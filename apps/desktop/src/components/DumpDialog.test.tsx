import { afterEach, expect, test, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { DumpDialog, type DumpTarget } from "./DumpDialog";
import { backend } from "../lib/backend";
import { pickSqlDumpPath } from "../lib/file-io";
import type * as BackendModule from "../lib/backend";
import { LanguageProvider } from "../i18n";

vi.mock("../lib/backend", async (importOriginal) => {
  const actual = await importOriginal<typeof BackendModule>();
  return { ...actual, backend: { call: vi.fn() } };
});
vi.mock("../lib/file-io", () => ({ pickSqlDumpPath: vi.fn() }));

const target: DumpTarget = { connectionId: "conn-1", schema: "sales", table: "orders", schemaTables: ["orders", "customers"] };
const renderDialog = (value: DumpTarget | null = target, onClose = vi.fn()) =>
  render(<LanguageProvider><DumpDialog target={value} onClose={onClose} /></LanguageProvider>);

afterEach(() => vi.clearAllMocks());

test("exports the whole schema with a row limit and reports truncated tables", async () => {
  vi.mocked(pickSqlDumpPath).mockResolvedValue("C:/dumps/sales.sql");
  vi.mocked(backend.call).mockResolvedValue({ path: "C:/dumps/sales.sql", tables: 2, rows: 150, truncatedTables: ["orders"] });
  renderDialog();

  fireEvent.click(screen.getByRole("radio", { name: /Whole schema/ }));
  fireEvent.click(screen.getByRole("checkbox", { name: "Structure (CREATE TABLE)" }));
  fireEvent.change(screen.getByRole("spinbutton"), { target: { value: "100" } });
  fireEvent.click(screen.getByRole("button", { name: "Choose file and export" }));

  expect(await screen.findByRole("status")).toHaveProperty("textContent", expect.stringContaining("Row limit reached in: orders"));
  expect(pickSqlDumpPath).toHaveBeenCalledWith("sales");
  expect(backend.call).toHaveBeenCalledWith("export.dump", {
    connectionId: "conn-1", schema: "sales", tables: ["orders", "customers"], includeStructure: false, includeData: true,
    rowLimit: 100, path: "C:/dumps/sales.sql",
  }, expect.any(AbortSignal));
});

test("a cancelled file choice exports nothing and backend errors are shown", async () => {
  vi.mocked(pickSqlDumpPath).mockResolvedValueOnce(null).mockResolvedValueOnce("C:/dumps/orders.sql");
  vi.mocked(backend.call).mockRejectedValue(new Error("permission denied for table orders"));
  renderDialog();
  const exportButton = screen.getByRole("button", { name: "Choose file and export" });

  fireEvent.click(exportButton);
  await waitFor(() => expect(pickSqlDumpPath).toHaveBeenCalledWith("sales.orders"));
  expect(backend.call).not.toHaveBeenCalled();

  fireEvent.click(exportButton);
  expect((await screen.findByRole("alert")).textContent).toContain("permission denied for table orders");
});

test("needs something to export and a positive whole row limit", () => {
  renderDialog();
  const exportButton = screen.getByRole("button", { name: "Choose file and export" });
  fireEvent.change(screen.getByRole("spinbutton"), { target: { value: "0" } });
  expect(exportButton).toHaveProperty("disabled", true);
  fireEvent.change(screen.getByRole("spinbutton"), { target: { value: "" } });
  fireEvent.click(screen.getByRole("checkbox", { name: "Structure (CREATE TABLE)" }));
  fireEvent.click(screen.getByRole("checkbox", { name: "Data (INSERT)" }));
  expect(exportButton).toHaveProperty("disabled", true);
});
