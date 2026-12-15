import os from "node:os";
import path from "node:path";
import fs from "node:fs";
import { ListBucketsCommand, S3Client } from "@aws-sdk/client-s3";
import { connectionMcpAccess, connectionMcpApproval, type ConnectionConfig, type McpAccess, type McpApproval, type Relation, type Database } from "@omni-sql/ts-types";
import type { Adapter, QueryBatch } from "@omni-sql/adapters-core";
import { registerAdapter, resolveAdapter } from "@omni-sql/adapters-core";
import { PostgresAdapter } from "@omni-sql/adapters-pg";
import { OracleAdapter } from "@omni-sql/adapters-oracle";
import { MysqlAdapter } from "@omni-sql/adapters-mysql";
import { MssqlAdapter } from "@omni-sql/adapters-mssql";
import { JdbcAdapter } from "@omni-sql/adapters-jdbc";
import { mongoSqlToNative } from "./mongo-sql.ts";
import { validateDumpParams, writeDump, type DumpParams, type DumpResult } from "./dump.ts";
import { mongoSqlSourcePlan } from "./mongo-sql-source.ts";
import { MongoAdapter } from "./mongo-adapter.ts";
import { OdbcAdapter } from "@omni-sql/adapters-odbc";
import { FlightSqlAdapter } from "@omni-sql/adapters-flight";
import { SqliteAdapter } from "@omni-sql/adapters-sqlite";
import { dialectDescriptor, duckdbFunctions, quoteIdentifier } from "@omni-sql/dialect-descriptors";
import {
  analyzeReadOnlySql,
  autocompleteTier1,
  findStatement,
  tokenize,
  type MetadataSource,
  type ScopeRef,
  type Token,
} from "@omni-sql/autocomplete-engine";
import { MetadataCache } from "@omni-sql/metadata-cache";
import { RpcDatabaseError, RpcValidationError, safeOracleDatabaseError, safePostgresDatabaseError, safeSqliteDatabaseError } from "./rpc-errors.ts";
import {
  assertEndpointHasNoEmbeddedCredentials,
  assertExecutionRiskAccepted,
  assertSafeExplainSql,
  extractLegacyEndpointCredentials,
} from "./security-policy.ts";

import { resolveCteRelations, analyzeQueryEditability } from "./sidecar-client.ts";
import { diagnoseDialectFunctions, diagnosePolyglotSyntaxError, mergeDiagnostics } from "./sql-diagnostics.ts";
import {
  getPassword,
  setPassword,
  deletePassword,
  passwordSlotFor,
} from "./keyring.ts";
import type {
  BackendRpcRouter,
  AddConnectionParams,
  AddConnectionResult,
  ListConnectionsResult,
  ListConnectionGroupsResult,
  CreateConnectionGroupParams,
  CreateConnectionGroupResult,
  RenameConnectionGroupParams,
  RenameConnectionGroupResult,
  DeleteConnectionGroupParams,
  DeleteConnectionGroupResult,
  MoveConnectionParams,
  MoveConnectionResult,
  TestConnectionParams,
  TestConnectionResult,
  ConnectionStatusParams,
  ListSchemasParams,
  ListSchemasResult,
  RunQueryParams,
  RunQueryResult,
  CancelQueryParams,
  CancelQueryResult,
  ExplainQueryParams,
  ExplainQueryResult,
  DiagnoseQueryParams,
  DiagnoseQueryResult,
  AnalyzeEditabilityParams,
  AnalyzeEditabilityResult,
  LookupRelatedRowParams,
  LookupRelatedRowResult,
  UpdateRowParams,
  UpdateRowResult,
  InsertRowParams,
  InsertRowResult,
  IntrospectParams,
  IntrospectResult,
  ListRelationsParams,
  ListRelationsResult,
  ListColumnsParams,
  ListColumnsResult,
  ListFunctionsParams,
  ListFunctionsResult,
  ListIndexesParams,
  ListIndexesResult,
  GetDefinitionParams,
  GetDefinitionResult,
  CompletionParams,
  CompletionResult,
  UpdateCheckParams,
  UpdateCheckResult,
} from "./protocol.ts";

// ─────────────────────────── SQLite cache path

const DB_PATH = process.env.OMNI_SQL_METADATA_DB
  ?? path.join(
    process.env.XDG_DATA_HOME ?? path.join(os.homedir(), ".local", "share"),
    "omni-sql",
    "metadata.db",
  );
fs.mkdirSync(path.dirname(DB_PATH), { recursive: true });
console.log(`[omni-sql] metadata cache at ${DB_PATH}`);

const cache = MetadataCache.open(DB_PATH);

// ─────────────────────────── State

interface Session {
  config: ConnectionConfig;
  adapter: Adapter;
}

const sessions = new Map<string, Session>();

const activeQueries = new Set<string>();

async function runCancellableQuery(session: Session, sql: string, limit: number, signal?: AbortSignal): Promise<RunQueryResult> {
  return withCancellableSession(session, signal, () => session.adapter.runQuery(sql, limit));
}

async function withCancellableSession<T>(session: Session, signal: AbortSignal | undefined, execute: () => Promise<T>): Promise<T> {
  const id = session.config.id;
  if (activeQueries.has(id)) throw new RpcValidationError("A query is already running on this connection");
  activeQueries.add(id);
  let started = false;
  let cancellation: Promise<void> | undefined;
  const cancel = (): void => {
    if (started) cancellation ??= session.adapter.cancelRunning?.().catch(() => undefined);
  };
  signal?.addEventListener("abort", cancel, { once: true });
  try {
    signal?.throwIfAborted();
    await session.adapter.connect();
    signal?.throwIfAborted();
    started = true;
    return await execute();
  } finally {
    signal?.removeEventListener("abort", cancel);
    await cancellation;
    activeQueries.delete(id);
  }
}

const DEFAULT_QUERY_LIMIT = 1_000;
const MAX_QUERY_LIMIT = 10_000;
const RELEASES_URL = "https://api.github.com/repos/cccadet/omni-sql/releases/latest";
// The beta channel considers every published release, prereleases included, so it also offers newer stables.
const RELEASES_LIST_URL = "https://api.github.com/repos/cccadet/omni-sql/releases?per_page=30";
const UPDATE_CHECK_TIMEOUT_MS = 2_000;

interface ReleaseVersion { core: [number, number, number]; prerelease: string[] }

function parseReleaseVersion(value: unknown): ReleaseVersion | null {
  if (typeof value !== "string") return null;
  const match = /^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/.exec(value);
  if (!match) return null;
  const core: [number, number, number] = [Number(match[1]), Number(match[2]), Number(match[3])];
  return core.every(Number.isSafeInteger) ? { core, prerelease: match[4]?.split(".") ?? [] } : null;
}

/** Semantic-version precedence: a release outranks its prereleases; numeric identifiers compare numerically. */
function compareVersions(left: ReleaseVersion, right: ReleaseVersion): number {
  for (let i = 0; i < 3; i += 1) {
    if (left.core[i] !== right.core[i]) return left.core[i]! - right.core[i]!;
  }
  if (left.prerelease.length === 0 || right.prerelease.length === 0) {
    return right.prerelease.length - left.prerelease.length;
  }
  for (let i = 0; i < Math.max(left.prerelease.length, right.prerelease.length); i += 1) {
    const a = left.prerelease[i];
    const b = right.prerelease[i];
    if (a === undefined) return -1;
    if (b === undefined) return 1;
    if (a === b) continue;
    const numericA = /^\d+$/.test(a);
    const numericB = /^\d+$/.test(b);
    if (numericA && numericB) return Number(a) - Number(b);
    if (numericA !== numericB) return numericA ? -1 : 1;
    return a < b ? -1 : 1;
  }
  return 0;
}

interface ReleaseCandidate { tag: string; url: string; version: ReleaseVersion }

function releaseCandidate(payload: unknown): ReleaseCandidate {
  if (payload === null || typeof payload !== "object") throw new Error("GitHub returned invalid release data");
  const release = payload as { tag_name?: unknown; html_url?: unknown };
  if (typeof release.tag_name !== "string" || typeof release.html_url !== "string") {
    throw new Error("GitHub returned incomplete release data");
  }
  const version = parseReleaseVersion(release.tag_name);
  let releaseUrl: URL;
  try {
    releaseUrl = new URL(release.html_url);
  } catch {
    throw new Error("GitHub returned invalid release URL");
  }
  if (!version || releaseUrl.protocol !== "https:") {
    throw new Error("GitHub returned an unsupported release");
  }
  return { tag: release.tag_name, url: release.html_url, version };
}

async function fetchReleases(url: string): Promise<unknown> {
  const response = await fetch(url, {
    headers: { accept: "application/vnd.github+json" },
    signal: AbortSignal.timeout(UPDATE_CHECK_TIMEOUT_MS),
  });
  if (!response.ok) throw new Error(`GitHub release check failed: HTTP ${response.status}`);
  return response.json();
}

async function newestBetaChannelRelease(): Promise<ReleaseCandidate | null> {
  const payload = await fetchReleases(RELEASES_LIST_URL);
  if (!Array.isArray(payload)) throw new Error("GitHub returned invalid release data");
  let newest: ReleaseCandidate | null = null;
  for (const item of payload) {
    // Drafts are unpublished, and non-version tags (the beta-channel manifest holder) are not installable releases.
    if (item === null || typeof item !== "object" || (item as { draft?: unknown }).draft === true) continue;
    let candidate: ReleaseCandidate;
    try {
      candidate = releaseCandidate(item);
    } catch {
      continue;
    }
    if (!newest || compareVersions(candidate.version, newest.version) > 0) newest = candidate;
  }
  return newest;
}

async function checkForUpdate({ currentVersion, channel = "stable" }: UpdateCheckParams): Promise<UpdateCheckResult> {
  const current = parseReleaseVersion(currentVersion);
  if (!current) throw new Error("invalid current application version");
  if (channel !== "stable" && channel !== "beta") throw new RpcValidationError("update.check channel must be stable or beta");
  const latest = channel === "beta" ? await newestBetaChannelRelease() : releaseCandidate(await fetchReleases(RELEASES_URL));
  if (!latest || compareVersions(latest.version, current) <= 0) return { available: false };
  return { available: true, version: latest.tag, releaseUrl: latest.url };
}

/** Validate untrusted JSON-RPC input before it reaches an adapter. */
export function normalizeQueryLimit(limit: unknown): number {
  if (limit === undefined) return DEFAULT_QUERY_LIMIT;
  if (typeof limit !== "number" || !Number.isFinite(limit) || !Number.isInteger(limit) || limit <= 0) {
    throw new RpcValidationError("query.run limit must be a finite positive integer");
  }
  if (limit > MAX_QUERY_LIMIT) {
    throw new RpcValidationError(`query.run limit must be at most ${MAX_QUERY_LIMIT}`);
  }
  return limit;
}

/** Close backend-owned resources during process shutdown. Safe to call more than once. */
let resourcesClosed = false;
export async function closeBackendResources(): Promise<void> {
  if (resourcesClosed) return;
  resourcesClosed = true;
  await Promise.allSettled(
    [...sessions.values()].map(async ({ adapter }) => {
      await adapter.close();
    }),
  );
  sessions.clear();
  cache.close();
}

// ─────────────────────────── Registry bootstrap

// Registro dos adaptadores reais suportados. Dialeto não registrado lança
// erro em resolveAdapter (não há mais fallback in-memory em produção).
registerAdapter("postgres", (config, password) => new PostgresAdapter(config, password));
registerAdapter("oracle", (config, password) => new OracleAdapter(config, password));
registerAdapter("mysql", (config, password) => new MysqlAdapter(config, password));
registerAdapter("mariadb", (config, password) => new MysqlAdapter(config, password));
registerAdapter("sqlserver", (config, password) => new MssqlAdapter(config, password));
registerAdapter("jdbc-generic", (config, password) => new JdbcAdapter(config, password));
registerAdapter("mongodb", (config, password) => new MongoAdapter(config, password));
registerAdapter("odbc", (config, password) => new OdbcAdapter(config, password));
registerAdapter("flight-sql", (config, password) => new FlightSqlAdapter(config, password));
registerAdapter("sqlite", (config, password) => new SqliteAdapter(config, password));

// ─────────────────────────── Adapter construction

// ─────────────────────────── Boot: restore persisted connections

// Never log adapter/keyring error text. Release launchers need no NODE_ENV.
function errorMessage(_error: unknown): string {
  return "operation failed";
}

function logValue(value: unknown): string {
  return String(value).replace(
    new RegExp(`[${String.fromCharCode(0)}-${String.fromCharCode(31)}${String.fromCharCode(127)}]`, "g"),
    (c) =>
    `\\u${c.charCodeAt(0).toString(16).padStart(4, "0")}`,
  );
}

async function readStoredPassword(
  config: Pick<ConnectionConfig, "id">,
  context: string,
): Promise<string | undefined> {
  try {
    return await getPassword(config);
  } catch (error) {
    console.warn(
      `[omni-sql] keyring read failed while ${logValue(context)}; ` +
      `continuing without stored password: ${errorMessage(error)}`,
    );
    return undefined;
  }
}

async function restoreConnections(): Promise<void> {
  for (const persistedConfig of cache.listConnections()) {
    if (persistedConfig.dialect === "s3" || persistedConfig.dialect === "duckdb") continue;
    let cfg = persistedConfig;
    let password: string | undefined;
    try {
      password = await getPassword(cfg);
    } catch (error) {
      console.warn(
        `[omni-sql] skipped restore for connection; keyring read failed: ${errorMessage(error)}`,
      );
      continue;
    }
    const legacy = extractLegacyEndpointCredentials(cfg);
    if (legacy) {
      try {
        if (password === undefined && legacy.password !== undefined) {
          await setPassword(legacy.config, legacy.password);
          password = legacy.password;
        }
        cfg = { ...legacy.config, groupId: cfg.groupId };
        cache.upsertConnection({ ...cfg, passwordSlot: passwordSlotFor(cfg) });
        console.log(`[omni-sql] migrated credential-bearing endpoint for connection ${logValue(cfg.id)}`);
      } catch (error) {
        console.warn(`[omni-sql] skipped legacy endpoint migration; keyring write failed: ${errorMessage(error)}`);
        continue;
      }
    }
    try {
      const configWithSlot = { ...cfg, passwordSlot: passwordSlotFor(cfg) };
      const adapter = resolveAdapter(configWithSlot, password);
      sessions.set(cfg.id, { config: configWithSlot, adapter });
      console.log(`[omni-sql] restored connection dialect=${logValue(cfg.dialect)}`);
    } catch (e) {
      console.warn(`[omni-sql] failed to restore connection: ${errorMessage(e)}`);
    }
  }
}

// Requests can arrive immediately after the HTTP listener starts. Keep the
// promise so connection.list/query handlers cannot race the restore and build
// a second, password-less session.
const connectionsRestored = restoreConnections();

// ─────────────────────────── Helpers

function requireSession(id: string): Session {
  const s = sessions.get(id);
  if (!s) throw new Error(`connection not found: ${id}`);
  return s;
}

/**
 * MCP permission of a saved connection. Local DuckDB and S3 have no adapter
 * session, so their saved config comes from the cache; unknown connections deny access.
 */
export function mcpAccessFor(connectionId: string): McpAccess {
  return connectionMcpAccess(sessions.get(connectionId)?.config ?? cache.getConnection(connectionId));
}

/** Dialect of a saved connection, or null when it is unknown. */
export function connectionDialectFor(connectionId: string): string | null {
  return (sessions.get(connectionId)?.config ?? cache.getConnection(connectionId))?.dialect ?? null;
}

/** Effective MCP approval mode of a saved connection; unknown connections always ask. */
export function mcpApprovalFor(connectionId: string): McpApproval {
  return connectionMcpApproval(sessions.get(connectionId)?.config ?? cache.getConnection(connectionId));
}

/**
 * Runs SQL for MCP read access: rejects anything but one read-only statement,
 * then uses the adapter's database-enforced read-only transaction when it has one.
 */
export async function runReadOnlyQuery(connectionId: string, sql: string, limit: number, signal?: AbortSignal): Promise<RunQueryResult> {
  await connectionsRestored;
  const s = requireSession(connectionId);
  const analysis = analyzeReadOnlySql(sql, s.config.dialect);
  if (!analysis.readOnly) throw new RpcValidationError(analysis.reason);
  const adapter = s.adapter;
  const run = adapter.runReadOnlyQuery ? adapter.runReadOnlyQuery.bind(adapter) : adapter.runQuery.bind(adapter);
  try {
    return await withCancellableSession(s, signal, () => run(sql, normalizeQueryLimit(limit)));
  } catch (error) {
    if (s.config.dialect === "oracle") throw safeOracleDatabaseError(error) ?? error;
    if (s.config.dialect === "postgres") throw safePostgresDatabaseError(error) ?? error;
    if (s.config.dialect === "sqlite") throw safeSqliteDatabaseError(error) ?? error;
    throw error;
  }
}

export async function* streamAnalysisQuery(
  connectionId: string,
  sql: string,
  batchSize: number,
  signal: AbortSignal,
): AsyncIterable<QueryBatch> {
  if (typeof sql !== "string" || sql.length === 0 || sql.length > 1_048_576) {
    throw new RpcValidationError("invalid analytical SQL");
  }
  if (!/^\s*(?:select|with)\b/iu.test(sql) || /;\s*\S/u.test(sql)) {
    throw new RpcValidationError("analytical streaming accepts one SELECT or WITH statement");
  }
  if (!Number.isSafeInteger(batchSize) || batchSize < 1 || batchSize > 10_000) {
    throw new RpcValidationError("analytical batch size must be between 1 and 10000");
  }
  await connectionsRestored;
  const session = sessions.get(connectionId);
  if (!session) throw new RpcValidationError("source connection is unavailable; reconnect it and try again");
  assertSafeExplainSql(sql, session.config.dialect);
  const adapter = session.adapter;
  if (!adapter.streamQuery) throw new RpcValidationError("analytical streaming is unavailable for this adapter");
  await adapter.connect();
  yield* adapter.streamQuery(sql, { batchSize, signal });
}

function requireNonEmptyText(value: unknown, field: string): string {
  if (typeof value !== "string" || value.trim().length === 0) {
    throw new RpcValidationError(`${field} must be a non-empty string`);
  }
  return value.trim();
}

interface ScopeRefIdentifierFlags {
  readonly schemaQuoted?: boolean;
  readonly tableQuoted?: boolean;
}

type BackendScopeRef = ScopeRef & ScopeRefIdentifierFlags;

interface BackendCteRelation extends Relation {
  readonly nameQuoted?: boolean;
}

interface CteNameInfo {
  readonly name: string;
  readonly quoted: boolean;
}

function foldUnquotedIdentifier(value: string, dialect: ConnectionConfig["dialect"] | undefined): string {
  switch (dialect) {
    case "postgres":
      return value.toLowerCase();
    case "oracle":
      return value.toUpperCase();
    default:
      return value.toLowerCase();
  }
}

function identifierMatchesCaseInsensitive(actual: string, requested: string): boolean {
  return actual.toLowerCase() === requested.toLowerCase();
}

function cteNameQuoting(
  sql: string,
  cursor: number,
  dialect: ReturnType<typeof dialectDescriptor>,
): readonly CteNameInfo[] {
  const statement = findStatement(sql, cursor, dialect).text;
  const tokens = tokenize(statement, dialect).filter((token) =>
    token.type !== "whitespace" && token.type !== "comment" && token.type !== "eof");
  const names: CteNameInfo[] = [];
  if (tokens[0]?.type !== "keyword" || tokens[0].upper !== "WITH") return names;

  const isName = (token: Token | undefined): token is Token =>
    token?.type === "identifier" || token?.type === "keyword";
  const isQuoted = (token: Token): boolean =>
    (dialect.identifierQuotePairs ?? dialect.identifierQuoteChars.map((quote) => [quote, quote] as const))
      .some(([open]) => statement.startsWith(open, token.start));
  const skipParenthesized = (start: number): number => {
    if (tokens[start]?.value !== "(") return start;
    let depth = 0;
    for (let i = start; i < tokens.length; i += 1) {
      if (tokens[i]!.value === "(") depth += 1;
      if (tokens[i]!.value === ")") {
        depth -= 1;
        if (depth === 0) return i + 1;
      }
    }
    return tokens.length;
  };

  let i = 1;
  if (tokens[i]?.type === "keyword" && tokens[i]?.upper === "RECURSIVE") i += 1;
  while (isName(tokens[i])) {
    const name = tokens[i]!;
    names.push({ name: name.value, quoted: isQuoted(name) });
    i += 1;
    if (tokens[i]?.value === "(") i = skipParenthesized(i);
    if (tokens[i]?.type !== "keyword" || tokens[i]?.upper !== "AS") break;
    i += 1;
    if (tokens[i]?.value !== "(") break;
    i = skipParenthesized(i);
    if (tokens[i]?.value !== ",") break;
    i += 1;
  }
  return names;
}

function annotateCteRelations(
  sql: string,
  cursor: number,
  dialect: ReturnType<typeof dialectDescriptor>,
  relations: readonly Relation[],
): BackendCteRelation[] {
  const names = cteNameQuoting(sql, cursor, dialect);
  const declarationCounts = new Map<string, number>();
  const quoteStates = new Map<string, Set<boolean>>();
  for (const name of names) {
    declarationCounts.set(name.name, (declarationCounts.get(name.name) ?? 0) + 1);
    const states = quoteStates.get(name.name) ?? new Set<boolean>();
    states.add(name.quoted);
    quoteStates.set(name.name, states);
  }
  const returnedCounts = new Map<string, number>();
  for (const relation of relations) {
    returnedCounts.set(relation.name, (returnedCounts.get(relation.name) ?? 0) + 1);
  }
  const ambiguousNames = new Set(
    [...declarationCounts.keys()].filter((name) =>
      (quoteStates.get(name)?.size ?? 0) > 1
      && (returnedCounts.get(name) ?? 0) < declarationCounts.get(name)!),
  );
  let nameIndex = 0;
  const annotated: BackendCteRelation[] = [];
  for (const relation of relations) {
    // Repeated raw names with mixed quoting cannot be matched safely after
    // sidecar omits one occurrence; discard relation instead of mis-tagging it.
    if (ambiguousNames.has(relation.name)) continue;
    const nextNameIndex = names.findIndex((name, index) => index >= nameIndex && name.name === relation.name);
    const nameInfo = nextNameIndex < 0 ? undefined : names[nextNameIndex];
    if (nameInfo) nameIndex = nextNameIndex + 1;
    annotated.push(nameInfo?.quoted
      ? { ...relation, nameQuoted: true }
      : { ...relation, name: foldUnquotedIdentifier(relation.name, dialect.dialect) });
  }
  return annotated;
}

// Identificadores não-citados passam por folding do dialeto (Postgres →
// minúsculas, Oracle → MAIÚSCULAS). PG/Oracle exigem nome canônico; dialetos
// genéricos mantêm fallback case-insensitive. Identificadores citados exigem
// igualdade exata. Varre schemas porque `schema` pode ser null/undefined.
function resolveRelationByName(
  connectionId: string,
  table: string,
  schema?: string | null,
  flags: ScopeRefIdentifierFlags = {},
): Relation | null {
  const dialect = sessions.get(connectionId)?.config.dialect;
  const strictFolding = dialect === "postgres" || dialect === "oracle";
  const foldedTable = foldUnquotedIdentifier(table, dialect);
  const foldedSchema = schema == null ? null : foldUnquotedIdentifier(schema, dialect);
  let fallback: Relation | null = null;
  for (const sch of cache.listSchemas(connectionId)) {
    const schemaMatches = schema == null
      || (flags.schemaQuoted ? sch.name === schema : identifierMatchesCaseInsensitive(sch.name, schema));
    if (!schemaMatches) continue;
    for (const r of cache.getTablesBySchema(connectionId, sch.name)) {
      const tableMatches = flags.tableQuoted
        ? r.name === table
        : identifierMatchesCaseInsensitive(r.name, table);
      const relationSchemaMatches = schema == null
        || (flags.schemaQuoted ? r.schema === schema : identifierMatchesCaseInsensitive(r.schema, schema));
      if (!tableMatches || !relationSchemaMatches) continue;

      const foldedSchemaMatch = schema == null || flags.schemaQuoted || sch.name === foldedSchema;
      const foldedTableMatch = flags.tableQuoted || r.name === foldedTable;
      if (foldedSchemaMatch && foldedTableMatch) return r;
      if (!strictFolding && fallback === null) fallback = r;
    }
  }
  return fallback;
}

// Fallback para dialetos sem extração de DDL pelo adaptador. O aviso evita
// apresentar metadados cacheados como uma definição fiel do banco.
function buildTableDdl(dialect: ConnectionConfig["dialect"], relation: Relation): string {
  const descriptor = dialectDescriptor(dialect);
  const q = (id: string) => quoteIdentifier(descriptor, id);
  const tableRef = `${q(relation.schema)}.${q(relation.name)}`;

  const columnLines = relation.columns
    .slice()
    .sort((a, b) => a.ordinalPosition - b.ordinalPosition)
    .map((c) => {
      const parts = [q(c.name), c.dataType];
      if (!c.nullable) parts.push("NOT NULL");
      if (c.defaultValue !== undefined) parts.push(`DEFAULT ${c.defaultValue}`);
      return `  ${parts.join(" ")}`;
    });

  const constraintLines: string[] = [];
  const pk = relation.constraints.find((c) => c.kind === "primary");
  if (pk) {
    constraintLines.push(`  CONSTRAINT ${q(pk.name)} PRIMARY KEY (${pk.columns.map(q).join(", ")})`);
  }
  for (const fk of relation.constraints.filter((c) => c.kind === "foreign")) {
    const ref = fk.references!;
    constraintLines.push(
      `  CONSTRAINT ${q(fk.name)} FOREIGN KEY (${fk.columns.map(q).join(", ")}) REFERENCES ${q(ref.schema)}.${q(ref.table)} (${q(ref.column)})`,
    );
  }

  return `-- DDL parcial reconstruído do cache; índices, CHECKs, comentários e opções de armazenamento podem estar ausentes.\nCREATE TABLE ${tableRef} (\n${[...columnLines, ...constraintLines].join(",\n")}\n);`;
}

export function metaSourceOf(
  session: Pick<Session, "config">,
  cteRelations: readonly BackendCteRelation[] = [],
): MetadataSource {
  return {
    dialect: dialectDescriptor(session.config.dialect),
    listSchemas: (): readonly string[] =>
      cache.listSchemas(session.config.id).map((schema) => schema.name),
    listRelations: (): readonly Relation[] => {
      const out: Relation[] = [...cteRelations];
      const strictFolding = session.config.dialect === "postgres" || session.config.dialect === "oracle";
      for (const s of cache.listSchemas(session.config.id)) {
        for (const rel of cache.getTablesBySchema(session.config.id, s.name)) {
          const shadowed = cteRelations.some((cte) => {
            if (cte.nameQuoted) return rel.name === cte.name;
            if (strictFolding) return rel.name === foldUnquotedIdentifier(cte.name, session.config.dialect);
            return identifierMatchesCaseInsensitive(rel.name, cte.name);
          });
          if (!shadowed) out.push(rel);
        }
      }
      return out;
    },
    listFunctions: () => cache.getFunctions(session.config.id),
    resolveRelation: (ref: ScopeRef): Relation | null => {
      const quotedRef = ref as BackendScopeRef;
      const strictFolding = session.config.dialect === "postgres" || session.config.dialect === "oracle";
      // CTEs (tier2 via sidecar/Calcite) sombreiam tabelas reais de mesmo
      // nome — mesma regra de resolução de escopo do SQL padrão.
      if (ref.schema == null) {
        const cte = quotedRef.tableQuoted
          ? cteRelations.find((r) => r.name === ref.table)
          : cteRelations
            .filter((r) => !r.nameQuoted)
            .find((r) => foldUnquotedIdentifier(r.name, session.config.dialect)
              === foldUnquotedIdentifier(ref.table, session.config.dialect))
            ?? (strictFolding ? undefined : cteRelations
              .filter((r) => !r.nameQuoted)
              .find((r) => identifierMatchesCaseInsensitive(r.name, ref.table)));
        if (cte) return cte;
      }
      return resolveRelationByName(session.config.id, ref.table, ref.schema, quotedRef);
    },
  };
}

export function mutatesDatabaseStructure(sql: string): boolean {
  const withoutLeadingComments = sql.replace(/^\s*(?:(?:--[^\r\n]*(?:\r?\n|$))|(?:\/\*[\s\S]*?\*\/))\s*/u, "");
  return /^(?:CREATE|ALTER|DROP)\b/iu.test(withoutLeadingComments);
}

async function refreshMetadataCache(connectionId: string, session: Session): Promise<Database> {
  const db = await session.adapter.introspect();
  const schemas = session.adapter.listSchemas().map((schema) => ({
    name: schema.name,
    relations: session.adapter.listTables(schema.name),
    functions: session.adapter.listFunctions(schema.name),
  }));
  cache.ingestIntrospection(connectionId, schemas);
  return db;
}

// ─────────────────────────── Handlers

export const handlers: BackendRpcRouter = {
  async "connection.add"({ config, password }: AddConnectionParams): Promise<AddConnectionResult> {
    await connectionsRestored;
    assertEndpointHasNoEmbeddedCredentials(config);
    if (config.dialect === "duckdb") {
      if (config.id !== "local-duckdb" || config.endpoint !== "local.duckdb" || password) throw new Error("invalid local DuckDB connection");
      cache.upsertConnection(config);
      return { connectionId: config.id, ok: true };
    }
    if (config.dialect === "s3") {
      const encodedBuckets = config.options?.buckets;
      let buckets: unknown = [config.endpoint];
      if (typeof encodedBuckets === "string") {
        try { buckets = JSON.parse(encodedBuckets); } catch { throw new Error("invalid S3 bucket list"); }
      }
      if (!Array.isArray(buckets) || buckets.length > 50
        || !buckets.every((bucket) => typeof bucket === "string" && /^s3:\/\/[^/@]+\/?$/.test(bucket))
        || (buckets.length === 0 ? config.endpoint !== "s3://" : !buckets.includes(config.endpoint))) {
        throw new Error("invalid S3 bucket or prefix URI");
      }
      if (config.options?.ducklakeMappings !== undefined) {
        let mappings: unknown;
        try { mappings = JSON.parse(String(config.options.ducklakeMappings)); } catch { throw new Error("invalid DuckLake mappings"); }
        if (!Array.isArray(mappings) || mappings.length > 50 || !mappings.every((value) => {
          if (!value || typeof value !== "object") return false;
          const mapping = value as Record<string, unknown>;
          const prefix = mapping.prefix;
          return typeof prefix === "string" && buckets.some((bucket) => prefix === bucket || prefix.startsWith(`${bucket}/`))
            && (mapping.kind === "postgres" ? typeof mapping.connectionId === "string" && !!mapping.connectionId
              && (mapping.metadataSchema === undefined || (typeof mapping.metadataSchema === "string"
                && mapping.metadataSchema.length <= 128 && !/\p{Cc}/u.test(mapping.metadataSchema)))
              :(mapping.kind === "sqlite" || mapping.kind === "duckdb") && typeof mapping.path === "string" && !!mapping.path.trim());
        })) throw new Error("invalid DuckLake mappings");
      }
      const endpoint = config.options?.endpoint;
      if (typeof endpoint === "string" && endpoint.includes("://")) {
        const url = new URL(endpoint);
        if (url.username || url.password) throw new Error("S3 endpoint cannot contain credentials");
      }
      const previous = sessions.get(config.id);
      if (previous) await previous.adapter.close().catch(() => undefined);
      sessions.delete(config.id);
      if (!config.user.trim()) {
        if (password) throw new Error("S3 Access Key ID is required with a secret key");
        await deletePassword(config).catch(() => undefined);
      } else {
        if (password) await setPassword(config, password);
        if (!await readStoredPassword(config, "saving S3 credentials")) {
          throw new Error("S3 Secret Access Key is required with an access key");
        }
      }
      cache.upsertConnection({ ...config, passwordSlot: passwordSlotFor(config) });
      return { connectionId: config.id, ok: true };
    }
    const configWithSlot: ConnectionConfig = {
      ...config,
      passwordSlot: passwordSlotFor(config),
    };

    if (password !== undefined && password.length > 0) {
      await setPassword(configWithSlot, password);
    }

    // Editar uma conexão existente reenvia senha vazia (o diálogo nunca a
    // preenche de volta) — sem isto, a sessão recém-criada ficaria sem
    // credencial até o próximo restart do backend.
    const effectivePassword = await readStoredPassword(configWithSlot, "adding connection");

    if (password !== undefined && password.length > 0 && effectivePassword !== password) {
      throw new Error(`senha não pôde ser recuperada do keyring para ${config.id}`);
    }

    const previous = sessions.get(config.id);
    if (previous) await previous.adapter.close().catch(() => undefined);

    const adapter = resolveAdapter(configWithSlot, effectivePassword);
    sessions.set(config.id, { config: configWithSlot, adapter });
    cache.upsertConnection(configWithSlot);
    return { connectionId: config.id, ok: true };
  },

  async "connection.list"(): Promise<ListConnectionsResult> {
    await connectionsRestored;
    const configs = cache.listConnections().map((c) => ({
      id: c.id,
      label: c.label,
      dialect: c.dialect,
      endpoint: c.endpoint,
      user: c.user,
      options: c.options,
      schemas: c.schemas,
      groupId: c.groupId,
      lastSyncedAt: cache.lastSyncedAt(c.id, "connection"),
    }));
    return { configs };
  },

  async "connection.mongoCredentials"({ connectionId }) {
    await connectionsRestored;
    const session = requireSession(connectionId);
    if (session.config.dialect !== "mongodb") throw new RpcValidationError("MongoDB connection required");
    return { endpoint: session.config.endpoint, user: session.config.user, password: await readStoredPassword(session.config, "reading MongoDB credentials") };
  },

  async "connection.s3Credentials"({ connectionId }) {
    await connectionsRestored;
    const configs = cache.listConnections();
    const config = configs.find((item) => item.id === connectionId && item.dialect === "s3");
    if (!config) throw new Error("S3 connection not found");
    const raw = config.options?.ducklakeMappings;
    if (typeof raw !== "string" || !raw) {
      return { accessKeyId: config.user, secretAccessKey: await readStoredPassword(config, "reading S3 credentials") };
    }
    const saved: unknown = JSON.parse(raw);
    if (!Array.isArray(saved) || saved.length > 50) throw new Error("invalid DuckLake mappings");
    const ducklakeMappings = await Promise.all(saved.map(async (mapping: unknown) => {
      if (!mapping || typeof mapping !== "object") throw new Error("invalid DuckLake mapping");
      const entry = mapping as Record<string, unknown>;
      const prefix = entry.prefix;
      if (typeof prefix !== "string" || !/^s3:\/\/[^/@]+(?:\/[^\r\n]*)?$/.test(prefix)) throw new Error("invalid DuckLake prefix");
      if (entry.kind === "postgres") {
        const pg = configs.find((item) => item.id === entry.connectionId && item.dialect === "postgres");
        if (!pg) throw new Error("PostgreSQL DuckLake catalog connection not found");
        const slash = pg.endpoint.lastIndexOf("/");
        const colon = pg.endpoint.lastIndexOf(":", slash);
        if (slash < 1 || colon < 1) throw new Error("invalid PostgreSQL DuckLake endpoint");
        const host = pg.endpoint.slice(0, colon);
        const port = Number(pg.endpoint.slice(colon + 1, slash));
        const database = pg.endpoint.slice(slash + 1);
        if (!host || !database || !Number.isInteger(port) || port < 1 || port > 65535) throw new Error("invalid PostgreSQL DuckLake endpoint");
        const metadataSchema = typeof entry.metadataSchema === "string" ? entry.metadataSchema.trim() : "";
        return { prefix, catalog: { kind: "postgres" as const, host, port, database, user: pg.user,
          password: await readStoredPassword(pg, "reading DuckLake catalog credentials"), ...(metadataSchema ? { metadataSchema } : {}) } };
      }
      if ((entry.kind === "sqlite" || entry.kind === "duckdb") && typeof entry.path === "string" && entry.path.trim()) {
        return { prefix, catalog: { kind: entry.kind as "sqlite" | "duckdb", path: entry.path } };
      }
      throw new Error("invalid DuckLake catalog configuration");
    }));
    return { accessKeyId: config.user, secretAccessKey: await readStoredPassword(config, "reading S3 credentials"), ducklakeMappings };
  },

  async "connection.listBuckets"({ config, password }) {
    await connectionsRestored;
    if (config.dialect !== "s3") throw new Error("S3 connection required");
    const saved = cache.listConnections().find((item) => item.id === config.id && item.dialect === "s3");
    const accessKeyId = config.user.trim();
    const secret = password || (saved?.user === accessKeyId && accessKeyId ? await readStoredPassword(saved, "listing S3 buckets") : undefined);
    if (Boolean(accessKeyId) !== Boolean(secret)) throw new Error("S3 access key and secret key must be provided together");
    const endpoint = String(config.options?.endpoint ?? "").trim();
    if (endpoint.includes("://")) {
      const url = new URL(endpoint);
      if (url.username || url.password) throw new Error("S3 endpoint cannot contain credentials");
    }
    const client = new S3Client({
      region: String(config.options?.region || "us-east-1"),
      ...(endpoint ? { endpoint, forcePathStyle: true } : {}),
      ...(accessKeyId ? { credentials: { accessKeyId, secretAccessKey: secret! } } : {}),
    });
    try {
      const result = await client.send(new ListBucketsCommand({}));
      return { buckets: result.Buckets?.flatMap((bucket) => bucket.Name ? [bucket.Name] : []) ?? [] };
    } finally {
      client.destroy();
    }
  },

  async "connectionGroup.list"(): Promise<ListConnectionGroupsResult> {
    await connectionsRestored;
    return { groups: cache.listConnectionGroups() };
  },

  async "connectionGroup.create"({ name }: CreateConnectionGroupParams): Promise<CreateConnectionGroupResult> {
    await connectionsRestored;
    const group = cache.createConnectionGroup(requireNonEmptyText(name, "connectionGroup.create name"));
    return { group };
  },

  async "connectionGroup.rename"({ groupId, name }: RenameConnectionGroupParams): Promise<RenameConnectionGroupResult> {
    await connectionsRestored;
    const group = cache.renameConnectionGroup(
      requireNonEmptyText(groupId, "connectionGroup.rename groupId"),
      requireNonEmptyText(name, "connectionGroup.rename name"),
    );
    return { group };
  },

  async "connectionGroup.delete"({ groupId }: DeleteConnectionGroupParams): Promise<DeleteConnectionGroupResult> {
    await connectionsRestored;
    cache.deleteConnectionGroup(requireNonEmptyText(groupId, "connectionGroup.delete groupId"));
    return { ok: true };
  },

  async "connection.move"({ connectionId, groupId }: MoveConnectionParams): Promise<MoveConnectionResult> {
    await connectionsRestored;
    cache.moveConnection(
      requireNonEmptyText(connectionId, "connection.move connectionId"),
      groupId === null ? null : requireNonEmptyText(groupId, "connection.move groupId"),
    );
    return { ok: true };
  },

  async "connection.remove"({ connectionId }): Promise<{ ok: boolean }> {
    await connectionsRestored;
    const s = sessions.get(connectionId);
    if (s) await s.adapter.close().catch(() => undefined);
    sessions.delete(connectionId);
    cache.removeConnection(connectionId);
    await deletePassword({ id: connectionId }).catch(() => undefined);
    return { ok: true };
  },

  async "connection.test"({ config, password }: TestConnectionParams): Promise<TestConnectionResult> {
    await connectionsRestored;
    if (config.dialect === "duckdb") return { ok: true, latencyMs: 0 };
    const effectivePassword =
      password !== undefined && password.length > 0
        ? password
        : await readStoredPassword(config, "testing connection");
    const adapter = resolveAdapter(config, effectivePassword);
    const startedAt = Date.now();
    try {
      if (config.dialect === "postgres" || config.dialect === "sqlite") {
        await adapter.connect();
        await adapter.close().catch(() => undefined);
        return { ok: true, latencyMs: Date.now() - startedAt };
      }
      const result = await adapter.test();
      await adapter.close().catch(() => undefined);
      return result.ok ? result : { ...result, message: safeTestFailureMessage(result.message) };
    } catch (e) {
      await adapter.close().catch(() => undefined);
      return {
        ok: false,
        latencyMs: Date.now() - startedAt,
        message: (e instanceof RpcDatabaseError || e instanceof RpcValidationError ? e.message : config.dialect === "postgres" ? safePostgresDatabaseError(e)?.message : config.dialect === "sqlite" ? safeSqliteDatabaseError(e)?.message : undefined) ?? "Connection test failed",
      };
    }
  },

  async "connection.status"({ connectionId }: ConnectionStatusParams): Promise<TestConnectionResult> {
    await connectionsRestored;
    const s = requireSession(connectionId);
    try {
      const result = await s.adapter.test();
      return result.ok ? result : { ...result, message: "Connection status unavailable" };
    } catch (e) {
      return { ok: false, latencyMs: 0, message: "Connection status unavailable" };
    }
  },

  async "connection.listSchemas"({ config, password }: ListSchemasParams): Promise<ListSchemasResult> {
    await connectionsRestored;
    const effectivePassword =
      password !== undefined && password.length > 0
        ? password
        : await readStoredPassword(config, "listing schemas");
    console.log(
      `[omni-sql] listSchemas start: dialect=${logValue(config.dialect)} ` +
      `hasPassword=${effectivePassword !== undefined}`,
    );
    const adapter = resolveAdapter(config, effectivePassword);
    const tConnect = Date.now();
    try {
      await adapter.connect();
      console.log(`[omni-sql] listSchemas: connected in ${Date.now() - tConnect}ms`);
      const tList = Date.now();
      const schemas = await adapter.listAvailableSchemas();
      console.log(
        `[omni-sql] listSchemas: adapter returned ${schemas.length} schemas ` +
        `in ${Date.now() - tList}ms`,
      );
      return { schemas };
    } catch (error) {
      if (config.dialect === "oracle") throw safeOracleDatabaseError(error) ?? error;
      if (config.dialect === "sqlite") throw safeSqliteDatabaseError(error) ?? error;
      throw error;
    } finally {
      await adapter.close().catch((e) => console.warn(`[omni-sql] listSchemas: close failed: ${errorMessage(e)}`));
    }
  },

  async "query.run"({ connectionId, sql, limit, executionRiskAccepted }: RunQueryParams, signal?: AbortSignal): Promise<RunQueryResult> {
    await connectionsRestored;
    const s = requireSession(connectionId);
    assertExecutionRiskAccepted(sql, s.config.dialect, executionRiskAccepted);
    let result: RunQueryResult;
    try {
      result = await runCancellableQuery(s, sql, normalizeQueryLimit(limit), signal);
    } catch (error) {
      if (s.config.dialect === "oracle") throw safeOracleDatabaseError(error) ?? error;
      if (s.config.dialect === "postgres") throw safePostgresDatabaseError(error) ?? error;
      if (s.config.dialect === "sqlite") throw safeSqliteDatabaseError(error) ?? error;
      throw error;
    }
    if (mutatesDatabaseStructure(sql)) {
      try {
        await refreshMetadataCache(connectionId, s);
      } catch (error) {
        // The DDL may already be committed. Never report it as failed merely
        // because the follow-up cache refresh failed.
        console.warn(`[omni-sql] metadata refresh after DDL failed: ${errorMessage(error)}`);
      }
    }
    return result;
  },

  async "query.cancel"({ connectionId }: CancelQueryParams): Promise<CancelQueryResult> {
    await connectionsRestored;
    const s = requireSession(connectionId);
    if (!s.adapter.cancelRunning) return { cancelled: false };
    await s.adapter.cancelRunning();
    return { cancelled: true };
  },

  async "query.mongoConvert"({ connectionId, sql }) {
    const session = requireSession(connectionId);
    if (session.config.dialect !== "mongodb") throw new RpcValidationError("MongoDB connection required");
    const database = /^mongodb(?:\+srv)?:\/\/[^/]+\/([^?]*)/i.exec(session.config.endpoint)?.[1];
    return { query: mongoSqlToNative(sql, database ? decodeURIComponent(database) : undefined) };
  },

  async "query.mongoSqlPlan"({ connectionId, sql }) {
    await connectionsRestored;
    const session = requireSession(connectionId);
    if (session.config.dialect !== "mongodb") throw new RpcValidationError("MongoDB connection required");
    const database = /^mongodb(?:\+srv)?:\/\/[^/]+\/([^?]*)/i.exec(session.config.endpoint)?.[1];
    try {
      return { query: mongoSqlToNative(sql, database ? decodeURIComponent(database) : undefined, true) };
    } catch (error) {
      if (error instanceof RpcValidationError) return { query: null };
      throw error;
    }
  },

  async "query.mongoSqlSource"({ connectionId, sql, explain }, signal?: AbortSignal) {
    await connectionsRestored;
    const session = requireSession(connectionId);
    if (!(session.adapter instanceof MongoAdapter)) throw new RpcValidationError("MongoDB connection required");
    const adapter = session.adapter;
    const database = /^mongodb(?:\+srv)?:\/\/[^/]+\/([^?]*)/i.exec(session.config.endpoint)?.[1];
    const plan = mongoSqlSourcePlan(sql, database ? decodeURIComponent(database) : undefined);
    if (!plan) return { source: null };
    return withCancellableSession(session, signal, async () => {
      const nativePlan = explain ? (await adapter.explain(plan.query)).textual : undefined;
      const snapshot = await adapter.readSqlSource(plan.query, plan.fields);
      return { source: { ...snapshot, sql: plan.sql, ...(nativePlan ? { nativePlan } : {}) } };
    });
  },

  async "query.explain"({ connectionId, sql }: ExplainQueryParams): Promise<ExplainQueryResult> {
    await connectionsRestored;
    const s = requireSession(connectionId);
    if (s.config.dialect !== "mongodb") assertSafeExplainSql(sql, s.config.dialect);
    await s.adapter.connect();
    return s.adapter.explain(sql);
  },

  async "query.diagnose"({ connectionId, sql }: DiagnoseQueryParams): Promise<DiagnoseQueryResult> {
    const s = requireSession(connectionId);
    if (s.config.dialect === "mongodb") return { diagnostics: [] };
    const local = diagnoseDialectFunctions(sql, s.config.dialect);
    if (!sql.trim() || !s.adapter.validateQuery) return { diagnostics: local };
    try {
      const database = await s.adapter.validateQuery(sql);
      const polyglot = diagnosePolyglotSyntaxError(sql, s.config.dialect, database);
      const merged = mergeDiagnostics(local, database);
      return { diagnostics: [...merged, ...polyglot].sort((a, b) => a.start - b.start) };
    } catch {
      return { diagnostics: local };
    }
  },

  async "query.analyzeEditability"({
    connectionId,
    sql,
  }: AnalyzeEditabilityParams): Promise<AnalyzeEditabilityResult> {
    const raw = await analyzeQueryEditability(sql);
    const notEditable = (reason: string): AnalyzeEditabilityResult => ({
      editable: false,
      reason,
      table: null,
      pkColumns: [],
      selectStar: raw.selectStar,
      columns: raw.columns,
    });
    if (!raw.editable || !raw.table) return notEditable(raw.reason ?? "não editável");

    // O sidecar (Calcite) só enxerga sintaxe — a tabela pode nem existir, ou
    // `schema` pode ter vindo `null` (não qualificada na query). Resolvemos
    // contra o metadata-cache real para pegar schema/nome concretos e a PK.
    const relation = resolveRelationByName(connectionId, raw.table.name, raw.table.schema);
    if (!relation) {
      // Cache is the source of truth for editability; a miss here means
      // introspect either failed or never ran. Log enough to disambiguate.
      const cachedSchemas = cache.listSchemas(connectionId);
      console.warn(
        `[omni-sql] analyzeEditability: relation not in cache ` +
        `cachedSchemas=${cachedSchemas.length}`,
      );
      return notEditable("Tabela não encontrada nos metadados (rode a introspecção da conexão).");
    }
    const pkColumns = relation.columns.filter((c) => c.isPrimaryKey).map((c) => c.name);
    if (pkColumns.length === 0) {
      return {
        editable: false,
        reason: "A tabela não tem chave primária conhecida — edição bloqueada por segurança.",
        table: { schema: relation.schema, name: relation.name },
        pkColumns: [],
        selectStar: raw.selectStar,
        columns: raw.columns,
      };
    }

    return {
      editable: true,
      reason: null,
      table: { schema: relation.schema, name: relation.name },
      pkColumns,
      selectStar: raw.selectStar,
      columns: raw.columns,
    };
  },

  async "row.update"({ connectionId, table, set, where }: UpdateRowParams): Promise<UpdateRowResult> {
    const s = requireSession(connectionId);
    // Nunca confiamos em `table`/`pkColumns` vindos do cliente para decidir
    // o que é seguro escrever — revalidamos tudo contra o metadata-cache
    // aqui, mesmo que o cliente já tenha visto essa mesma informação vinda
    // de "query.analyzeEditability" (que pode estar desatualizada, ou o
    // cliente pode ter sido adulterado).
    const relation = resolveRelationByName(connectionId, table.name, table.schema);
    if (!relation) throw new RpcValidationError("tabela não encontrada");

    const pkColumns = relation.columns.filter((c) => c.isPrimaryKey).map((c) => c.name);
    if (pkColumns.length === 0) throw new RpcValidationError("tabela sem chave primária conhecida");
    const pkSet = new Set(pkColumns);
    const whereKeys = Object.keys(where);
    if (whereKeys.length !== pkColumns.length || !whereKeys.every((k) => pkSet.has(k))) {
      throw new RpcValidationError("where deve cobrir exatamente as colunas de chave primária da tabela");
    }

    const validColumns = new Set(relation.columns.map((c) => c.name));
    for (const col of Object.keys(set)) {
      if (!validColumns.has(col)) throw new RpcValidationError("coluna desconhecida");
    }
    if (Object.keys(set).length === 0) throw new RpcValidationError("nada para atualizar");

    await s.adapter.connect();
    const rowsAffected = await s.adapter.updateRow({
      schema: relation.schema,
      table: relation.name,
      set,
      where,
    });
    if (rowsAffected !== 1) {
      throw new RpcValidationError(
        rowsAffected === 0
          ? "nenhuma linha corresponde à chave primária informada (dado desatualizado?)"
          : `atualização afetou ${rowsAffected} linhas — abortada por segurança`,
      );
    }
    return { rowsAffected };
  },

  async "relation.lookup"({ connectionId, source, value }: LookupRelatedRowParams): Promise<LookupRelatedRowResult> {
    await connectionsRestored;
    const session = requireSession(connectionId);
    if (!source || typeof source.schema !== "string" || typeof source.table !== "string" || typeof source.column !== "string") {
      throw new RpcValidationError("origem da relação inválida");
    }
    const relation = resolveRelationByName(connectionId, source.table, source.schema);
    const constraint = relation?.constraints.find((item) =>
      item.kind === "foreign" && item.columns.length === 1 && item.columns[0] === source.column && item.references,
    );
    const target = constraint?.references;
    if (!target) throw new RpcValidationError("chave estrangeira simples não encontrada nos metadados");
    if (typeof value !== "string" && typeof value !== "number" && typeof value !== "boolean") {
      throw new RpcValidationError("valor da chave estrangeira inválido");
    }
    if (typeof value === "number" && !Number.isFinite(value)) throw new RpcValidationError("valor inválido");
    if (typeof value === "string" && value.length > 1000) throw new RpcValidationError("valor muito longo");
    const targetRelation = resolveRelationByName(connectionId, target.table, target.schema);
    if (!targetRelation?.columns.some((column) => column.name === target.column)) {
      throw new RpcValidationError("tabela relacionada não encontrada nos metadados");
    }
    const q = (identifier: string) => quoteIdentifier(dialectDescriptor(session.config.dialect), identifier);
    const backslashEscapes = session.config.dialect === "postgres" || session.config.dialect === "mysql" || session.config.dialect === "mariadb";
    const literal = typeof value === "number" ? String(value)
      : typeof value === "boolean" ? (value ? "1" : "0")
      : `${session.config.dialect === "sqlserver" ? "N" : session.config.dialect === "postgres" ? "E" : ""}'${(backslashEscapes ? value.replaceAll("\\", "\\\\") : value).replaceAll("'", "''")}'`;
    const sql = `SELECT * FROM ${q(target.schema)}.${q(target.table)} WHERE ${q(target.column)} = ${literal}`;
    await session.adapter.connect();
    return session.adapter.runQuery(sql, 2);
  },

  async "row.insert"({ connectionId, table, values }: InsertRowParams): Promise<InsertRowResult> {
    const s = requireSession(connectionId);
    const relation = resolveRelationByName(connectionId, table.name, table.schema);
    if (!relation || relation.kind !== "table") throw new RpcValidationError("tabela não encontrada");
    const validColumns = new Set(relation.columns.map((column) => column.name));
    const columns = Object.keys(values);
    if (columns.length === 0) throw new RpcValidationError("informe ao menos um valor para inserir");
    for (const column of columns) {
      if (!validColumns.has(column)) throw new RpcValidationError("coluna desconhecida");
    }
    await s.adapter.connect();
    const rowsAffected = await s.adapter.insertRow({
      schema: relation.schema,
      table: relation.name,
      values,
    });
    if (rowsAffected !== 1) throw new RpcValidationError(`inserção afetou ${rowsAffected} linhas`);
    return { rowsAffected };
  },

  async "metadata.introspect"({ connectionId }: IntrospectParams): Promise<IntrospectResult> {
    const s = requireSession(connectionId);
    console.log(
      `[omni-sql] introspect start: dialect=${logValue(s.config.dialect)}`,
    );
    const tConnect = Date.now();
    try {
      await s.adapter.connect();
      console.log(`[omni-sql] introspect: connected in ${Date.now() - tConnect}ms, querying metadata…`);
      const tIntro = Date.now();
      const db: Database = await refreshMetadataCache(connectionId, s);
      console.log(`[omni-sql] introspect: adapter.introspect() returned in ${Date.now() - tIntro}ms`);
      return db;
    } catch (error) {
      if (s.config.dialect === "oracle") throw safeOracleDatabaseError(error) ?? error;
      if (s.config.dialect === "sqlite") throw safeSqliteDatabaseError(error) ?? error;
      throw error;
    }
  },

  async "metadata.listRelations"({
    connectionId,
    includeColumns = false,
    search,
  }: ListRelationsParams): Promise<ListRelationsResult> {
    const s = requireSession(connectionId);
    const query = search?.trim().toLocaleLowerCase();
    const all: ListRelationsResult["relations"][number][] = [];
    for (const schemaName of cache.listSchemas(s.config.id).map((x) => x.name)) {
      const rels = cache.getTablesBySchema(s.config.id, schemaName);
      for (const r of rels) {
        if (query && !r.name.toLocaleLowerCase().includes(query) &&
            !r.description?.toLocaleLowerCase().includes(query) &&
            !r.columns.some((column) => column.name.toLocaleLowerCase().includes(query) || column.description?.toLocaleLowerCase().includes(query))) continue;
        all.push({
          schema: r.schema,
          name: r.name,
          ...(r.description ? { description: r.description } : {}),
          kind: r.kind,
          ...(includeColumns
            ? {
                columns: r.columns.map((c) => ({
                  name: c.name,
                  ...(c.fields ? { fields: c.fields } : {}),
                  ...(c.description ? { description: c.description } : {}),
                  dataType: c.dataType,
                  nullable: c.nullable,
                  isPrimaryKey: c.isPrimaryKey,
                  ...(c.defaultValue !== undefined ? { defaultValue: c.defaultValue } : {}),
                  ...(c.foreignKeyTo ? { foreignKeyTo: c.foreignKeyTo } : {}),
                })),
              }
            : {}),
        });
      }
    }
    return { relations: all };
  },

  async "metadata.listSchemas"({ connectionId }: { connectionId: string }) {
    const s = requireSession(connectionId);
    return { schemas: cache.listSchemas(s.config.id).map((schema) => schema.name) };
  },

  async "metadata.listColumns"({ connectionId, schema, table }: ListColumnsParams): Promise<ListColumnsResult> {
    requireSession(connectionId);
    const relation = resolveRelationByName(connectionId, table, schema);
    if (!relation) throw new RpcValidationError("tabela não encontrada");
    return {
      ...(relation.description ? { description: relation.description } : {}),
      columns: cache.getColumnsByTable(connectionId, schema, table).map((column) => ({
        name: column.name,
        ...(column.fields ? { fields: column.fields } : {}),
        ...(column.description ? { description: column.description } : {}),
        dataType: column.dataType,
        nullable: column.nullable,
        isPrimaryKey: column.isPrimaryKey,
        ...(column.defaultValue !== undefined ? { defaultValue: column.defaultValue } : {}),
        ...(column.foreignKeyTo ? { foreignKeyTo: column.foreignKeyTo } : {}),
      })),
      constraints: relation.constraints.map((constraint) => ({
        name: constraint.name,
        kind: constraint.kind,
        columns: constraint.columns,
      })),
    };
  },

  async "metadata.listFunctions"({
    connectionId,
    schema,
  }: ListFunctionsParams): Promise<ListFunctionsResult> {
    const s = requireSession(connectionId);
    return { functions: cache.getFunctions(s.config.id, schema) };
  },

  async "metadata.listIndexes"({
    connectionId,
    schema,
    table,
  }: ListIndexesParams): Promise<ListIndexesResult> {
    const s = requireSession(connectionId);
    await s.adapter.connect();
    const indexes = await s.adapter.listIndexes(schema, table);
    return { indexes };
  },

  async "export.dump"(params: DumpParams, signal?: AbortSignal): Promise<DumpResult> {
    validateDumpParams(params);
    await connectionsRestored;
    // S3 and other non-relational connections have no SQL session to read from.
    const saved = connectionDialectFor(params.connectionId);
    if (saved === "mongodb" || saved === "s3" || saved === "duckdb") throw new RpcValidationError("SQL dumps are available for relational connections");
    const s = requireSession(params.connectionId);
    const dialect = s.config.dialect;
    const adapter = s.adapter;
    const stream = adapter.streamQuery?.bind(adapter);
    if (!stream) throw new RpcValidationError("this connection cannot stream table rows");
    const abort = signal ?? new AbortController().signal;
    return withCancellableSession(s, signal, () => writeDump({
      dialect,
      tableDefinition: async (schema, table) => (await handlers["metadata.getDefinition"]({ connectionId: params.connectionId, kind: "table", schema, name: table })).sql,
      rows: (sql, rowSignal) => stream(sql, { batchSize: 1_000, signal: rowSignal }),
    }, params, abort));
  },

  async "metadata.getDefinition"({
    connectionId,
    kind,
    schema,
    name,
  }: GetDefinitionParams): Promise<GetDefinitionResult> {
    const s = requireSession(connectionId);
    if (kind === "table") {
      if (s.adapter.getTableDefinition) {
        await s.adapter.connect();
        return { sql: await s.adapter.getTableDefinition(schema, name) };
      }
      const relation = resolveRelationByName(connectionId, name, schema);
      if (!relation) throw new RpcValidationError("tabela não encontrada");
      return { sql: buildTableDdl(s.config.dialect, relation) };
    }
    await s.adapter.connect();
    const sql = await s.adapter.getDefinition(kind, schema, name);
    return { sql };
  },

  async "completion.get"({
    connectionId,
    sql,
    cursor,
  }: CompletionParams): Promise<CompletionResult> {
    const s = requireSession(connectionId);
    const mongoSql = s.config.dialect === "mongodb";
    if (mongoSql && /^\s*\{/.test(sql)) return { suggestions: [] };
    // Tier2: resolve colunas de CTEs via sidecar JVM/Calcite antes de rodar
    // o tier1 (lexer puro, síncrono) — best-effort, timeout curto; se o
    // sidecar não responder a tempo, cteRelations fica vazio e o
    // autocomplete segue 100% tier1, como sempre foi.
    const descriptor = dialectDescriptor(mongoSql ? "duckdb" : s.config.dialect);
    const cteRelations = annotateCteRelations(
      sql,
      cursor,
      descriptor,
      await resolveCteRelations(sql, cursor, descriptor),
    );
    const base = metaSourceOf(s, cteRelations);
    const meta = mongoSql ? { ...base, dialect: descriptor, listFunctions: () => duckdbFunctions } : base;
    const suggestions = autocompleteTier1(sql, cursor, meta);
    return { suggestions };
  },

  "update.check": checkForUpdate,
};

/**
 * Adapter test failures carry the driver's reason ("Access denied for user…",
 * "self-signed certificate"), which is the user's main diagnosis. Keep one
 * bounded line and redact anything that looks like a credential.
 */
export function safeTestFailureMessage(message: string | undefined): string {
  const firstLine = message?.split(/\r?\n/, 1)[0]?.trim();
  if (!firstLine) return "Connection test failed";
  const redacted = [...firstLine
    .replace(/(\/\/[^\s/:@]+:)[^@\s]+@/g, "$1***@")
    .replace(/\b(password|pwd|secret|token)\s*=\s*[^;\s)]*/gi, "$1=***")]
    .filter((character) => character.charCodeAt(0) >= 32 && character.charCodeAt(0) !== 127)
    .join("");
  return `Connection test failed: ${redacted.length > 300 ? `${redacted.slice(0, 299)}…` : redacted}`;
}
