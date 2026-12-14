import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent, PointerEvent as ReactPointerEvent } from "react";
import {
  Button,
  Card,
  Checkbox,
  Input,
  Popover,
  PopoverSurface,
  PopoverTrigger,
  Spinner,
  Tab,
  TabList,
  Text,
  Toast,
  ToastBody,
  ToastFooter,
  ToastTitle,
  ToastTrigger,
  Toaster,
  tokens,
  Tooltip,
  useToastController,
} from "@fluentui/react-components";
import {
  ArrowDownloadRegular,
  AddRegular,
  ChevronLeftRegular,
  ChevronRightRegular,
  DismissRegular,
  EditRegular,
  CalendarLtrRegular,
  FilterRegular,
  TableRegular,
  DocumentRegular,
  ChatRegular,
  WrenchRegular,
  OpenRegular,
  CheckmarkCircleRegular,
  LockClosedRegular,
  ArrowSortRegular,
  ArrowSortUpRegular,
  ArrowSortDownRegular,
} from "@fluentui/react-icons";
import { DocumentValue } from "./DocumentValue";
import type { QueryResult, RowEditability } from "@omni-sql/ts-types";
import type { RelationInfo } from "../lib/backend";
import { useLanguage } from "../i18n";
import { exportCsvFile, openExportedFile, revealExportedFile } from "../lib/file-io";
import { formatDuration } from "../lib/format-duration";
import { readableBsonValue } from "../lib/bson-value";
import { useCsvOptions } from "./CsvOptionsDialog";
import { resultColumnComment, type ColumnComment } from "../lib/column-comment";

const MIN_COLUMN_WIDTH = 48;
const MAX_COLUMN_WIDTH = 1600;
const DEFAULT_COLUMN_WIDTH = 150;
/** Horizontal cell padding (10px each side) plus room for the resize handle. */
const COLUMN_HORIZONTAL_PADDING = 28;
const QUICK_EDIT_KEY = "omni-sql:grid:quickEdit";

function loadQuickEdit(): boolean {
  try {
    return localStorage.getItem(QUICK_EDIT_KEY) === "true";
  } catch {
    return false;
  }
}

function saveQuickEdit(enabled: boolean): void {
  try {
    localStorage.setItem(QUICK_EDIT_KEY, String(enabled));
  } catch {
    // localStorage can be unavailable in restricted webviews.
  }
}

/** The result column the user selected in the grid, with its catalog comment when known. */
export interface GridColumnSelection {
  readonly name: string;
  readonly comment: ColumnComment | null;
}

export interface ResultsGridProps {
  result?: QueryResult | null;
  error?: string | null;
  /** Non-error outcome of the last run, such as a user cancellation. */
  notice?: string | null;
  running?: boolean;
  planText?: string | null;
  editability?: RowEditability | null;
  relations?: readonly RelationInfo[];
  onLookupRelated?: (source: { schema: string; table: string; column: string }, value: string | number | boolean) => Promise<QueryResult>;
  /** Called when an edit is made. It must only update the parent's staged state. */
  onStageCellEdit?: (rowIndex: number, colIndex: number, value: unknown) => void;
  /** Controlled staged values. The indexes are indexes in the original result. */
  stagedChanges?: readonly StagedCellEdit[];
  onDiscardChanges?: () => void | Promise<void>;
  onCommitChanges?: (changes: readonly StagedCellEdit[]) => void | Promise<void>;
  commitPending?: () => void | Promise<void>;
  committing?: boolean;
  /** Kept for compatibility; it is now called only when applying all edits. */
  onCellEdit?: (rowIndex: number, colIndex: number, value: unknown) => Promise<void>;
  onInsertRow?: (values: Readonly<Record<number, unknown>>) => void | Promise<void>;
  onExportFullCsv?: (delimiter: string) => void | Promise<void>;
  /** Context for the empty state before the first run: where the query goes and its row cap. */
  emptyState?: { target?: string | null; limit: number; onOpenHistory?: () => void };
  /** SQL that produced the result; used to find catalog comments of result columns. */
  sourceSql?: string | null;
  /** Called when a column header or cell is selected, and with null when the result changes. */
  onColumnSelect?: (selection: GridColumnSelection | null) => void;
}

export interface StagedCellEdit {
  readonly rowIndex: number;
  readonly colIndex: number;
  readonly value: unknown;
}

const PAGE_SIZE = 100;

export function serializeCellValue(value: unknown, readableBson = false): string {
  if (readableBson) value = readableBsonValue(value);
  if (value == null) return "";
  if (value instanceof Date) {
    try {
      return value.toISOString();
    } catch {
      return String(value);
    }
  }
  if (typeof value === "string" || typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") {
    return String(value);
  }
  if (typeof value === "symbol" || typeof value === "function") return String(value);

  const seen = new WeakSet<object>();
  try {
    return JSON.stringify(value, (_key, nested: unknown) => {
      if (readableBson && _key !== "$date") nested = readableBsonValue(nested);
      if (typeof nested === "bigint") return `${nested}n`;
      if (nested && typeof nested === "object") {
        if (seen.has(nested)) return "[Circular]";
        seen.add(nested);
      }
      return nested;
    }) ?? "";
  } catch {
    return "[Unserializable]";
  }
}

function escapeCsv(value: unknown, delimiter: string): string {
  const serialized = serializeCellValue(value);
  // Spreadsheet programs evaluate a formula even when a cell is valid CSV.
  // Preserve the value as text for all formula-like prefixes.
  const s = /^[\t\r ]*[=+\-@]/.test(serialized) ? `'${serialized}` : serialized;
  if (s.includes(delimiter) || s.includes('"') || s.includes("\n") || s.includes("\r")) {
    return `"${s.replace(/"/g, '""')}"`;
  }
  return s;
}

function compareValues(a: unknown, b: unknown): number {
  if (a === b) return 0;
  if (a == null) return 1;
  if (b == null) return -1;
  return serializeCellValue(a, true).localeCompare(serializeCellValue(b, true), undefined, { numeric: true });
}

function columnTypeLabel(dataType: string): string {
  const type = dataType.toLowerCase();
  if (type.endsWith("[]")) return "{}";
  if (
    type.includes("int") ||
    type.includes("serial") ||
    type.includes("number") ||
    type.includes("decimal") ||
    type.includes("numeric") ||
    type.includes("float") ||
    type.includes("double") ||
    type.includes("real") ||
    type.includes("money")
  ) {
    return "123";
  }
  if (type.includes("date") || type.includes("time") || type.includes("timestamp")) return "data";
  if (type.includes("bool") || type.includes("bit")) return "T/F";
  if (type.includes("json") || type.includes("xml") || type.includes("array") || type.includes("struct") || type.includes("list") || type.includes("map")) {
    return "{}";
  }
  if (type.includes("uuid") || type.includes("objectid")) return "id";
  if (type.includes("enum")) return "abc";
  if (type.includes("binary") || type.includes("blob") || type.includes("bytea")) return "bin";
  if (type.includes("char") || type.includes("text") || type.includes("varchar") || type.includes("clob") || type.includes("string")) {
    return "abc";
  }
  return "?";
}

export function ResultsGrid({
  result,
  error,
  notice = null,
  running = false,
  planText,
  editability,
  relations = [],
  onLookupRelated,
  onStageCellEdit,
  stagedChanges,
  onDiscardChanges,
  onCommitChanges,
  commitPending,
  committing = false,
  onCellEdit,
  onInsertRow,
  onExportFullCsv,
  emptyState,
  sourceSql = null,
  onColumnSelect,
}: ResultsGridProps) {
  const { t } = useLanguage();
  const { requestCsvOptions, csvOptionsDialog } = useCsvOptions();
  const toasterId = useId();
  const { dispatchToast } = useToastController(toasterId);
  const [activeTab, setActiveTab] = useState<"data" | "messages" | "plan" | "related">("data");
  const [resultView, setResultView] = useState<"table" | "documents">("table");
  const documentView = result?.documents !== undefined && resultView === "documents";
  const [related, setRelated] = useState<{ title: string; result: QueryResult | null; error: string | null; loading: boolean } | null>(null);
  const relatedRequestRef = useRef(0);
  const [globalFilter, setGlobalFilter] = useState("");
  const [columnFinder, setColumnFinder] = useState("");
  const [hiddenColumnIndexes, setHiddenColumnIndexes] = useState<ReadonlySet<number>>(() => new Set());
  // Column widths in px keyed by result column index. Empty = natural (auto) layout;
  // once the user resizes, every visible column gets a fixed width so it can shrink.
  const [columnWidths, setColumnWidths] = useState<Readonly<Record<number, number>>>({});
  const [sortColumn, setSortColumn] = useState<number | undefined>(undefined);
  const [sortDirection, setSortDirection] = useState<"ascending" | "descending">("ascending");
  const [page, setPage] = useState(0);
  const [editingCell, setEditingCell] = useState<{ row: number; col: number; value: string } | null>(null);
  const [localChanges, setLocalChanges] = useState<StagedCellEdit[]>([]);
  const [focusedColumnIndex, setFocusedColumnIndex] = useState<number | null>(null);
  const [addingRow, setAddingRow] = useState(false);
  const [newRowValues, setNewRowValues] = useState<Record<number, string>>({});
  const [activeCell, setActiveCell] = useState<{ row: number; col: number } | null>(null);
  const [selectedColumnIndex, setSelectedColumnIndex] = useState<number | null>(null);
  // Off: a click only selects; double-click, Enter or F2 edit. On: a click edits.
  const [quickEdit, setQuickEdit] = useState(loadQuickEdit);
  const restoreCellFocusRef = useRef(false);
  const keyboardHintId = useId();
  const gridScrollRef = useRef<HTMLDivElement | null>(null);
  const columnFocusTimerRef = useRef<number | null>(null);
  const previousResultRef = useRef<QueryResult | null | undefined>(result);
  // Column names the current widths belong to; widths survive re-runs with the same columns.
  const columnWidthsSignatureRef = useRef<string | null>(null);
  const applyingChangesRef = useRef(false);
  const editFinalizedRef = useRef(false);

  const rows = useMemo(() => result?.rows ?? [], [result?.rows]);

  // Reset sort/filters/selection on new result
  useEffect(() => {
    relatedRequestRef.current += 1;
    setRelated(null);
    setSortColumn(undefined);
    setPage(0);
    setActiveCell(null);
    setSelectedColumnIndex(null);
    onColumnSelect?.(null);
    setColumnFinder("");
    setFocusedColumnIndex(null);
    setHiddenColumnIndexes(new Set());
    // Keep resized widths when the query is re-run (the result is briefly null while running).
    const columnsSignature = result?.columns.length ? JSON.stringify(result.columns.map((column) => column.name)) : null;
    if (columnsSignature !== null && columnsSignature !== columnWidthsSignatureRef.current) {
      columnWidthsSignatureRef.current = columnsSignature;
      setColumnWidths({});
    }
    if (error) {
      setActiveTab("messages");
    } else if (result) {
      setActiveTab("data");
    }
  }, [result?.columns, error]); // eslint-disable-line react-hooks/exhaustive-deps

  // A new plan is what the user asked to see.
  useEffect(() => {
    if (planText) setActiveTab("plan");
  }, [planText]);
  const formattedPlan = useMemo(() => planText ? formatPlanText(planText) : null, [planText]);

  const sourceRelation = useMemo(() => {
    if (!editability?.table) return null;
    return relations.find((relation) => relation.schema === editability.table?.schema && relation.name === editability.table.name) ?? null;
  }, [editability, relations]);

  const sourceColumns = useMemo(() => {
    const resultColumns = result?.columns ?? [];
    return resultColumns.map((column, index) => {
      const sourceName = editability?.selectStar ? column.name : editability?.columns[index]?.sourceColumn;
      if (!sourceName || resultColumns.filter((item) => item.name === column.name).length !== 1) return null;
      return sourceRelation?.columns?.find((item) => item.name === sourceName) ?? null;
    });
  }, [result?.columns, editability, sourceRelation]);

  const columnComments = useMemo(() => (result?.columns ?? []).map((column, index): ColumnComment | null => {
    const source = sourceColumns[index];
    const description = source?.description?.trim();
    if (source && description) return { label: `${sourceRelation?.name ?? ""}${sourceRelation ? "." : ""}${source.name}`, comment: description };
    return resultColumnComment(sourceSql, column.name, relations);
  }), [result?.columns, sourceColumns, sourceRelation, sourceSql, relations]);

  const selectColumn = useCallback((columnIndex: number) => {
    const column = result?.columns[columnIndex];
    if (!column) return;
    setSelectedColumnIndex(columnIndex);
    onColumnSelect?.({ name: column.name, comment: columnComments[columnIndex] ?? null });
  }, [result?.columns, columnComments, onColumnSelect]);

  const foreignKeyColumns = useMemo(
    () => sourceColumns.map((column) => column?.foreignKeyTo ?? null),
    [sourceColumns],
  );

  const lookupRelated = useCallback(async (columnIndex: number, value: unknown) => {
    const target = foreignKeyColumns[columnIndex];
    const table = editability?.table;
    const column = editability?.selectStar ? result?.columns[columnIndex]?.name : editability?.columns[columnIndex]?.sourceColumn;
    if (!target || !table?.schema || !column || !onLookupRelated || (typeof value !== "string" && typeof value !== "number" && typeof value !== "boolean")) return;
    const request = ++relatedRequestRef.current;
    setRelated({ title: `${target.schema}.${target.table} · ${target.column} = ${serializeCellValue(value)}`, result: null, error: null, loading: true });
    setActiveTab("related");
    try {
      const next = await onLookupRelated({ schema: table.schema, table: table.name, column }, value);
      if (request === relatedRequestRef.current) setRelated((current) => current && { ...current, result: next, loading: false });
    } catch (error) {
      if (request === relatedRequestRef.current) setRelated((current) => current && { ...current, error: error instanceof Error ? error.message : String(error), loading: false });
    }
  }, [foreignKeyColumns, editability, result?.columns, onLookupRelated]);

  useEffect(() => {
    if (previousResultRef.current !== result) {
      previousResultRef.current = result;
      // An optimistic row.update replaces the result while applying changes.
      // Keep local changes until the apply operation has finished; externally
      // controlled changes are intentionally left to the parent to clear.
      if (!applyingChangesRef.current) setLocalChanges([]);
    }
  }, [result]);

  const indexedRows = useMemo(() => rows.map((row, rowIndex) => ({ row, rowIndex })), [rows]);
  const changes = useMemo(() => {
    const merged = new Map<string, StagedCellEdit>();
    for (const change of stagedChanges ?? []) merged.set(`${change.rowIndex}:${change.colIndex}`, change);
    for (const change of localChanges) merged.set(`${change.rowIndex}:${change.colIndex}`, change);
    return [...merged.values()];
  }, [stagedChanges, localChanges]);
  const changeByCell = useMemo(
    () => new Map(changes.map((change) => [`${change.rowIndex}:${change.colIndex}`, change.value])),
    [changes],
  );

  const filteredRows = useMemo(() => {
    let list = indexedRows;
    const term = globalFilter.trim().toLowerCase();
    if (term) {
      list = list.filter(({ row, rowIndex }) =>
        row.some((cell, colIndex) =>
          serializeCellValue(changeByCell.get(`${rowIndex}:${colIndex}`) ?? cell, true).toLowerCase().includes(term),
        ),
      );
    }
    return list;
  }, [indexedRows, globalFilter, changeByCell]);

  const sortedRows = useMemo(() => {
    if (sortColumn === undefined || !result) return filteredRows;
    const colIndex = sortColumn;
    const dir = sortDirection === "ascending" ? 1 : -1;
    return [...filteredRows].sort((a, b) =>
      compareValues(
        changeByCell.get(`${a.rowIndex}:${colIndex}`) ?? a.row[colIndex],
        changeByCell.get(`${b.rowIndex}:${colIndex}`) ?? b.row[colIndex],
      ) * dir,
    );
  }, [filteredRows, sortColumn, sortDirection, result, changeByCell]);

  const totalPages = Math.max(1, Math.ceil(sortedRows.length / PAGE_SIZE));
  const pageRows = useMemo(() => {
    const start = page * PAGE_SIZE;
    return sortedRows.slice(start, start + PAGE_SIZE);
  }, [sortedRows, page]);

  const stageEdit = useCallback((rowIndex: number, colIndex: number, value: unknown) => {
    const change = { rowIndex, colIndex, value } satisfies StagedCellEdit;
    setLocalChanges((current) => [
      ...current.filter((item) => item.rowIndex !== rowIndex || item.colIndex !== colIndex),
      change,
    ]);
    onStageCellEdit?.(rowIndex, colIndex, value);
  }, [onStageCellEdit]);

  const handleSort = useCallback(
    (col: number) => {
      if (sortColumn === col && sortDirection === "descending") {
        // Third click returns to the order the database sent.
        setSortColumn(undefined);
        setSortDirection("ascending");
      } else if (sortColumn === col) {
        setSortDirection("descending");
      } else {
        setSortColumn(col);
        setSortDirection("ascending");
      }
      setPage(0);
    },
    [sortColumn, sortDirection],
  );

  const handleExportCsv = useCallback(async () => {
    if (!result) return;
    const delimiter = await requestCsvOptions();
    if (delimiter === null) return;
    const header = result.columns.map((c) => escapeCsv(c.name, delimiter)).join(delimiter);
    const body = sortedRows
      .map(({ row, rowIndex }) => row.map((value, colIndex) => escapeCsv(changeByCell.get(`${rowIndex}:${colIndex}`) ?? value, delimiter)).join(delimiter))
      .join("\n");
    try {
      const path = await exportCsvFile(`${header}\n${body}`);
      if (!path) return;
      const fileName = path.split(/[\\/]/).pop() ?? path;
      const notifyOpenError = (error: unknown) => {
        dispatchToast(
          <Toast>
            <ToastTitle>{`${t("openFailed")}: ${error instanceof Error ? error.message : String(error)}`}</ToastTitle>
          </Toast>,
          { intent: "error", timeout: 8_000 },
        );
      };
      dispatchToast(
        <Toast className="omni-export-toast">
          <ToastTitle
            action={(
              <ToastTrigger>
                <Button size="small" appearance="transparent" aria-label={t("close")} icon={<DismissRegular />} />
              </ToastTrigger>
            )}
          >
            {t("csvExported")}
          </ToastTitle>
          <ToastBody>
            {t("rowsSavedTo").replace("{count}", String(sortedRows.length)).replace("{file}", fileName)}
          </ToastBody>
          <ToastFooter className="omni-export-toast-actions">
            <ToastTrigger>
              <Button
                appearance="transparent"
                size="small"
                onClick={() => {
                  void Promise.resolve(openExportedFile(path)).catch(notifyOpenError);
                }}
              >
                {t("openCsv")}
              </Button>
            </ToastTrigger>
            <ToastTrigger>
              <Button
                appearance="transparent"
                size="small"
                onClick={() => {
                  void Promise.resolve(revealExportedFile(path)).catch(notifyOpenError);
                }}
              >
                {t("showInExplorer")}
              </Button>
            </ToastTrigger>
          </ToastFooter>
        </Toast>,
        { intent: "success", timeout: 5_000 },
      );
    } catch (error) {
      dispatchToast(
        <Toast>
          <ToastTitle
            action={(
              <ToastTrigger>
                <Button appearance="transparent" aria-label={t("close")} icon={<DismissRegular />} />
              </ToastTrigger>
            )}
          >
            {`${t("saveFailed")}: ${error instanceof Error ? error.message : String(error)}`}
          </ToastTitle>
        </Toast>,
        { intent: "error", timeout: 8_000 },
      );
    }
  }, [result, sortedRows, changeByCell, t, dispatchToast, requestCsvOptions]);

  const isColumnEditable = useCallback((colIndex: number) => {
    if (!editability?.editable) return false;
    // An empty mapping is the sidecar's SELECT * marker: every result column
    // is a direct source column in that case.
    return editability.columns.length === 0 || editability.columns[colIndex]?.sourceColumn != null;
  }, [editability]);

  const startEdit = useCallback(
    (rowIndex: number, colIndex: number) => {
      const col = result?.columns[colIndex];
      if (!col || !isColumnEditable(colIndex) || committing || running) return;
      const originalRowIndex = pageRows[rowIndex]?.rowIndex;
      if (originalRowIndex === undefined) return;
      const value = changeByCell.get(`${originalRowIndex}:${colIndex}`) ?? pageRows[rowIndex]?.row[colIndex];
      editFinalizedRef.current = false;
      setEditingCell({ row: originalRowIndex, col: colIndex, value: serializeCellValue(value) });
    },
    [isColumnEditable, pageRows, result?.columns, changeByCell, committing, running],
  );

  const commitEdit = useCallback(async () => {
    if (!editingCell || editFinalizedRef.current) return;
    editFinalizedRef.current = true;
    stageEdit(editingCell.row, editingCell.col, editingCell.value);
    setEditingCell(null);
  }, [editingCell, stageEdit]);

  const cancelEdit = useCallback(() => {
    editFinalizedRef.current = true;
    setEditingCell(null);
  }, []);

  const applyChanges = useCallback(async () => {
    if (changes.length === 0 || committing || applyingChangesRef.current) return;
    applyingChangesRef.current = true;
    restoreCellFocusRef.current = true;
    try {
      if (onCommitChanges) {
        await onCommitChanges(changes);
      } else if (commitPending) {
        await commitPending();
      } else if (onCellEdit) {
        for (const change of changes) {
          await onCellEdit(change.rowIndex, change.colIndex, change.value);
          setLocalChanges((current) =>
            current.filter(
              (item) =>
                item.rowIndex !== change.rowIndex ||
                item.colIndex !== change.colIndex ||
                !Object.is(item.value, change.value),
            ),
          );
        }
      }
      if (onCommitChanges || commitPending) setLocalChanges([]);
    } catch (error) {
      restoreCellFocusRef.current = false;
      throw error;
    } finally {
      applyingChangesRef.current = false;
    }
  }, [changes, committing, onCommitChanges, commitPending, onCellEdit]);

  const discardChanges = useCallback(async () => {
    restoreCellFocusRef.current = true;
    setLocalChanges([]);
    await onDiscardChanges?.();
  }, [onDiscardChanges]);

  const insertRow = useCallback(async () => {
    if (!onInsertRow || Object.keys(newRowValues).length === 0 || committing) return;
    await onInsertRow(newRowValues);
    setAddingRow(false);
    setNewRowValues({});
  }, [onInsertRow, newRowValues, committing]);

  const columns = useMemo(
    () =>
      result?.columns.map((col, index) => ({
        key: col.name,
        name: col.name,
        dataType: col.dataType,
        index,
        editable:
          isColumnEditable(index),
      })) ?? [],
    [result?.columns, isColumnEditable],
  );

  const columnFinderOptions = useMemo(() => {
    const nameCounts = new Map<string, number>();
    for (const column of columns) {
      nameCounts.set(column.name, (nameCounts.get(column.name) ?? 0) + 1);
    }
    return columns.map((column) => ({
      ...column,
      label: (nameCounts.get(column.name) ?? 0) > 1 ? `${column.name} (${column.index + 1})` : column.name,
    }));
  }, [columns]);
  const visibleColumns = useMemo(
    () => columns.filter((column) => !hiddenColumnIndexes.has(column.index)),
    [columns, hiddenColumnIndexes],
  );
  const columnsSized = Object.keys(columnWidths).length > 0;
  const widthOf = (columnIndex: number) => columnWidths[columnIndex] ?? DEFAULT_COLUMN_WIDTH;
  const tableWidth = columnsSized ? visibleColumns.reduce((sum, column) => sum + widthOf(column.index), 0) : undefined;

  // Freeze the rendered widths of all visible columns so later changes only affect one column.
  const measureColumnWidths = useCallback((): Record<number, number> => {
    const measured: Record<number, number> = { ...columnWidths };
    for (const column of visibleColumns) {
      if (measured[column.index] !== undefined) continue;
      const header = gridScrollRef.current?.querySelector<HTMLTableCellElement>(`th[data-column-index="${column.index}"]`);
      measured[column.index] = Math.max(MIN_COLUMN_WIDTH, Math.round(header?.getBoundingClientRect().width || DEFAULT_COLUMN_WIDTH));
    }
    return measured;
  }, [columnWidths, visibleColumns]);

  const setColumnWidth = useCallback((columnIndex: number, width: number) => {
    setColumnWidths((current) => ({ ...current, [columnIndex]: Math.max(MIN_COLUMN_WIDTH, Math.min(MAX_COLUMN_WIDTH, Math.round(width))) }));
  }, []);

  const startColumnResize = useCallback((event: ReactPointerEvent<HTMLElement>, columnIndex: number) => {
    if (event.button !== 0) return;
    event.preventDefault();
    event.stopPropagation();
    const measured = measureColumnWidths();
    const startWidth = measured[columnIndex] ?? DEFAULT_COLUMN_WIDTH;
    const startX = event.clientX;
    setColumnWidths(measured);
    const handle = event.currentTarget;
    const pointerId = event.pointerId;
    handle.setPointerCapture?.(pointerId);
    const previousCursor = document.body.style.cursor;
    document.body.style.cursor = "col-resize";
    const onMove = (moveEvent: PointerEvent) => setColumnWidth(columnIndex, startWidth + moveEvent.clientX - startX);
    const onEnd = () => {
      handle.removeEventListener("pointermove", onMove);
      handle.removeEventListener("pointerup", onEnd);
      handle.removeEventListener("pointercancel", onEnd);
      if (handle.hasPointerCapture?.(pointerId)) handle.releasePointerCapture(pointerId);
      document.body.style.cursor = previousCursor;
    };
    handle.addEventListener("pointermove", onMove);
    handle.addEventListener("pointerup", onEnd);
    handle.addEventListener("pointercancel", onEnd);
  }, [measureColumnWidths, setColumnWidth]);

  // Double-click: fit the column to its widest rendered header/cell content.
  const autoFitColumn = useCallback((columnIndex: number) => {
    const grid = gridScrollRef.current;
    if (!grid) return;
    let width = MIN_COLUMN_WIDTH;
    grid.querySelectorAll<HTMLElement>(`th[data-column-index="${columnIndex}"] > .omni-result-head, td[data-column-index="${columnIndex}"] > div`).forEach((element) => {
      width = Math.max(width, element.scrollWidth + COLUMN_HORIZONTAL_PADDING);
    });
    setColumnWidths({ ...measureColumnWidths() });
    setColumnWidth(columnIndex, width);
  }, [measureColumnWidths, setColumnWidth]);

  const resizeColumnByKeyboard = useCallback((event: ReactKeyboardEvent<HTMLElement>, columnIndex: number) => {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    event.stopPropagation();
    const measured = measureColumnWidths();
    setColumnWidths(measured);
    const step = event.shiftKey ? 64 : 16;
    setColumnWidth(columnIndex, (measured[columnIndex] ?? DEFAULT_COLUMN_WIDTH) + (event.key === "ArrowRight" ? step : -step));
  }, [measureColumnWidths, setColumnWidth]);

  const gridCanEdit = columns.some((column) => column.editable);
  const gridKeyboardHelp = t(gridCanEdit ? "gridKeyboardHint" : "gridReadOnlyKeyboardHint");
  const focusableCell = activeCell && pageRows.some(({ rowIndex }) => rowIndex === activeCell.row)
    && visibleColumns.some(({ index }) => index === activeCell.col)
    ? activeCell : { row: pageRows[0]?.rowIndex, col: visibleColumns[0]?.index };

  useEffect(() => {
    if (editingCell || !restoreCellFocusRef.current) return;
    restoreCellFocusRef.current = false;
    gridScrollRef.current?.querySelector<HTMLTableCellElement>(
      `td[data-row-index="${focusableCell.row}"][data-column-index="${focusableCell.col}"]`,
    )?.focus();
  }, [editingCell, focusableCell.row, focusableCell.col, changes.length]);

  const filteredColumnOptions = useMemo(() => {
    const term = columnFinder.trim().toLocaleLowerCase();
    if (!term) return columnFinderOptions;
    return columnFinderOptions.filter((column) => column.label.toLocaleLowerCase().includes(term));
  }, [columnFinder, columnFinderOptions]);

  const toggleColumnVisibility = useCallback((columnIndex: number) => {
    setHiddenColumnIndexes((current) => {
      const next = new Set(current);
      if (next.has(columnIndex)) {
        next.delete(columnIndex);
      } else {
        next.add(columnIndex);
      }
      return next;
    });
  }, []);

  const focusColumn = useCallback((columnIndex: number) => {
    if (hiddenColumnIndexes.has(columnIndex)) return;
    setFocusedColumnIndex(columnIndex);
    if (columnFocusTimerRef.current !== null) window.clearTimeout(columnFocusTimerRef.current);

    const grid = gridScrollRef.current;
    const header = grid?.querySelector<HTMLTableCellElement>(`th[data-column-index="${columnIndex}"]`);
    if (grid && header) {
      grid.scrollTo({
        left: Math.max(0, header.offsetLeft - grid.clientWidth / 2 + header.offsetWidth / 2),
        behavior: "smooth",
      });
    }

    columnFocusTimerRef.current = window.setTimeout(() => {
      setFocusedColumnIndex(null);
      columnFocusTimerRef.current = null;
    }, 2_500);
  }, [hiddenColumnIndexes]);

  useEffect(() => () => {
    if (columnFocusTimerRef.current !== null) window.clearTimeout(columnFocusTimerRef.current);
  }, []);

  return (
    <Card
      className="omni-results-grid"
      style={{
        height: "100%",
        borderRadius: 0,
        background: tokens.colorNeutralBackground2,
        display: "flex",
        flexDirection: "column",
        padding: 0,
        gap: 0,
        minHeight: 0,
        overflow: "auto",
      }}
    >
      {csvOptionsDialog}
      <div className="omni-results-header">
        <TabList
          size="small"
          selectedValue={activeTab}
          onTabSelect={(_, data) => setActiveTab(data.value as "data" | "messages" | "plan" | "related")}
        >
          <Tab value="data" icon={<TableRegular fontSize={12} />}>{t("data")}</Tab>
          <Tab value="messages" icon={<ChatRegular fontSize={12} />}>{t("messages")}</Tab>
          {related && <Tab value="related" icon={<OpenRegular fontSize={12} />}>{t("related")}</Tab>}
          {planText && <Tab value="plan" icon={<WrenchRegular fontSize={12} />}>{t("plan")}</Tab>}
        </TabList>
        {activeTab === "data" && result?.documents !== undefined && <div className="omni-result-view" role="group" aria-label={t("resultView")}>
          <Button size="small" appearance={documentView ? "subtle" : "secondary"} icon={<TableRegular />} aria-pressed={!documentView} onClick={() => setResultView("table")}>{t("tableView")}</Button>
          <Button size="small" appearance={documentView ? "secondary" : "subtle"} icon={<DocumentRegular />} aria-pressed={documentView} onClick={() => setResultView("documents")}>{t("documentsView")}</Button>
        </div>}
        <span className={`omni-execution-status${error ? " is-error" : ""}`} role="status" aria-live="polite">
          {running ? <><Spinner size="tiny" />{t("running")}</> : error ? t("error") : notice && !result ? notice : result ? <><CheckmarkCircleRegular aria-hidden /><span className="omni-execution-label">{t("executionCompleted")} · </span>{formatDuration(result.elapsedMs)}</> : null}
        </span>
        {activeTab === "data" && result && editability && !editability.editable && (
          <Tooltip content={`${t("inlineEditingUnavailableText")}${editability.reason ? `: ${editability.reason}` : "."} ${gridKeyboardHelp}`} relationship="description">
            <span className="omni-readonly-status" role="status" tabIndex={0} aria-label={`${t("inlineEditingUnavailableText")}${editability.reason ? `: ${editability.reason}` : "."}`}>
              <LockClosedRegular aria-hidden />
              <span className="omni-readonly-label">{t("readOnly")}</span>
            </span>
          </Tooltip>
        )}
        {activeTab === "data" && result && (
          <>
            <div className="omni-results-inspect-actions" role="group" aria-label={t("filterData")}>
            <Input
              size="small"
              aria-label={t("filterData")}
              placeholder={t("filterData")}
              value={globalFilter}
              onChange={(_, data) => {
                setGlobalFilter(data.value);
                setPage(0);
              }}
              contentAfter={
                <>
                  {globalFilter && (
                    <Button
                      size="small"
                      appearance="transparent"
                      icon={<DismissRegular />}
                      aria-label={t("clearSearch")}
                      title={t("clearSearch")}
                      onClick={() => {
                        setGlobalFilter("");
                        setPage(0);
                      }}
                    />
                  )}
                  <FilterRegular aria-hidden="true" />
                </>
              }
              className="omni-results-filter"
            />
            {!documentView && <Popover positioning="below-end">
              <PopoverTrigger disableButtonEnhancement>
                <Button size="small" appearance="subtle" icon={<TableRegular />}>{t("columns")}</Button>
              </PopoverTrigger>
              <PopoverSurface
                style={{
                  width: 280,
                  padding: 12,
                  display: "flex",
                  flexDirection: "column",
                  gap: 8,
                }}
              >
                <Text weight="semibold">{t("columns")}</Text>
                <Input
                  aria-label={t("searchColumns")}
                  placeholder={t("searchColumns")}
                  value={columnFinder}
                  onChange={(_, data) => setColumnFinder(data.value)}
                />
                <div style={{ display: "flex", flexDirection: "column", gap: 2, maxHeight: 280, overflowY: "auto" }}>
                  {filteredColumnOptions.map((column) => (
                    <div key={column.index} style={{ display: "flex", alignItems: "center", gap: 4 }}>
                      <Checkbox
                        aria-label={`${t("columns")}: ${column.label}`}
                        checked={!hiddenColumnIndexes.has(column.index)}
                        onChange={() => toggleColumnVisibility(column.index)}
                      />
                      <Button
                        appearance="transparent"
                        disabled={hiddenColumnIndexes.has(column.index)}
                        onClick={() => focusColumn(column.index)}
                        style={{ justifyContent: "flex-start", flex: 1, minWidth: 0 }}
                      >
                        {column.label}
                      </Button>
                    </div>
                  ))}
                </div>
                <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>
                  {t("columnsHint")}
                </Text>
              </PopoverSurface>
            </Popover>}
            </div>
            <div className="omni-results-edit-actions">
            {gridCanEdit && (
              <Tooltip content={t("quickEditHint")} relationship="description">
                <Button
                  size="small"
                  appearance={quickEdit ? "primary" : "subtle"}
                  icon={<EditRegular />}
                  aria-pressed={quickEdit}
                  onClick={() => { saveQuickEdit(!quickEdit); setQuickEdit(!quickEdit); }}
                >
                  <span className="omni-quick-edit-label">{t("quickEdit")}</span>
                </Button>
              </Tooltip>
            )}
            {editability?.editable && onInsertRow && (
              addingRow ? (
                <div className="omni-new-row-actions">
                  <Button appearance="primary" onClick={() => void insertRow()} disabled={Object.keys(newRowValues).length === 0 || committing}>{t("insert")}</Button>
                  <Button appearance="subtle" onClick={() => { setAddingRow(false); setNewRowValues({}); }}>{t("cancel")}</Button>
                </div>
              ) : (
                <Button
                  appearance="outline"
                  icon={<AddRegular />}
                  aria-label={t("addRow")}
                  disabled={committing}
                  onClick={() => { setAddingRow(true); setNewRowValues({}); }}
                >
                  {t("addRow")}
                </Button>
              )
            )}
            {(changes.length > 0 || committing) && (
              <div className="omni-results-pending-actions" role="group" aria-label={t("apply")}>
                <Button
                  appearance="subtle"
                  aria-label={t("discardChanges")}
                  onClick={() => void discardChanges()}
                  disabled={committing}
                >
                  {t("discard")}
                </Button>
                <Button
                  appearance="primary"
                  onClick={() => void applyChanges()}
                  disabled={changes.length === 0 || committing}
                >
                  {committing ? t("applying") : `${t("apply")}${changes.length ? ` ${changes.length}` : ""}`}
                </Button>
              </div>
            )}
            </div>
            <div className="omni-results-export-actions" role="group" aria-label={t("export")}>
              <Tooltip content={t("exportCsv")} relationship="label">
                <Button size="small" appearance="subtle" aria-label={t("exportCsv")} icon={<ArrowDownloadRegular />} onClick={() => void handleExportCsv()} disabled={rows.length === 0} />
              </Tooltip>
              {onExportFullCsv && <Tooltip content={t("analysisExportCsvSafe")} relationship="description">
                <Button size="small" aria-label={t("analysisExportCsv")} appearance="subtle" onClick={() => { void requestCsvOptions().then((delimiter) => { if (delimiter !== null) return onExportFullCsv(delimiter); }); }} disabled={running}>
                  {t("analysisExportCsv")}
                </Button>
              </Tooltip>}
            </div>
          </>
        )}
      </div>

      <Toaster toasterId={toasterId} position="bottom-end" />
      {activeTab === "data" && result && !running && !documentView && <div className={`omni-results-keyboard-hint${gridCanEdit ? "" : " is-readonly"}`}>
        <Text id={keyboardHintId} size={200}>{gridKeyboardHelp}</Text>
        {(gridCanEdit || changes.length > 0 || committing) && <Text role="status" aria-live="polite" size={200}>
          {t("pendingChanges").replace("{count}", String(changes.length))}
        </Text>}
      </div>}

      <div ref={gridScrollRef} style={{ flex: "1 0 80px", minHeight: 80, overflow: "auto" }}>
        {activeTab === "data" && (
          <>
            {running ? (
              <div
                role="status"
                data-testid="query-running-indicator"
                aria-live="polite"
                style={{
                  minHeight: "100%",
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "center",
                  padding: 24,
                }}
              >
                <Spinner size="small" label={t("running")} />
              </div>
            ) : !result ? (
              error || notice || !emptyState ? <Text className="omni-empty-state" size={200}>
                {error ? t("queryFailedHint") : notice ?? t("queryReadyHint")}
              </Text> : <div className="omni-results-empty">
                <Text weight="semibold" size={400}>{t("resultsEmptyTitle")}</Text>
                <Text className="omni-results-empty-copy">{renderEmptyHint(emptyState.target
                  ? t("resultsEmptyRun").replace("{target}", emptyState.target).replace("{limit}", emptyState.limit.toLocaleString())
                  : t("resultsEmptyNoConnection"))}</Text>
                {emptyState.onOpenHistory && <Button appearance="transparent" size="small" className="omni-results-empty-link" onClick={emptyState.onOpenHistory}>{t("openHistory")}</Button>}
              </div>
            ) : (
              <>
              {filteredRows.length === 0 && <Text className="omni-empty-state" size={200}>
                {result.rows.length > 0 ? t("resultFilterEmpty") : result.rowsAffected !== undefined ? `${t("affectedRows")}: ${result.rowsAffected}` : t("queryEmptyHint")}
              </Text>}
              {documentView ? <div className="omni-documents" aria-label={t("documentsView")}>
                {pageRows.map(({ rowIndex }) => <article className="omni-document" key={rowIndex}>
                  <DocumentValue name={t("documentNumber").replace("{number}", String(rowIndex + 1))} value={result.documents![rowIndex]} expanded />
                </article>)}
              </div> : <table
                style={{
                  borderCollapse: "collapse",
                  fontSize: "var(--omni-grid-font, 12px)",
                  ...(columnsSized ? { width: tableWidth } : { minWidth: "100%" }),
                  tableLayout: "fixed",
                }}
              >
                {columnsSized && <colgroup>
                  {visibleColumns.map((col) => <col key={`${col.key}:${col.index}`} style={{ width: widthOf(col.index) }} />)}
                </colgroup>}
                <thead style={{ position: "sticky", top: 0, zIndex: 1 }}>
                  <tr>
                    {visibleColumns.map((col) => (
                      (() => {
                        const typeLabel = columnTypeLabel(col.dataType);
                        const description = columnComments[col.index]?.comment;
                        const sorted = sortColumn === col.index;
                        const selected = selectedColumnIndex === col.index;
                        return (
                          <th
                            key={`${col.key}:${col.index}`}
                            data-column-index={col.index}
                            data-numeric={columnTypeLabel(col.dataType) === "123" || undefined}
                            data-column-focused={focusedColumnIndex === col.index || undefined}
                            data-column-selected={selected || undefined}
                            onClick={() => selectColumn(col.index)}
                            aria-sort={sorted ? sortDirection : "none"}
                            title={`${t("connectionType")}: ${col.dataType}${col.editable ? ` · ${t("editableColumn")}` : ""}${description ? `\n${description}` : ""}`}
                            style={{
                              padding: "var(--omni-grid-head-py, 8px) 10px",
                              borderBottom: `1px solid ${tokens.colorNeutralStroke1}`,
                              textAlign: "left",
                              background:
                                focusedColumnIndex === col.index
                                  ? tokens.colorPaletteYellowBackground2
                                  : selected ? tokens.colorNeutralBackground3Selected : tokens.colorNeutralBackground3,
                              boxShadow: selected ? `inset 0 -2px 0 ${tokens.colorBrandStroke1}` : undefined,
                              whiteSpace: "nowrap",
                              cursor: "pointer",
                              fontWeight: 600,
                              verticalAlign: "middle",
                              position: "relative",
                              overflow: columnsSized ? "hidden" : undefined,
                            }}
                          >
                            <div className="omni-result-head">
                              <Button appearance="transparent" size="small" className="omni-result-column-name"
                                aria-label={t("selectColumn").replace("{column}", col.name)}
                                aria-pressed={selected}
                                onClick={(event) => { event.stopPropagation(); selectColumn(col.index); }}>
                                <span
                                  aria-hidden="true"
                                  style={{
                                    color: tokens.colorPaletteYellowForeground1,
                                    fontSize: typeLabel === "data" ? 14 : 10,
                                    fontWeight: 700,
                                    letterSpacing: "-0.02em",
                                    lineHeight: 1,
                                    minWidth: 24,
                                    textAlign: "center",
                                  }}
                                >
                                  {typeLabel === "data" ? <CalendarLtrRegular /> : typeLabel}
                                </span>
                                <span className="omni-result-column-label">{col.name}</span>
                              </Button>
                              <Button appearance="transparent" size="small" className="omni-result-sort"
                                data-sorted={sorted || undefined}
                                aria-label={t("sortByColumn").replace("{column}", col.name)}
                                title={t("sortByColumn").replace("{column}", col.name)}
                                icon={sorted ? (sortDirection === "ascending" ? <ArrowSortUpRegular /> : <ArrowSortDownRegular />) : <ArrowSortRegular />}
                                onClick={(event) => { event.stopPropagation(); handleSort(col.index); }} />
                            </div>
                            <span
                              className="omni-col-resize-handle"
                              role="separator"
                              aria-orientation="vertical"
                              aria-label={t("resizeColumn").replace("{column}", col.name)}
                              aria-valuenow={columnsSized ? widthOf(col.index) : undefined}
                              aria-valuemin={MIN_COLUMN_WIDTH}
                              aria-valuemax={MAX_COLUMN_WIDTH}
                              tabIndex={0}
                              onPointerDown={(event) => startColumnResize(event, col.index)}
                              onClick={(event) => event.stopPropagation()}
                              onDoubleClick={(event) => { event.stopPropagation(); autoFitColumn(col.index); }}
                              onKeyDown={(event) => resizeColumnByKeyboard(event, col.index)}
                            />
                          </th>
                        );
                      })()
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {addingRow && (
                    <tr data-testid="new-row" style={{ background: tokens.colorPaletteYellowBackground2 }}>
                      {visibleColumns.map((col) => (
                        <td key={`new:${col.index}`} style={{ padding: "var(--omni-grid-cell-py, 4px) 10px", borderBottom: `1px solid ${tokens.colorNeutralStroke1}` }}>
                          {col.editable ? (
                            <Input
                              aria-label={`${t("newRowValue")} ${col.name}`}
                              placeholder={t("defaultValue")}
                              value={newRowValues[col.index] ?? ""}
                              onChange={(_, data) => setNewRowValues((current) => ({ ...current, [col.index]: data.value }))}
                              onKeyDown={(event) => {
                                if (event.key === "Enter") void insertRow();
                                if (event.key === "Escape") {
                                  setAddingRow(false);
                                  setNewRowValues({});
                                }
                              }}
                            />
                          ) : <Text size={200}>—</Text>}
                        </td>
                      ))}
                    </tr>
                  )}
                  {pageRows.map(({ row, rowIndex: originalRowIndex }, displayRowIndex) => (
                    <tr
                      key={originalRowIndex}
                    >
                      {visibleColumns.map((col) => {
                        const cellKey = `${originalRowIndex}:${col.index}`;
                        const cellValue = changeByCell.get(cellKey) ?? row[col.index];
                        const isEditing =
                          editingCell && editingCell.row === originalRowIndex && editingCell.col === col.index;
                        return (
                          <td
                            key={`${col.key}:${col.index}`}
                            data-row-index={originalRowIndex}
                            data-column-index={col.index}
                            data-numeric={columnTypeLabel(col.dataType) === "123" || undefined}
                            data-selected={activeCell?.row === originalRowIndex && activeCell.col === col.index || undefined}
                            tabIndex={!isEditing && focusableCell.row === originalRowIndex && focusableCell.col === col.index ? 0 : -1}
                            aria-describedby={keyboardHintId}
                            onFocus={() => {
                              setActiveCell({ row: originalRowIndex, col: col.index });
                              if (selectedColumnIndex !== col.index) selectColumn(col.index);
                            }}
                            onKeyDown={(event) => {
                              if (event.target !== event.currentTarget) return;
                              if (event.key === "Enter" || event.key === "F2") {
                                event.preventDefault();
                                startEdit(displayRowIndex, col.index);
                                return;
                              }
                              let nextRow = displayRowIndex;
                              let nextCol = visibleColumns.findIndex((item) => item.index === col.index);
                              switch (event.key) {
                                case "ArrowDown": nextRow++; break;
                                case "ArrowUp": nextRow--; break;
                                case "ArrowRight": nextCol++; break;
                                case "ArrowLeft": nextCol--; break;
                                case "Home": nextCol = 0; if (event.ctrlKey) nextRow = 0; break;
                                case "End": nextCol = visibleColumns.length - 1; if (event.ctrlKey) nextRow = pageRows.length - 1; break;
                                default: return;
                              }
                              event.preventDefault();
                              nextRow = Math.max(0, Math.min(pageRows.length - 1, nextRow));
                              nextCol = Math.max(0, Math.min(visibleColumns.length - 1, nextCol));
                              gridScrollRef.current?.querySelector<HTMLTableCellElement>(
                                `td[data-row-index="${pageRows[nextRow]?.rowIndex}"][data-column-index="${visibleColumns[nextCol]?.index}"]`,
                              )?.focus();
                            }}
                            data-column-focused={focusedColumnIndex === col.index || undefined}
                            style={{
                              padding: "var(--omni-grid-cell-py, 4px) 10px",
                              borderBottom: `1px solid ${tokens.colorNeutralStroke1}`,
                              whiteSpace: "nowrap",
                              overflow: columnsSized ? "hidden" : undefined,
                              background:
                                focusedColumnIndex === col.index
                                  ? tokens.colorPaletteYellowBackground2
                                  : selectedColumnIndex === col.index ? tokens.colorSubtleBackgroundHover : undefined,
                              color: tokens.colorNeutralForeground1,
                              cursor: quickEdit && col.editable ? "text" : "default",
                            }}
                            onClick={(e) => {
                              // Input clicks must not bubble back into the cell
                              // activation path and recreate/reset the editor.
                              if ((e.target as HTMLElement).closest("input")) return;
                              e.stopPropagation();
                              setActiveCell({ row: originalRowIndex, col: col.index });
                              e.currentTarget.focus();
                              if (quickEdit && col.editable) startEdit(displayRowIndex, col.index);
                            }}
                            onDoubleClick={(e) => {
                              if ((e.target as HTMLElement).closest("input, button")) return;
                              if (col.editable) startEdit(displayRowIndex, col.index);
                            }}
                          >
                            {isEditing ? (
                              <Input
                                autoFocus
                                aria-label={t("editCellValue").replace("{column}", col.name).replace("{row}", String(originalRowIndex + 1))}
                                value={editingCell.value}
                                onChange={(_, data) => setEditingCell({ ...editingCell, value: data.value })}
                                onBlur={commitEdit}
                                onKeyDown={(e) => {
                                  e.stopPropagation();
                                  if (e.key === "Enter" || e.key === "Escape") {
                                    e.preventDefault();
                                    restoreCellFocusRef.current = true;
                                    if (e.key === "Enter") void commitEdit();
                                    else cancelEdit();
                                  }
                                }}
                                style={{ minWidth: 60 }}
                              />
                            ) : (
                              <div
                                style={{
                                  display: "flex",
                                  alignItems: "center",
                                  gap: 4,
                                  whiteSpace: "nowrap",
                                  padding: "var(--omni-grid-value-py, 2px) 0",
                                  background: changeByCell.has(cellKey) ? tokens.colorPaletteYellowBackground1 : undefined,
                                  color: changeByCell.has(cellKey)
                                    ? tokens.colorPaletteYellowForeground2
                                    : undefined,
                                  borderRadius: 2,
                                }}
                              >
                                <span title={cellValue != null && typeof cellValue === "object" ? serializeCellValue(cellValue) : undefined} style={{ fontVariantNumeric: "tabular-nums", minWidth: 0, overflow: "hidden", textOverflow: "ellipsis" }}>{cellValue == null && !changeByCell.has(cellKey)
                                  // NULL must not look like an empty string.
                                  ? <span className="omni-null-value">NULL</span>
                                  : serializeCellValue(cellValue, true)}</span>
                                {cellValue != null && foreignKeyColumns[col.index] && onLookupRelated && (typeof cellValue === "string" || typeof cellValue === "number" || typeof cellValue === "boolean") && (
                                  <Button size="small" appearance="subtle" icon={<OpenRegular fontSize={12} />}
                                    aria-label={`${t("openRelated")}: ${serializeCellValue(cellValue)}`}
                                    title={`${t("openRelated")}: ${foreignKeyColumns[col.index]?.schema}.${foreignKeyColumns[col.index]?.table}`}
                                    onClick={(event) => { event.stopPropagation(); void lookupRelated(col.index, cellValue); }}
                                    onKeyDown={(event) => event.stopPropagation()} />
                                )}
                              </div>
                            )}
                          </td>
                        );
                      })}
                    </tr>
                  ))}
                </tbody>
              </table>}
              </>
            )}
          </>
        )}

        {activeTab === "related" && related && (
          <div style={{ padding: 16, overflow: "auto", flex: 1 }}>
            <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", marginBottom: 12 }}>
              <Text weight="semibold">{related.title}</Text>
              <Button size="small" appearance="subtle" icon={<DismissRegular />} aria-label={t("closeRelated")} onClick={() => { relatedRequestRef.current += 1; setRelated(null); setActiveTab("data"); }} />
            </div>
            {related.loading ? <Spinner label={t("loading")} /> : related.error ? <Text style={{ color: tokens.colorPaletteRedForeground1 }}>{related.error}</Text>
              : related.result?.rows.length ? related.result.rows.map((row, rowIndex) => (
                <table key={rowIndex} style={{ borderCollapse: "collapse", width: "100%", marginBottom: 12 }}><tbody>
                  {related.result?.columns.map((column, columnIndex) => (
                    <tr key={columnIndex}><th style={{ textAlign: "left", padding: 6, borderBottom: `1px solid ${tokens.colorNeutralStroke1}` }}>{column.name}</th>
                      <td style={{ padding: 6, borderBottom: `1px solid ${tokens.colorNeutralStroke1}` }}>{serializeCellValue(row[columnIndex], true)}</td></tr>
                  ))}
                </tbody></table>
              )) : <Text>{t("relatedNotFound")}</Text>}
          </div>
        )}

        {activeTab === "messages" && (
          <div style={{ padding: 16 }}>
            {error ? (
              <Text role="alert" style={{ color: tokens.colorPaletteRedForeground1 }}>{error}</Text>
            ) : notice && !result ? (
              <Text>{notice}</Text>
            ) : result ? (
              <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
                <Text>
                  {result.rowsAffected !== undefined
                    ? `${t("affectedRows")}: ${result.rowsAffected}`
                    : `${t("returnedRows")}: ${result.rows.length}`}
                </Text>
                <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>
                  {t("elapsed")}: {formatDuration(result.elapsedMs)}
                </Text>
                {result.rowsMoreAvailable && (
                  <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>
                    {t("moreRows")}
                  </Text>
                )}
              </div>
            ) : (
              <Text className="omni-empty-state" size={200}>
                {t("noMessages")}
              </Text>
            )}
          </div>
        )}

        {activeTab === "plan" && planText && (
          <pre
            style={{
              padding: 16,
              margin: 0,
              fontSize: 12,
              whiteSpace: "pre-wrap",
              fontFamily: "monospace",
              color: tokens.colorNeutralForeground1,
            }}
          >
            {formattedPlan}
          </pre>
        )}
      </div>

      {activeTab === "data" && result && sortedRows.length > 0 && (
        <div
          style={{
            display: "flex",
            flexShrink: 0,
            alignItems: "center",
            justifyContent: "space-between",
            padding: "6px 12px",
            borderTop: `1px solid ${tokens.colorNeutralStroke1}`,
            gap: 8,
          }}
        >
          <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>
            {sortedRows.length} {t("of")} {rows.length} {t(documentView ? "documentsView" : "rows")}
          </Text>
          <div style={{ display: "flex", alignItems: "center", gap: 4 }}>
            <Button
              icon={<ChevronLeftRegular />}
              aria-label={t("previousPage")}
              appearance="subtle"
              disabled={page <= 0}
              onClick={() => setPage((p) => Math.max(0, p - 1))}
            />
            <Text size={200}>
              {page + 1} / {totalPages}
            </Text>
            <Button
              icon={<ChevronRightRegular />}
              aria-label={t("nextPage")}
              appearance="subtle"
              disabled={page >= totalPages - 1}
              onClick={() => setPage((p) => Math.min(totalPages - 1, p + 1))}
            />
          </div>
        </div>
      )}
    </Card>
  );
}

/** Renders "{shortcut}" in an empty-state hint as Ctrl + Enter key caps. */
function renderEmptyHint(text: string) {
  const [before, after = ""] = text.split("{shortcut}");
  return <>{before}<kbd>Ctrl</kbd> + <kbd>Enter</kbd>{after}</>;
}

/** JSON plans (PostgreSQL, MySQL) and SHOWPLAN XML (SQL Server) arrive on one line; indent them. */
function formatPlanText(plan: string): string {
  const trimmed = plan.trim();
  if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
    try {
      return JSON.stringify(JSON.parse(trimmed), null, 2);
    } catch {
      return plan;
    }
  }
  if (trimmed.startsWith("<") && !trimmed.includes("\n")) {
    let depth = 0;
    return trimmed.replace(/>\s*</gu, ">\n<").split("\n").map((line) => {
      if (/^<\//u.test(line)) depth = Math.max(0, depth - 1);
      const indented = `${"  ".repeat(depth)}${line}`;
      if (/^<[^!?/][^>]*[^/]>$/u.test(line) && !/<\/[^>]+>$/u.test(line.slice(1))) depth += 1;
      return indented;
    }).join("\n");
  }
  return plan;
}
