import pg, { type Pool, type PoolClient, type Query as PgQuery, type QueryResult as PgQueryResult } from "pg";
import { randomUUID } from "node:crypto";
import type {
  ConnectionConfig,
  ExplainResult,
  FunctionDef,
  IndexInfo,
  QueryResult,
  Relation,
} from "@omni-sql/ts-types";
import { postgresDescriptor } from "@omni-sql/dialect-descriptors";
import { databaseDiagnostic, type Adapter, type QueryBatch, type QueryStreamOptions, type RowInsertSpec, type RowUpdateSpec, type TestResult } from "@omni-sql/adapters-core";
import { CachedAdapter } from "@omni-sql/adapters-core";
import {
  getDefinitionViaPool,
  getTableDefinitionViaPool,
  insertRowViaPool,
  introspectSchemas,
  listFunctionsPerSchema,
  listIndexesViaPool,
  listSchemaNames,
  mapPgOidToDataType,
  runQueryViaPool,
  runReadOnlyQueryViaPool,
  updateRowViaPool,
} from "./introspection.ts";

/**
 * Adaptador PostgreSQL real (Fase 2).
 *
 * Usa driver `pg` (node-postgres) com pool nativo. Introspecção via
 * `information_schema` (relações/colunas constraints) + `pg_catalog`
 * (`pg_proc`, `pg_namespace`, `pg_type`) para funções com overloads.
 *
 * O motor de autocomplete nunca viu isto — só consome a interface `Adapter`.
 */
export class PostgresAdapter extends CachedAdapter implements Adapter {
  readonly dialect = "postgres" as const;

  private readonly pool: Pool;
  private activeQuery: {
    client: PoolClient;
    query: PgQuery;
    token: symbol;
  } | null = null;

  constructor(config: ConnectionConfig, password?: string) {
    super(config);
    const conn = parseEndpoint(config.endpoint, config.user, password, config.options);
    this.pool = new pg.Pool({
      connectionString: conn.connectionString,
      max: 4,
      statement_timeout: 30_000,
      ...(conn.directOptions ?? {}),
    });
    // timestamptz values are returned as text in the session zone; use the
    // desktop's zone so they read like local time instead of the server's.
    const zone = localTimeZone();
    if (zone) {
      this.pool.on("connect", (client) => {
        client.query(`SET TIME ZONE '${zone}'`).catch(() => undefined);
      });
    }
  }

  async connect(): Promise<void> {
    const c = await this.pool.connect();
    await c.query("SELECT 1");
    c.release();
  }
  async close(): Promise<void> {
    await this.pool.end();
  }
  async test(): Promise<TestResult> {
    const t0 = Date.now();
    try {
      await this.connect();
      return { ok: true, latencyMs: Date.now() - t0 };
    } catch (e) {
      return { ok: false, latencyMs: Date.now() - t0, message: (e as Error).message };
    }
  }

  async listAvailableSchemas(): Promise<readonly string[]> {
    const client = await this.pool.connect();
    try {
      return await listSchemaNames(client);
    } finally {
      client.release();
    }
  }

  protected databaseName(): string {
    return "postgres";
  }

  protected async introspectSchemas(): Promise<readonly (readonly [unknown, string, readonly Relation[]])[]> {
    const client = await this.pool.connect();
    try {
      return await introspectSchemas(client, this.schemaFilter);
    } finally {
      client.release();
    }
  }

  protected async listFunctionsForSchema(schema: string): Promise<readonly FunctionDef[]> {
    const client = await this.pool.connect();
    try {
      return await listFunctionsPerSchema(client, schema);
    } finally {
      client.release();
    }
  }

  async runQuery(sql: string, limit: number): Promise<QueryResult> {
    return runQueryViaPool(this.pool, sql, limit, undefined, (client, query) => {
      const activeQuery = { client, query, token: Symbol() };
      this.activeQuery = activeQuery;
      return () => {
        if (this.activeQuery?.token === activeQuery.token) this.activeQuery = null;
      };
    });
  }

  async runReadOnlyQuery(sql: string, limit: number): Promise<QueryResult> {
    return runReadOnlyQueryViaPool(this.pool, sql, limit, (client, query) => {
      const activeQuery = { client, query, token: Symbol() };
      this.activeQuery = activeQuery;
      return () => {
        if (this.activeQuery?.token === activeQuery.token) this.activeQuery = null;
      };
    });
  }

  async cancelRunning(): Promise<void> {
    const activeQuery = this.activeQuery;
    if (!activeQuery) return;

    const pgCancel = (pg as unknown as {
      cancel?: (client: PoolClient, query: PgQuery) => void;
    }).cancel;
    if (pgCancel) {
      pgCancel(activeQuery.client, activeQuery.query);
      return;
    }

    // pg@8 exposes cancellation as Client#cancel(client, query). The fresh
    // Client owns separate connection used only for PostgreSQL cancel packet.
    const cancelClient = new pg.Client(this.pool.options);
    const cancel = (pg.Client.prototype as unknown as {
      cancel(client: PoolClient, query: PgQuery): void;
    }).cancel;
    cancel.call(cancelClient, activeQuery.client, activeQuery.query);
  }

  async updateRow(spec: RowUpdateSpec): Promise<number> {
    return updateRowViaPool(this.pool, spec);
  }
  async insertRow(spec: RowInsertSpec): Promise<number> { return insertRowViaPool(this.pool, spec); }

  async explain(sql: string): Promise<ExplainResult> {
    const client = await this.pool.connect();
    let discard = false;
    try {
      await client.query("BEGIN READ ONLY");
      // Extended protocol rejects additional statements, including COMMIT bypasses.
      const query = { text: `EXPLAIN (FORMAT JSON) ${sql}`, queryMode: "extended" };
      const r = await client.query(query);
      return {
        textual: JSON.stringify(r.rows, null, 2),
        format: "json",
        raw: r.rows,
      };
    } finally {
      try {
        await client.query("ROLLBACK");
      } catch {
        discard = true;
      }
      client.release(discard);
    }
  }

  async validateQuery(sql: string) {
    try { await this.explain(sql); return []; }
    catch (e) { return [databaseDiagnostic(sql, e, this.dialect)] as const; }
  }

  async listIndexes(schema: string, table: string): Promise<readonly IndexInfo[]> {
    return listIndexesViaPool(this.pool, schema, table);
  }

  async getDefinition(kind: "view" | "function", schema: string, name: string): Promise<string> {
    return getDefinitionViaPool(this.pool, kind, schema, name);
  }

  async *streamQuery(sql: string, options: QueryStreamOptions): AsyncIterable<QueryBatch> {
    if (!Number.isSafeInteger(options.batchSize) || options.batchSize < 1 || options.batchSize > 10_000) {
      throw new Error("stream batch size must be between 1 and 10000");
    }
    const client = await this.pool.connect();
    const cursorName = `omni_analysis_${randomUUID().replaceAll("-", "")}`;
    const abort = () => { void this.cancelRunning(); };
    options.signal.addEventListener("abort", abort, { once: true });
    try {
      await client.query("BEGIN READ ONLY");
      await client.query(`DECLARE ${cursorName} NO SCROLL CURSOR FOR ${sql}`);
      let emittedSchema = false;
      while (!options.signal.aborted) {
        const query = new pg.Query({
          text: `FETCH ${options.batchSize} FROM ${cursorName}`,
          types: { getTypeParser: (oid, format) =>
            [1082, 1083, 1114, 1184, 1266].includes(oid)
              ? (value: string) => value
              : pg.types.getTypeParser(oid, format),
          },
        });
        const activeQuery = { client, query, token: Symbol() };
        this.activeQuery = activeQuery;
        const result = await new Promise<PgQueryResult>((resolve, reject) => {
          query.once("error", reject);
          query.once("end", resolve);
          client.query(query);
        }).finally(() => {
          if (this.activeQuery?.token === activeQuery.token) this.activeQuery = null;
        });
        const columns = result.fields.map((field) => ({
          name: field.name,
          dataType: mapPgOidToDataType(field.dataTypeID),
          nullable: true,
        }));
        if (result.rows.length === 0) {
          if (!emittedSchema) yield { columns, rows: [] };
          break;
        }
        emittedSchema = true;
        yield {
          columns,
          rows: result.rows.map((row) => columns.map((column) => (row as Record<string, unknown>)[column.name] ?? null)),
        };
      }
      if (options.signal.aborted) throw new Error("analytical source query cancelled");
    } finally {
      options.signal.removeEventListener("abort", abort);
      this.activeQuery = null;
      await client.query("ROLLBACK").catch(() => undefined);
      client.release();
    }
  }

  async getTableDefinition(schema: string, name: string): Promise<string> {
    return getTableDefinitionViaPool(this.pool, schema, name);
  }

  dialectDescriptor() {
    return postgresDescriptor;
  }
}

// ─────────────────────────── Wire helpers

interface ParsedEndpoint {
  connectionString?: string;
  directOptions?: Record<string, string | number | boolean>;
}

function parseEndpoint(
  endpoint: string,
  user: string,
  password?: string,
  options?: Record<string, string | number | boolean>,
): ParsedEndpoint {
  const directOptions: Record<string, string | number | boolean> = { ...options };
  if (password !== undefined && password.length > 0) {
    directOptions.password = password;
  }

  if (endpoint.startsWith("postgres://") || endpoint.startsWith("postgresql://")) {
    return { connectionString: endpoint, directOptions };
  }
  if (endpoint.startsWith("host=") || endpoint.startsWith("port=")) {
    return { connectionString: endpoint, directOptions };
  }
  // host:port/db without user — pass structured options to pg.Pool.
  const [hostPort, db] = endpoint.split("/");
  const [host, port] = (hostPort ?? "").split(":");
  return {
    directOptions: {
      ...directOptions,
      host: host ?? "",
      ...(port ? { port: Number(port) } : {}),
      database: db ?? "postgres",
      user,
    },
  };
}

export type { Pool, PoolClient };

function localTimeZone(): string | null {
  try {
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    return /^[A-Za-z0-9_+\-/]{1,64}$/.test(zone) ? zone : null;
  } catch {
    return null;
  }
}
