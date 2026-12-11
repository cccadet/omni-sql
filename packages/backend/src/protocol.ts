import type {
  Column,
  ConnectionConfig,
  ConnectionGroup,
  QueryResult,
  Database,
  RowEditability,
  FunctionDef,
  IndexInfo,
  ObjectDefinitionKind,
  ExplainResult,
  SqlDiagnostic,
  McpStatusResult,
  McpHttpStatus,
  McpHttpStartParams,
  McpExecuteApproval,
  McpLocalExecutionGrant,
  McpLocalExecutionResult,
  McpToolResultByName,
  McpHistoryResult,
  McpUiNextParams,
  McpUiNextResult,
  McpUiRespondParams,
  McpUiRespondResult,
} from "@omni-sql/ts-types";
import type { Suggestion } from "@omni-sql/autocomplete-engine";
import type { DumpParams, DumpResult } from "./dump.ts";

// ─────────────────────────── JSON-RPC envelope

export interface JsonRpcRequest<P = unknown> {
  jsonrpc: "2.0";
  id: string | number | null;
  method: string;
  params?: P;
}

export interface JsonRpcResponse<R = unknown> {
  jsonrpc: "2.0";
  id: string | number | null;
  result?: R;
  error?: JsonRpcError;
}

export interface JsonRpcError {
  code: number;
  message: string;
  data?: unknown;
}

// ─────────────────────────── Methods (typed contracts)

export type RpcMethod = keyof RpcRouter;

// ─────────────────────────── Params/Results

export interface AddConnectionParams {
  config: ConnectionConfig;
  password?: string;
}
export interface AddConnectionResult {
  connectionId: string;
  ok: boolean;
}

export interface ListConnectionsResult {
  configs: ReadonlyArray<
    Omit<ConnectionConfig, "passwordSlot" | "groupId"> & {
      groupId: string | null;
      lastSyncedAt?: number;
    }
  >;
}

export interface ListConnectionGroupsResult {
  groups: ReadonlyArray<ConnectionGroup>;
}

export interface CreateConnectionGroupParams {
  name: string;
}
export interface CreateConnectionGroupResult {
  group: ConnectionGroup;
}

export interface RenameConnectionGroupParams {
  groupId: string;
  name: string;
}
export interface RenameConnectionGroupResult {
  group: ConnectionGroup;
}

export interface DeleteConnectionGroupParams {
  groupId: string;
}
export interface DeleteConnectionGroupResult {
  ok: boolean;
}

export interface MoveConnectionParams {
  connectionId: string;
  groupId: string | null;
}
export interface MoveConnectionResult {
  ok: boolean;
}

export interface TestConnectionParams {
  config: ConnectionConfig;
  password?: string;
}
export interface TestConnectionResult {
  ok: boolean;
  latencyMs: number;
  message?: string;
}

export interface ConnectionStatusParams {
  connectionId: string;
}

export interface RunQueryParams {
  connectionId: string;
  sql: string;
  limit?: number;
  /** Explicit acknowledgement required when the server detects destructive SQL. */
  executionRiskAccepted?: boolean;
}
export type RunQueryResult = QueryResult;

export interface CancelQueryParams {
  connectionId: string;
}
export interface CancelQueryResult {
  cancelled: boolean;
}

export interface ExplainQueryParams {
  connectionId: string;
  sql: string;
}
export type ExplainQueryResult = ExplainResult;

export interface DiagnoseQueryParams {
  connectionId: string;
  sql: string;
}
export interface DiagnoseQueryResult {
  diagnostics: readonly SqlDiagnostic[];
}

export interface AnalyzeEditabilityParams {
  connectionId: string;
  sql: string;
}
export type AnalyzeEditabilityResult = RowEditability;

export interface LookupRelatedRowParams {
  connectionId: string;
  source: { schema: string; table: string; column: string };
  value: string | number | boolean;
}
export type LookupRelatedRowResult = QueryResult;

export interface UpdateRowParams {
  connectionId: string;
  table: { schema: string; name: string };
  /** Coluna → novo valor. */
  set: Record<string, unknown>;
  /** Coluna de PK → valor original — deve cobrir exatamente a PK da tabela. */
  where: Record<string, unknown>;
}
export interface UpdateRowResult {
  rowsAffected: number;
}
export interface InsertRowParams {
  connectionId: string;
  table: { schema: string; name: string };
  values: Record<string, unknown>;
}
export interface InsertRowResult { rowsAffected: number; }

export interface IntrospectParams {
  connectionId: string;
}
export type IntrospectResult = Database;

export interface ListRelationsParams {
  connectionId: string;
  schema?: string;
  includeColumns?: boolean;
  search?: string;
}
export interface ListRelationsResult {
  relations: ReadonlyArray<{
    schema: string;
    name: string;
    description?: string;
    kind: "table" | "view";
    columns?: ReadonlyArray<{
      name: string;
      fields?: readonly Column[];
      description?: string;
      dataType: string;
      nullable: boolean;
      isPrimaryKey: boolean;
      defaultValue?: string;
      foreignKeyTo?: { schema: string; table: string; column: string };
    }>;
  }>;
}
export interface ListCachedSchemasParams { connectionId: string; }
export interface ListCachedSchemasResult { schemas: readonly string[]; }
export interface ListColumnsParams {
  connectionId: string;
  schema: string;
  table: string;
}
export interface ListColumnsResult {
  description?: string;
  columns: NonNullable<ListRelationsResult["relations"][number]["columns"]>;
  constraints: ReadonlyArray<{
    name: string;
    kind: "primary" | "foreign" | "unique";
    columns: readonly string[];
  }>;
}

export interface ListSchemasParams {
  config: ConnectionConfig;
  password?: string;
}
export interface ListSchemasResult {
  schemas: readonly string[];
}

export interface ListFunctionsParams {
  connectionId: string;
  schema?: string;
}
export interface ListFunctionsResult {
  functions: readonly FunctionDef[];
}

export interface ListIndexesParams {
  connectionId: string;
  schema: string;
  table: string;
}
export interface ListIndexesResult {
  indexes: readonly IndexInfo[];
}

export interface GetDefinitionParams {
  connectionId: string;
  kind: ObjectDefinitionKind;
  schema: string;
  name: string;
}
export interface GetDefinitionResult {
  sql: string;
}

export interface CompletionParams {
  connectionId: string;
  sql: string;
  cursor: number;
}
export interface CompletionResult {
  suggestions: readonly Suggestion[];
}

export type UpdateChannel = "stable" | "beta";
export interface UpdateCheckParams {
  currentVersion: string;
  /** Defaults to stable. Beta also offers prereleases (Windows builds only). */
  channel?: UpdateChannel;
}
export interface UpdateCheckResult {
  available: boolean;
  version?: string;
  releaseUrl?: string;
}

export interface McpUiRouter {
  "mcp.ui.next": (p?: McpUiNextParams, context?: McpUiRequestContext) => Promise<McpUiNextResult>;
  "mcp.ui.respond": (p: McpUiRespondParams) => Promise<McpUiRespondResult>;
  "mcp.status": () => Promise<McpStatusResult>;
  "mcp.history": () => Promise<McpHistoryResult>;
  "mcp.http.status": () => Promise<McpHttpStatus>;
  "mcp.http.start": (p: McpHttpStartParams) => Promise<McpHttpStatus>;
  "mcp.http.stop": () => Promise<McpHttpStatus>;
  "mcp.ui.execute": (p: McpExecuteApproval) => Promise<McpToolResultByName["executeSql"]>;
  "mcp.ui.authorizeLocal": (p: McpExecuteApproval) => Promise<McpLocalExecutionGrant>;
  "mcp.ui.completeLocal": (p: McpLocalExecutionResult) => Promise<McpToolResultByName["executeSql"]>;
  "mcp.ui.release": (p: { listenerId: string }) => Promise<{ released: boolean }>;
}

export interface McpUiRequestContext {
  readonly signal: AbortSignal;
}

// ─────────────────────────── Routing table

export interface RpcRouter {
  "connection.add": (p: AddConnectionParams) => Promise<AddConnectionResult>;
  "connection.list": () => Promise<ListConnectionsResult>;
  "connection.mongoCredentials": (p: { connectionId: string }) => Promise<{ endpoint: string; user: string; password?: string }>;
  "connection.s3Credentials": (p: { connectionId: string }) => Promise<{ accessKeyId: string; secretAccessKey?: string; ducklakeMappings?: { prefix: string; catalog: { kind: "postgres"; host: string; port: number; database: string; user: string; password?: string; metadataSchema?: string } | { kind: "sqlite" | "duckdb"; path: string } }[] }>;
  "connection.listBuckets": (p: { config: ConnectionConfig; password?: string }) => Promise<{ buckets: string[] }>;
  "connection.remove": (p: { connectionId: string }) => Promise<{ ok: boolean }>;
  "connectionGroup.list": () => Promise<ListConnectionGroupsResult>;
  "connectionGroup.create": (p: CreateConnectionGroupParams) => Promise<CreateConnectionGroupResult>;
  "connectionGroup.rename": (p: RenameConnectionGroupParams) => Promise<RenameConnectionGroupResult>;
  "connectionGroup.delete": (p: DeleteConnectionGroupParams) => Promise<DeleteConnectionGroupResult>;
  "connection.move": (p: MoveConnectionParams) => Promise<MoveConnectionResult>;
  "connection.test": (p: TestConnectionParams) => Promise<TestConnectionResult>;
  "connection.status": (p: ConnectionStatusParams) => Promise<TestConnectionResult>;
  "connection.listSchemas": (p: ListSchemasParams) => Promise<ListSchemasResult>;
  "query.run": (p: RunQueryParams, signal?: AbortSignal) => Promise<RunQueryResult>;
  "export.dump": (p: DumpParams, signal?: AbortSignal) => Promise<DumpResult>;
  "query.cancel": (p: CancelQueryParams) => Promise<CancelQueryResult>;
  "query.mongoConvert": (p: { connectionId: string; sql: string }) => Promise<{ query: string }>;
  "query.mongoSqlPlan": (p: { connectionId: string; sql: string }) => Promise<{ query: string | null }>;
  "query.mongoSqlSource": (p: { connectionId: string; sql: string; explain?: boolean }, signal?: AbortSignal) => Promise<{
    source: { sql: string; documents: unknown[]; structure: unknown; rowCount: number; nativePlan?: string } | null;
  }>;
  "query.explain": (p: ExplainQueryParams) => Promise<ExplainQueryResult>;
  "query.diagnose": (p: DiagnoseQueryParams) => Promise<DiagnoseQueryResult>;
  "query.analyzeEditability": (p: AnalyzeEditabilityParams) => Promise<AnalyzeEditabilityResult>;
  "relation.lookup": (p: LookupRelatedRowParams) => Promise<LookupRelatedRowResult>;
  "row.update": (p: UpdateRowParams) => Promise<UpdateRowResult>;
  "row.insert": (p: InsertRowParams) => Promise<InsertRowResult>;
  "metadata.introspect": (p: IntrospectParams) => Promise<IntrospectResult>;
  "metadata.listSchemas": (p: ListCachedSchemasParams) => Promise<ListCachedSchemasResult>;
  "metadata.listRelations": (p: ListRelationsParams) => Promise<ListRelationsResult>;
  "metadata.listColumns": (p: ListColumnsParams) => Promise<ListColumnsResult>;
  "metadata.listFunctions": (p: ListFunctionsParams) => Promise<ListFunctionsResult>;
  "metadata.listIndexes": (p: ListIndexesParams) => Promise<ListIndexesResult>;
  "metadata.getDefinition": (p: GetDefinitionParams) => Promise<GetDefinitionResult>;
  "completion.get": (p: CompletionParams) => Promise<CompletionResult>;
  "update.check": (p: UpdateCheckParams) => Promise<UpdateCheckResult>;
  "mcp.ui.next": (p?: McpUiNextParams, context?: McpUiRequestContext) => Promise<McpUiNextResult>;
  "mcp.ui.respond": (p: McpUiRespondParams) => Promise<McpUiRespondResult>;
  "mcp.status": () => Promise<McpStatusResult>;
  "mcp.history": () => Promise<McpHistoryResult>;
  "mcp.http.status": () => Promise<McpHttpStatus>;
  "mcp.http.start": (p: McpHttpStartParams) => Promise<McpHttpStatus>;
  "mcp.http.stop": () => Promise<McpHttpStatus>;
  "mcp.ui.execute": (p: McpExecuteApproval) => Promise<McpToolResultByName["executeSql"]>;
  "mcp.ui.authorizeLocal": (p: McpExecuteApproval) => Promise<McpLocalExecutionGrant>;
  "mcp.ui.completeLocal": (p: McpLocalExecutionResult) => Promise<McpToolResultByName["executeSql"]>;
  "mcp.ui.release": (p: { listenerId: string }) => Promise<{ released: boolean }>;
}

export type BackendRpcRouter = Omit<RpcRouter, keyof McpUiRouter>;

export type RpcHandler<K extends keyof RpcRouter> = RpcRouter[K];
