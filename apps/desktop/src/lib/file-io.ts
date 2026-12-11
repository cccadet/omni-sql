import { save, open as openDialog } from "@tauri-apps/plugin-dialog";
import { invoke } from "@tauri-apps/api/core";

const JAR_FILTERS = [{ name: "JAR", extensions: ["jar"] }];

export function basenameNoExt(path: string): string {
  const file = path.split(/[\\/]/).pop() ?? path;
  return file.replace(/\.sql$/i, "");
}

/**
 * Saves SQL through one native dialog, or straight to `path` when the user
 * already picked that file this session. Returns the path written, null when cancelled.
 */
export async function saveSqlFile(path: string, contents: string, saveAs = false): Promise<string | null> {
  return invoke<string | null>("save_sql_file", { path, contents, saveAs });
}

export async function exportCsvFile(contents: string): Promise<string | null> {
  return invoke<string | null>("write_csv_file", { contents });
}

/** Saves an omni-sql connection export through the native dialog; null when cancelled. */
export async function exportConnectionsFile(contents: string): Promise<string | null> {
  return invoke<string | null>("write_connections_file", { contents });
}

export async function openExportedFile(path: string): Promise<void> {
  await invoke("open_csv_file", { path });
}

export async function revealExportedFile(path: string): Promise<void> {
  await invoke("reveal_csv_file", { path });
}

/** Picks and reads a SQL file through one native dialog; null when cancelled. */
export async function openSqlFile(): Promise<{ path: string; contents: string } | null> {
  return invoke<{ path: string; contents: string } | null>("open_sql_file");
}

export async function pickJarPath(): Promise<string | null> {
  const result = await openDialog({ filters: JAR_FILTERS, multiple: false });
  return typeof result === "string" ? result : null;
}

export async function pickSqlitePath(): Promise<string | null> {
  const result = await openDialog({
    filters: [
      { name: "SQLite", extensions: ["db", "sqlite", "sqlite3", "db3"] },
      { name: "*", extensions: ["*"] },
    ],
    multiple: false,
  });
  return typeof result === "string" ? result : null;
}

export async function pickAnalysisExportPath(defaultName: string, format: "csv" | "parquet" | "arrow"): Promise<string | null> {
  const labels = { csv: "CSV", parquet: "Parquet", arrow: "Arrow IPC" } as const;
  return (await save({
    filters: [{ name: labels[format], extensions: [format] }],
    defaultPath: `${defaultName}.${format}`,
  })) ?? null;
}

export async function pickSqlDumpPath(defaultName: string): Promise<string | null> {
  return (await save({ filters: [{ name: "SQL", extensions: ["sql"] }], defaultPath: `${defaultName}.sql` })) ?? null;
}

export async function pickAnalysisImportPath(): Promise<string | null> {
  const result = await openDialog({
    filters: [{ name: "Analytical data", extensions: ["csv", "parquet", "json"] }],
    multiple: false,
  });
  return typeof result === "string" ? result : null;
}
