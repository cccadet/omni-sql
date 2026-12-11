import fs from "node:fs";
import path from "node:path";
import type { ConnectionConfig } from "@omni-sql/ts-types";
import type { QueryBatch } from "@omni-sql/adapters-core";
import { dialectDescriptor, quoteIdentifier } from "@omni-sql/dialect-descriptors";
import { RpcValidationError } from "./rpc-errors.ts";

type Dialect = ConnectionConfig["dialect"];

export interface DumpParams {
  readonly connectionId: string;
  readonly schema: string;
  readonly tables: readonly string[];
  readonly includeStructure: boolean;
  readonly includeData: boolean;
  /** Rows per table; omitted means every row. */
  readonly rowLimit?: number;
  /** Absolute path of the .sql file to write. */
  readonly path: string;
}

export interface DumpResult {
  readonly path: string;
  readonly tables: number;
  readonly rows: number;
  /** Tables whose row limit was reached. */
  readonly truncatedTables: readonly string[];
}

export interface DumpSource {
  readonly dialect: Dialect;
  tableDefinition(schema: string, table: string): Promise<string>;
  rows(sql: string, signal: AbortSignal): AsyncIterable<QueryBatch>;
}

const MAX_DUMP_TABLES = 5_000;
const INSERT_BATCH_ROWS = 100;

export function validateDumpParams(params: DumpParams): DumpParams {
  if (typeof params.schema !== "string" || params.schema.length === 0 || params.schema.length > 256) throw new RpcValidationError("schema is required");
  if (!Array.isArray(params.tables) || params.tables.length === 0 || params.tables.length > MAX_DUMP_TABLES ||
    params.tables.some((table) => typeof table !== "string" || table.length === 0 || table.length > 256)) {
    throw new RpcValidationError(`tables must list 1 to ${MAX_DUMP_TABLES} table names`);
  }
  if (typeof params.includeStructure !== "boolean" || typeof params.includeData !== "boolean" || (!params.includeStructure && !params.includeData)) {
    throw new RpcValidationError("choose structure, data or both");
  }
  if (params.rowLimit !== undefined && (!Number.isSafeInteger(params.rowLimit) || params.rowLimit < 1)) {
    throw new RpcValidationError("rowLimit must be a positive integer");
  }
  if (typeof params.path !== "string" || !path.isAbsolute(params.path) || !/\.sql$/iu.test(params.path) || params.path.length > 4096) {
    throw new RpcValidationError("dump path must be an absolute .sql file path");
  }
  return params;
}

function hex(bytes: Uint8Array): string {
  return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString("hex");
}

function pad(value: number, length = 2): string {
  return String(value).padStart(length, "0");
}

/** A literal the dialect reads back as the same value. */
export function sqlLiteral(value: unknown, dialect: Dialect): string {
  if (value === null || value === undefined) return "NULL";
  if (typeof value === "number") return Number.isFinite(value) ? String(value) : "NULL";
  if (typeof value === "bigint") return value.toString();
  if (typeof value === "boolean") return dialect === "postgres" ? (value ? "TRUE" : "FALSE") : value ? "1" : "0";
  if (value instanceof Uint8Array) {
    const digits = hex(value);
    switch (dialect) {
      case "postgres": return `'\\x${digits}'::bytea`;
      case "sqlserver": return `0x${digits}`;
      case "oracle": return `HEXTORAW('${digits}')`;
      default: return `X'${digits}'`;
    }
  }
  let text: string;
  if (value instanceof Date) {
    // UTC wall time without a zone suffix every dialect accepts in a string literal.
    text = `${value.getUTCFullYear()}-${pad(value.getUTCMonth() + 1)}-${pad(value.getUTCDate())} ${pad(value.getUTCHours())}:${pad(value.getUTCMinutes())}:${pad(value.getUTCSeconds())}.${pad(value.getUTCMilliseconds(), 3)}`;
  } else if (typeof value === "string") {
    text = value;
  } else {
    text = JSON.stringify(value) ?? String(value);
  }
  const quoted = `'${text.replaceAll("'", "''")}'`;
  if (dialect === "mysql" || dialect === "mariadb") return quoted.replaceAll("\\", "\\\\");
  return dialect === "sqlserver" ? `N${quoted}` : quoted;
}

function statementEnd(sql: string): string {
  const trimmed = sql.trimEnd();
  return /;\s*$/u.test(trimmed) || /\n\/\s*$/u.test(trimmed) ? `${trimmed}\n` : `${trimmed};\n`;
}

/**
 * Writes a schema dump (DDL and/or INSERT statements) to `<path>.part` and
 * renames it into place only when complete, so a failure never leaves a
 * partial file under the requested name.
 */
export async function writeDump(source: DumpSource, params: DumpParams, signal: AbortSignal): Promise<DumpResult> {
  const descriptor = dialectDescriptor(source.dialect);
  const q = (identifier: string) => quoteIdentifier(descriptor, identifier);
  const partPath = `${params.path}.part`;
  const out = fs.createWriteStream(partPath, { encoding: "utf8" });
  const write = (chunk: string) => new Promise<void>((resolve, reject) => {
    out.write(chunk, (error) => error ? reject(error) : resolve());
  });
  let rows = 0;
  const truncatedTables: string[] = [];
  try {
    await write(`-- omni-sql dump · ${source.dialect} · schema ${params.schema} · ${new Date().toISOString()}\n\n`);
    for (const table of params.tables) {
      signal.throwIfAborted();
      const target = `${q(params.schema)}.${q(table)}`;
      await write(`-- Table ${params.schema}.${table}\n`);
      if (params.includeStructure) await write(`${statementEnd(await source.tableDefinition(params.schema, table))}\n`);
      if (!params.includeData) continue;
      let tableRows = 0;
      let pending: string[] = [];
      let columnList = "";
      const flush = async () => {
        if (pending.length === 0) return;
        // Oracle has no multi-row VALUES; other dialects batch rows per INSERT.
        await write(source.dialect === "oracle"
          ? pending.map((values) => `INSERT INTO ${target} ${columnList} VALUES ${values};\n`).join("")
          : `INSERT INTO ${target} ${columnList} VALUES\n  ${pending.join(",\n  ")};\n`);
        pending = [];
      };
      stream: for await (const batch of source.rows(`SELECT * FROM ${target}`, signal)) {
        if (!columnList) columnList = `(${batch.columns.map((column) => q(column.name)).join(", ")})`;
        for (const row of batch.rows) {
          if (params.rowLimit !== undefined && tableRows >= params.rowLimit) {
            truncatedTables.push(table);
            break stream;
          }
          pending.push(`(${row.map((cell) => sqlLiteral(cell, source.dialect)).join(", ")})`);
          tableRows += 1;
          if (pending.length >= INSERT_BATCH_ROWS) await flush();
        }
      }
      await flush();
      rows += tableRows;
      await write("\n");
    }
    await new Promise<void>((resolve, reject) => out.end((error?: Error | null) => error ? reject(error) : resolve()));
    await fs.promises.rename(partPath, params.path);
    return { path: params.path, tables: params.tables.length, rows, truncatedTables };
  } catch (error) {
    out.destroy();
    await fs.promises.rm(partPath, { force: true }).catch(() => undefined);
    throw error;
  }
}
