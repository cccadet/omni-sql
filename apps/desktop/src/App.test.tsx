import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { FluentProvider, webDarkTheme } from "@fluentui/react-components";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { check } from "@tauri-apps/plugin-updater";
import { openUrl } from "@tauri-apps/plugin-opener";
import App from "./App";
import { McpUiBridge } from "./lib/mcp-ui-bridge";
import { LanguageProvider } from "./i18n";
import { backend } from "./lib/backend";
import { notifyDesktop } from "./lib/desktop-notify";
import type * as DesktopNotifyModule from "./lib/desktop-notify";
import { openSqlFile, pickAnalysisExportPath, pickAnalysisImportPath, saveSqlFile } from "./lib/file-io";
import { MCP_MAX_ERROR_MESSAGE_BYTES } from "@omni-sql/ts-types";

const editorMockState = vi.hoisted(() => ({
  selection: null as { sql: string; start: number } | null,
  /** Text the mock cursor sits on when previewing a CTE. */
  previewCte: "",
}));

vi.mock("@tauri-apps/api/app", () => ({ getVersion: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(), Channel: class { onmessage: (message: unknown) => void = () => undefined; } }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));
vi.mock("@tauri-apps/plugin-updater", () => ({ check: vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn(async () => undefined) }));
vi.mock("./lib/backend", () => ({ backend: { call: vi.fn() } }));
vi.mock("./lib/desktop-notify", async (importOriginal) => ({
  ...(await importOriginal<typeof DesktopNotifyModule>()),
  notifyDesktop: vi.fn(async () => true),
}));
vi.mock("./theme", () => ({ useEditorMonacoTheme: () => "test-monaco-theme" }));
vi.mock("./lib/file-io", () => ({
  basenameNoExt: (path: string) => path.split("/").at(-1)?.replace(/\.sql$/u, "") ?? path,
  exportConnectionsFile: vi.fn(),
  openSqlFile: vi.fn(),
  pickAnalysisExportPath: vi.fn(),
  pickAnalysisImportPath: vi.fn(),
  pickSqlDumpPath: vi.fn(),
  saveSqlFile: vi.fn(),
}));
vi.mock("./components/Editor", async () => {
  const { createElement, forwardRef, useImperativeHandle } = await import("react");
  const { splitStatements } = await import("./lib/sql-statements");
  const Editor = forwardRef<{
    insertAtCursor: () => void;
    getRunTarget: () => { selectionText: null; cursorOffset: number; currentStatement: null };
    getStatements: () => { text: string; start: number; end: number }[];
    getCurrentStatement: () => { text: string; start: number; end: number };
    getAllText: () => string;
    getSelectionOrCurrent: () => { sql: string; start: number };
    formatDocument: () => void;
    replaceTextRange: () => void;
  }, {
    value: string;
    onRun?: () => void;
    onRunAll?: () => void;
    onPreviewCte?: (statement: string, offset: number) => void;
    onAutocomplete?: (cursor: number, sql: string) => Promise<{ label: string }[]>;
    diagnostics?: readonly { message: string }[];
  }>(({ value, onRun, onRunAll, onPreviewCte, onAutocomplete, diagnostics }, ref) => {
    useImperativeHandle(ref, () => ({
      insertAtCursor: () => undefined,
      getRunTarget: () => ({ selectionText: null, cursorOffset: value.length, currentStatement: null }),
      getStatements: () => splitStatements(value),
      getCurrentStatement: () => ({ text: value, start: 0, end: value.length }),
      getAllText: () => value,
      getSelectionOrCurrent: () => editorMockState.selection ?? { sql: value, start: 0 },
      formatDocument: () => undefined,
      replaceTextRange: () => undefined,
    }), [value]);
    return createElement(
      "div",
      null,
      createElement("textarea", { "aria-label": "SQL editor", readOnly: true, value }),
      createElement("button", { type: "button", "aria-label": "Editor run current", onClick: onRun }, "Editor run current"),
      createElement("button", { type: "button", "aria-label": "Editor run all", onClick: onRunAll }, "Editor run all"),
      createElement("button", { type: "button", "aria-label": "Editor preview CTE", onClick: () => onPreviewCte?.(value, value.indexOf(editorMockState.previewCte)) }, "Editor preview CTE"),
      createElement("button", { type: "button", "aria-label": "Editor autocomplete", onClick: async (event: { currentTarget: HTMLButtonElement }) => {
        const button = event.currentTarget;
        const suggestions = await onAutocomplete?.(value.length, value);
        button.textContent = suggestions?.map((item) => item.label).join(",") ?? "";
      } }, "Editor autocomplete"),
      diagnostics?.map((diagnostic) => createElement("div", { key: diagnostic.message }, diagnostic.message)),
    );
  });
  return { Editor };
});

const call = vi.mocked(backend.call);
let runError: Error | null;
let diagnosis: { message: string; severity: "error"; start: number; end: number; source: "database" }[];
let blockQueryRun: boolean;
let rejectBlockedQueryRun: ((reason?: unknown) => void) | null;
let updateCheckResult: { available: boolean; version?: string; releaseUrl?: string };

function seedSession(sql: string, queryLimit = 1000, connectionId: string | null = null) {
  localStorage.setItem("omni-sql:session", JSON.stringify({
    tabs: [{
      id: "tab-1",
      title: "Query 1",
      sql,
      queryLimit,
      connectionId,
      filePath: null,
      savedSql: null,
      error: null,
    }],
    activeTabId: "tab-1",
    counter: 1,
  }));
}

function renderApp() {
  return render(
    <FluentProvider theme={webDarkTheme}>
      <LanguageProvider>
        <App themeName="dark" onToggleTheme={vi.fn()} />
      </LanguageProvider>
    </FluentProvider>,
  );
}

async function connectToDatabase() {
  fireEvent.click(await screen.findByRole("button", { name: /^Switch connection/ }));
  fireEvent.click(await screen.findByRole("button", { name: /^Local Postgres/ }));
  await waitFor(() => expect(call).toHaveBeenCalledWith("connection.status", { connectionId: "conn-1" }));
}

beforeEach(() => {
  localStorage.clear();
  runError = null;
  diagnosis = [];
  blockQueryRun = false;
  rejectBlockedQueryRun = null;
  updateCheckResult = { available: false };
  editorMockState.selection = null;
  editorMockState.previewCte = "";
  vi.mocked(getVersion).mockResolvedValue("0.1.0");
  vi.mocked(listen).mockResolvedValue(() => undefined);
  vi.mocked(invoke).mockResolvedValue(undefined);
  call.mockReset();
  vi.mocked(openSqlFile).mockResolvedValue(null);
  vi.mocked(pickAnalysisExportPath).mockResolvedValue(null);
  vi.mocked(pickAnalysisImportPath).mockResolvedValue(null);
  vi.mocked(saveSqlFile).mockResolvedValue(null);
  call.mockImplementation(async (method, _params, signal) => {
    switch (method) {
      case "query.mongoSqlPlan":
        return { query: null };
      case "mcp.ui.next":
        throw new Error("MCP UI polling disabled in test");
      case "mcp.status":
        return { uiConnected: false, queueSize: 0, inFlight: 0 };
      case "connection.list":
        return {
          configs: [{ id: "conn-1", label: "Local Postgres", dialect: "postgres", endpoint: "localhost", user: "user" }],
        };
      case "connectionGroup.list":
        return { groups: [] };
      case "update.check":
        return updateCheckResult;
      case "connection.status":
        return { online: true };
      case "metadata.listRelations":
        return { relations: [] };
      case "metadata.listSchemas":
        return { schemas: ["public"] };
      case "metadata.listFunctions":
        return { functions: [] };
      case "query.run":
        if (blockQueryRun) {
          return new Promise<never>((_resolve, reject) => {
            rejectBlockedQueryRun = reject;
            signal?.addEventListener("abort", () => reject(new DOMException("Aborted", "AbortError")), { once: true });
          });
        }
        if (runError) {
          diagnosis = [{ message: "syntax error", severity: "error", start: 0, end: 1, source: "database" }];
          throw runError;
        }
        return {
          columns: [{ name: "id", dataType: "integer", nullable: false }],
          rows: [[42]],
          rowsMoreAvailable: false,
          elapsedMs: 3,
          sql: "SELECT remote_payload_must_not_be_persisted",
        };
      case "query.analyzeEditability":
        return { editable: false, reason: null, table: null, pkColumns: [], selectStar: false, columns: [] };
      case "query.diagnose":
        return { diagnostics: diagnosis };
      default:
        return {};
    }
  });
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  vi.unstubAllGlobals();
});


describe("App history persistence", () => {
  it("drops malformed storage entries while retaining valid legacy history", async () => {
    localStorage.setItem("omni-sql:history", JSON.stringify([
      "SELECT legacy",
      { sql: "SELECT failed", status: "failure" },
      { sql: "   " },
      { sql: 42 },
      { sql: "x".repeat(32 * 1024 + 1) },
      { sql: "SELECT unknown status", status: "unknown" },
    ]));

    renderApp();

    await waitFor(() => {
      expect(JSON.parse(localStorage.getItem("omni-sql:history") ?? "null")).toEqual([
        { sql: "SELECT legacy" },
        { sql: "SELECT failed", ok: false },
        { sql: "SELECT unknown status" },
      ]);
    });
  });
});
describe("App execution flow", () => {
  it("opens a local dataset in its own tab and preserves the source connection", async () => {
    seedSession("SELECT 42", 1000, "conn-1");
    const dataset = { id: "targets", workspaceId: "local-duckdb", name: "targets.csv", relationName: 'targets"2026', columns: [], rowCount: 5, approximateBytes: 100, createdAtMs: 1, coverage: "complete", selection: { mode: "full" }, scannedRows: 5 };
    vi.mocked(invoke).mockImplementation(async (command, args) => command === "analysis_list_datasets"
      ? (args as { workspaceId?: string })?.workspaceId === "local-duckdb" ? [dataset] : [] : undefined);
    const defaultCall = call.getMockImplementation()!;
    call.mockImplementation((method, params, signal) => method === "connection.list"
      ? Promise.resolve({ configs: [
        { id: "conn-1", label: "Local Postgres", dialect: "postgres", endpoint: "localhost", user: "user" },
        { id: "local-duckdb", label: "Local DuckDB", dialect: "duckdb", endpoint: "local.duckdb", user: "" },
      ] }) : defaultCall(method, params, signal));
    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Local analysis" }));
    fireEvent.click(await screen.findByRole("button", { name: "targets.csv" }));
    await waitFor(() => {
      const session = JSON.parse(localStorage.getItem("omni-sql:session") ?? "null");
      expect(session.tabs).toEqual(expect.arrayContaining([
        expect.objectContaining({ id: "tab-1", connectionId: "conn-1", sql: "SELECT 42" }),
        expect.objectContaining({ connectionId: "local-duckdb", sql: 'SELECT * FROM "targets""2026" LIMIT 1000' }),
      ]));
      expect(session.activeTabId).not.toBe("tab-1");
    });
  });

  it("opens a linked table in an S3 tab, where its rows can be fetched", async () => {
    seedSession("SELECT 42", 1000, "conn-1");
    const dataset = { id: "dim", workspaceId: "federated", name: "dim_documento", relationName: "dim_documento", columns: [], rowCount: 0, approximateBytes: 0, createdAtMs: 1, coverage: "complete", selection: { mode: "full" }, scannedRows: 0, linked: true, sourceDialect: "oracle" };
    vi.mocked(invoke).mockImplementation(async (command, args) => command === "analysis_list_datasets"
      ? (args as { workspaceId?: string })?.workspaceId === "federated" ? [dataset] : [] : undefined);
    const defaultCall = call.getMockImplementation()!;
    call.mockImplementation((method, params, signal) => method === "connection.list"
      ? Promise.resolve({ configs: [
        { id: "conn-1", label: "Local Postgres", dialect: "postgres", endpoint: "localhost", user: "user" },
        { id: "lake", label: "Lakehouse", dialect: "s3", endpoint: "s3", user: "" },
      ] }) : defaultCall(method, params, signal));
    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Local analysis" }));
    fireEvent.click(await screen.findByRole("button", { name: "dim_documento" }));
    await waitFor(() => {
      const session = JSON.parse(localStorage.getItem("omni-sql:session") ?? "null");
      expect(session.tabs).toEqual(expect.arrayContaining([
        expect.objectContaining({ connectionId: "lake", sql: 'SELECT * FROM "dim_documento" LIMIT 1000' }),
      ]));
      expect(session.tabs).not.toEqual(expect.arrayContaining([expect.objectContaining({ connectionId: "local-duckdb" })]));
    });
  });

  it("previews a local CSV and waits for confirmation before creating the connection or dataset", async () => {
    vi.mocked(pickAnalysisImportPath).mockResolvedValue("C:/tmp/orders.csv");
    vi.mocked(invoke).mockImplementation(async (command) => command === "analysis_preview_csv"
      ? { columns: ["id", "name"], rows: [["001", "Ada"]], rowsMoreAvailable: false } : undefined);
    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Import file" }));
    const delimiterControl = await screen.findByRole("combobox", { name: "Delimiter" });
    delimiterControl.focus();
    fireEvent.change(delimiterControl, { target: { value: ";" } });
    expect(await screen.findByText("001")).toBeTruthy();
    expect(call.mock.calls.some(([method]) => method === "connection.add")).toBe(false);
    expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "analysis_import_file")).toBe(false);
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    expect(call.mock.calls.some(([method]) => method === "connection.add")).toBe(false);
    fireEvent.click(await screen.findByRole("button", { name: "Import file" }));
    const nextDelimiterControl = await screen.findByRole("combobox", { name: "Delimiter" });
    nextDelimiterControl.focus();
    fireEvent.change(nextDelimiterControl, { target: { value: ";" } });
    expect(await screen.findByText("001")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Import CSV" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("analysis_import_file", {
      request: expect.objectContaining({ path: "C:/tmp/orders.csv", workspaceId: "local-duckdb", delimiter: ";", selection: { mode: "full" } }),
    }));
  });

  it("exports the executed local SQL beyond the grid preview", async () => {
    seedSession("SELECT id FROM orders", 100, "local-duckdb");
    const defaultCall = call.getMockImplementation()!;
    call.mockImplementation((method, params, signal) => method === "connection.list"
      ? Promise.resolve({ configs: [{ id: "local-duckdb", label: "Local DuckDB", dialect: "duckdb", endpoint: "memory://local", user: "" }] })
      : defaultCall(method, params, signal));
    vi.mocked(invoke).mockImplementation(async (command) => command === "analysis_query"
      ? { columns: [{ name: "id", dataType: "integer", nullable: false }], rows: [[42]], rowsMoreAvailable: true }
      : command === "analysis_export_query" ? { path: "C:/tmp/orders.csv", rows: 500, bytes: 1000 } : undefined);
    vi.mocked(pickAnalysisExportPath).mockResolvedValue("C:/tmp/orders.csv");
    renderApp();

    fireEvent.click(await screen.findByRole("button", { name: "Run" }));
    fireEvent.click(await screen.findByRole("button", { name: "Export full CSV" }));
    fireEvent.change(screen.getByRole("combobox", { name: "Delimiter" }), { target: { value: ";" } });
    fireEvent.click(screen.getByRole("button", { name: "Choose destination" }));

    await waitFor(() => expect(vi.mocked(invoke)).toHaveBeenCalledWith("analysis_export_query", {
      request: expect.objectContaining({ workspaceId: "local-duckdb", sql: "SELECT id FROM orders", path: "C:/tmp/orders.csv", format: "csv", delimiter: ";" }),
    }));
  });

  it("previews a CTE with its preceding CTEs without touching the editor or history", async () => {
    const sql = "WITH a AS (SELECT 1 AS id), b AS (SELECT id FROM a) SELECT * FROM b WHERE";
    seedSession(sql, 1000, "conn-1");
    editorMockState.previewCte = "b AS";
    renderApp();

    fireEvent.click(await screen.findByRole("button", { name: "Editor preview CTE" }));

    await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", {
      connectionId: "conn-1",
      sql: "WITH a AS (SELECT 1 AS id), b AS (SELECT id FROM a)\nSELECT * FROM b",
      limit: 1000,
    }, expect.any(AbortSignal)));
    expect(await screen.findByText("Preview of CTE b")).toBeTruthy();
    expect(await screen.findByText("42")).toBeTruthy();
    expect((screen.getByLabelText("SQL editor") as HTMLTextAreaElement).value).toBe(sql);
    expect(localStorage.getItem("omni-sql:history") ?? "[]").not.toContain("SELECT * FROM b");
  });

  it("refuses to preview a CTE when an included CTE changes data", async () => {
    seedSession("WITH gone AS (DELETE FROM t RETURNING id), kept AS (SELECT 1) SELECT * FROM kept", 1000, "conn-1");
    editorMockState.previewCte = "kept AS";
    renderApp();

    fireEvent.click(await screen.findByRole("button", { name: "Editor preview CTE" }));

    expect(await screen.findByText(/CTE gone changes data/)).toBeTruthy();
    expect(call.mock.calls.some(([method]) => method === "query.run")).toBe(false);
  });

  it("explains the selected statement instead of the whole editor", async () => {
    seedSession("SELECT 1;\nSELECT 2", 1000, "conn-1");
    editorMockState.selection = { sql: "SELECT 2", start: 10 };
    renderApp();

    fireEvent.click(await screen.findByRole("button", { name: "Explain SQL" }));

    await waitFor(() => expect(call).toHaveBeenCalledWith("query.explain", {
      connectionId: "conn-1",
      sql: "SELECT 2",
    }));
  });

  it("runs each statement of a multi-statement selection separately", async () => {
    const first = "UPDATE t SET a = 'x;y' WHERE id IN (1, 2)";
    const second = "UPDATE t SET a = 'z' WHERE id IN (3)";
    seedSession(`${first};\n${second};`, 1000, "conn-1");
    editorMockState.selection = { sql: `${first};\n${second};`, start: 0 };
    renderApp();

    fireEvent.click(await screen.findByRole("button", { name: "Run" }));

    await waitFor(() => {
      const runs = call.mock.calls.filter(([method]) => method === "query.run").map(([, params]) => (params as { sql: string }).sql);
      expect(runs).toEqual([first, second]);
    });
  });

  it("runs current SQL and renders returned rows", async () => {
    renderApp();

    await connectToDatabase();

    fireEvent.click(screen.getByRole("button", { name: "Run" }));

    await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", {
      connectionId: "conn-1",
      sql: "SELECT 1",
      limit: 1000,
    }, expect.any(AbortSignal)));
    expect(await screen.findByText("42")).toBeTruthy();
    expect(screen.getByText("1 of 1 rows")).toBeTruthy();
  });

  it("persists only editor SQL when the backend response has untrusted fields", async () => {
    renderApp();
    await connectToDatabase();

    fireEvent.click(screen.getByRole("button", { name: "Run" }));

    await waitFor(() => {
      expect(JSON.parse(localStorage.getItem("omni-sql:history") ?? "null")).toEqual([
        expect.objectContaining({ sql: "SELECT 1", ok: true, executedAt: expect.any(String) }),
      ]);
    });
  });

  it("cancels active query from toolbar", async () => {
    blockQueryRun = true;
    renderApp();

    await connectToDatabase();
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    expect(await screen.findByTestId("query-running-indicator")).toBeTruthy();
    expect(screen.queryByText("No results")).toBeNull();
    const cancel = await screen.findByRole("button", { name: "Cancel" });

    fireEvent.click(cancel);
    fireEvent.click(cancel);

    await waitFor(() => expect(call).toHaveBeenCalledWith("query.cancel", { connectionId: "conn-1" }));
    expect(call.mock.calls.filter(([method]) => method === "query.cancel")).toHaveLength(1);
    expect(rejectBlockedQueryRun).toBeTruthy();
  });

  it("notifies on the desktop when a long query fails, but not for a quick one", async () => {
    let now = 1_000_000;
    const clock = vi.spyOn(Date, "now").mockImplementation(() => now);
    try {
      renderApp();
      await connectToDatabase();
      fireEvent.click(screen.getByRole("button", { name: "Run" }));
      expect(await screen.findByText("42")).toBeTruthy();
      expect(notifyDesktop).not.toHaveBeenCalled();

      blockQueryRun = true;
      fireEvent.click(screen.getByRole("button", { name: "Run" }));
      expect(await screen.findByTestId("query-running-indicator")).toBeTruthy();
      await waitFor(() => expect(rejectBlockedQueryRun).toBeTruthy());
      now += 11_000;
      await act(async () => { rejectBlockedQueryRun!(new Error("statement timeout")); });

      await waitFor(() => expect(notifyDesktop).toHaveBeenCalledWith({ title: "Query failed", body: expect.stringContaining("Local Postgres") }));
    } finally { clock.mockRestore(); }
  });

  it("restores a persisted connection from the listed connections", async () => {
    seedSession("SELECT 1", 1000, "conn-1");
    renderApp();

    expect((await screen.findAllByText("Local Postgres")).length).toBeGreaterThan(0);
    await waitFor(() => expect(call).toHaveBeenCalledWith("connection.status", { connectionId: "conn-1" }));
  });

  it("runs selected current statement without other statements", async () => {
    seedSession("SELECT 1;\nSELECT 2");
    editorMockState.selection = { sql: "SELECT 1", start: 0 };
    renderApp();
    await connectToDatabase();

    fireEvent.click(screen.getByRole("button", { name: "Run" }));

    await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", {
      connectionId: "conn-1",
      sql: "SELECT 1",
      limit: 1000,
    }, expect.any(AbortSignal)));
  });

  it("runs all statements when editor requests it", async () => {
    seedSession("SELECT 1;\nSELECT 2");
    renderApp();
    await connectToDatabase();

    fireEvent.click(screen.getByRole("button", { name: "Editor run all" }));

    await waitFor(() => {
      const runs = call.mock.calls.filter(([method]) => method === "query.run");
      expect(runs).toHaveLength(2);
      expect(runs[0]).toEqual(["query.run", {
        connectionId: "conn-1",
        sql: "SELECT 1",
        limit: 1000,
      }, expect.any(AbortSignal)]);
      expect(runs[1]).toEqual(["query.run", {
        connectionId: "conn-1",
        sql: "SELECT 2",
        limit: 1000,
      }, expect.any(AbortSignal)]);
    });
  });

  it("runs adjacent inserts as separate statements", async () => {
    seedSession("INSERT INTO SCHEMA.DOCUMENTO (ID_VERSAO, NM_DOCUMENTO) VALUES (1, 'TESTE_1.pdf');INSERT INTO SCHEMA.DOCUMENTO (ID_VERSAO, NM_DOCUMENTO) VALUES (1, 'TESTE_2.pdf')");
    renderApp();
    await connectToDatabase();

    fireEvent.click(screen.getByRole("button", { name: "Editor run all" }));

    await waitFor(() => {
      const runs = call.mock.calls.filter(([method]) => method === "query.run");
      expect(runs.map(([, params]) => params)).toEqual([
        {
          connectionId: "conn-1",
          sql: "INSERT INTO SCHEMA.DOCUMENTO (ID_VERSAO, NM_DOCUMENTO) VALUES (1, 'TESTE_1.pdf')",
          limit: 1000,
        },
        {
          connectionId: "conn-1",
          sql: "INSERT INTO SCHEMA.DOCUMENTO (ID_VERSAO, NM_DOCUMENTO) VALUES (1, 'TESTE_2.pdf')",
          limit: 1000,
        },
      ]);
    });
  });

  it("collects variables before running and substitutes submitted values", async () => {
    seedSession("SELECT * FROM users WHERE id = :id");
    renderApp();
    await connectToDatabase();

    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    const dialog = await screen.findByRole("dialog");
    fireEvent.change(within(dialog).getByPlaceholderText("Value for :id"), { target: { value: "42" } });
    const submit = within(dialog).getByText("Run", { selector: "button" });
    await waitFor(() => expect((submit as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(submit);

    await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", {
      connectionId: "conn-1",
      sql: "SELECT * FROM users WHERE id = '42'",
      limit: 1000,
    }, expect.any(AbortSignal)));
  });

  it("sends configured query limit", async () => {
    renderApp();
    await connectToDatabase();

    fireEvent.change(screen.getByRole("combobox", { name: "Row limit" }), { target: { value: "500" } });
    fireEvent.click(screen.getByRole("button", { name: "Run" }));

    await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", {
      connectionId: "conn-1",
      sql: "SELECT 1",
      limit: 500,
    }, expect.any(AbortSignal)));
  });

  it("shows execution errors in result messages", async () => {
    runError = Object.assign(new Error("query failed"), { code: -32000 });
    renderApp();

    await connectToDatabase();
    fireEvent.click(screen.getByRole("button", { name: "Run" }));

    expect(await screen.findByText("query failed")).toBeTruthy();
    expect(call).toHaveBeenCalledWith("query.run", {
      connectionId: "conn-1",
      sql: "SELECT 1",
      limit: 1000,
    }, expect.any(AbortSignal));
    await waitFor(() => expect(call).toHaveBeenCalledWith("query.diagnose", {
      connectionId: "conn-1",
      sql: "SELECT 1",
    }));
    expect(await screen.findByText("syntax error")).toBeTruthy();

    await waitFor(() => {
      const session = JSON.parse(localStorage.getItem("omni-sql:session") ?? "null") as { tabs: Array<{ latestSqlExecutionError?: unknown }> };
      expect(session.tabs[0]?.latestSqlExecutionError).toEqual({
        message: "query failed",
        code: "-32000",
        position: { start: 0, end: 1 },
      });
    });

    runError = null;
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    await screen.findByText("42");
    await waitFor(() => {
      const session = JSON.parse(localStorage.getItem("omni-sql:session") ?? "null") as { tabs: Array<{ latestSqlExecutionError?: unknown }> };
      expect(session.tabs[0]?.latestSqlExecutionError).toBeNull();
    });
  });

  it("bounds persisted Unicode execution errors by UTF-8 byte length", async () => {
    runError = new Error("🚀".repeat(MCP_MAX_ERROR_MESSAGE_BYTES));
    renderApp();

    await connectToDatabase();
    fireEvent.click(screen.getByRole("button", { name: "Run" }));

    await waitFor(() => {
      const session = JSON.parse(localStorage.getItem("omni-sql:session") ?? "null") as {
        tabs: Array<{ latestSqlExecutionError?: { message?: string } }>;
      };
      const message = session.tabs[0]?.latestSqlExecutionError?.message;
      expect(message).toBeDefined();
      expect(new TextEncoder().encode(message).byteLength).toBeLessThanOrEqual(MCP_MAX_ERROR_MESSAGE_BYTES);
      expect(message?.includes("\uFFFD")).toBe(false);
    });
  });
});

  it("confirms metadata refresh in an application dialog", async () => {
    renderApp();
    await connectToDatabase();

    fireEvent.click(screen.getByRole("button", { name: "Refresh metadata" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText("Do you want to force refresh this connection's metadata?")).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith("metadata.introspect", { connectionId: "conn-1" });

    fireEvent.click(within(dialog).getByText("Refresh", { selector: "button" }));
    await waitFor(() => expect(call).toHaveBeenCalledWith("metadata.introspect", { connectionId: "conn-1" }));
  });

  it("creates a connection folder from Manage connections and reloads folders", async () => {
    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: /^Switch connection/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Manage connections…" }));
    // In jsdom, Fluent's focus manager leaves any dialog opened from a menu or popover aria-hidden
    // (Settings from the app menu behaves the same), so look inside it with hidden elements included.
    const manage = await screen.findByRole("dialog", { name: "Manage connections", hidden: true });
    fireEvent.click(await within(manage).findByRole("button", { name: "New folder", hidden: true }));
    fireEvent.change(await within(manage).findByPlaceholderText("Folder name"), { target: { value: "Reporting" } });
    fireEvent.click(within(manage).getByRole("button", { name: "Create folder", hidden: true }));
    await waitFor(() => expect(call).toHaveBeenCalledWith("connectionGroup.create", { name: "Reporting" }));
    await waitFor(() => expect(call.mock.calls.filter(([method]) => method === "connectionGroup.list").length).toBeGreaterThan(1));
  });

  it("introspects and loads metadata for the first saved connection", async () => {
    const defaultImplementation = call.getMockImplementation();
    let saved = false;
    let synced = false;
    let finishRefresh!: () => void;
    const pendingRefresh = new Promise<void>((resolve) => { finishRefresh = resolve; });
    call.mockImplementation(async (method, params, signal) => {
      if (method === "connection.list") {
        return { configs: saved
          ? [{ id: "conn-new", label: "First database", dialect: "postgres", endpoint: "localhost:5432/postgres", user: "postgres", lastSyncedAt: synced ? Date.now() : undefined }]
          : [] };
      }
      if (method === "metadata.introspect") {
        await pendingRefresh;
        synced = true;
        return {};
      }
      if (method === "connection.add") {
        saved = true;
        return { ok: true, connectionId: "conn-new" };
      }
      return defaultImplementation?.(method, params, signal);
    });

    renderApp();
    fireEvent.click((await screen.findAllByRole("button", { name: "New connection" })).at(-1)!);
    fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "First database" } });
    fireEvent.change(screen.getByPlaceholderText("e.g. 127.0.0.1"), { target: { value: "localhost" } });
    fireEvent.change(screen.getByRole("textbox", { name: "User" }), { target: { value: "postgres" } });
    fireEvent.click(screen.getByRole("button", { name: "Save connection" }));

    await waitFor(() => expect(call).toHaveBeenCalledWith("metadata.introspect", { connectionId: "conn-new" }));
    await waitFor(() => expect(screen.getByRole("button", { name: "Refresh metadata" }).getAttribute("aria-busy")).toBe("true"));
    expect((screen.getByRole("button", { name: "Refresh metadata" }) as HTMLButtonElement).disabled).toBe(true);
    await act(async () => { finishRefresh(); });
    await waitFor(() => expect(screen.getByRole("button", { name: "Refresh metadata" }).getAttribute("aria-description")).toContain("Metadata updated today"));
    expect(screen.getByRole("button", { name: "Refresh metadata" }).getAttribute("aria-busy")).toBe("false");
    await waitFor(() => expect(call).toHaveBeenCalledWith("metadata.listRelations", { connectionId: "conn-new", includeColumns: true }));
    expect(call).toHaveBeenCalledWith("metadata.listFunctions", { connectionId: "conn-new" });
  });

  it("writes Save As and opens selected SQL files in new tabs", async () => {
    vi.mocked(saveSqlFile).mockResolvedValue("/tmp/report.sql");
    vi.mocked(openSqlFile).mockResolvedValue({ path: "/tmp/import.sql", contents: "SELECT imported" });
    renderApp();

    fireEvent.click(screen.getByRole("button", { name: "Save Tab" }));
    await waitFor(() => expect(saveSqlFile).toHaveBeenCalledWith(expect.stringMatching(/\.sql$/u), "SELECT 1"));
    expect(await screen.findByText("report")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Open saved tab" }));
    await waitFor(() => expect(openSqlFile).toHaveBeenCalledTimes(1));
    expect(await screen.findByText("import")).toBeTruthy();
  });

describe("App update event listener", () => {
  it("synchronizes the native menu language and routes its actions", async () => {
    let nativeMenuAction: ((event: { payload: string }) => void) | null = null;
    vi.mocked(listen).mockImplementation(async (event, listener) => {
      if (event === "native-menu-action") nativeMenuAction = listener as unknown as (event: { payload: string }) => void;
      return () => undefined;
    });

    renderApp();
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("set_native_menu_language", { language: "en" }));
    await waitFor(() => expect(nativeMenuAction).not.toBeNull());

    act(() => nativeMenuAction!({ payload: "show-history" }));
    expect(screen.getByRole("button", { name: "Close history" })).toBeTruthy();
  });

  it("keeps an analytical source import error visible in the dialog", async () => {
    seedSession("SELECT id FROM customers", 1000, "conn-1");
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === "analysis_import_source") throw new Error("Source query failed");
      return undefined;
    });
    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Run" }));
    await screen.findByText("42");
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Send to Analyze locally" }));
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Analyze locally", hidden: true }));
    expect(await screen.findByText("Source query failed")).toBeTruthy();
    expect(dialog.isConnected).toBe(true);
  });

  it("reports an event-triggered update check as up to date", async () => {
    let checkForUpdates: (() => Promise<void>) | null = null;
    vi.mocked(listen).mockImplementation(async (event, listener) => {
      if (event === "check-for-updates") checkForUpdates = listener as unknown as () => Promise<void>;
      return () => undefined;
    });

    renderApp();
    await waitFor(() => expect(checkForUpdates).not.toBeNull());

    await act(async () => {
      await checkForUpdates!();
    });

    expect(await screen.findByText("Omni SQL is up to date.")).toBeTruthy();
    expect(call).toHaveBeenCalledWith("update.check", { currentVersion: "0.1.0", channel: "stable" });
  });

  it("reports an event-triggered update check failure", async () => {
    let checkForUpdates: (() => Promise<void>) | null = null;
    vi.mocked(listen).mockImplementation(async (event, listener) => {
      if (event === "check-for-updates") checkForUpdates = listener as unknown as () => Promise<void>;
      return () => undefined;
    });

    renderApp();
    await waitFor(() => expect(checkForUpdates).not.toBeNull());
    vi.mocked(getVersion).mockRejectedValueOnce(new Error("version unavailable"));

    await act(async () => {
      await checkForUpdates!();
    });

    expect(await screen.findByText("Could not check for updates: version unavailable")).toBeTruthy();
  });

  it("downloads and installs an available update on Windows", async () => {
    updateCheckResult = {
      available: true,
      version: "v0.2.10",
      releaseUrl: "https://github.com/cccadet/omni-sql/releases/tag/v0.2.10",
    };
    vi.stubGlobal("navigator", { ...window.navigator, userAgent: "Windows" });
    vi.stubGlobal("confirm", vi.fn(() => true));
    const download = vi.fn(async (onEvent: (event: unknown) => void) => {
      onEvent({ event: "Started", data: { contentLength: 100 } });
      onEvent({ event: "Progress", data: { chunkLength: 42 } });
      onEvent({ event: "Finished" });
    });
    const install = vi.fn(async () => undefined);
    vi.mocked(check).mockResolvedValue({ download, install } as never);

    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Update v0.2.10 available" }));

    await waitFor(() => expect(check).toHaveBeenCalledWith({ timeout: 30_000 }));
    await waitFor(() => expect(install).toHaveBeenCalledTimes(1));
    expect(download).toHaveBeenCalledTimes(1);
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("prepare_update_install");
    const prepareIndex = vi.mocked(invoke).mock.calls.findIndex(([command]) => command === "prepare_update_install");
    expect(vi.mocked(invoke).mock.invocationCallOrder[prepareIndex] ?? Infinity).toBeLessThan(install.mock.invocationCallOrder[0] ?? -1);
    expect(screen.getByText("Installing update…")).toBeTruthy();
  });

  it("installs through the beta channel command when beta updates are enabled", async () => {
    localStorage.setItem("omni-sql:updateChannel", "beta");
    updateCheckResult = { available: true, version: "v0.27.0-beta.1" };
    vi.stubGlobal("navigator", { ...window.navigator, userAgent: "Windows" });
    vi.stubGlobal("confirm", vi.fn(() => true));
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command !== "install_beta_update") return undefined;
      const channel = (args as { onEvent: { onmessage: (event: unknown) => void } }).onEvent;
      channel.onmessage({ event: "Started", data: { contentLength: 100 } });
      channel.onmessage({ event: "Progress", data: { chunkLength: 100 } });
      channel.onmessage({ event: "Finished" });
      return "0.27.0-beta.1";
    });

    renderApp();
    await waitFor(() => expect(call).toHaveBeenCalledWith("update.check", { currentVersion: "0.1.0", channel: "beta" }));
    fireEvent.click(await screen.findByRole("button", { name: "Update v0.27.0-beta.1 available" }));

    await waitFor(() => expect(vi.mocked(invoke)).toHaveBeenCalledWith("install_beta_update", expect.anything()));
    expect(check).not.toHaveBeenCalled();
    expect(screen.getByText("Installing update…")).toBeTruthy();
  });

  it("opens the release page instead of installing over a portable Windows copy", async () => {
    updateCheckResult = {
      available: true,
      version: "v0.2.10",
      releaseUrl: "https://github.com/cccadet/omni-sql/releases/tag/v0.2.10",
    };
    vi.stubGlobal("navigator", { ...window.navigator, userAgent: "Windows" });
    vi.stubGlobal("confirm", vi.fn(() => true));
    vi.mocked(invoke).mockImplementation(async (command) => command === "is_portable_install" ? true : undefined);

    renderApp();
    await waitFor(() => expect(vi.mocked(invoke)).toHaveBeenCalledWith("is_portable_install"));
    fireEvent.click(await screen.findByRole("button", { name: "Update v0.2.10 available" }));

    await waitFor(() => expect(openUrl).toHaveBeenCalledWith("https://github.com/cccadet/omni-sql/releases/tag/v0.2.10"));
    expect(window.confirm).toHaveBeenCalledWith("Version v0.2.10 is available. Open GitHub Releases?");
    expect(check).not.toHaveBeenCalled();
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("prepare_update_install");
  });

  it("keeps the update available when installation is declined", async () => {
    updateCheckResult = { available: true, version: "v0.2.10" };
    vi.stubGlobal("navigator", { ...window.navigator, userAgent: "Windows" });
    vi.stubGlobal("confirm", vi.fn(() => false));

    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Update v0.2.10 available" }));

    expect(window.confirm).toHaveBeenCalled();
    expect(check).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Update v0.2.10 available" })).toBeTruthy();
  });

  it("shows download progress and caps it at 100 percent", async () => {
    updateCheckResult = { available: true, version: "v0.2.10" };
    vi.stubGlobal("navigator", { ...window.navigator, userAgent: "Windows" });
    vi.stubGlobal("confirm", vi.fn(() => true));
    let onProgress: ((event: unknown) => void) | undefined;
    vi.mocked(check).mockResolvedValue({
      download: vi.fn(async (callback: (event: unknown) => void) => {
        onProgress = callback;
        await new Promise<void>(() => undefined);
      }),
    } as never);

    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Update v0.2.10 available" }));
    await waitFor(() => expect(onProgress).toBeDefined());

    act(() => onProgress!({ event: "Started", data: { contentLength: 100 } }));
    act(() => onProgress!({ event: "Progress", data: { chunkLength: 150 } }));
    expect(screen.getByText("Downloading update… 100%")).toBeTruthy();
  });

  it("reports that the app became current when the signed update is no longer available", async () => {
    updateCheckResult = { available: true, version: "v0.2.10" };
    vi.stubGlobal("navigator", { ...window.navigator, userAgent: "Windows" });
    vi.stubGlobal("confirm", vi.fn(() => true));
    vi.mocked(check).mockResolvedValue(null);

    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Update v0.2.10 available" }));

    expect(await screen.findByText("Omni SQL is up to date.")).toBeTruthy();
  });

  it("shows a signed update installation failure", async () => {
    updateCheckResult = { available: true, version: "v0.2.10" };
    vi.stubGlobal("navigator", { ...window.navigator, userAgent: "Windows" });
    vi.stubGlobal("confirm", vi.fn(() => true));
    vi.mocked(check).mockRejectedValue(new Error("signature rejected"));

    renderApp();
    fireEvent.click(await screen.findByRole("button", { name: "Update v0.2.10 available" }));

    expect(await screen.findByText("Could not install the update: signature rejected")).toBeTruthy();
  });
});


it("MCP execution shows connection and SQL and requires approval before the execution RPC", async () => {
  seedSession("SELECT original", 1000, "conn-1");
  // Writes reach the approval dialog only on connections with read and write MCP access.
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "conn-1", label: "Local Postgres", dialect: "postgres", endpoint: "localhost", user: "user", options: { mcpAccess: "write" } }] })
    : defaultCall(method, params, signal));
  const bridges: McpUiBridge[] = [];
  const start = vi.spyOn(McpUiBridge.prototype, "start").mockImplementation(function (this: McpUiBridge) { bridges.push(this); });
  try {
    renderApp();
    await waitFor(async () => expect(await bridges.at(-1)!.handleRequest({ id: "context", tool: "getActiveConnectionContext", args: {}, expiresAt: Date.now() + 60_000 })).toMatchObject({ connectionId: "conn-1" }));
    let pending!: Promise<unknown>;
    await act(async () => {
      pending = bridges.at(-1)!.handleRequest({ id: "mcp-execute", tool: "executeSql", args: { sql: "DELETE FROM users", limit: 25 }, expiresAt: Date.now() + 60_000 });
    });
    const dialog = await screen.findByRole("dialog", { name: "Approve SQL execution" });
    expect(within(dialog).getByText(/Local Postgres/)).toBeTruthy();
    expect(within(dialog).getByText("DELETE FROM users")).toBeTruthy();
    // A user away from the window must still learn that an approval is waiting before it expires.
    expect(notifyDesktop).toHaveBeenCalledWith({ title: "Approve SQL execution", body: expect.stringContaining("Local Postgres") });
    expect(call.mock.calls.some(([method]) => method === "mcp.ui.execute")).toBe(false);
    const run = await within(dialog).findByRole("button", { name: "Run" });
    await act(async () => { fireEvent.click(run); await pending; });
    expect(call).toHaveBeenCalledWith("mcp.ui.execute", expect.objectContaining({ id: "mcp-execute", connectionId: "conn-1" }));
    expect((screen.getByLabelText("SQL editor") as HTMLTextAreaElement).value).toBe("SELECT original");
  } finally { start.mockRestore(); }
});

it("MCP execution preselects the suggested connection, warns about production and runs on the user's pick", async () => {
  seedSession("SELECT original", 1000, "conn-1");
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [
      { id: "conn-1", label: "Orders dev", dialect: "postgres", endpoint: "localhost", user: "user", options: { mcpAccess: "write", environment: "development" } },
      { id: "conn-2", label: "Orders prod", dialect: "postgres", endpoint: "prod", user: "user", options: { mcpAccess: "write", environment: "production" } },
      { id: "conn-3", label: "HR", dialect: "postgres", endpoint: "hr", user: "user", options: { mcpAccess: "off" } },
    ] })
    : defaultCall(method, params, signal));
  const bridges: McpUiBridge[] = [];
  const start = vi.spyOn(McpUiBridge.prototype, "start").mockImplementation(function (this: McpUiBridge) { bridges.push(this); });
  try {
    renderApp();
    await waitFor(async () => expect(await bridges.at(-1)!.handleRequest({ id: "list", tool: "listConnections", args: {}, expiresAt: Date.now() + 60_000 })).toEqual({
      activeConnectionId: "conn-1",
      connections: [
        { connectionId: "conn-1", label: "Orders dev", dialect: "postgres", mcpAccess: "write", environment: { id: "development", name: "Development" } },
        { connectionId: "conn-2", label: "Orders prod", dialect: "postgres", mcpAccess: "write", environment: { id: "production", name: "Production" } },
      ],
    }));
    let pending!: Promise<unknown>;
    await act(async () => {
      pending = bridges.at(-1)!.handleRequest({ id: "mcp-execute", tool: "executeSql", args: { connectionId: "conn-2", sql: "UPDATE orders SET status = 'x'" }, expiresAt: Date.now() + 60_000 });
    });
    const dialog = await screen.findByRole("dialog", { name: "Approve SQL execution" });
    const picker = within(dialog).getByLabelText("Run on connection") as HTMLSelectElement;
    expect(picker.value).toBe("conn-2");
    expect([...picker.options].map((option) => option.value)).toEqual(["conn-1", "conn-2"]);
    expect(within(dialog).getByText("Connection suggested by the MCP client.")).toBeTruthy();
    expect(within(dialog).getByText("This is not the active connection.")).toBeTruthy();
    expect(within(dialog).getByText(/Production environment/)).toBeTruthy();
    // Focus the picker like a user would: changing it while focus is outside the
    // modal lets Tabster deactivate the modalizer and aria-hide the dialog.
    act(() => picker.focus());
    fireEvent.change(picker, { target: { value: "conn-1" } });
    await waitFor(() => expect(screen.queryByText(/Production environment/)).toBeNull());
    const run = await within(await screen.findByRole("dialog", { name: "Approve SQL execution" })).findByRole("button", { name: "Run" });
    await act(async () => { fireEvent.click(run); await pending; });
    expect(call).toHaveBeenCalledWith("mcp.ui.execute", expect.objectContaining({ id: "mcp-execute", connectionId: "conn-1" }));
  } finally { start.mockRestore(); }
});

it("keeps MongoDB native/SQL text per tab and falls back to DuckDB for unsupported SQL", async () => {
  const native = '{"collection":"items","operation":"find","filter":{"name":"a;b"}}';
  seedSession(native, 100, "mongo-1");
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : defaultCall(method, params, signal));
  vi.mocked(invoke).mockImplementation(async (command) => command === "analysis_query_mongo"
    ? { columns: [{ name: "n", dataType: "BIGINT", nullable: false }], rows: [[1]], rowsMoreAvailable: false } : undefined);
  renderApp();
  const tag = await screen.findByRole("radio", { name: "SQL" });
  expect(tag.getAttribute("aria-checked")).toBe("false");
  fireEvent.click(screen.getByRole("button", { name: "Run" }));
  await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", expect.objectContaining({ connectionId: "mongo-1", sql: native }), expect.any(AbortSignal)));
  await waitFor(() => expect((tag as HTMLInputElement).disabled).toBe(false));
  fireEvent.click(tag);
  expect(tag.getAttribute("aria-checked")).toBe("true");

  expect((screen.getByRole("textbox", { name: "SQL editor" }) as HTMLTextAreaElement).value).toEqual("SELECT 1");
  fireEvent.click(screen.getByRole("button", { name: "Run" }));
  await waitFor(() => expect(vi.mocked(invoke)).toHaveBeenCalledWith("analysis_query_mongo", { request: expect.objectContaining({ connectionId: "mongo-1", sql: "SELECT 1", limit: 100, explain: false }) }));
  expect(call.mock.calls.filter(([method]) => method === "query.run")).toHaveLength(1);
  await waitFor(() => expect((tag as HTMLInputElement).disabled).toBe(false));
  fireEvent.click(screen.getByRole("radio", { name: "Mongo JSON" }));
  expect((screen.getByRole("textbox", { name: "SQL editor" }) as HTMLTextAreaElement).value).toEqual(native);
  fireEvent.click(tag);
  expect((screen.getByRole("textbox", { name: "SQL editor" }) as HTMLTextAreaElement).value).toEqual("SELECT 1");
  fireEvent.click(screen.getByRole("button", { name: "New tab" }));
  await waitFor(() => expect(tag.getAttribute("aria-checked")).toBe("false"));
  expect((screen.getByRole("textbox", { name: "SQL editor" }) as HTMLTextAreaElement).value).toEqual(expect.stringContaining('"operation": "find"'));
  fireEvent.click(screen.getByRole("tab", { name: /Query 1/ }));
  expect(tag.getAttribute("aria-checked")).toBe("true");
});

it("runs S3 DuckLake queries with only the referenced catalog table", async () => {
  seedSession('SELECT * FROM "replicacao-totvs"."srespuni__pat_proced" LIMIT 1000', 1000, "s3-1");
  const catalog = { kind: "sqlite" as const, path: "/tmp/lake.sqlite" };
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "s3-1", label: "Lake", dialect: "s3", endpoint: "s3://replicacao-totvs", user: "", options: { region: "us-east-1" } }] })
    : method === "connection.s3Credentials"
      ? Promise.resolve({ accessKeyId: "", ducklakeMappings: [{ prefix: "s3://replicacao-totvs/lake", catalog }] })
      : defaultCall(method, params, signal));
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "analysis_list_s3") return { objects: ["s3://replicacao-totvs/lake/ducklake-1.parquet"], truncated: false };
    if (command === "analysis_list_ducklake") {
      return ["pat_proced", "other_a", "other_b"].map((name) => ({ schema: "srespuni", name, uri: "s3://replicacao-totvs/lake" }));
    }
    if (command === "analysis_list_datasets") return [];
    if (command === "analysis_query_s3_catalog") return { columns: [{ name: "n", dataType: "BIGINT", nullable: false }], rows: [[1]], rowsMoreAvailable: false };
    return undefined;
  });
  renderApp();
  fireEvent.click(await screen.findByRole("button", { name: "Run" }));

  await waitFor(() => expect(vi.mocked(invoke)).toHaveBeenCalledWith("analysis_query_s3_catalog", { request: expect.objectContaining({
    sources: [expect.objectContaining({ schema: "replicacao-totvs", name: "srespuni__pat_proced", format: "ducklake", catalog })],
  }) }));
});

it("warns when the S3 listing was truncated so tables may be missing", async () => {
  seedSession("SELECT 1", 1000, "s3-1");
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "s3-1", label: "Lake", dialect: "s3", endpoint: "s3://lakehouse", user: "", options: { region: "us-east-1" } }] })
    : method === "connection.s3Credentials" ? Promise.resolve({ accessKeyId: "" })
      : defaultCall(method, params, signal));
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "analysis_list_s3") return { objects: ["s3://lakehouse/materialized/vw_fato_custo/_delta_log/00000000000000000000.json"], truncated: true };
    if (command === "analysis_list_datasets") return [];
    return undefined;
  });
  renderApp();

  expect(await screen.findByText(/S3 listing hit its size limit/)).toBeTruthy();
});

it.each([false, true])("resolves MongoDB CTE completion from SQL mode or /mongo (command=%s)", async (command) => {
  const sql = "WITH x AS (SELECT name FROM items) SELECT x.";
  seedSession(command ? `/mongo\n${sql}` : sql, 100, "mongo-1");
  if (!command) {
    const session = JSON.parse(localStorage.getItem("omni-sql:session")!);
    session.tabs[0].mongoSqlMode = true;
    localStorage.setItem("omni-sql:session", JSON.stringify(session));
  }
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : method === "completion.get" ? Promise.resolve({ suggestions: [{ label: "name", kind: "column", relevance: 100 }] })
    : defaultCall(method, params, signal));
  renderApp();
  await screen.findByRole("radio", { name: "SQL" });
  const button = screen.getByRole("button", { name: "Editor autocomplete" });
  fireEvent.click(button);
  await waitFor(() => expect(button.textContent).toBe("name"));
  expect(call).toHaveBeenCalledWith("completion.get", { connectionId: "mongo-1", sql, cursor: sql.length }, undefined);
});

it("splits native MongoDB commands on `;` for run current and run all", async () => {
  const first = '{"collection":"a","operation":"find","filter":{"n":"x;y"}}';
  const second = '{"collection":"b","operation":"find"}';
  seedSession(`${first};\n\n${second};`, 100, "mongo-1");
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : defaultCall(method, params, signal));
  editorMockState.selection = { sql: second, start: first.length + 3 };
  try {
    renderApp();
    const runCurrent = await screen.findByRole("button", { name: "Editor run current" });
    fireEvent.click(runCurrent);
    await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", expect.objectContaining({ connectionId: "mongo-1", sql: second }), expect.any(AbortSignal)));
    await waitFor(() => expect(screen.queryByText("Running…")).toBeNull());
    call.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Editor run all" }));
    await waitFor(() => expect(call.mock.calls.filter(([method]) => method === "query.run").map(([, params]) => (params as { sql: string }).sql)).toEqual([first, second]));
  } finally { editorMockState.selection = null; }
});

it.each(["Editor run current", "Editor run all"])("does not send an empty native MongoDB command with %s", async (action) => {
  seedSession(" ;\n ; ", 100, "mongo-1");
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : defaultCall(method, params, signal));
  renderApp();
  await screen.findByRole("radio", { name: "SQL" });
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: action })); });
  expect(call.mock.calls.some(([method]) => method === "query.run")).toBe(false);
  expect(screen.queryByText(/Extended JSON/)).toBeNull();
});

it("runs each statement separately in MongoDB SQL mode with Run all", async () => {
  const sql = "SELECT 1;\nSELECT 2";
  seedSession(sql, 100, "mongo-1");
  const session = JSON.parse(localStorage.getItem("omni-sql:session")!);
  session.tabs[0].mongoSqlMode = true;
  localStorage.setItem("omni-sql:session", JSON.stringify(session));
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : defaultCall(method, params, signal));
  vi.mocked(invoke).mockImplementation(async (command) => command === "analysis_query_mongo"
    ? { columns: [{ name: "n", dataType: "BIGINT", nullable: false }], rows: [[2]], rowsMoreAvailable: false } : undefined);
  renderApp();
  await screen.findByRole("radio", { name: "SQL" });
  fireEvent.click(screen.getByRole("button", { name: "Editor run all" }));
  await waitFor(() => expect(call.mock.calls.filter(([method]) => method === "query.mongoSqlPlan").map(([, params]) => (params as { sql: string }).sql)).toEqual(["SELECT 1", "SELECT 2"]));
});

it("runs a Mongo SQL WHERE through the native driver without changing the editor", async () => {
  const sql = "SELECT * FROM base_laudos.padronizacao WHERE id_guia = '52712827'";
  seedSession(sql, 100, "mongo-1");
  const session = JSON.parse(localStorage.getItem("omni-sql:session")!);
  session.tabs[0].mongoSqlMode = true;
  localStorage.setItem("omni-sql:session", JSON.stringify(session));
  const native = JSON.stringify({ database: "base_laudos", collection: "padronizacao", operation: "find", filter: { id_guia: { $eq: "52712827" } } });
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/base_laudos", user: "" }] })
    : method === "query.mongoSqlPlan" ? Promise.resolve({ query: native }) : defaultCall(method, params, signal));
  renderApp();
  await screen.findByRole("radio", { name: "SQL" });
  const editor = screen.getByRole("textbox", { name: "SQL editor" });
  fireEvent.click(screen.getByRole("button", { name: "Run" }));
  await waitFor(() => expect(call).toHaveBeenCalledWith("query.run", { connectionId: "mongo-1", sql: native, limit: 100 }, expect.any(AbortSignal)));
  expect(call).toHaveBeenCalledWith("query.mongoSqlPlan", { connectionId: "mongo-1", sql }, expect.any(AbortSignal));
  expect((editor as HTMLTextAreaElement).value).toBe(sql);
  expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "analysis_query_mongo")).toBe(false);
});

it.each(["Editor run current", "Editor run all", "Convert SQL to MongoDB"])("converts /mongo with %s without executing", async (action) => {
  const sql = "SELECT status, COUNT(*) AS total FROM test.items GROUP BY status";
  const native = JSON.stringify({ database: "test", collection: "items", operation: "aggregate", pipeline: [{ $group: { _id: "$status", total: { $sum: 1 } } }] });
  seedSession(`/mongo\n${sql}`, 100, "mongo-1");
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : method === "query.mongoConvert" ? Promise.resolve({ query: native }) : defaultCall(method, params, signal));
  renderApp();
  await screen.findByRole("button", { name: "Convert SQL to MongoDB" });
  fireEvent.click(screen.getByRole("button", { name: action }));
  await waitFor(() => expect((screen.getByLabelText("SQL editor") as HTMLTextAreaElement).value).toBe(native));
  expect(call).toHaveBeenCalledWith("query.mongoConvert", { connectionId: "mongo-1", sql });
  expect(call.mock.calls.some(([method]) => method === "query.run")).toBe(false);
  expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "analysis_query_mongo")).toBe(false);
});

it("preserves unsupported SQL and shows the conversion error", async () => {
  const original = "/mongo\nSELECT * FROM a JOIN b ON a.id = b.id";
  seedSession(original, 100, "mongo-1");
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : method === "query.mongoConvert" ? Promise.reject(new Error("SQL → MongoDB: joins não suportados")) : defaultCall(method, params, signal));
  renderApp();
  fireEvent.click(await screen.findByRole("button", { name: "Convert SQL to MongoDB" }));
  await screen.findByText("SQL → MongoDB: joins não suportados");
  expect((screen.getByLabelText("SQL editor") as HTMLTextAreaElement).value).toBe(original);
  expect(call.mock.calls.some(([method]) => method === "query.run")).toBe(false);
});

it("does not overwrite the editor if the query mode changes during conversion", async () => {
  const original = "/mongo\nSELECT * FROM test.items";
  seedSession(original, 100, "mongo-1");
  let resolveConversion!: (value: { query: string }) => void;
  const pending = new Promise<{ query: string }>((resolve) => { resolveConversion = resolve; });
  const defaultCall = call.getMockImplementation()!;
  call.mockImplementation((method, params, signal) => method === "connection.list"
    ? Promise.resolve({ configs: [{ id: "mongo-1", label: "MongoDB test", dialect: "mongodb", endpoint: "mongodb://localhost/test", user: "" }] })
    : method === "query.mongoConvert" ? pending : defaultCall(method, params, signal));
  renderApp();
  fireEvent.click(await screen.findByRole("button", { name: "Convert SQL to MongoDB" }));
  await waitFor(() => expect(call.mock.calls.some(([method]) => method === "query.mongoConvert")).toBe(true));
  fireEvent.click(screen.getByRole("radio", { name: "SQL" }));
  await act(async () => { resolveConversion({ query: '{"operation":"find","collection":"items"}' }); await pending; });
  expect((screen.getByLabelText("SQL editor") as HTMLTextAreaElement).value).toBe("SELECT 1");
  fireEvent.click(screen.getByRole("radio", { name: "Mongo JSON" }));
  expect((screen.getByLabelText("SQL editor") as HTMLTextAreaElement).value).toBe(original);
});
