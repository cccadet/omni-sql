// @vitest-environment node
import { expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { basenameNoExt, exportConnectionsFile, exportCsvFile, openExportedFile, openSqlFile, pickJarPath, revealExportedFile, saveSqlFile } from "./file-io";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn(), save: vi.fn() }));

it("handles SQL filenames across Windows and POSIX paths", () => {
  expect(basenameNoExt("/queries/Report.SQL")).toBe("Report");
  expect(basenameNoExt("C:\\queries\\draft.sql")).toBe("draft");
  expect(basenameNoExt("untitled")).toBe("untitled");
});

it("leaves the SQL file dialog to one native command, never a webview dialog", async () => {
  vi.mocked(invoke).mockResolvedValueOnce("/tmp/query.sql").mockResolvedValueOnce({ path: "/tmp/query.sql", contents: "SELECT 1" }).mockResolvedValueOnce(null);
  vi.mocked(open).mockResolvedValueOnce("/tmp/sidecar.jar");

  await expect(saveSqlFile("query.sql", "SELECT 1")).resolves.toBe("/tmp/query.sql");
  await expect(openSqlFile()).resolves.toEqual({ path: "/tmp/query.sql", contents: "SELECT 1" });
  await expect(openSqlFile()).resolves.toBeNull();
  expect(invoke).toHaveBeenNthCalledWith(1, "save_sql_file", { path: "query.sql", contents: "SELECT 1", saveAs: false });
  expect(invoke).toHaveBeenNthCalledWith(2, "open_sql_file");
  expect(save).not.toHaveBeenCalled();
  expect(open).not.toHaveBeenCalled();
  await expect(pickJarPath()).resolves.toBe("/tmp/sidecar.jar");
  expect(open).toHaveBeenCalledWith({ filters: [{ name: "JAR", extensions: ["jar"] }], multiple: false });
});

it("uses the native CSV export command", async () => {
  vi.mocked(invoke).mockResolvedValueOnce("/tmp/results.csv");

  await expect(exportCsvFile("id,name\n1,Ada")).resolves.toBe("/tmp/results.csv");
  expect(invoke).toHaveBeenCalledWith("write_csv_file", { contents: "id,name\n1,Ada" });
});

it("uses the native connection export command", async () => {
  vi.mocked(invoke).mockResolvedValueOnce(null);

  await expect(exportConnectionsFile("{}")).resolves.toBeNull();
  expect(invoke).toHaveBeenCalledWith("write_connections_file", { contents: "{}" });
});

it("opens an exported CSV with the system application", async () => {
  await openExportedFile("/tmp/results.csv");
  expect(invoke).toHaveBeenCalledWith("open_csv_file", { path: "/tmp/results.csv" });
});

it("reveals an exported CSV in the system file manager", async () => {
  await revealExportedFile("/tmp/results.csv");
  expect(invoke).toHaveBeenCalledWith("reveal_csv_file", { path: "/tmp/results.csv" });
});
