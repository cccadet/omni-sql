import mysql, { type Pool, type PoolConnection, type RowDataPacket } from "mysql2/promise";
import type { Connection as CallbackConnection, FieldPacket } from "mysql2";
import type {
  ConnectionConfig,
  ExplainResult,
  FunctionDef,
  IndexInfo,
  QueryResult,
  Relation,
} from "@omni-sql/ts-types";
import { mysqlDescriptor, mariadbDescriptor } from "@omni-sql/dialect-descriptors";
import { databaseDiagnostic, type Adapter, type QueryBatch, type QueryStreamOptions, type RowInsertSpec, type RowUpdateSpec, type TestResult } from "@omni-sql/adapters-core";
import { CachedAdapter } from "@omni-sql/adapters-core";
import {
  getDefinitionViaPool,
  getTableDefinitionViaPool,
  insertRowViaPool,
  cancelQueryViaPool,
  introspectSchemas,
  listFunctionsPerSchema,
  listIndexesViaPool,
  listSchemaNames,
  runQueryViaPool,
  updateRowViaPool,
} from "./introspection.ts";

/**
 * Adaptador MySQL real (Fase 4). Usa driver `mysql2/promise` com pool
 * nativo. Introspecção via `information_schema` — mesma família de views
 * ANSI usada pelo `adapters-pg`, mas MySQL não tem overload de função nem
 * precisa de um segundo join para achegar FK (`key_column_usage` já traz
 * `referenced_table_*` direto).
 *
 * O motor de autocomplete nunca viu isto — só consome a interface `Adapter`.
 * O dialeto `mariadb` reusa este adaptador (mesmo protocolo de fio).
 */
export class MysqlAdapter extends CachedAdapter implements Adapter {
  readonly dialect: "mysql" | "mariadb";

  private readonly pool: Pool;
  private activeQuery: {
    threadId: number;
    token: symbol;
  } | null = null;

  constructor(config: ConnectionConfig, password?: string) {
    super(config);
    this.dialect = config.dialect === "mariadb" ? "mariadb" : "mysql";
    this.pool = mysql.createPool({
      ...parseEndpoint(config.endpoint, config.user, password, config.options),
      connectionLimit: 4,
      connectTimeout: 10_000,
    });
  }

  async connect(): Promise<void> {
    const c = await this.pool.getConnection();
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
    const conn = await this.pool.getConnection();
    try {
      return await listSchemaNames(conn);
    } finally {
      conn.release();
    }
  }

  protected databaseName(): string {
    return this.dialect;
  }

  protected async introspectSchemas(): Promise<readonly (readonly [unknown, string, readonly Relation[]])[]> {
    const conn = await this.pool.getConnection();
    try {
      return await introspectSchemas(conn, this.schemaFilter);
    } finally {
      conn.release();
    }
  }

  protected async listFunctionsForSchema(schema: string): Promise<readonly FunctionDef[]> {
    const conn = await this.pool.getConnection();
    try {
      return await listFunctionsPerSchema(conn, schema);
    } finally {
      conn.release();
    }
  }

  async runQuery(sql: string, limit: number): Promise<QueryResult> {
    return runQueryViaPool(this.pool, sql, limit, (connection) => this.trackQuery(connection));
  }

  async runReadOnlyQuery(sql: string, limit: number): Promise<QueryResult> {
    return runQueryViaPool(this.pool, sql, limit, (connection) => this.trackQuery(connection), true);
  }

  private trackQuery(connection: PoolConnection): () => void {
    const activeQuery = {
      threadId: connection.threadId,
      token: Symbol(),
    };
    this.activeQuery = activeQuery;
    return () => {
      if (this.activeQuery?.token === activeQuery.token) this.activeQuery = null;
    };
  }

  async cancelRunning(): Promise<void> {
    const activeQuery = this.activeQuery;
    if (!activeQuery) return;
    await cancelQueryViaPool(
      this.pool,
      activeQuery.threadId,
      () => this.activeQuery?.token === activeQuery.token,
    );
  }

  async updateRow(spec: RowUpdateSpec): Promise<number> {
    return updateRowViaPool(this.pool, spec);
  }
  async insertRow(spec: RowInsertSpec): Promise<number> { return insertRowViaPool(this.pool, spec); }

  async explain(sql: string): Promise<ExplainResult> {
    const [rows] = await this.pool.query<(RowDataPacket & { EXPLAIN: string })[]>(
      `EXPLAIN FORMAT=JSON ${sql}`,
    );
    const textual = rows[0]?.EXPLAIN ?? "{}";
    return { textual, format: "json", raw: JSON.parse(textual) };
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
    const connection = await this.pool.getConnection();
    const activeQuery = { threadId: connection.threadId, token: Symbol() };
    this.activeQuery = activeQuery;
    const abort = () => { void this.cancelRunning().catch(() => undefined); };
    options.signal.addEventListener("abort", abort, { once: true });
    try {
      const query = (connection.connection as unknown as CallbackConnection).query({
        sql, rowsAsArray: true, supportBigNumbers: true, bigNumberStrings: true, dateStrings: true,
      });
      let columns: QueryBatch["columns"] = [];
      query.once("fields", (fields: FieldPacket[]) => {
        columns = fields.map((field) => ({
          name: field.name,
          dataType: mysqlFieldTypeName(field),
          nullable: true,
        }));
      });
      const stream = query.stream({ highWaterMark: options.batchSize });
      let rows: QueryBatch["rows"][number][] = [];
      let emittedRows = false;
      for await (const row of stream) {
        if (options.signal.aborted) break;
        rows.push(row as unknown[]);
        if (rows.length >= options.batchSize) {
          yield { columns, rows };
          emittedRows = true;
          rows = [];
        }
      }
      if (options.signal.aborted) throw new Error("analytical source query cancelled");
      if (rows.length > 0 || !emittedRows) yield { columns, rows };
    } finally {
      options.signal.removeEventListener("abort", abort);
      if (this.activeQuery?.token === activeQuery.token) this.activeQuery = null;
      connection.release();
    }
  }

  async getTableDefinition(schema: string, name: string): Promise<string> {
    return getTableDefinitionViaPool(this.pool, schema, name);
  }

  dialectDescriptor() {
    return this.dialect === "mariadb" ? mariadbDescriptor : mysqlDescriptor;
  }
}

// ─────────────────────────── Wire helpers

interface PoolOptions {
  uri?: string;
  host?: string;
  port?: number;
  database?: string;
  user?: string;
  password?: string;
}

function parseEndpoint(
  endpoint: string,
  user: string,
  password?: string,
  options?: Record<string, string | number | boolean>,
): PoolOptions {
  if (endpoint.startsWith("mysql://") || endpoint.startsWith("mariadb://")) {
    return { uri: endpoint.replace(/^mariadb:\/\//, "mysql://") };
  }
  // host:port/db sem user embutido — passa opções estruturadas ao pool.
  const [hostPort, db] = endpoint.split("/");
  const [host, port] = (hostPort ?? "").split(":");
  return {
    ...options,
    host: host ?? "",
    ...(port ? { port: Number(port) } : {}),
    database: db ?? "",
    user,
    ...(password !== undefined && password.length > 0 ? { password } : {}),
  };
}

export type { Pool, PoolConnection };

/**
 * mysql2 reports column types as protocol codes; local analysis maps column
 * types by name, so a bare code (`"3"`) would import every column as text.
 */
export function mysqlFieldTypeName(field: Partial<Pick<FieldPacket, "type" | "columnLength" | "decimals" | "flags" | "characterSet">>): string {
  const decimals = field.decimals ?? 0;
  switch (field.type) {
    case 0: case 246: {
      const unsigned = (Number(field.flags ?? 0) & 32) !== 0;
      const length = field.columnLength ?? 0;
      const precision = Math.min(38, Math.max(1, length - (decimals > 0 ? 1 : 0) - (unsigned ? 0 : 1)));
      return `decimal(${precision},${Math.min(decimals, precision)})`;
    }
    case 1: case 2: case 3: case 8: case 9: case 13: return "bigint";
    case 4: case 5: return "double";
    case 10: case 14: return "date";
    case 7: case 12: return "timestamp";
    case 11: return "time";
    case 245: return "json";
    case 249: case 250: case 251: case 252:
      return field.characterSet === 63 ? "blob" : "text";
    default: return "varchar";
  }
}
