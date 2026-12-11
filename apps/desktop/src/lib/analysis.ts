import { invoke } from "@tauri-apps/api/core";
import { backend } from "./backend";
import type { DuckLakeCatalog } from "./s3-sources";
import type { QueryResult } from "@omni-sql/ts-types";

export interface DatasetColumn {
  readonly name: string;
  readonly originalName: string;
  readonly dataType: string;
  readonly sourceDataType: string;
  readonly nullable: boolean;
}

export interface DatasetRef {
  readonly id: string;
  readonly workspaceId: string;
  readonly name: string;
  readonly relationName: string;
  readonly columns: readonly DatasetColumn[];
  readonly rowCount: number;
  readonly approximateBytes: number;
  readonly createdAtMs: number;
  readonly coverage: "complete" | "sampled" | "truncated";
  readonly selection: { mode: "full" } | { mode: "first_n"; rows: number } | { mode: "reservoir"; rows: number; seed: number };
  readonly retainedTarget?: number;
  readonly scannedRows: number;
  readonly sourceTotal?: number;
  readonly sourceConnectionId?: string;
  readonly sourceSql?: string;
  readonly sourceUri?: string;
  readonly sourceStartedAtMs?: number;
  readonly sourceFinishedAtMs?: number;
  /** A linked source table keeps no rows; S3 queries fetch what they need. */
  readonly linked?: boolean;
  readonly sourceDialect?: string;
}

/** What one linked table contributed to an S3 query. */
export interface LinkedFetch {
  readonly relationName: string;
  readonly rows: number;
  readonly strategy: "keys" | "join" | "limited" | "filtered" | "full";
  readonly keys?: number;
  readonly fetchedColumns: number;
  readonly totalColumns: number;
  readonly cachedAgeMs?: number;
}

export interface AnalysisOperationStatus {
  readonly operationId: string;
  readonly state: "running" | "cancelling" | "succeeded" | "cancelled" | "failed";
  readonly scannedRows: number;
  readonly retainedRows: number;
  readonly processedBytes: number;
  readonly startedAtMs: number;
  readonly finishedAtMs?: number;
}

export interface AnalysisResultHandle {
  readonly id: string;
  readonly workspaceId: string;
  readonly columns: QueryResult["columns"];
  readonly rowCount: number;
  readonly createdAtMs: number;
}

export interface NormalizedAnalysisSource {
  readonly sql: string;
  readonly suggestedName?: string;
}

function parseRelationPath(value: string): string[] | null {
  const parts: string[] = [];
  let current = "";
  let quoted = false;

  for (let index = 0; index < value.length; index += 1) {
    const character = value[index]!;
    if (character === '"') {
      current += character;
      if (quoted && value[index + 1] === '"') {
        current += '"';
        index += 1;
      } else {
        quoted = !quoted;
      }
    } else if (character === "." && !quoted) {
      parts.push(current.trim());
      current = "";
    } else {
      current += character;
    }
  }
  parts.push(current.trim());
  if (quoted || parts.length > 3 || parts.some((part) => !part)) return null;

  const identifiers = parts.map((part) => {
    if (/^[A-Za-z_][A-Za-z0-9_$]*$/.test(part)) return part;
    if (/^"(?:[^"]|"")+"$/.test(part)) return part.slice(1, -1).replaceAll('""', '"');
    return null;
  });
  return identifiers.every((part): part is string => part !== null) ? identifiers : null;
}

function quoteSourceIdentifier(value: string): string {
  return `"${value.replaceAll('"', '""')}"`;
}

/** Accepts a PostgreSQL SELECT/WITH query or a one-to-three-part relation name. */
export function normalizeAnalysisSource(value: string): NormalizedAnalysisSource | null {
  const trimmed = value.trim();
  if (/^(?:select|with)\b/i.test(trimmed)) return { sql: trimmed };

  const relationParts = parseRelationPath(trimmed);
  if (!relationParts) return null;
  return {
    sql: `SELECT * FROM ${relationParts.map(quoteSourceIdentifier).join(".")}`,
    suggestedName: relationParts.at(-1),
  };
}

export function suggestAnalysisDatasetName(sql: string, fallback: string): string {
  const identifier = '(?:"(?:[^"]|"")*"|[A-Za-z_][A-Za-z0-9_$]*)';
  const match = new RegExp(`\\bfrom\\s+(${identifier}(?:\\s*\\.\\s*${identifier}){0,2})`, "i").exec(sql);
  const relationParts = match?.[1] ? parseRelationPath(match[1]) : null;
  if (relationParts?.length) return relationParts.at(-1)!;
  return /^(?:query|consulta|sql)\s*\d+$/i.test(fallback.trim()) ? "Local analysis" : fallback;
}

function transportValue(value: unknown): unknown {
  if (value == null || typeof value === "string" || typeof value === "number" || typeof value === "boolean") return value;
  if (typeof value === "bigint") return value.toString();
  if (value instanceof Date) return value.toISOString();
  if (value instanceof Uint8Array) return [...value];
  if (Array.isArray(value)) return value.map(transportValue);
  if (typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, nested]) => [key, transportValue(nested)]));
  }
  throw new Error(`Unsupported analytical value: ${typeof value}`);
}

export async function importQueryResult(input: {
  workspaceId: string;
  name: string;
  result: QueryResult;
  sourceConnectionId?: string;
  sourceSql?: string;
  selection?:
    | { mode: "full" }
    | { mode: "first_n"; rows: number }
    | { mode: "reservoir"; rows: number; seed: number };
}): Promise<DatasetRef> {
  return invoke<DatasetRef>("analysis_import_result", {
    request: {
      operationId: `import-${crypto.randomUUID()}`,
      workspaceId: input.workspaceId,
      name: input.name,
      // Snapshot bindings accept JSON documents, not BSON envelopes as scalar SQL values.
      columns: input.result.columns.map((column, index) => input.result.rows.some((row) => {
        const value = row[index];
        return value != null && typeof value === "object" && !(value instanceof Date) && !(value instanceof Uint8Array);
      }) ? { ...column, dataType: "JSON" } : column),
      rows: input.result.rows.map((row) => row.map(transportValue)),
      rowsMoreAvailable: input.result.rowsMoreAvailable,
      sourceConnectionId: input.sourceConnectionId,
      sourceSql: input.sourceSql,
      selection: input.selection ?? { mode: "full" },
    },
  });
}

export async function importQuerySource(input: {
  workspaceId: string;
  name: string;
  connectionId: string;
  sql: string;
  operationId?: string;
  selection:
    | { mode: "full" }
    | { mode: "first_n"; rows: number }
    | { mode: "reservoir"; rows: number; seed: number };
  batchSize?: number;
}): Promise<DatasetRef> {
  return invoke<DatasetRef>("analysis_import_source", {
    request: {
      operationId: input.operationId ?? `import-${crypto.randomUUID()}`,
      workspaceId: input.workspaceId,
      name: input.name,
      connectionId: input.connectionId,
      sql: input.sql,
      selection: input.selection,
      batchSize: input.batchSize ?? 1_000,
    },
  });
}

export async function runAnalysis(workspaceId: string, sql: string, limit = 1_000, operationId = `query-${crypto.randomUUID()}`): Promise<QueryResult> {
  const started = performance.now();
  const result = await invoke<Omit<QueryResult, "elapsedMs">>("analysis_query", {
    request: { operationId, workspaceId, sql, limit },
  });
  return { ...result, elapsedMs: performance.now() - started };
}

export async function startStableAnalysis(workspaceId: string, sql: string, operationId = `query-start-${crypto.randomUUID()}`): Promise<AnalysisResultHandle> {
  return invoke<AnalysisResultHandle>("analysis_query_start", { request: { operationId, workspaceId, sql } });
}

export async function readStableAnalysisPage(workspaceId: string, handleId: string, offset: number, limit = 1_000, operationId = `query-page-${crypto.randomUUID()}`): Promise<QueryResult> {
  const result = await invoke<Omit<QueryResult, "elapsedMs">>("analysis_query_page", { request: { operationId, workspaceId, handleId, offset, limit } });
  return { ...result, elapsedMs: 0 };
}

export async function dropStableAnalysis(workspaceId: string, handleId: string): Promise<boolean> {
  return invoke<boolean>("analysis_query_drop", { workspaceId, handleId });
}

export async function runMongoSql(connectionId: string, sql: string, limit: number, operationId: string, explain = false, signal?: AbortSignal): Promise<QueryResult> {
  const started = performance.now();
  const plan = await backend.call<{ query: string | null }>("query.mongoSqlPlan", { connectionId, sql }, signal);
  signal?.throwIfAborted();
  if (plan.query !== null) {
    if (explain) {
      const result = await backend.call<{ textual: string }>("query.explain", { connectionId, sql: plan.query }, signal);
      return { columns: [{ name: "plan", dataType: "VARCHAR", nullable: false }], rows: [[result.textual]], rowsMoreAvailable: false, elapsedMs: performance.now() - started };
    }
    return backend.call<QueryResult>("query.run", { connectionId, sql: plan.query, limit }, signal);
  }
  const result = await invoke<Omit<QueryResult, "elapsedMs">>("analysis_query_mongo", { request: { connectionId, sql, limit, operationId, explain } });
  return { ...result, elapsedMs: performance.now() - started };
}

export async function cancelAnalysis(operationId: string): Promise<boolean> {
  return invoke<boolean>("analysis_cancel", { operationId });
}

export async function getAnalysisOperationStatus(operationId: string): Promise<AnalysisOperationStatus | null> {
  return invoke<AnalysisOperationStatus | null>("analysis_operation_status", { operationId });
}

export async function exportAnalysis(input: {
  workspaceId: string;
  sql: string;
  path: string;
  format: "csv" | "parquet" | "arrow_ipc";
  delimiter?: string;
  operationId?: string;
}): Promise<{ path: string; provenancePath: string; rows: number; bytes: number }> {
  return invoke("analysis_export_query", {
    request: {
      operationId: input.operationId ?? `export-${crypto.randomUUID()}`,
      workspaceId: input.workspaceId,
      sql: input.sql,
      path: input.path,
      format: input.format,
      ...(input.delimiter !== undefined ? { delimiter: input.delimiter } : {}),
    },
  });
}

export async function importAnalysisFile(input: {
  workspaceId: string;
  name: string;
  path: string;
  format: "csv" | "parquet" | "json";
  delimiter?: string;
  selection:
    | { mode: "full" }
    | { mode: "first_n"; rows: number }
    | { mode: "reservoir"; rows: number; seed: number };
  operationId?: string;
}): Promise<DatasetRef> {
  return invoke<DatasetRef>("analysis_import_file", {
    request: {
      operationId: input.operationId ?? `file-import-${crypto.randomUUID()}`,
      workspaceId: input.workspaceId,
      name: input.name,
      path: input.path,
      format: input.format,
      ...(input.delimiter !== undefined ? { delimiter: input.delimiter } : {}),
      selection: input.selection,
    },
  });
}

export interface CsvPreview {
  readonly columns: readonly string[];
  readonly rows: readonly (readonly (string | null)[])[];
  readonly rowsMoreAvailable: boolean;
}

export function previewAnalysisCsv(path: string, delimiter: string): Promise<CsvPreview> {
  return invoke("analysis_preview_csv", { request: { path, delimiter } });
}

export async function importAnalysisS3(input: {
  workspaceId: string;
  name: string;
  uri: string;
  format: "csv" | "parquet" | "delta" | "iceberg" | "ducklake";
  tableSchema?: string;
  tableName?: string;
  catalog?: DuckLakeCatalog;
  region: string;
  endpoint?: string;
  accessKeyId?: string;
  secretAccessKey?: string;
  selection: { mode: "full" } | { mode: "first_n"; rows: number } | { mode: "reservoir"; rows: number; seed: number };
  operationId?: string;
}): Promise<DatasetRef> {
  return invoke<DatasetRef>("analysis_import_s3", {
    request: { ...input, operationId: input.operationId ?? `s3-import-${crypto.randomUUID()}` },
  });
}

export async function runAnalysisS3(input: {
  workspaceId: string;
  uri: string;
  format: "csv" | "parquet" | "delta" | "iceberg" | "ducklake";
  tableSchema?: string;
  tableName?: string;
  catalog?: DuckLakeCatalog;
  region: string;
  endpoint?: string;
  accessKeyId?: string;
  secretAccessKey?: string;
  sql: string;
  limit?: number;
  operationId?: string;
}): Promise<QueryResult> {
  const started = performance.now();
  const result = await invoke<Omit<QueryResult, "elapsedMs">>("analysis_query_s3", {
    request: { ...input, limit: input.limit ?? 1_000, operationId: input.operationId ?? `s3-query-${crypto.randomUUID()}` },
  });
  return { ...result, elapsedMs: performance.now() - started };
}

export interface S3TableInfo {
  readonly location: string;
  readonly columns: readonly { name: string; dataType: string }[];
  readonly partitionColumns: readonly string[];
  readonly fileCount?: number;
  readonly totalBytes?: number;
  readonly rowCount?: number;
  readonly version?: string;
  readonly snapshotCount?: number;
  readonly lastModified?: string;
  readonly formatVersion?: string;
  /** Metrics the table could not provide, with the reason. */
  readonly notes: readonly string[];
}

export async function getS3TableInfo(input: {
  uri: string;
  format: "csv" | "parquet" | "delta" | "iceberg" | "ducklake";
  tableSchema?: string;
  tableName?: string;
  catalog?: DuckLakeCatalog;
  region: string;
  endpoint?: string;
  accessKeyId?: string;
  secretAccessKey?: string;
}): Promise<S3TableInfo> {
  return invoke<S3TableInfo>("analysis_s3_table_info", { request: { ...input, operationId: `s3-info-${crypto.randomUUID()}` } });
}

/** Objects relevant to table discovery; `truncated` means a listing bound was reached and some tables may be missing. */
export interface S3Listing { objects: string[]; truncated: boolean }

export async function listAnalysisS3(input: { uri: string; region: string; endpoint?: string; accessKeyId?: string; secretAccessKey?: string; prefix: string }): Promise<S3Listing> {
  return invoke<S3Listing>("analysis_list_s3", { request: input });
}

export async function listAnalysisDuckLake(input: { uri: string; region: string; endpoint?: string; accessKeyId?: string; secretAccessKey?: string; prefix: string; catalog: DuckLakeCatalog }): Promise<{ schema: string; name: string; uri: string }[]> {
  return invoke("analysis_list_ducklake", { request: input });
}

export async function runS3CatalogQuery(input: {
  workspaceId: string;
  sources: readonly { schema: string; name: string; uri: string; format: "csv" | "parquet" | "delta" | "iceberg" | "ducklake"; tableSchema?: string; tableName?: string; catalog?: DuckLakeCatalog }[];
  region: string;
  endpoint?: string;
  accessKeyId?: string;
  secretAccessKey?: string;
  sql: string;
  limit: number;
  operationId?: string;
  /** Ignore cached rows of linked tables. */
  refreshLinked?: boolean;
}): Promise<QueryResult & { linkedFetches?: readonly LinkedFetch[] }> {
  const started = performance.now();
  const result = await invoke<Omit<QueryResult, "elapsedMs"> & { linkedFetches?: readonly LinkedFetch[] }>("analysis_query_s3_catalog", {
    request: { ...input, operationId: input.operationId ?? `s3-catalog-${crypto.randomUUID()}` },
  });
  return { ...result, elapsedMs: performance.now() - started };
}

export async function importS3CatalogQuery(input: Parameters<typeof runS3CatalogQuery>[0] & {
  name: string;
  selection: DatasetRef["selection"];
}): Promise<DatasetRef> {
  return invoke<DatasetRef>("analysis_import_s3_catalog", {
    request: { ...input, operationId: input.operationId ?? `s3-import-${crypto.randomUUID()}` },
  });
}

/** Registers a source table for S3 joins without copying its rows. */
export async function linkQuerySource(input: { name: string; connectionId: string; sql: string; dialect: string; operationId?: string }): Promise<DatasetRef> {
  return invoke<DatasetRef>("analysis_link_source", {
    request: { ...input, operationId: input.operationId ?? `link-${crypto.randomUUID()}` },
  });
}

/** Drops cached rows of linked tables, so the next query reads the sources again. */
export async function clearLinkedCache(): Promise<number> {
  return invoke<number>("analysis_clear_linked_cache");
}

export async function listAnalysisDatasets(workspaceId: string): Promise<readonly DatasetRef[]> {
  return invoke<DatasetRef[]>("analysis_list_datasets", { workspaceId });
}

export async function renameAnalysisDataset(workspaceId: string, datasetId: string, name: string): Promise<DatasetRef> {
  return invoke<DatasetRef>("analysis_rename_dataset", { workspaceId, datasetId, name });
}

export async function dropAnalysisDataset(workspaceId: string, datasetId: string): Promise<boolean> {
  return invoke<boolean>("analysis_drop_dataset", { workspaceId, datasetId });
}

export async function clearAnalysis(workspaceId: string): Promise<number> {
  return invoke<number>("analysis_clear", { workspaceId });
}
