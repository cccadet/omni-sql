import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { expect, test, vi } from "vitest";
import type { QueryResult } from "@omni-sql/ts-types";
import { LanguageProvider } from "../i18n";
import { ResultsGrid, serializeCellValue } from "./ResultsGrid";
import { exportCsvFile, openExportedFile, revealExportedFile } from "../lib/file-io";

vi.mock("../lib/file-io", () => ({ exportCsvFile: vi.fn(), openExportedFile: vi.fn(), revealExportedFile: vi.fn() }));

const result: QueryResult = {
  columns: [
    { name: "id", dataType: "integer", nullable: false },
    { name: "payload", dataType: "json", nullable: true },
  ],
  rows: [
    [2, { nested: { label: "needle" }, values: ["x", 2] }],
    [10, { nested: { label: "other" }, values: ["y", 3] }],
  ],
  rowsMoreAvailable: false,
  elapsedMs: 1,
};

const firstPayload = result.rows[0]![1];

test("reports execution progress, completion duration and failure beside the results", () => {
  const { rerender } = render(<LanguageProvider><ResultsGrid running /></LanguageProvider>);
  expect(screen.getAllByRole("status").some((status) => status.textContent?.includes("Running"))).toBe(true);
  rerender(<LanguageProvider><ResultsGrid result={result} /></LanguageProvider>);
  expect(screen.getAllByRole("status").some((status) => status.textContent === "Completed · 1 ms")).toBe(true);
  rerender(<LanguageProvider><ResultsGrid error="Invalid SQL" /></LanguageProvider>);
  expect(screen.getByRole("alert").textContent).toBe("Invalid SQL");
  expect(screen.getAllByRole("status").some((status) => status.textContent?.includes("Completed"))).toBe(false);
});

test("keeps the reason for read-only results accessible from the compact status", () => {
  render(<LanguageProvider><ResultsGrid result={result} editability={{ editable: false, reason: "No primary key", table: null, pkColumns: [], selectStar: false, columns: [] }} /></LanguageProvider>);
  const status = screen.getByRole("status", { name: "Inline editing unavailable: No primary key" });
  expect(status.textContent).toBe("Read-only");
  expect(status.tabIndex).toBe(0);
  const cell = screen.getAllByRole("cell")[0]!;
  expect(document.getElementById(cell.getAttribute("aria-describedby")!)?.textContent).toBe("Cells: use arrow keys to navigate. These results are read-only.");
  expect(screen.queryByText("Pending changes: 0")).toBeNull();
});

test("offers documents only for native Mongo results and preserves BSON, nesting and absent fields", async () => {
  const documents = [
    { _id: { $oid: "507f1f77bcf86cd799439011" }, profile: { city: "São Paulo" }, tags: ["one", { $numberLong: "9223372036854775807" }], price: null },
    { _id: { $oid: "507f1f77bcf86cd799439012" }, amount: { $numberDecimal: "12345678901234567890.123" }, date: { $date: { $numberLong: "0" } } },
  ];
  const mongo = { ...result, documents };
  const { rerender } = render(<LanguageProvider><ResultsGrid result={mongo} /></LanguageProvider>);
  expect(screen.getByRole("button", { name: "Table" }).getAttribute("aria-pressed")).toBe("true");
  fireEvent.click(screen.getByRole("button", { name: "Documents", pressed: false }));
  expect(screen.queryByRole("table")).toBeNull();
  expect(screen.queryByRole("button", { name: "Columns" })).toBeNull();
  expect(screen.queryByText(/Cells: arrow keys/)).toBeNull();
  const articles = screen.getAllByRole("article");
  expect(within(articles[0]!).getByText('"price"')).toBeTruthy();
  expect(within(articles[0]!).getByText("null", { selector: ".omni-document-value" })).toBeTruthy();
  expect(within(articles[1]!).queryByText('"price"')).toBeNull();
  expect(screen.getByText('"507f1f77bcf86cd799439011"')).toBeTruthy();
  expect(screen.getAllByText("ObjectId")).toHaveLength(2);
  expect(screen.getByText('"12345678901234567890.123"')).toBeTruthy();
  expect(screen.getByText('"1970-01-01T00:00:00.000Z"')).toBeTruthy();
  expect(screen.queryByText('"São Paulo"')).toBeNull();
  fireEvent.click(screen.getByText("profile"));
  await screen.findByText('"São Paulo"');
  fireEvent.click(screen.getByText("tags"));
  await screen.findByText('"9223372036854775807"');
  fireEvent.click(screen.getByText("tags"));
  await waitFor(() => expect(screen.queryByText('"9223372036854775807"')).toBeNull());
  fireEvent.click(screen.getByRole("button", { name: "Table" }));
  expect(screen.getByRole("table")).toBeTruthy();
  rerender(<LanguageProvider><ResultsGrid result={result} /></LanguageProvider>);
  expect(screen.queryByRole("group", { name: "Result view" })).toBeNull();
});

test("documents share grid filtering, sorting and pagination and keep the selected view on new results", () => {
  const documents = Array.from({ length: 101 }, (_, index) => ({ id: index, label: `item-${index}` }));
  const mongo = { ...result, rows: documents.map(({ id, label }) => [id, label]), documents };
  const { rerender } = render(<LanguageProvider><ResultsGrid result={mongo} /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Sort by id" }));
  fireEvent.click(screen.getByRole("button", { name: "Sort by id" }));
  fireEvent.click(screen.getByRole("button", { name: "Documents" }));
  expect(within(screen.getAllByRole("article")[0]!).getByText("Document 101")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Next page" }));
  expect(screen.getAllByRole("article")).toHaveLength(1);
  expect(screen.getByText("Document 1")).toBeTruthy();
  fireEvent.change(screen.getByRole("textbox", { name: "Filter data…" }), { target: { value: "item-50" } });
  expect(screen.getAllByRole("article")).toHaveLength(1);
  expect(screen.getByText("Document 51")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Table" }));
  expect(screen.getAllByRole("row")).toHaveLength(2);
  fireEvent.click(screen.getByRole("button", { name: "Documents" }));
  rerender(<LanguageProvider><ResultsGrid result={{ ...mongo, columns: [...mongo.columns] }} /></LanguageProvider>);
  expect(screen.getByRole("button", { name: "Documents", pressed: true })).toBeTruthy();
  fireEvent.change(screen.getByRole("textbox", { name: "Filter data…" }), { target: { value: "absent-value" } });
  expect(screen.queryByRole("article")).toBeNull();
  expect(screen.getByText("No rows match this filter. Clear or change the filter.")).toBeTruthy();
  rerender(<LanguageProvider><ResultsGrid result={{ ...mongo, rows: [], documents: [] }} /></LanguageProvider>);
  expect(screen.getByText("The query returned no rows. Review its filters and run it again.")).toBeTruthy();
});

test("distinguishes empty queries, unmatched filters, and execution failures", () => {
  const { rerender } = render(<LanguageProvider><ResultsGrid result={{ ...result, rows: [] }} /></LanguageProvider>);
  expect(screen.getByText("The query returned no rows. Review its filters and run it again.")).toBeTruthy();
  rerender(<LanguageProvider><ResultsGrid result={result} /></LanguageProvider>);
  fireEvent.change(screen.getByRole("textbox", { name: "Filter data…" }), { target: { value: "absent-value" } });
  expect(screen.getByText("No rows match this filter. Clear or change the filter.")).toBeTruthy();
  rerender(<LanguageProvider><ResultsGrid error="Synthetic query error" /></LanguageProvider>);
  expect(screen.getByRole("alert").textContent).toBe("Synthetic query error");
  fireEvent.click(screen.getByRole("tab", { name: "Data" }));
  expect(screen.getByText("Execution failed. Check Messages, adjust the statement, and try again.")).toBeTruthy();
});

const renderGrid = () => render(
  <LanguageProvider>
    <ResultsGrid result={result} />
  </LanguageProvider>,
);

test("sorts duplicate column names independently through focusable headers", () => {
  render(<LanguageProvider><ResultsGrid result={{ ...result,
    columns: [result.columns[0]!, result.columns[0]!], rows: [[2, 30], [10, 1]],
  }} /></LanguageProvider>);
  const buttons = screen.getAllByRole("button", { name: "Sort by id" });
  buttons[1]!.focus();
  fireEvent.click(buttons[1]!);
  expect(buttons[1]!.closest("th")?.getAttribute("aria-sort")).toBe("ascending");
  expect(within(screen.getAllByRole("row")[1]!).getByText("10")).toBeTruthy();
  fireEvent.click(buttons[1]!);
  expect(buttons[1]!.closest("th")?.getAttribute("aria-sort")).toBe("descending");
  expect(within(screen.getAllByRole("row")[1]!).getByText("2")).toBeTruthy();
});

test("navigates read-only cells without intercepting filter keys or starting an editor", () => {
  renderGrid();
  const cells = screen.getAllByRole("cell");
  cells[0]!.focus();
  fireEvent.keyDown(cells[0]!, { key: "ArrowRight" });
  expect(document.activeElement).toBe(cells[1]);
  fireEvent.keyDown(cells[1]!, { key: "ArrowDown" });
  expect(document.activeElement).toBe(cells[3]);
  expect(cells[3]!.getAttribute("data-selected")).toBe("true");
  expect(cells[1]!.hasAttribute("data-selected")).toBe(false);
  fireEvent.keyDown(cells[3]!, { key: "Home", ctrlKey: true });
  expect(document.activeElement).toBe(cells[0]);
  fireEvent.keyDown(cells[0]!, { key: "F2" });
  expect(screen.queryByRole("textbox", { name: "Edit id, row 1" })).toBeNull();
  const filter = screen.getByRole("textbox", { name: "Filter data…" });
  filter.focus();
  expect(fireEvent.keyDown(filter, { key: "ArrowDown" })).toBe(true);
  expect(document.activeElement).toBe(filter);
});

test("keeps a cell reachable after pagination, filtering and hiding the active column", () => {
  render(<LanguageProvider><ResultsGrid result={{ ...result,
    rows: Array.from({ length: 101 }, (_, index) => [index, `item-${index}`]),
  }} /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Next page" }));
  let cell = screen.getByText("100").closest("td")!;
  expect(cell.tabIndex).toBe(0);
  cell.focus();
  fireEvent.keyDown(cell, { key: "ArrowRight" });
  expect(document.activeElement?.textContent).toBe("item-100");
  fireEvent.click(screen.getByRole("button", { name: "Columns" }));
  fireEvent.click(screen.getByRole("checkbox", { name: "Columns: payload" }));
  expect(cell.tabIndex).toBe(0);
  fireEvent.change(screen.getByRole("textbox", { name: "Filter data…" }), { target: { value: "item-50" } });
  cell = screen.getByText("50").closest("td")!;
  expect(cell.tabIndex).toBe(0);
  cell.focus();
  fireEvent.keyDown(cell, { key: "ArrowRight" });
  expect(document.activeElement).toBe(cell);
});

test("edits sorted rows by keyboard, restores focus and applies only explicitly", async () => {
  const apply = vi.fn().mockResolvedValue(undefined);
  render(<LanguageProvider><ResultsGrid result={result}
    editability={{ editable: true, reason: null, table: { schema: "public", name: "orders" }, pkColumns: ["id"], selectStar: true, columns: [] }}
    onCommitChanges={apply} /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Sort by id" }));
  fireEvent.click(screen.getByRole("button", { name: "Sort by id" }));
  const cell = screen.getByText("10").closest("td")!;
  cell.focus();
  fireEvent.keyDown(cell, { key: "Enter" });
  let input = screen.getByRole("textbox", { name: "Edit id, row 2" });
  fireEvent.change(input, { target: { value: "99" } });
  fireEvent.keyDown(input, { key: "Escape" });
  expect(document.activeElement).toBe(cell);
  expect(screen.queryByRole("button", { name: "Apply 1" })).toBeNull();
  fireEvent.keyDown(cell, { key: "F2" });
  input = screen.getByRole("textbox", { name: "Edit id, row 2" });
  fireEvent.change(input, { target: { value: "99" } });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(document.activeElement).toBe(cell);
  expect(screen.getByText("Pending changes: 1").getAttribute("role")).toBe("status");
  expect(apply).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Apply 1" }));
  expect(apply).toHaveBeenCalledWith([{ rowIndex: 1, colIndex: 0, value: "99" }]);
  await screen.findByText("Pending changes: 0");
  expect(document.activeElement).toBe(cell);
  fireEvent.keyDown(cell, { key: "F2" });
  input = screen.getByRole("textbox", { name: "Edit id, row 2" });
  fireEvent.change(input, { target: { value: "88" } });
  fireEvent.keyDown(input, { key: "Enter" });
  const discard = screen.getByRole("button", { name: "Discard changes" });
  discard.focus();
  fireEvent.click(discard);
  expect(document.activeElement).toBe(cell);
  expect(apply).toHaveBeenCalledTimes(1);
});

test("offers full analytical CSV export separately from the grid export", async () => {
  const onExportFullCsv = vi.fn();
  render(<LanguageProvider><ResultsGrid result={result} onExportFullCsv={onExportFullCsv} /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Export full CSV" }));
  expect(onExportFullCsv).not.toHaveBeenCalled();
  fireEvent.change(screen.getByRole("combobox", { name: "Delimiter" }), { target: { value: "\t" } });
  fireEvent.click(screen.getByRole("button", { name: "Choose destination" }));
  await waitFor(() => expect(onExportFullCsv).toHaveBeenCalledWith("\t"));
  expect(screen.getByRole("button", { name: "Export CSV" })).toBeTruthy();
});

test("shows query progress instead of the empty state while running", () => {
  render(
    <LanguageProvider>
      <ResultsGrid running result={null} />
    </LanguageProvider>,
  );

  expect(screen.getByTestId("query-running-indicator").textContent).toContain("Running…");
  expect(screen.queryByText("No results")).toBeNull();
});

test("offers result tools only after execution and apply only for pending edits", () => {
  const { rerender } = render(<LanguageProvider><ResultsGrid /></LanguageProvider>);
  expect(screen.getByText("Run a statement to view its results here.")).toBeTruthy();
  expect(screen.queryByRole("textbox", { name: "Filter data…" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Columns" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Export CSV" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Apply" })).toBeNull();

  rerender(<LanguageProvider><ResultsGrid result={result} /></LanguageProvider>);
  expect(screen.getByRole("textbox", { name: "Filter data…" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "Columns" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "Export CSV" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Apply" })).toBeNull();

  rerender(<LanguageProvider><ResultsGrid result={result} stagedChanges={[{ rowIndex: 0, colIndex: 0, value: 7 }]} /></LanguageProvider>);
  expect(screen.getByRole("button", { name: "Apply 1" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "Discard changes" })).toBeTruthy();
});

test("serializes nested values without object coercion", () => {
  expect(serializeCellValue(firstPayload)).toBe('{"nested":{"label":"needle"},"values":["x",2]}');
  expect(serializeCellValue(null)).toBe("");
  expect(serializeCellValue(new Date("2024-01-02T03:04:05.000Z"))).toBe("2024-01-02T03:04:05.000Z");
});

test("serializes BigInt, circular, callable, and invalid-date values safely", () => {
  const circular: { self?: unknown; count: bigint } = { count: 1n };
  circular.self = circular;
  expect(serializeCellValue(circular)).toBe('{"count":"1n","self":"[Circular]"}');
  expect(serializeCellValue(Symbol("marker"))).toBe("Symbol(marker)");
  expect(serializeCellValue(() => undefined)).toContain("=>");
  expect(serializeCellValue(new Date("invalid"))).toBe("Invalid Date");
});

test("uses serialized nested values for display, filtering, and sorting", () => {
  renderGrid();
  const serialized = serializeCellValue(firstPayload);

  expect(screen.getByText(serialized)).toBeTruthy();

  fireEvent.change(screen.getByRole("textbox", { name: "Filter data…" }), { target: { value: "needle" } });
  expect(screen.getByText(serialized)).toBeTruthy();
  expect(screen.queryByText('{"nested":{"label":"other"},"values":["y",3]}')).toBeNull();

  fireEvent.change(screen.getByRole("textbox", { name: "Filter data…" }), { target: { value: "" } });
  fireEvent.click(screen.getByRole("button", { name: "Sort by id" }));
  const rows = screen.getAllByRole("row");
  expect(within(rows[1]!).getByText("2")).toBeTruthy();
  expect(within(rows[2]!).getByText("10")).toBeTruthy();
});

test("finds a column, scrolls it into focus, and temporarily highlights it", () => {
  vi.useFakeTimers();
  try {
    renderGrid();
    const header = screen.getByRole("columnheader", { name: /payload/ });
    const grid = header.closest("div[style*='overflow']")!;
    const scrollTo = vi.fn();
    Object.defineProperties(header, {
      offsetLeft: { value: 400 },
      offsetWidth: { value: 100 },
    });
    Object.defineProperties(grid, {
      clientWidth: { value: 200 },
      scrollTo: { value: scrollTo },
    });

    fireEvent.click(screen.getByRole("button", { name: "Columns" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Search columns…" }), { target: { value: "payload" } });
    fireEvent.click(screen.getByRole("button", { name: "payload" }));

    expect(scrollTo).toHaveBeenCalledWith({ left: 350, behavior: "smooth" });
    expect(header.getAttribute("data-column-focused")).toBe("true");
    expect(screen.getByText(serializeCellValue(firstPayload)).closest("td")?.getAttribute("data-column-focused")).toBe("true");

    act(() => vi.advanceTimersByTime(2_500));
    expect(header.getAttribute("data-column-focused")).toBeNull();
    fireEvent.click(screen.getByRole("checkbox", { name: "Columns: payload" }));
    expect(screen.queryByRole("columnheader", { name: /payload/ })).toBeNull();
  } finally {
    vi.useRealTimers();
  }
});

test("exports through the native save flow", async () => {
  vi.mocked(exportCsvFile).mockResolvedValueOnce("C:\\exports\\resultados.csv");
  vi.mocked(openExportedFile).mockResolvedValueOnce(undefined);
  vi.mocked(revealExportedFile).mockResolvedValueOnce(undefined);
  renderGrid();
  fireEvent.click(screen.getByRole("button", { name: "Export CSV" }));
  fireEvent.click(screen.getByRole("button", { name: "Choose destination" }));
  await waitFor(() => expect(exportCsvFile).toHaveBeenCalledWith('id,payload\n2,"{""nested"":{""label"":""needle""},""values"":[""x"",2]}"\n10,"{""nested"":{""label"":""other""},""values"":[""y"",3]}"'));
  expect(await screen.findByText("2 rows saved to resultados.csv")).toBeTruthy();
  fireEvent.click(await screen.findByRole("button", { name: "Open CSV" }));
  expect(openExportedFile).toHaveBeenCalledWith("C:\\exports\\resultados.csv");
});

test("displays BSON values without envelopes while retaining exact raw values", () => {
  const values = { id: { $oid: "6ac4e4f54dee13476cf0fbd0" }, date: { $date: { $numberLong: "0" } }, items: [{ count: { $numberLong: "9007199254740993" }, price: { $numberDecimal: "12345678901234567890.123456789" } }] };
  expect(serializeCellValue(values, true)).toBe('{"id":"6ac4e4f54dee13476cf0fbd0","date":"1970-01-01T00:00:00.000Z","items":[{"count":"9007199254740993","price":"12345678901234567890.123456789"}]}');
  expect(serializeCellValue(values)).toBe(JSON.stringify(values));
  expect(serializeCellValue({ $date: "2024-01-02T03:04:05+03:00" }, true)).toBe("2024-01-02T00:04:05.000Z");
  for (const value of [{ $oid: "invalid" }, { $date: { $numberLong: "999999999999999999" } }, { $date: "invalid" }, { $numberLong: "abc" }, { $oid: "6ac4e4f54dee13476cf0fbd0", other: 1 }]) {
    expect(serializeCellValue(value, true)).toBe(JSON.stringify(value));
  }
  const circular: { self?: unknown } = {};
  circular.self = circular;
  expect(serializeCellValue(circular, true)).toBe('{"self":"[Circular]"}');
});

test("Mongo result cells show readable IDs and dates, filter by them and export original BSON", async () => {
  const mongo: QueryResult = {
    columns: [{ name: "_id", dataType: "JSON", nullable: false }, { name: "data_evento", dataType: "JSON", nullable: false }],
    rows: [[{ $oid: "6ac4e4f54dee13476cf0fbd0" }, { $date: { $numberLong: "0" } }]],
    rowsMoreAvailable: false, elapsedMs: 1,
  };
  render(<LanguageProvider><ResultsGrid result={mongo} /></LanguageProvider>);
  expect(screen.getByText("6ac4e4f54dee13476cf0fbd0").getAttribute("title")).toBe('{"$oid":"6ac4e4f54dee13476cf0fbd0"}');
  expect(screen.getByText("1970-01-01T00:00:00.000Z")).toBeTruthy();
  fireEvent.change(screen.getByRole("textbox", { name: "Filter data…" }), { target: { value: "1970-01-01" } });
  expect(screen.getByText("6ac4e4f54dee13476cf0fbd0")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Export CSV" }));
  fireEvent.click(screen.getByRole("button", { name: "Choose destination" }));
  await waitFor(() => expect(exportCsvFile).toHaveBeenLastCalledWith('_id,data_evento\n"{""$oid"":""6ac4e4f54dee13476cf0fbd0""}","{""$date"":{""$numberLong"":""0""}}"'));
});

test("exports formula-like headers and cells as spreadsheet text", async () => {
  vi.mocked(exportCsvFile).mockResolvedValueOnce("/tmp/resultados.csv");
  const formulaResult: QueryResult = {
    columns: [{ name: "=header", dataType: "text", nullable: true }],
    rows: [["  @SUM(A1:A2)"], ["-42"], ["normal"]],
    rowsMoreAvailable: false,
    elapsedMs: 1,
  };
  render(<LanguageProvider><ResultsGrid result={formulaResult} /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Export CSV" }));
  fireEvent.click(screen.getByRole("button", { name: "Choose destination" }));
  await waitFor(() => expect(exportCsvFile).toHaveBeenCalledWith("'=header\n'  @SUM(A1:A2)\n'-42\nnormal"));
});

test("shows native CSV export failures", async () => {
  vi.mocked(exportCsvFile).mockRejectedValueOnce(new Error("disk full"));
  renderGrid();
  fireEvent.click(screen.getByRole("button", { name: "Export CSV" }));
  fireEvent.click(screen.getByRole("button", { name: "Choose destination" }));
  expect(await screen.findByText("Could not save: disk full")).toBeTruthy();
});

test.each([";", "\t", "|"])("escapes headers and values for delimiter %j and cancels without writing", async (delimiter) => {
  vi.mocked(exportCsvFile).mockClear().mockResolvedValue(null);
  const sample: QueryResult = {
    columns: [{ name: `name${delimiter}part`, dataType: "text", nullable: true }, { name: "value", dataType: "text", nullable: true }],
    rows: [[`a${delimiter}b`, 'quote"\r\nnext'], [null, "=1+1"]], rowsMoreAvailable: true, elapsedMs: 1,
  };
  render(<LanguageProvider><ResultsGrid result={sample} /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Export CSV" }));
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(exportCsvFile).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Export CSV" }));
  fireEvent.change(screen.getByRole("combobox", { name: "Delimiter" }), { target: { value: delimiter === "|" ? "custom" : delimiter } });
  if (delimiter === "|") fireEvent.change(screen.getByRole("textbox", { name: "Custom delimiter" }), { target: { value: delimiter } });
  fireEvent.click(screen.getByRole("button", { name: "Choose destination" }));
  await waitFor(() => expect(exportCsvFile).toHaveBeenCalledWith(`"name${delimiter}part"${delimiter}value\n"a${delimiter}b"${delimiter}"quote""\r\nnext"\n${delimiter}'=1+1`));
});

test("stages editable cells and commits or discards the staged batch", async () => {
  const stage = vi.fn();
  const commit = vi.fn();
  const discard = vi.fn();
  render(
    <LanguageProvider>
      <ResultsGrid
        result={result}
        editability={{ editable: true, reason: null, table: { schema: "public", name: "orders" }, pkColumns: ["id"], selectStar: false, columns: [] }}
        onStageCellEdit={stage}
        onCommitChanges={commit}
        onDiscardChanges={discard}
      />
    </LanguageProvider>,
  );

  fireEvent.doubleClick(screen.getByText("2").closest("td")!);
  const editInput = screen.getAllByRole("textbox").at(-1)!;
  fireEvent.change(editInput, { target: { value: "7" } });
  fireEvent.keyDown(editInput, { key: "Enter" });
  expect(stage).toHaveBeenCalledWith(0, 0, "7");
  fireEvent.click(await screen.findByRole("button", { name: "Apply 1" }));
  expect(commit).toHaveBeenCalledWith([{ rowIndex: 0, colIndex: 0, value: "7" }]);

  fireEvent.doubleClick(screen.getByText("7").closest("td")!);
  const secondEdit = screen.getAllByRole("textbox").at(-1)!;
  fireEvent.change(secondEdit, { target: { value: "8" } });
  fireEvent.keyDown(secondEdit, { key: "Enter" });
  fireEvent.click(screen.getByRole("button", { name: "Discard changes" }));
  expect(discard).toHaveBeenCalledOnce();
});

test("opens a foreign key in the related tab without starting cell editing", async () => {
  const lookup = vi.fn().mockResolvedValue({
    columns: [{ name: "name", dataType: "text", nullable: false }],
    rows: [["Acme"]], rowsMoreAvailable: false, elapsedMs: 1,
  });
  render(<LanguageProvider><ResultsGrid
    result={{ ...result, columns: [{ name: "customer_id", dataType: "integer", nullable: false }], rows: [[42]] }}
    editability={{ editable: true, reason: null, table: { schema: "public", name: "orders" }, pkColumns: ["customer_id"], selectStar: true, columns: [] }}
    relations={[{ schema: "public", name: "orders", kind: "table", columns: [{ name: "customer_id", dataType: "integer", nullable: false, isPrimaryKey: true, foreignKeyTo: { schema: "public", table: "customers", column: "id" } }] }]}
    onLookupRelated={lookup}
    onCellEdit={vi.fn()}
  /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Open related record: 42" }));
  expect(lookup).toHaveBeenCalledWith({ schema: "public", table: "orders", column: "customer_id" }, 42);
  expect(screen.queryByRole("textbox", { name: "42" })).toBeNull();
  expect(await screen.findByText("Acme")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Close related record" }));
  expect(screen.queryByRole("tab", { name: "Related" })).toBeNull();
  fireEvent.doubleClick(screen.getByText("42").closest("td")!);
  expect(screen.getByDisplayValue("42")).toBeTruthy();
});

test("shows the source column description in the header hint", () => {
  render(<LanguageProvider><ResultsGrid
    result={{ ...result, columns: [{ name: "status", dataType: "varchar", nullable: true }, { name: "total", dataType: "numeric", nullable: true }], rows: [["open", 10]] }}
    editability={{ editable: false, reason: null, table: { schema: "public", name: "orders" }, pkColumns: [], selectStar: true, columns: [] }}
    relations={[{ schema: "public", name: "orders", kind: "table", columns: [
      { name: "status", dataType: "varchar", nullable: true, isPrimaryKey: false, description: "Order lifecycle state" },
      { name: "total", dataType: "numeric", nullable: true, isPrimaryKey: false },
    ] }]}
  /></LanguageProvider>);
  const [status, total] = screen.getAllByRole("columnheader");
  expect(status?.getAttribute("title")).toMatch(/varchar\nOrder lifecycle state$/);
  expect(total?.getAttribute("title")).toMatch(/numeric$/);
});

test("selecting a header or cell reports the column comment found in the executed SQL, without sorting", () => {
  const onColumnSelect = vi.fn();
  render(<LanguageProvider><ResultsGrid
    result={{ ...result, columns: [{ name: "IDGUIACONSULTA", dataType: "NUMBER", nullable: false }, { name: "total", dataType: "numeric", nullable: true }], rows: [[10, 1], [2, 3]] }}
    sourceSql="SELECT g.idguiaconsulta, count(*) total FROM tasy.guia g GROUP BY g.idguiaconsulta"
    relations={[{ schema: "TASY", name: "GUIA", kind: "table", columns: [
      { name: "IDGUIACONSULTA", dataType: "NUMBER", nullable: false, isPrimaryKey: true, description: "Consultation guide id" },
    ] }]}
    onColumnSelect={onColumnSelect}
  /></LanguageProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Select column IDGUIACONSULTA" }));
  expect(onColumnSelect).toHaveBeenLastCalledWith({ name: "IDGUIACONSULTA", comment: { label: "GUIA.IDGUIACONSULTA", comment: "Consultation guide id" } });
  expect(screen.getAllByRole("columnheader")[0]!.getAttribute("aria-sort")).toBe("none");
  expect(within(screen.getAllByRole("row")[1]!).getByText("10")).toBeTruthy();
  fireEvent.click(screen.getByText("3").closest("td")!);
  expect(onColumnSelect).toHaveBeenLastCalledWith({ name: "total", comment: null });
});

test("sorting cycles ascending, descending and back to the original order", () => {
  render(<LanguageProvider><ResultsGrid result={{ ...result, rows: [[10, null], [2, null], [7, null]] }} /></LanguageProvider>);
  const sort = screen.getByRole("button", { name: "Sort by id" });
  const firstId = () => within(screen.getAllByRole("row")[1]!).getAllByRole("cell")[0]!.textContent;
  fireEvent.click(sort);
  expect(firstId()).toBe("2");
  fireEvent.click(sort);
  expect(firstId()).toBe("10");
  fireEvent.click(sort);
  expect(screen.getAllByRole("columnheader")[0]!.getAttribute("aria-sort")).toBe("none");
  expect(firstId()).toBe("10");
  expect(within(screen.getAllByRole("row")[2]!).getAllByRole("cell")[0]!.textContent).toBe("2");
});

test("a click only selects a cell until quick edit is on", () => {
  localStorage.removeItem("omni-sql:grid:quickEdit");
  render(<LanguageProvider><ResultsGrid result={result}
    editability={{ editable: true, reason: null, table: { schema: "public", name: "orders" }, pkColumns: ["id"], selectStar: true, columns: [] }}
    onCommitChanges={vi.fn()} /></LanguageProvider>);
  const cell = screen.getByText("2").closest("td")!;
  fireEvent.click(cell);
  expect(screen.queryByRole("textbox", { name: "Edit id, row 1" })).toBeNull();
  expect(cell.getAttribute("data-selected")).toBe("true");

  fireEvent.click(screen.getByRole("button", { name: "Quick edit" }));
  expect(screen.getByRole("button", { name: "Quick edit" }).getAttribute("aria-pressed")).toBe("true");
  expect(localStorage.getItem("omni-sql:grid:quickEdit")).toBe("true");
  fireEvent.click(cell);
  expect(screen.getByRole("textbox", { name: "Edit id, row 1" })).toBeTruthy();
  localStorage.removeItem("omni-sql:grid:quickEdit");
});

test("adds a row from an empty editable result and omits untouched columns", async () => {
  const insertRow = vi.fn().mockResolvedValue(undefined);
  render(
    <LanguageProvider>
      <ResultsGrid
        result={{ ...result, rows: [] }}
        editability={{ editable: true, reason: null, table: { schema: "public", name: "orders" }, pkColumns: ["id"], selectStar: true, columns: [] }}
        onInsertRow={insertRow}
      />
    </LanguageProvider>,
  );

  fireEvent.click(screen.getByRole("button", { name: "Add row" }));
  fireEvent.change(screen.getByRole("textbox", { name: "New row value payload" }), { target: { value: "hello" } });
  fireEvent.click(screen.getByRole("button", { name: "Insert" }));

  expect(insertRow).toHaveBeenCalledWith({ 1: "hello" });
});

test("cancels a new row with Escape and clears its draft", () => {
  render(
    <LanguageProvider>
      <ResultsGrid
        result={{ ...result, rows: [] }}
        editability={{ editable: true, reason: null, table: { schema: "public", name: "orders" }, pkColumns: ["id"], selectStar: true, columns: [] }}
        onInsertRow={vi.fn()}
      />
    </LanguageProvider>,
  );

  fireEvent.click(screen.getByRole("button", { name: "Add row" }));
  const input = screen.getByRole("textbox", { name: "New row value payload" });
  fireEvent.change(input, { target: { value: "discard me" } });
  fireEvent.keyDown(input, { key: "Escape" });

  expect(screen.queryByTestId("new-row")).toBeNull();
  expect(screen.getByRole("button", { name: "Add row" })).toBeTruthy();
});

test("surfaces messages and plans for result and error states", async () => {
  const resultWithMessages: QueryResult = { ...result, rowsAffected: 2, rowsMoreAvailable: true };
  render(
    <LanguageProvider>
      <ResultsGrid result={resultWithMessages} error="query failed" planText="EXPLAIN SELECT 1" />
    </LanguageProvider>,
  );

  // A new plan opens the Plan tab on its own.
  expect(await screen.findByText("EXPLAIN SELECT 1")).toBeTruthy();
  fireEvent.click(screen.getByRole("tab", { name: "Messages" }));
  expect(screen.getByText("query failed")).toBeTruthy();
});

test("resizes result columns by dragging or using the keyboard on the header divider, without sorting", () => {
  render(<LanguageProvider><ResultsGrid result={result} /></LanguageProvider>);
  const table = screen.getByRole("table");
  const handle = screen.getByRole("separator", { name: "Resize column id" });
  expect(table.querySelector("colgroup")).toBeNull();

  act(() => {
    handle.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true, button: 0, clientX: 100 }));
    handle.dispatchEvent(new MouseEvent("pointermove", { bubbles: true, clientX: 180 }));
    handle.dispatchEvent(new MouseEvent("pointerup", { bubbles: true, clientX: 180 }));
  });
  fireEvent.click(handle);
  const widths = () => Array.from(table.querySelectorAll("col"), (col) => col.style.width);
  // jsdom has no layout, so unmeasured columns start from the 150px default.
  expect(widths()).toEqual(["230px", "150px"]);
  expect(table.style.width).toBe("380px");
  expect(handle.getAttribute("aria-valuenow")).toBe("230");
  expect(screen.getAllByRole("columnheader")[0]!.getAttribute("aria-sort")).toBe("none");

  // Moving after release must not keep resizing.
  act(() => { handle.dispatchEvent(new MouseEvent("pointermove", { bubbles: true, clientX: 400 })); });
  expect(widths()[0]).toBe("230px");

  fireEvent.keyDown(handle, { key: "ArrowLeft" });
  expect(widths()[0]).toBe("214px");
  fireEvent.keyDown(screen.getByRole("separator", { name: "Resize column payload" }), { key: "ArrowLeft", shiftKey: true });
  expect(widths()).toEqual(["214px", "86px"]);
  for (let index = 0; index < 20; index++) fireEvent.keyDown(handle, { key: "ArrowLeft" });
  expect(widths()[0]).toBe("48px");
});

test("keeps resized column widths when the same query is re-run and resets them for different columns", () => {
  const view = render(<LanguageProvider><ResultsGrid result={result} /></LanguageProvider>);
  const widths = () => Array.from(screen.getByRole("table").querySelectorAll("col"), (col) => col.style.width);
  fireEvent.keyDown(screen.getByRole("separator", { name: "Resize column id" }), { key: "ArrowRight" });
  expect(widths()).toEqual(["166px", "150px"]);

  // A re-run clears the result while running, then delivers a new object with the same columns.
  view.rerender(<LanguageProvider><ResultsGrid result={null} running /></LanguageProvider>);
  view.rerender(<LanguageProvider><ResultsGrid result={{ ...result, columns: result.columns.map((column) => ({ ...column })), rows: [...result.rows] }} /></LanguageProvider>);
  expect(widths()).toEqual(["166px", "150px"]);

  view.rerender(<LanguageProvider><ResultsGrid result={{ ...result, columns: [{ ...result.columns[0]!, name: "other" }, ...result.columns.slice(1)] }} /></LanguageProvider>);
  expect(screen.getByRole("table").querySelector("colgroup")).toBeNull();
});

test("shows a notice instead of an error and renders NULL cells distinctly", () => {
  const withNull: QueryResult = { ...result, rows: [[1, null]] };
  const view = render(<LanguageProvider><ResultsGrid result={null} notice="Query cancelled" /></LanguageProvider>);
  expect(screen.getAllByText("Query cancelled").length).toBeGreaterThan(0);
  view.unmount();
  render(<LanguageProvider><ResultsGrid result={withNull} /></LanguageProvider>);
  expect(screen.getByText("NULL").className).toContain("omni-null-value");
});

test("indents single-line JSON and XML plans", async () => {
  const view = render(<LanguageProvider><ResultsGrid result={null} planText='{"Plan":{"Node Type":"Seq Scan"}}' /></LanguageProvider>);
  expect((await screen.findByText(/"Node Type": "Seq Scan"/)).textContent).toContain('{\n  "Plan": {\n    "Node Type"');
  view.unmount();
  render(<LanguageProvider><ResultsGrid result={null} planText='<ShowPlanXML><Batch><Stmt a="1"/></Batch></ShowPlanXML>' /></LanguageProvider>);
  expect((await screen.findByText(/ShowPlanXML/)).textContent).toBe('<ShowPlanXML>\n  <Batch>\n    <Stmt a="1"/>\n  </Batch>\n</ShowPlanXML>');
});
