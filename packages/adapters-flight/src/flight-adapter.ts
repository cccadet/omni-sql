import type { ConnectionConfig, ExplainResult, FunctionDef, IndexInfo, QueryResult, QueryResultColumn, Relation } from "@omni-sql/ts-types";
import { flightSqlDescriptor } from "@omni-sql/dialect-descriptors";
import { AdapterError, CachedAdapter, type Adapter, type QueryBatch, type QueryStreamOptions, type RowInsertSpec, type RowUpdateSpec, type TestResult } from "@omni-sql/adapters-core";

/** Subset of the native `@omni-sql/flight-native` addon the adapter uses. */
export interface FlightCursorLike {
  next(maxRows: number): Promise<string>;
  close(): Promise<void>;
}
export interface FlightConnectionLike {
  query(sql: string): Promise<FlightCursorLike>;
  executeUpdate(sql: string): Promise<number>;
  schemas(): Promise<string>;
  tables(schema?: string | null): Promise<string>;
}
export interface FlightConnectOptions {
  endpoint: string;
  username?: string;
  password?: string;
  token?: string;
  headers?: Record<string, string>;
  timeoutMs?: number;
}
export interface FlightDriver { connect(options: FlightConnectOptions): Promise<FlightConnectionLike>; }

interface Page { columns: QueryResultColumn[]; rows: unknown[][]; done: boolean; }
interface NativeTable { catalog: string | null; schema: string | null; name: string | null; type: string | null; columns?: { name: string; dataType: string; nullable: boolean }[]; }

// The addon is a platform binary. Loading it lazily keeps a missing or
// mismatched build from crashing the backend: only Flight connections fail.
export function lazyFlightDriver(load: () => Promise<FlightDriver> = loadNativeDriver): FlightDriver {
  let loaded: Promise<FlightDriver> | undefined;
  return {
    connect: async (options) => {
      loaded ??= load().catch((error: unknown) => {
        loaded = undefined;
        throw new AdapterError("driver-missing", `não foi possível carregar o driver Arrow Flight: ${errorText(error)}`, { cause: error });
      });
      return (await loaded).connect(options);
    },
  };
}
async function loadNativeDriver(): Promise<FlightDriver> {
  const native = (await import("@omni-sql/flight-native")).default as { FlightSqlConnection: FlightDriver };
  return { connect: (options) => native.FlightSqlConnection.connect(options) };
}
const defaultFlightDriver = lazyFlightDriver();

const UPDATE_STATEMENT = /^(?:INSERT|UPDATE|DELETE|MERGE|UPSERT|CREATE|DROP|ALTER|TRUNCATE|GRANT|REVOKE|COMMENT|ATTACH|DETACH|USE|SET|INSTALL|LOAD|COPY|VACUUM|CHECKPOINT)\b/iu;

export class FlightSqlAdapter extends CachedAdapter implements Adapter {
  readonly dialect = "flight-sql" as const;
  private connection: FlightConnectionLike | null = null;
  private connecting?: Promise<FlightConnectionLike>;
  private readonly options: FlightConnectOptions;
  private readonly driver: FlightDriver;
  private tableCache?: Promise<readonly NativeTable[]>;

  constructor(config: ConnectionConfig, password?: string, driver: FlightDriver = defaultFlightDriver) {
    super(config);
    const endpoint = normalizeFlightEndpoint(config.endpoint);
    const timeoutSeconds = positiveInteger(config.options?.timeout, 30);
    const headers = stringRecord(config.options?.headers);
    this.options = {
      endpoint,
      timeoutMs: timeoutSeconds * 1000,
      ...(config.user ? { username: config.user, ...(password ? { password } : {}) } : password ? { token: password } : {}),
      ...(headers ? { headers } : {}),
    };
    this.driver = driver;
  }

  async connect(): Promise<void> { await this.getConnection(); }
  async close(): Promise<void> {
    if (this.connecting) await this.connecting.catch(() => undefined);
    // Dropping the reference releases the gRPC channel once pending cursors end.
    this.connection = null;
    this.tableCache = undefined;
  }
  async test(): Promise<TestResult> {
    const started = Date.now();
    try {
      const connection = await this.getConnection();
      await connection.schemas();
      return { ok: true, latencyMs: Date.now() - started };
    } catch (error) { return { ok: false, latencyMs: Date.now() - started, message: classifyFlightError(error).message }; }
  }

  async listAvailableSchemas(): Promise<readonly string[]> {
    const connection = await this.getConnection();
    const rows = parseJson<{ catalog: string | null; schema: string | null }[]>(await connection.schemas().catch((error: unknown) => { throw classifyFlightError(error); }));
    const names = rows.map((row) => displaySchema(row.catalog, row.schema));
    if (names.length === 0) for (const table of await this.tables()) names.push(displaySchema(table.catalog, table.schema));
    return [...new Set(names)].sort(compareStrings);
  }
  protected databaseName(): string { return "flight-sql"; }
  protected async introspectSchemas(): Promise<readonly (readonly [unknown, string, readonly Relation[]])[]> {
    this.tableCache = undefined;
    const grouped = new Map<string, Relation[]>();
    for (const table of await this.tables()) {
      if (!table.name) continue;
      const schema = displaySchema(table.catalog, table.schema);
      if (this.schemaFilter?.length && !this.schemaFilter.includes(schema)) continue;
      const relation: Relation = {
        schema,
        name: table.name,
        kind: /view/iu.test(table.type ?? "") ? "view" : "table",
        columns: (table.columns ?? []).map((column, index) => ({
          name: column.name || `column_${index + 1}`,
          dataType: column.dataType || "UNKNOWN",
          nullable: column.nullable,
          isPrimaryKey: false,
          ordinalPosition: index + 1,
        })),
        constraints: [],
      };
      grouped.set(schema, [...(grouped.get(schema) ?? []), relation]);
    }
    return [...grouped.entries()].sort(([a], [b]) => compareStrings(a, b)).map(([schema, relations]) => [schema, schema, relations] as const);
  }
  protected async listFunctionsForSchema(_schema: string): Promise<readonly FunctionDef[]> { return []; }

  async runQuery(sql: string, limit: number): Promise<QueryResult> {
    return this.execute(sql, limit, true);
  }

  /** Flight SQL has no read-only transaction. Callers validate the SQL first;
   * this path only guarantees the statement never goes through the update RPC. */
  async runReadOnlyQuery(sql: string, limit: number): Promise<QueryResult> {
    return this.execute(sql, limit, false);
  }

  private async execute(sql: string, limit: number, allowUpdate: boolean): Promise<QueryResult> {
    const started = Date.now();
    const connection = await this.getConnection();
    try {
      if (allowUpdate && isUpdateStatement(sql)) {
        const affected = await connection.executeUpdate(sql);
        return { columns: [], rows: [], rowsAffected: affected >= 0 ? affected : undefined, rowsMoreAvailable: false, elapsedMs: Date.now() - started };
      }
      const cursor = await connection.query(sql);
      try {
        let columns: QueryResultColumn[] = [];
        const rows: unknown[][] = [];
        let done = false;
        while (rows.length <= limit) {
          const page = parsePage(await cursor.next(limit + 1 - rows.length));
          if (page.columns.length) columns = page.columns;
          rows.push(...page.rows);
          if (page.done) { done = true; break; }
        }
        return { columns, rows: rows.slice(0, limit), rowsMoreAvailable: rows.length > limit || !done, elapsedMs: Date.now() - started };
      } finally { await cursor.close().catch(() => undefined); }
    } catch (error) { throw classifyFlightError(error); }
  }

  async *streamQuery(sql: string, options: QueryStreamOptions): AsyncIterable<QueryBatch> {
    if (!Number.isSafeInteger(options.batchSize) || options.batchSize < 1 || options.batchSize > 10_000) {
      throw new Error("stream batch size must be between 1 and 10000");
    }
    const connection = await this.getConnection();
    let cursor: FlightCursorLike | undefined;
    const abort = () => { void cursor?.close().catch(() => undefined); };
    options.signal.addEventListener("abort", abort, { once: true });
    try {
      cursor = await connection.query(sql);
      let emitted = false;
      while (!options.signal.aborted) {
        const page = parsePage(await cursor.next(options.batchSize));
        for (const row of page.rows) for (const [index, value] of row.entries()) {
          const column = page.columns[index];
          if (typeof value === "string" && column && /^(?:U?Int64|Decimal)/iu.test(column.dataType)) {
            throw new Error(`Arrow Flight analytical streaming cannot preserve ${column.dataType} precision; cast ${column.name} to text in the source SQL`);
          }
        }
        if (page.rows.length > 0 || (!emitted && page.done)) {
          emitted = true;
          yield { columns: page.columns, rows: page.rows };
        }
        if (page.done) break;
      }
      if (options.signal.aborted) throw new Error("analytical source query cancelled");
    } catch (error) {
      if (options.signal.aborted) throw error;
      throw classifyFlightError(error);
    } finally {
      options.signal.removeEventListener("abort", abort);
      await cursor?.close().catch(() => undefined);
    }
  }

  async explain(_sql: string): Promise<ExplainResult> { throw new AdapterError("unsupported", "EXPLAIN não é portável via Arrow Flight SQL"); }
  async listIndexes(_schema: string, _table: string): Promise<readonly IndexInfo[]> { return []; }
  async getDefinition(_kind: "view" | "function", _schema: string, _name: string): Promise<string> { throw new AdapterError("unsupported", "definição de objetos não é portável via Arrow Flight SQL"); }
  async updateRow(_spec: RowUpdateSpec): Promise<number> { throw new AdapterError("unsupported", "edição de célula ainda não é suportada via Arrow Flight SQL"); }
  async insertRow(_spec: RowInsertSpec): Promise<number> { throw new AdapterError("unsupported", "inserção de linha ainda não é suportada via Arrow Flight SQL"); }
  dialectDescriptor() { return flightSqlDescriptor; }

  private async tables(): Promise<readonly NativeTable[]> {
    this.tableCache ??= this.getConnection()
      .then(async (connection) => parseJson<NativeTable[]>(await connection.tables(null)))
      .catch((error: unknown) => { this.tableCache = undefined; throw classifyFlightError(error); });
    return this.tableCache;
  }
  private async getConnection(): Promise<FlightConnectionLike> {
    if (this.connection) return this.connection;
    this.connecting ??= this.driver.connect(this.options)
      .then((connection) => (this.connection = connection))
      .catch((error: unknown) => { throw classifyFlightError(error); })
      .finally(() => { this.connecting = undefined; });
    return this.connecting;
  }
}

/** Accepts `host:port` and the Flight URI schemes; rejects other schemes and embedded credentials. */
export function normalizeFlightEndpoint(endpoint: string): string {
  const value = endpoint.trim();
  if (!value) throw new AdapterError("credentials", "Arrow Flight requer um endpoint host:porta");
  const withScheme = value.includes("://") ? value : `grpc://${value}`;
  const match = /^(grpc(?:\+tcp|\+tls)?):\/\/([^/?#]+)\/?$/iu.exec(withScheme);
  if (!match) throw new AdapterError("credentials", "endpoint Arrow Flight deve ser grpc://host:porta ou grpc+tls://host:porta");
  if (match[2]!.includes("@")) throw new AdapterError("credentials", "endpoint Arrow Flight não pode incluir usuário ou senha; use os campos de conexão");
  return `${match[1]!.toLowerCase()}://${match[2]}`;
}

export function isUpdateStatement(sql: string): boolean {
  const body = sql.replace(/^(?:\s+|--[^\n]*(?:\n|$)|\/\*[\s\S]*?\*\/)*/u, "");
  return UPDATE_STATEMENT.test(body);
}

function parsePage(raw: string): Page {
  const page = parseJson<Page>(raw);
  return { columns: page.columns ?? [], rows: page.rows ?? [], done: page.done === true };
}
function parseJson<T>(raw: string): T {
  try { return JSON.parse(raw) as T; }
  catch (error) { throw new AdapterError("unsupported", "resposta inválida do driver Arrow Flight", { cause: error }); }
}
function displaySchema(catalog: string | null, schema: string | null): string {
  return schema || catalog || "default";
}
/** `options.headers` is a JSON object of string values (connection options are scalar). */
function stringRecord(raw: unknown): Record<string, string> | undefined {
  let value: unknown;
  try { value = typeof raw === "string" ? JSON.parse(raw) : undefined; } catch { return undefined; }
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const entries = Object.entries(value).filter((entry): entry is [string, string] => typeof entry[1] === "string" && entry[0].trim() !== "");
  return entries.length ? Object.fromEntries(entries) : undefined;
}
function positiveInteger(value: unknown, fallback: number): number { return typeof value === "number" && Number.isInteger(value) && value > 0 ? value : fallback; }
function compareStrings(left: string, right: string): number { return left.localeCompare(right, undefined, { numeric: true, sensitivity: "base" }); }
function errorText(error: unknown): string { return error instanceof Error ? error.message : String(error); }

export function classifyFlightError(error: unknown): AdapterError {
  if (error instanceof AdapterError) return error;
  const message = errorText(error).replace(/(authorization|password)\s*[:=]\s*\S+/giu, "$1=***");
  const tag = /^credentials:|Unauthenticated|PermissionDenied|authenticat|password|credential|invalid token/iu.test(message) ? "credentials"
    : /^timeout:|DeadlineExceeded|timed out|timeout/iu.test(message) ? "timeout"
    : /^network:|Unavailable|transport error|connection refused|dns error|tcp connect/iu.test(message) ? "network" : "unsupported";
  return new AdapterError(tag, message.replace(/^(?:credentials|timeout|network):\s*/u, ""), { cause: error });
}
