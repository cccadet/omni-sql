import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Button, Combobox, Dialog,DialogActions, DialogBody, DialogContent, DialogSurface, DialogTitle, Dropdown, Input, Menu, MenuDivider, MenuItem, MenuList, MenuPopover, MenuTrigger, MessageBar, MessageBarBody, Option, Radio, RadioGroup, Text, Title1, tokens } from "@fluentui/react-components";
import { AddRegular, AppsListRegular, FolderRegular, ArrowSwapRegular, ArrowSyncRegular, SignOutRegular, BookRegular, DatabaseRegular, DocumentArrowUpRegular, FolderOpenRegular, HistoryRegular, NavigationRegular, PanelLeftRegular, SaveRegular, SettingsRegular, WeatherSunnyRegular, WeatherMoonRegular } from "@fluentui/react-icons";
import { getVersion } from "@tauri-apps/api/app";
import { Channel, invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { check, type DownloadEvent } from "@tauri-apps/plugin-updater";
import { useEditorMonacoTheme, type ThemeName } from "./theme";
import type { Density } from "./lib/density";
import { LONG_QUERY_NOTIFY_MS, loadDesktopNotificationsEnabled, notifyDesktop, saveDesktopNotificationsEnabled } from "./lib/desktop-notify";
import { loadUpdateChannel, saveUpdateChannel, type UpdateChannel } from "./lib/update-channel";
import { loadLinkedTablesEnabled, saveLinkedTablesEnabled } from "./lib/experimental";
import { columnCommentAt, loadColumnCommentsEnabled, saveColumnCommentsEnabled } from "./lib/column-comment";
import { useSession, makeTab } from "./hooks/useSession";
import { useTabState } from "./hooks/useTabState";
import { DumpDialog, type DumpTarget } from "./components/DumpDialog";
import { S3TableInfoDialog, type S3TableInfoState } from "./components/S3TableInfoDialog";
import { useConnections } from "./hooks/useConnections";
import { Toolbar } from "./components/Toolbar";
import { TabBar } from "./components/TabBar";
import { Sidebar } from "./components/Sidebar";
import { DuckDbIcon } from "./components/DuckDbIcon";
import { DIALECT_LABELS } from "./lib/dialect-labels";
import { ConnectionSwitcher } from "./components/ConnectionSwitcher";
import { ManageConnectionsDialog } from "./components/ManageConnectionsDialog";
import { ConnectionImportDialog } from "./components/ConnectionImportDialog";
import { buildConnectionExport } from "./lib/connection-import";
import { loadConnectionUsage, recordConnectionUse } from "./lib/recent-connections";
import { sortByName } from "./lib/sort-by-name";
import { usesCustomTitleBar, WindowControls, WindowResizeHandles } from "./components/WindowControls";
import { Editor, type EditorHandle } from "./components/Editor";
import { ResultsGrid, type GridColumnSelection } from "./components/ResultsGrid";
import { StatusBar, type ConnectionHealth, type McpVisualState, type UpdateCheckStatus, type UpdateInfo } from "./components/StatusBar";
import { McpEditDialog, type McpEditProposal } from "./components/McpEditDialog";
import { BackgroundProcessesDialog } from "./components/BackgroundProcessesDialog";
import { MemoryLimitDialog } from "./components/MemoryLimitDialog";
import { applyAnalysisMemoryLimit, DEFAULT_ANALYSIS_MEMORY_LIMIT_MB, loadAnalysisMemoryLimit, saveAnalysisMemoryLimit } from "./lib/analysis-memory";
import { ConnectionDialog } from "./components/ConnectionDialog";
import { FormatSettings } from "./components/FormatSettings";
import { HistoryPanel, type HistoryEntry } from "./components/HistoryPanel";
import { VariablesDialog } from "./components/VariablesDialog";
import { SqlCommandLibrary } from "./components/SqlCommandLibrary";
import { ExecutionRiskDialog } from "./components/ExecutionRiskDialog";
import { loadFormatterSettings, saveFormatterSettings, type FormatterSettings } from "./lib/format-sql";
import { backend, type ConnectionEntry, type ConnectionGroup, type RelationColumn, type RelationInfo, type SqlDiagnostic } from "./lib/backend";
import { splitStatements } from "./lib/sql-statements";
import { buildCtePreview, type CtePreview } from "./lib/cte-preview";
import { extractVariablesUnion, substituteVariables } from "./lib/sql-variables";
import { MCP_MAX_ERROR_MESSAGE_BYTES, MCP_MAX_SQL_BYTES, connectionMcpAccess, connectionMcpApproval, type DialectId, type FunctionDef, type McpSchemaSummaryRelation, type McpToolResultByName, type McpToolArgsByName, type QueryResult, type RowEditability, type SqlExecutionError } from "@omni-sql/ts-types";
import { analyzeExecutionRisk, analyzeReadOnlySql, type ExecutionRiskAnalysis, type Suggestion } from "@omni-sql/autocomplete-engine";
import { basenameNoExt, exportConnectionsFile, pickAnalysisExportPath, pickAnalysisImportPath, openSqlFile, saveSqlFile } from "./lib/file-io";
import { useLanguage, type TranslationKey } from "./i18n";
import { useCsvOptions } from "./components/CsvOptionsDialog";
import { McpUiBridge, type McpExecutionOutcome, type McpUiConnection, type McpUiState } from "./lib/mcp-ui-bridge";
import { EnvironmentBadge, environmentName, findConnectionEnvironment } from "./components/Environments";
import { useEnvironments, type EnvironmentDefinition } from "./lib/environments";
import { localizeSuggestionLabels } from "./lib/localize-suggestions";
import { cancelAnalysis, clearLinkedCache, dropAnalysisDataset, exportAnalysis, getAnalysisOperationStatus, importAnalysisFile, importQueryResult, importQuerySource, importS3CatalogQuery, linkQuerySource, listAnalysisDatasets, getS3TableInfo, listAnalysisS3, renameAnalysisDataset, runMongoSql, runAnalysis, runS3CatalogQuery, suggestAnalysisDatasetName, type AnalysisOperationStatus, type DatasetRef, type LinkedFetch } from "./lib/analysis";
import { s3Buckets } from "./lib/s3-buckets";
import { discoverConfiguredS3Tables, duckLakeCandidatePrefixes, resolveDuckLakeSource, selectReferencedS3Sources, type S3DiscoveryCredentials, type S3TableSource } from "./lib/s3-sources";
import { mongoCommandSql } from "./lib/mongo-command";
import { initialMongoQuery, mongoSuggestions } from "./lib/mongo-autocomplete";
import { s3ReferencedRelations, s3Suggestions } from "./lib/s3-autocomplete";
import type { McpStatusResult } from "@omni-sql/ts-types";

const HISTORY_KEY = "omni-sql:history";
/** Longest catalog comment sent to MCP clients per table or column. */
const MCP_COMMENT_CHARS = 500;
const CHECK_FOR_UPDATES_EVENT = "check-for-updates";
const SHOW_PROCESSES_EVENT = "show-background-processes";
const NATIVE_MENU_EVENT = "native-menu-action";
const MCP_PROPOSAL_SAFETY_WINDOW_MS = 1_000;
const TRUSTED_WARNING_CONNECTIONS_KEY = "omni-sql:trusted-warning-connections";

const HISTORY_MAX_ENTRIES = 200;
const historyTextEncoder = new TextEncoder();


function supportsInAppUpdate(): boolean {
  return /Windows/u.test(navigator.userAgent);
}

function connectionDatabase(connection: ConnectionEntry | null): string | null {
  if (!connection) return null;
  try {
    if (connection.endpoint.includes("://")) {
      const url = new URL(connection.endpoint);
      return decodeURIComponent(url.pathname.replace(/^\//u, "")) || url.hostname || null;
    }
  } catch {
    // JDBC and driver-specific endpoints are handled by the simple fallback.
  }
  const path = connection.endpoint.split(/[/?#]/u)[1];
  return path ? decodeURIComponent(path) : null;
}

function loadTrustedWarningConnections(): Set<string> {
  try {
    const value: unknown = JSON.parse(localStorage.getItem(TRUSTED_WARNING_CONNECTIONS_KEY) ?? "[]");
    return new Set(Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : []);
  } catch {
    return new Set();
  }
}

function saveTrustedWarningConnections(connections: ReadonlySet<string>): void {
  try {
    localStorage.setItem(TRUSTED_WARNING_CONNECTIONS_KEY, JSON.stringify([...connections]));
  } catch {
    // localStorage can be unavailable in restricted webviews.
  }
}

function toMcpUiConnection(connection: ConnectionEntry, environments: readonly EnvironmentDefinition[], t: (key: TranslationKey) => string): McpUiConnection {
  const environment = findConnectionEnvironment(connection, environments);
  const name = environment ? environmentName(environment, t).trim() : "";
  return {
    id: connection.id,
    label: connection.label,
    dialect: connection.dialect,
    mcpAccess: connectionMcpAccess(connection),
    mcpApproval: connectionMcpApproval(connection),
    ...(environment ? { environment: { id: environment.id, name: name || environment.id } } : {}),
  };
}

interface ActiveQuery {
  tabId: string;
  sequence: number;
  connectionId: string;
  engineOperationId: string | null;
  abortController: AbortController;
  cancelPromise: Promise<void> | null;
  cancelSettled: boolean;
  finished: boolean;
}


function makeHistoryId(): string {
  return `hist-${crypto.randomUUID()}`;
}

function isHistorySql(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0 &&
    historyTextEncoder.encode(value).byteLength <= MCP_MAX_SQL_BYTES;
}

function restoreHistoryEntry(value: unknown): Omit<HistoryEntry, "id"> | null {
  if (typeof value === "string") return isHistorySql(value) ? { sql: value } : null;
  if (value === null || typeof value !== "object" || Array.isArray(value) || !("sql" in value)) return null;
  const record = value as { sql: unknown; ok?: unknown; status?: unknown; executedAt?: unknown };
  if (!isHistorySql(record.sql)) return null;
  const ok = typeof record.ok === "boolean"
    ? record.ok
    : record.status === "success" || record.status === "ok"
      ? true
      : record.status === "failure" || record.status === "error"
        ? false
        : undefined;
  const executedAt = typeof record.executedAt === "string" && !Number.isNaN(Date.parse(record.executedAt))
    ? record.executedAt
    : undefined;
  return { sql: record.sql, ...(ok === undefined ? {} : { ok }), ...(executedAt ? { executedAt } : {}) };
}

function persistableHistoryEntry(value: HistoryEntry): Omit<HistoryEntry, "id"> | null {
  if (!isHistorySql(value.sql)) return null;
  return {
    sql: value.sql,
    ...(typeof value.ok === "boolean" ? { ok: value.ok } : {}),
    ...(value.executedAt && !Number.isNaN(Date.parse(value.executedAt)) ? { executedAt: value.executedAt } : {}),
  };
}

function loadHistory(): HistoryEntry[] {
  try {
    const raw = localStorage.getItem(HISTORY_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    // History used to contain execution metadata. Keep only its SQL when
    // reading older sessions, while preserving a known success/failure value.
    return parsed.slice(0, HISTORY_MAX_ENTRIES).flatMap((item) => {
      const restored = restoreHistoryEntry(item);
      return restored ? [{ id: makeHistoryId(), ...restored }] : [];
    });
  } catch {
    return [];
  }
}

function saveHistory(entries: HistoryEntry[]) {
  try {
    const stored = entries
      .slice(0, HISTORY_MAX_ENTRIES)
      .flatMap((entry) => {
        const safeEntry = persistableHistoryEntry(entry);
        return safeEntry ? [safeEntry] : [];
      });
    localStorage.setItem(HISTORY_KEY, JSON.stringify(stored));
  } catch {
    // localStorage indisponível/cheio
  }
}

function boundedErrorText(value: string): string {
  if (new TextEncoder().encode(value).byteLength <= MCP_MAX_ERROR_MESSAGE_BYTES) return value || "SQL execution failed";
  const characters = [...value];
  while (characters.length > 0 && new TextEncoder().encode(characters.join("")).byteLength > MCP_MAX_ERROR_MESSAGE_BYTES) {
    characters.pop();
  }
  return characters.join("") || "SQL execution failed";
}

function sqlExecutionErrorFrom(error: unknown): SqlExecutionError {
  const message = boundedErrorText(error instanceof Error ? error.message : "SQL execution failed");
  const code = error && typeof error === "object" && "code" in error
    ? (error as { code?: unknown }).code
    : undefined;
  return {
    message,
    ...(typeof code === "string" || typeof code === "number" ? { code: boundedErrorText(String(code)) } : {}),
  };
}

function matchingDiagnostic(
  diagnostics: readonly SqlDiagnostic[],
  message: string,
): SqlDiagnostic | undefined {
  const errors = diagnostics.filter((diagnostic) => diagnostic.severity === "error");
  return errors.find((diagnostic) => diagnostic.message === message ||
    diagnostic.message.includes(message) || message.includes(diagnostic.message)) ?? errors[0];
}

function diagnosticPosition(diagnostic: { start: number; end: number }): SqlExecutionError["position"] | undefined {
  if (!Number.isSafeInteger(diagnostic.start) || diagnostic.start < 0) return undefined;
  if (!Number.isSafeInteger(diagnostic.end) || diagnostic.end < diagnostic.start) return { start: diagnostic.start };
  return { start: diagnostic.start, end: diagnostic.end };
}

const CTE_PREVIEW_ERRORS = {
  "no-cte": "ctePreviewNoCte",
  incomplete: "ctePreviewIncomplete",
  unsupported: "ctePreviewUnsupported",
  "data-modifying": "ctePreviewDataModifying",
} as const satisfies Record<Extract<CtePreview, { ok: false }>["reason"], TranslationKey>;

export interface AppProps {
  themeName: ThemeName;
  onToggleTheme: () => void;
  density?: Density;
  onDensityChange?: (density: Density) => void;
}

export default function App({ themeName: name, onToggleTheme: toggle, density, onDensityChange }: AppProps) {
  const { language, t } = useLanguage();
  const { requestCsvOptions, csvOptionsDialog } = useCsvOptions();
  const { tabs, activeTabId, setTabs, addTab, closeTab, selectTab, updateTabSql, renameTab, updateTab, getTabRevision, compareAndSwapTabSql } = useSession();
  const { connections, error: connectionsError, loadConnections } = useConnections();
  const [connectionGroups, setConnectionGroups] = useState<ConnectionGroup[]>([]);
  const [connectionUsage, setConnectionUsage] = useState(loadConnectionUsage);
  const [manageConnectionsOpen, setManageConnectionsOpen] = useState(false);
  const [connectionImportOpen, setConnectionImportOpen] = useState(false);
  const editorRef = useRef<EditorHandle | null>(null);
  const [resultsPercent, setResultsPercent] = useState(60);
  const resultsDrag = useRef<{ y: number; height: number; total: number } | null>(null);

  const [dialogOpen, setDialogOpen] = useState(false);
  const [backgroundProcessesOpen, setBackgroundProcessesOpen] = useState(false);
  const [analysisDataset, setAnalysisDataset] = useState<DatasetRef | null>(null);
  const [localDatasets, setLocalDatasets] = useState<DatasetRef[]>([]);
  const [localDatasetsLoading, setLocalDatasetsLoading] = useState(false);
  const [localDatasetsError, setLocalDatasetsError] = useState(false);
  const [localDatasetsRevision, setLocalDatasetsRevision] = useState(0);
  const [analysisImporting, setAnalysisImporting] = useState(false);
  const [analysisImportOperationId, setAnalysisImportOperationId] = useState<string | null>(null);
  const [analysisImportStatus, setAnalysisImportStatus] = useState<AnalysisOperationStatus | null>(null);
  const [analysisImportOpen, setAnalysisImportOpen] = useState(false);
  const [mcpDialogOpen, setMcpDialogOpen] = useState(false);
  const [memoryLimitMb, setMemoryLimitMb] = useState(loadAnalysisMemoryLimit);
  const [memoryLimitOpen, setMemoryLimitOpen] = useState(false);
  const [analysisImportError, setAnalysisImportError] = useState<string | null>(null);
  const [crossSourceOpen, setCrossSourceOpen] = useState(false);
  const [crossSourceConnectionId, setCrossSourceConnectionId] = useState("");
  const [crossSourceSearch, setCrossSourceSearch] = useState("");
  const [crossSourceSql, setCrossSourceSql] = useState("");
  const [crossSourceRelations, setCrossSourceRelations] = useState<RelationInfo[]>([]);
  const [crossSourceError, setCrossSourceError] = useState<string | null>(null);
  const [crossSourceBusy, setCrossSourceBusy] = useState(false);
  const [crossSourceLimit, setCrossSourceLimit] = useState(10000);
  const [crossSourceAllRows, setCrossSourceAllRows] = useState(false);
  const [linkedTablesEnabled, setLinkedTablesEnabled] = useState(loadLinkedTablesEnabled);
  const [columnCommentsEnabled, setColumnCommentsEnabled] = useState(loadColumnCommentsEnabled);
  const [crossSourceLink, setCrossSourceLink] = useState(true);
  const [analysisSelection, setAnalysisSelection] = useState<"full" | "first_n" | "reservoir">("full");
  const [analysisLoadOrigin, setAnalysisLoadOrigin] = useState<"displayed" | "source">("source");
  const [analysisSampleRows, setAnalysisSampleRows] = useState(1_000);
  const [analysisSourceSql, setAnalysisSourceSql, pruneAnalysisSourceSql] = useTabState<string | null>(activeTabId, null);
  const [editingConfig, setEditingConfig] = useState<ConnectionEntry | null>(null);
  const [duplicatingConnection, setDuplicatingConnection] = useState(false);
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [sidebarCache, setSidebarCache] = useState<Record<string, { schemas: string[]; relations: RelationInfo[]; functions: FunctionDef[] }>>({});
  const [s3Catalog, setS3Catalog] = useState<Record<string, ({ schema: string; name: string } & S3TableSource)[]>>({});
  const [s3DuckLakeCandidates, setS3DuckLakeCandidates] = useState<Record<string, string[]>>({});
  const [s3CatalogTruncated, setS3CatalogTruncated] = useState<Record<string, boolean>>({});
  const s3ColumnRequests = useRef(new Map<string, Promise<RelationColumn[]>>());
  const [s3Prefixes, setS3Prefixes] = useState<Record<string, string>>({});
  const [sidebarLoading, setSidebarLoading] = useState(false);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [history, setHistory] = useState<HistoryEntry[]>(loadHistory);
  const [formatSettingsOpen, setFormatSettingsOpen] = useState(false);
  const [desktopNotifications, setDesktopNotifications] = useState(loadDesktopNotificationsEnabled);
  // Beta builds ship for Windows only, so other platforms always follow stable.
  const [updateChannel, setUpdateChannel] = useState<UpdateChannel>(() => supportsInAppUpdate() ? loadUpdateChannel() : "stable");
  const updateChannelRef = useRef(updateChannel);
  updateChannelRef.current = updateChannel;
  const [commandLibraryOpen, setCommandLibraryOpen] = useState(false);
  const [formatterSettings, setFormatterSettings] = useState<FormatterSettings>(loadFormatterSettings);
  const [cursorPosition, setCursorPosition] = useState<{ line: number; column: number } | null>(null);
  const [busyMsg, setBusyMsg] = useState<string | null>(null);
  const [pendingConnectionSwitch, setPendingConnectionSwitch] = useState<string | null>(null);
  const transientStatusTimer = useRef<number | undefined>(undefined);
  /** Short confirmation in the status bar that clears itself. */
  const showTransientStatus = useCallback((message: string) => {
    window.clearTimeout(transientStatusTimer.current);
    setBusyMsg(message);
    transientStatusTimer.current = window.setTimeout(() => setBusyMsg((current) => current === message ? null : current), 4_000);
  }, []);
  const [metadataRefreshConfirmOpen, setMetadataRefreshConfirmOpen] = useState(false);
  const [metadataRefreshFailures, setMetadataRefreshFailures] = useState<Record<string, true>>({});
  const [metadataRefreshing, setMetadataRefreshing] = useState<Record<string, true>>({});
  // Results and execution state belong to each tab, so tabs can run queries side by side.
  const [result, setResult, pruneResult] = useTabState<QueryResult | null>(activeTabId, null);
  const [running, setRunning, pruneRunning] = useTabState(activeTabId, false);
  const [editability, setEditability, pruneEditability] = useTabState<RowEditability | null>(activeTabId, null);
  const [planText, setPlanText, prunePlanText] = useTabState<string | null>(activeTabId, null);
  const [pendingRun, setPendingRun] = useState<{
    sqls: string[];
    label: string;
    runAll: boolean;
  } | null>(null);
  const [variablesOpen, setVariablesOpen] = useState(false);
  const [variableNames, setVariableNames] = useState<string[]>([]);
  const [runAfterVariables, setRunAfterVariables] = useState<{ sqls: string[]; label: string; ctePreview?: string } | null>(null);
  const [pendingRiskRun, setPendingRiskRun] = useState<{ sqls: string[]; label: string; analysis: ExecutionRiskAnalysis; ctePreview?: string } | null>(null);
  /** Name of the CTE whose preview is in the results grid; null for normal runs. */
  const [ctePreviewName, setCtePreviewName, pruneCtePreviewName] = useTabState<string | null>(activeTabId, null);
  const [trustedWarningConnections, setTrustedWarningConnections] = useState(loadTrustedWarningConnections);
  const [diagnostics, setDiagnostics] = useState<SqlDiagnostic[]>([]);
  const [connectionHealth, setConnectionHealth] = useState<ConnectionHealth>("unknown");
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [appVersion, setAppVersion] = useState<string | undefined>(undefined);
  useEffect(() => {
    void getVersion().then(setAppVersion).catch(() => undefined);
  }, []);
  const [updateCheckStatus, setUpdateCheckStatus] = useState<UpdateCheckStatus | null>(null);
  // Portable copies cannot be replaced by the installer, so updates open the release page.
  const [portableInstall, setPortableInstall] = useState(false);
  const [mcpStatus, setMcpStatus] = useState<McpStatusResult | null>(null);
  const [mcpError, setMcpError] = useState<string | null>(null);
  const [mcpStarted, setMcpStarted] = useState(false);
  const [mcpProposal, setMcpProposal] = useState<McpEditProposal | null>(null);
  /** `connectionId` is the connection chosen in an execution approval. */
  const mcpProposalResolverRef = useRef<((outcome: "approved" | "rejected" | "stale", connectionId?: string) => void) | null>(null);
  const mcpStateRef = useRef<McpUiState>({ activeTab: null, activeConnection: null, connections: [], editor: null });
  const environments = useEnvironments();
  const mcpConnections = useMemo(
    () => connections.map((connection) => toMcpUiConnection(connection, environments, t)),
    [connections, environments, t],
  );
  const connectionHealthCheckRef = useRef(0);
  const executionSequenceRef = useRef(0);
  /** Latest execution sequence per tab; late results of older runs are dropped. */
  const latestSequenceRef = useRef(new Map<string, number>());
  const activeQueriesRef = useRef(new Map<string, ActiveQuery>());
  useEffect(() => {
    const live = new Set(tabs.map((tab) => tab.id));
    for (const prune of [pruneResult, pruneRunning, pruneEditability, prunePlanText, pruneCtePreviewName, pruneAnalysisSourceSql]) prune(live);
  }, [tabs, pruneResult, pruneRunning, pruneEditability, prunePlanText, pruneCtePreviewName, pruneAnalysisSourceSql]);

  const installUpdate = useCallback(async () => {
    const version = updateInfo?.version ?? "";
    if (!window.confirm(t("installUpdatePrompt").replace("{version}", version))) return;

    setUpdateCheckStatus({ state: "checking" });
    setBusyMsg(t("checkingForUpdates"));
    let downloaded = 0;
    let contentLength: number | undefined;
    const onDownloadEvent = (event: DownloadEvent) => {
      if (event.event === "Started") {
        contentLength = event.data.contentLength;
        setUpdateCheckStatus({ state: "downloading", percent: contentLength === 0 ? null : 0 });
      } else if (event.event === "Progress") {
        downloaded += event.data.chunkLength;
        const percent = contentLength
          ? Math.min(100, Math.round((downloaded / contentLength) * 100))
          : null;
        setUpdateCheckStatus({ state: "downloading", percent });
      } else {
        setUpdateCheckStatus({ state: "installing" });
      }
    };
    const reportCurrent = () => {
      setUpdateInfo({ available: false });
      setUpdateCheckStatus({ state: "up-to-date" });
    };
    try {
      if (updateChannel === "beta") {
        // Rust picks the newer of the beta and stable manifests, then downloads, stops sidecars and installs.
        const onEvent = new Channel<DownloadEvent>();
        onEvent.onmessage = onDownloadEvent;
        setBusyMsg(null);
        const installed = await invoke<string | null>("install_beta_update", { onEvent });
        if (!installed) reportCurrent();
        return;
      }
      const update = await check({ timeout: 30_000 });
      if (!update) {
        reportCurrent();
        return;
      }

      setBusyMsg(null);
      setUpdateCheckStatus({ state: "downloading", percent: null });
      await update.download(onDownloadEvent);
      setUpdateCheckStatus({ state: "installing" });
      await invoke("prepare_update_install");
      await update.install();
    } catch (error) {
      setUpdateCheckStatus({
        state: "error",
        message: `${t("updateInstallFailed")}: ${error instanceof Error ? error.message : String(error)}`,
      });
    } finally {
      setBusyMsg(null);
    }
  }, [t, updateInfo?.version, updateChannel]);

  useEffect(() => {
    void invoke<boolean>("is_portable_install")
      .then((portable) => setPortableInstall(portable === true))
      .catch(() => undefined);
  }, []);

  // Re-checks when the channel changes, so opting into beta shows a pending beta right away.
  useEffect(() => {
    let cancelled = false;
    void getVersion()
      .then((currentVersion) => backend.call<UpdateInfo>("update.check", { currentVersion, channel: updateChannel }))
      .then((info) => { if (!cancelled) setUpdateInfo(info); })
      .catch(() => undefined);
    return () => { cancelled = true; };
  }, [updateChannel]);

  useEffect(() => {
    let cancelled = false;
    let checking = false;
    let unlisten: (() => void) | null = null;
    void listen(CHECK_FOR_UPDATES_EVENT, async () => {
      if (cancelled || checking) return;
      checking = true;
      setUpdateInfo(null);
      setUpdateCheckStatus({ state: "checking" });
      setBusyMsg(t("checkingForUpdates"));
      try {
        const currentVersion = await getVersion();
        const info = await backend.call<UpdateInfo>("update.check", { currentVersion, channel: updateChannelRef.current });
        if (cancelled) return;
        setUpdateInfo(info);
        setUpdateCheckStatus(info.available && info.version
          ? { state: "available", version: info.version }
          : { state: "up-to-date" });
      } catch (error) {
        if (!cancelled) {
          setUpdateCheckStatus({
            state: "error",
            message: `${t("updateCheckFailed")}: ${error instanceof Error ? error.message : String(error)}`,
          });
        }
      } finally {
        checking = false;
        if (!cancelled) setBusyMsg(null);
      }
    }).then((cleanup) => {
      if (cancelled) cleanup();
      else unlisten = cleanup;
    }).catch(() => undefined);
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [t]);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    void listen(SHOW_PROCESSES_EVENT, () => setBackgroundProcessesOpen(true))
      .then((cleanup) => { if (cancelled) cleanup(); else unlisten = cleanup; })
      .catch(() => undefined);
    return () => { cancelled = true; unlisten?.(); };
  }, []);

  useEffect(() => {
    void loadConnections();
  }, [loadConnections]);

  useEffect(() => {
    const key = "omni-sql-analysis-s3-sources";
    const raw = localStorage.getItem(key);
    if (!raw) return;
    void (async () => {
      const sources: unknown = JSON.parse(raw);
      if (!Array.isArray(sources)) return;
      const { configs } = await backend.call<{ configs: ConnectionEntry[] }>("connection.list", {});
      const registeredBuckets = new Set(configs.filter((config) => config.dialect === "s3").map((config) => config.endpoint));
      for (const source of sources) {
        if (!source || typeof source !== "object") continue;
        const entry = source as Record<string, unknown>;
        if (typeof entry.uri !== "string" || !/^s3:\/\/[^/@]+\/.+/.test(entry.uri)
          || !["csv", "parquet", "delta", "iceberg"].includes(String(entry.format))) continue;
        const bucket = entry.uri.match(/^s3:\/\/[^/]+/)?.[0] ?? entry.uri;
        if (registeredBuckets.has(bucket)) continue;
        await backend.call("connection.add", { config: {
          id: `conn-${crypto.randomUUID()}`, label: String(entry.name || entry.uri), dialect: "s3",
          endpoint: bucket, user: "", options: {
            region: String(entry.region ?? ""), endpoint: String(entry.endpoint ?? ""),
          },
        } });
        registeredBuckets.add(bucket);
      }
      localStorage.removeItem(key);
      await loadConnections();
    })().catch(() => undefined);
  }, [loadConnections]);

  const loadConnectionGroups = useCallback(async () => {
    try {
      const result = await backend.call<{ groups: ConnectionGroup[] }>("connectionGroup.list", {});
      setConnectionGroups(sortByName(result.groups, (group) => group.name));
    } catch {
      setConnectionGroups([]);
    }
  }, []);

  useEffect(() => {
    void loadConnectionGroups();
  }, [loadConnectionGroups]);

  useEffect(() => {
    if (connectionsError) {
      setBusyMsg(`${t("error")}: ${connectionsError}`);
    }
  }, [connectionsError, t]);

  useEffect(() => {
    saveHistory(history);
  }, [history]);

  useEffect(() => {
    if (!analysisImportOperationId) {
      setAnalysisImportStatus(null);
      return;
    }
    let stopped = false;
    const refresh = async () => {
      const status = await getAnalysisOperationStatus(analysisImportOperationId).catch(() => null);
      if (!stopped && status) setAnalysisImportStatus(status);
    };
    void refresh();
    const timer = window.setInterval(() => void refresh(), 300);
    return () => { stopped = true; window.clearInterval(timer); };
  }, [analysisImportOperationId]);

  const activeTab = tabs.find((t) => t.id === activeTabId) ?? tabs[0]!;
  const activeConnectionId = activeTab?.connectionId ?? null;

  const discoverS3Catalog = useCallback(async (s3: ConnectionEntry, prefixOverride?: string) => {
    const connectionId = s3.id;
    const credentials = await backend.call<S3DiscoveryCredentials>("connection.s3Credentials", { connectionId });
    const buckets = s3Buckets(s3);
    const candidates: string[] = [];
    let truncated = false;
    const sources = (await Promise.all(buckets.map(async (bucketUri) => {
      const listing = await listAnalysisS3({ uri: bucketUri, region: String(s3.options?.region ?? ""),
        endpoint: String(s3.options?.endpoint ?? "") || undefined, accessKeyId: credentials.accessKeyId || undefined,
        secretAccessKey: credentials.secretAccessKey, prefix: prefixOverride ?? s3Prefixes[connectionId] ?? "" });
      const objects = listing.objects;
      truncated ||= listing.truncated;
      const schema = bucketUri.slice(5);
      candidates.push(...duckLakeCandidatePrefixes(objects).filter((prefix) =>
        !(credentials.ducklakeMappings ?? []).some((mapping) => prefix === mapping.prefix || prefix.startsWith(`${mapping.prefix}/`))));
      const used = new Set<string>();
      const tables = await discoverConfiguredS3Tables(objects, bucketUri, String(s3.options?.region ?? ""),
        String(s3.options?.endpoint ?? "") || undefined, credentials);
      return tables.map((table) => {
        const base = table.format === "ducklake" ? `${table.tableSchema}__${table.tableName}` : (table.format === "iceberg" ? table.uri.split("/metadata/")[0]! : table.uri)
          .slice(bucketUri.length + 1).replace(/\.(?:csv|parquet)$/i, "").replaceAll("/", "__");
        let name = base;
        for (let suffix = 2; used.has(name.toLowerCase()); suffix += 1) name = `${base}_${suffix}`;
        used.add(name.toLowerCase());
        return { ...table, catalog: undefined, schema, name };
      });
    }))).flat();
    setS3DuckLakeCandidates((previous) => ({ ...previous, [connectionId]: candidates }));
    setS3CatalogTruncated((previous) => ({ ...previous, [connectionId]: truncated }));
    setS3Catalog((previous) => ({ ...previous, [connectionId]: sources }));
    return { buckets, sources };
  }, [s3Prefixes]);

  /** Runs SQL over the S3 tables it references, discovering the catalog on first use. */
  const runS3Sql = useCallback(async (connection: ConnectionEntry, sql: string, limit: number, workspaceId: string, operationId: string) => {
    const credentials = await backend.call<S3DiscoveryCredentials>("connection.s3Credentials", { connectionId: connection.id });
    return runS3CatalogQuery({
      workspaceId,
      sources: selectReferencedS3Sources(s3Catalog[connection.id] ?? (await discoverS3Catalog(connection)).sources, sql)
        .map((source) => resolveDuckLakeSource(source, credentials)),
      region: String(connection.options?.region ?? ""),
      endpoint: String(connection.options?.endpoint ?? "") || undefined,
      accessKeyId: credentials.accessKeyId || undefined,
      secretAccessKey: credentials.secretAccessKey,
      sql,
      limit,
      operationId,
    });
  }, [s3Catalog, discoverS3Catalog]);
  // MCP handlers are created once; they read the latest S3 state through these refs.
  const runS3SqlRef = useRef(runS3Sql);
  runS3SqlRef.current = runS3Sql;
  const connectionsRef = useRef(connections);
  connectionsRef.current = connections;
  const s3CatalogRef = useRef(s3Catalog);
  s3CatalogRef.current = s3Catalog;
  const discoverS3CatalogRef = useRef(discoverS3Catalog);
  discoverS3CatalogRef.current = discoverS3Catalog;

  const sendCurrentSqlToAnalysis = useCallback(() => {
    if (!activeConnectionId) return;
    const sql = (editorRef.current?.getSelectionOrCurrent().sql ?? activeTab.sql).trim();
    if (!sql) return;
    setAnalysisSourceSql(sql);
    setAnalysisLoadOrigin("source");
    setAnalysisImportError(null);
    setAnalysisImportOpen(true);
  }, [activeConnectionId, activeTab.sql, setAnalysisSourceSql]);

  const importCurrentResultForAnalysis = useCallback(async () => {
    if (!result || analysisImporting) return;
    if (analysisLoadOrigin === "source" && (!activeConnectionId || !analysisSourceSql)) return;
    setAnalysisImporting(true);
    setAnalysisImportError(null);
    const operationId = `import-${crypto.randomUUID()}`;
    setAnalysisImportOperationId(operationId);
    try {
      const selection = analysisSelection === "full"
        ? { mode: "full" as const }
        : analysisSelection === "first_n"
          ? { mode: "first_n" as const, rows: analysisSampleRows }
          : { mode: "reservoir" as const, rows: analysisSampleRows, seed: 42 };
      const sourceSql = analysisSourceSql ?? activeTab.sql;
      const datasetName = suggestAnalysisDatasetName(sourceSql, activeTab.title);
      await backend.call("connection.add", { config: { id: "local-duckdb", label: "Local DuckDB", dialect: "duckdb", endpoint: "local.duckdb", user: "" } });
      const sourceConnection = connections.find((connection) => connection.id === activeConnectionId);
      let dataset: DatasetRef;
      if (analysisLoadOrigin === "source" && sourceConnection?.dialect === "s3") {
        const credentials = await backend.call<S3DiscoveryCredentials>("connection.s3Credentials", { connectionId: activeConnectionId });
        dataset = await importS3CatalogQuery({
          workspaceId: activeTab.id,
          name: datasetName,
          sources: selectReferencedS3Sources(s3Catalog[sourceConnection.id] ?? (await discoverS3Catalog(sourceConnection)).sources, analysisSourceSql!)
            .map((source) => resolveDuckLakeSource(source, credentials)),
          region: String(sourceConnection.options?.region ?? ""),
          endpoint: String(sourceConnection.options?.endpoint ?? "") || undefined,
          accessKeyId: credentials.accessKeyId || undefined,
          secretAccessKey: credentials.secretAccessKey,
          sql: analysisSourceSql!,
          limit: activeTab.queryLimit,
          operationId,
          selection,
        });
      } else if (analysisLoadOrigin === "source") {
        dataset = await importQuerySource({
            workspaceId: "federated",
            name: datasetName,
            connectionId: activeConnectionId!,
            sql: analysisSourceSql!,
            operationId,
            selection,
        });
      } else {
        dataset = await importQueryResult({
            workspaceId: "local-duckdb",
            name: datasetName,
            result,
            ...(activeConnectionId ? { sourceConnectionId: activeConnectionId } : {}),
            sourceSql,
            selection,
        });
      }
      setAnalysisDataset(dataset);
      await loadConnections();
      setSidebarCache((previous) => {
        const next = { ...previous };
        delete next["local-duckdb"];
        for (const connection of connections) if (connection.dialect === "s3") delete next[connection.id];
        return next;
      });
      const analysisTab = makeTab({
        title: dataset.name ?? datasetName,
        connectionId: "local-duckdb",
        sql: `SELECT * FROM "${dataset.relationName.replaceAll('"', '""')}" LIMIT 1000`,
      });
      setTabs((previous) => [...previous, analysisTab]);
      selectTab(analysisTab.id);
      setAnalysisImportOpen(false);
    } catch (error) {
      setAnalysisImportError(error instanceof Error ? error.message : String(error));
    } finally {
      setAnalysisImporting(false);
      setAnalysisImportOperationId(null);
    }
  }, [activeConnectionId, activeTab.id, activeTab.queryLimit, activeTab.sql, activeTab.title, analysisImporting, analysisLoadOrigin, analysisSampleRows, analysisSelection, analysisSourceSql, connections, discoverS3Catalog, loadConnections, result, s3Catalog, selectTab, setTabs]);

  const activeDialect: DialectId = useMemo(
    () => {
      const dialect = connections.find((c) => c.id === activeConnectionId)?.dialect ?? "jdbc-generic";
      return dialect === "mongodb" && activeTab.mongoSqlMode ? "duckdb" : dialect;
    },
    [connections, activeConnectionId, activeTab.mongoSqlMode],
  );
  const activeConnection = useMemo(
    () => connections.find((c) => c.id === activeConnectionId) ?? null,
    [connections, activeConnectionId],
  );
  // The engine starts at its default; a saved limit is re-applied once per launch.
  useEffect(() => {
    const saved = loadAnalysisMemoryLimit();
    if (saved === DEFAULT_ANALYSIS_MEMORY_LIMIT_MB) return;
    void applyAnalysisMemoryLimit(saved).then(setMemoryLimitMb, () => setMemoryLimitMb(DEFAULT_ANALYSIS_MEMORY_LIMIT_MB));
  }, []);
  const saveMemoryLimit = useCallback(async (value: number) => {
    const applied = await applyAnalysisMemoryLimit(value);
    setMemoryLimitMb(applied);
    saveAnalysisMemoryLimit(applied);
  }, []);
  const usesAnalysisEngine = activeConnection?.dialect === "s3" || activeConnection?.dialect === "duckdb" || activeConnection?.dialect === "mongodb";
  useEffect(() => {
    if (activeConnection?.dialect === "mongodb" && !activeTab.mongoSqlMode && activeTab.sql === "SELECT 1") {
      updateTabSql(activeTab.id, initialMongoQuery(activeConnection.endpoint, sidebarCache[activeConnection.id]?.relations));
    }
  }, [activeConnection, activeTab.id, activeTab.sql, activeTab.mongoSqlMode, updateTabSql, sidebarCache]);

  const crossSourceConnection = connections.find((connection) => connection.id === crossSourceConnectionId);
  const crossSourceConnectionOptions = useMemo(() => connections
    .filter((connection) => connection.dialect !== "s3" && connection.dialect !== "duckdb" && connection.dialect !== "mongodb")
    .map((connection) => {
      const environment = findConnectionEnvironment(connection, environments);
      const environmentTag = environment ? environmentName(environment, t).trim() || environment.id : "";
      const label = `${connection.label} (${DIALECT_LABELS[connection.dialect] ?? connection.dialect})`;
      return { id: connection.id, connection, label, text: environmentTag ? `${label} · ${environmentTag}` : label };
    }), [connections, environments, t]);
  const selectedCrossSourceConnection = crossSourceConnectionOptions.find((option) => option.id === crossSourceConnectionId);
  // Rendering thousands of options makes the popup sluggish; typing narrows the list.
  const crossSourceTableOptions = useMemo(() => {
    const search = crossSourceSearch.trim().toLowerCase();
    return crossSourceRelations
      .map((relation) => `${relation.schema}.${relation.name}`)
      .filter((qualified) => qualified.toLowerCase().includes(search))
      .slice(0, 200);
  }, [crossSourceRelations, crossSourceSearch]);

  useEffect(() => {
    if (!crossSourceOpen || !crossSourceConnectionId) { setCrossSourceRelations([]); return; }
    let current = true;
    void backend.call<{ relations: RelationInfo[] }>("metadata.listRelations", { connectionId: crossSourceConnectionId, includeColumns: false })
      .then(({ relations }) => { if (current) setCrossSourceRelations(relations); })
      .catch((error: unknown) => { if (current) setCrossSourceError(error instanceof Error ? error.message : String(error)); });
    return () => { current = false; };
  }, [crossSourceOpen, crossSourceConnectionId]);

  const selectCrossSourceRelation = useCallback((relation: RelationInfo) => {
    const dialect = crossSourceConnection?.dialect;
    const quote = (value: string) => dialect === "mysql" || dialect === "mariadb"
      ? `\`${value.replaceAll("`", "``")}\``
      : dialect === "sqlserver" ? `[${value.replaceAll("]", "]]")}]`
        : `"${value.replaceAll('"', '""')}"`;
    setCrossSourceSql(`SELECT * FROM ${quote(relation.schema)}.${quote(relation.name)}`);
  }, [crossSourceConnection]);

  mcpStateRef.current = {
    activeTab: activeTab ? {
      id: activeTab.id,
      title: activeTab.title,
      sql: activeTab.sql,
      latestSqlExecutionError: activeTab.latestSqlExecutionError ?? null,
      mongoSqlMode: activeTab.mongoSqlMode,
    } : null,
    activeConnection: mcpConnections.find((connection) => connection.id === activeConnection?.id) ?? null,
    connections: mcpConnections,
    editor: editorRef.current,
  };

  useEffect(() => {
    let current = true;
    const checkId = ++connectionHealthCheckRef.current;
    if (!activeConnectionId || !activeConnection) {
      setConnectionHealth("unknown");
      return () => { current = false; };
    }
    if (activeDialect === "s3" || activeDialect === "duckdb") {
      setConnectionHealth("online");
      return () => { current = false; };
    }
    setConnectionHealth("verifying");
    void backend.call<{ status?: string; online?: boolean; ok?: boolean }>("connection.status", { connectionId: activeConnectionId })
      .then((response) => {
        if (!current || checkId !== connectionHealthCheckRef.current) return;
        setConnectionHealth(response.status === "offline" || response.online === false || response.ok === false ? "offline" : "online");
      })
      .catch(() => {
        if (current && checkId === connectionHealthCheckRef.current) setConnectionHealth("offline");
      });
    return () => { current = false; };
  }, [activeConnectionId, activeConnection, activeDialect]);

  useEffect(() => {
    setDiagnostics([]);
    if (!activeConnectionId || !activeConnection || activeDialect === "mongodb" || activeDialect === "s3" || activeDialect === "duckdb" || !activeTab.sql.trim()) return;
    const timer = window.setTimeout(() => {
      const statement = editorRef.current?.getCurrentStatement();
      const base = statement?.start ?? 0;
      const sql = statement?.text ?? activeTab.sql;
      void backend
        .call<{ diagnostics: SqlDiagnostic[] }>("query.diagnose", {
          connectionId: activeConnectionId,
          sql,
        })
        .then((response) => setDiagnostics(response.diagnostics.map((diagnostic) => ({
          ...diagnostic,
          start: diagnostic.start + base,
          end: diagnostic.end + base,
        }))))
        .catch(() => setDiagnostics([]));
    }, 650);
    return () => window.clearTimeout(timer);
  }, [activeConnectionId, activeConnection, activeDialect, activeTab.sql, cursorPosition]);

  const loadSidebarData = useCallback(async (connectionId: string | null, prefixOverride?: string) => {
    if (!connectionId) return;
    setSidebarLoading(true);
    try {
      const s3 = connections.find((item) => item.id === connectionId && item.dialect === "s3");
      const local = connections.find((item) => item.id === connectionId && item.dialect === "duckdb");
      if (local) {
        const datasets = [...await listAnalysisDatasets("local-duckdb"), ...await listAnalysisDatasets("federated")];
        setLocalDatasets(datasets);
        setSidebarCache((previous) => ({ ...previous, [connectionId]: {
          schemas: ["main"],
          relations: datasets.map((dataset) => ({ schema: "main", name: dataset.relationName, kind: "table", columns: dataset.columns.map((column) => ({ name: column.name, dataType: column.dataType, nullable: column.nullable, isPrimaryKey: false })) })),
          functions: [],
        } }));
        return;
      }
      if (s3) {
        for (const key of s3ColumnRequests.current.keys()) {
          if (key.startsWith(`${connectionId}:`)) s3ColumnRequests.current.delete(key);
        }
        const { buckets, sources } = await discoverS3Catalog(s3, prefixOverride);
        const localDatasets = [...await listAnalysisDatasets("local-duckdb"), ...await listAnalysisDatasets("federated")];
        setSidebarCache((previous) => ({ ...previous, [connectionId]: {
          schemas: [...buckets.map((bucket) => bucket.slice(5)), ...(localDatasets.length ? ["local"] : [])],
          relations: [...sources.map((source) => ({ schema: source.schema, name: source.name, kind: "table" as const, format: source.format })),
            ...localDatasets.map((dataset) => ({ schema: "local", name: dataset.relationName, kind: "table" as const,
              columns: dataset.columns.map((column) => ({ name: column.name, dataType: column.dataType, nullable: column.nullable, isPrimaryKey: false })) }))],
          functions: [],
        } }));
        return;
      }
      const [schemaRes, relRes, fnRes] = await Promise.all([
        backend.call<{ schemas: string[] }>("metadata.listSchemas", { connectionId }),
        backend.call<{ relations: RelationInfo[] }>("metadata.listRelations", { connectionId, includeColumns: true }),
        backend.call<{ functions: FunctionDef[] }>("metadata.listFunctions", { connectionId }),
      ]);
      setSidebarCache((prev) => ({ ...prev, [connectionId]: { schemas: schemaRes.schemas, relations: relRes.relations, functions: fnRes.functions } }));
    } catch (error) {
      setBusyMsg(`${t("error")}: ${error instanceof Error ? error.message : String(error)}`);
      window.setTimeout(() => setBusyMsg(null), 6_000);
    } finally {
      setSidebarLoading(false);
    }
  }, [connections, discoverS3Catalog, t]);

  const importCrossSource = useCallback(async () => {
    if (!crossSourceConnectionId || !crossSourceSql.trim() || crossSourceBusy) return;
    setCrossSourceBusy(true);
    setCrossSourceError(null);
    try {
      const name = suggestAnalysisDatasetName(crossSourceSql, crossSourceConnection?.label ?? "Imported table");
      const link = linkedTablesEnabled && crossSourceLink;
      const imported = link
        ? await linkQuerySource({ name, connectionId: crossSourceConnectionId, sql: crossSourceSql.trim(), dialect: crossSourceConnection?.dialect ?? "generic" })
        : await importQuerySource({ workspaceId: "federated", name,
          connectionId: crossSourceConnectionId, sql: crossSourceSql.trim(),
          selection: crossSourceAllRows ? { mode: "full" } : { mode: "first_n", rows: crossSourceLimit } });
      if (activeConnectionId) {
        setSidebarCache((previous) => { const next = { ...previous }; delete next[activeConnectionId]; return next; });
        await loadSidebarData(activeConnectionId);
      }
      setCrossSourceOpen(false);
      setLocalDatasetsRevision((value) => value + 1);
      setBusyMsg(link
        ? t("linkedTableAdded").replace("{name}", imported.relationName)
        : `${imported.relationName}: ${imported.rowCount.toLocaleString()} linhas disponíveis como local."${imported.relationName.replaceAll('"', '""')}"`);
      window.setTimeout(() => setBusyMsg(null), 8000);
    } catch (error) {
      setCrossSourceError(error instanceof Error ? error.message : String(error));
    } finally {
      setCrossSourceBusy(false);
    }
  }, [activeConnectionId, crossSourceAllRows, crossSourceBusy, crossSourceConnection, crossSourceConnectionId, crossSourceLimit, crossSourceLink, crossSourceSql, linkedTablesEnabled, loadSidebarData, t]);

  const activeRelations = activeConnectionId ? sidebarCache[activeConnectionId]?.relations : undefined;
  // The grid's selection wins until the editor cursor moves or the tab changes.
  const [gridColumnSelection, setGridColumnSelection] = useState<{ tabId: string; selection: GridColumnSelection } | null>(null);
  useEffect(() => { setGridColumnSelection(null); }, [cursorPosition]);
  const onGridColumnSelect = useCallback((selection: GridColumnSelection | null) => {
    setGridColumnSelection(selection ? { tabId: activeTab.id, selection } : null);
  }, [activeTab.id]);
  const columnComment = useMemo(() => {
    if (!columnCommentsEnabled) return null;
    if (gridColumnSelection?.tabId === activeTab.id) return gridColumnSelection.selection.comment;
    return columnCommentAt(activeTab.sql, cursorPosition, activeRelations);
  }, [activeRelations, activeTab.id, activeTab.sql, columnCommentsEnabled, cursorPosition, gridColumnSelection]);

  const refreshLinkedData = useCallback(async () => {
    try {
      await clearLinkedCache();
      setBusyMsg(t("linkedCacheCleared"));
    } catch (error) {
      setBusyMsg(`${t("error")}: ${error instanceof Error ? error.message : String(error)}`);
    }
    window.setTimeout(() => setBusyMsg(null), 6000);
  }, [t]);

  const loadS3Columns = useCallback(async (connectionId: string, schema: string, table: string): Promise<RelationColumn[]> => {
    const existing = sidebarCache[connectionId]?.relations.find((relation) => relation.schema === schema && relation.name === table);
    if (existing?.columns !== undefined) return existing.columns;
    const source = s3Catalog[connectionId]?.find((item) => item.schema === schema && item.name === table);
    const connection = connections.find((item) => item.id === connectionId && item.dialect === "s3");
    if (!source || !connection) return [];
    const key = `${connectionId}:${source.name}:${source.uri}`;
    let request = s3ColumnRequests.current.get(key);
    if (!request) {
      request = (async () => {
        const credentials = await backend.call<S3DiscoveryCredentials>("connection.s3Credentials", { connectionId });
        const quote = (value: string) => `"${value.replaceAll('"', '""')}"`;
        const result = await runS3CatalogQuery({ workspaceId: "local-duckdb", sources: [resolveDuckLakeSource(source, credentials)],
          region: String(connection.options?.region ?? ""), endpoint: String(connection.options?.endpoint ?? "") || undefined,
          accessKeyId: credentials.accessKeyId || undefined, secretAccessKey: credentials.secretAccessKey,
          sql: `SELECT * FROM ${quote(schema)}.${quote(table)} LIMIT 0`, limit: 1 });
        const columns = result.columns.map((column) => ({ ...column, isPrimaryKey: false }));
        setSidebarCache((previous) => {
          const data = previous[connectionId];
          if (!data) return previous;
          return { ...previous, [connectionId]: { ...data, relations: data.relations.map((relation) =>
            relation.schema === schema && relation.name === table ? { ...relation, columns } : relation) } };
        });
        return columns;
      })();
      s3ColumnRequests.current.set(key, request);
      void request.catch(() => s3ColumnRequests.current.delete(key));
    }
    return request;
  }, [connections, s3Catalog, sidebarCache]);

  const onS3PrefixChange = useCallback((prefix: string) => {
    if (!activeConnectionId) return;
    setS3Prefixes((previous) => ({ ...previous, [activeConnectionId]: prefix }));
    void loadSidebarData(activeConnectionId, prefix);
  }, [activeConnectionId, loadSidebarData]);

  useEffect(() => {
    if (activeConnectionId && activeConnection && !sidebarCache[activeConnectionId]) {
      void loadSidebarData(activeConnectionId);
    }
  }, [activeConnectionId, activeConnection, loadSidebarData, sidebarCache]);

  const introspectConnection = useCallback(async (connectionId: string, tabId: string) => {
    setMetadataRefreshing((previous) => ({ ...previous, [connectionId]: true }));
    setBusyMsg(t("refreshMetadata"));
    try {
      await backend.call("metadata.introspect", { connectionId });
      setMetadataRefreshFailures((previous) => {
        const remaining = { ...previous };
        delete remaining[connectionId];
        return remaining;
      });
      ++connectionHealthCheckRef.current;
      setConnectionHealth("online");
      await loadConnections();
      await loadSidebarData(connectionId);
      updateTab(tabId, { error: null, notice: null });
    } catch (e) {
      setMetadataRefreshFailures((previous) => ({ ...previous, [connectionId]: true }));
      updateTab(tabId, { error: `${t("error")}: ${e instanceof Error ? e.message : String(e)}` });
    } finally {
      setMetadataRefreshing((previous) => {
        const remaining = { ...previous };
        delete remaining[connectionId];
        return remaining;
      });
      setBusyMsg(null);
    }
  }, [loadConnections, loadSidebarData, updateTab, t]);

  const introspectActive = useCallback(async () => {
    if (!activeConnectionId) return;
    await introspectConnection(activeConnectionId, activeTab.id);
  }, [activeConnectionId, activeTab.id, introspectConnection]);

  const onRefreshMetadata = useCallback(() => {
    if (!activeConnectionId) return;
    if (activeDialect === "s3" || (activeDialect === "duckdb" && activeConnection?.dialect !== "mongodb")) {
      void loadSidebarData(activeConnectionId);
      return;
    }
    setMetadataRefreshConfirmOpen(true);
  }, [activeConnectionId, activeConnection, activeDialect, loadSidebarData]);

  const bindConnection = useCallback(
    async (id: string, target: "this-tab" | "new-tab") => {
      setPendingConnectionSwitch(null);
      if (target === "new-tab") {
        addTab(id);
      } else {
        const tabId = activeTab.id;
        updateTab(tabId, { connectionId: id, error: null, notice: null, latestSqlExecutionError: null });
        // Results belong to the previous connection; keeping them under the new one misleads.
        setResult(null, tabId);
        setEditability(null, tabId);
        setPlanText(null, tabId);
      }
      setConnectionUsage((usage) => recordConnectionUse(usage, id));
      await loadSidebarData(id);
    },
    [activeTab.id, addTab, updateTab, loadSidebarData, setEditability, setPlanText, setResult],
  );

  const onSelectConnection = useCallback(
    async (id: string) => {
      if (id === activeTab.connectionId) return;
      // A tab with real SQL on another connection asks first: running it on the wrong database is easy.
      const hasWork = activeTab.connectionId !== null && activeTab.sql.trim() !== "" && activeTab.sql.trim() !== "SELECT 1";
      if (hasWork) {
        setPendingConnectionSwitch(id);
        return;
      }
      await bindConnection(id, "this-tab");
    },
    [activeTab.connectionId, activeTab.sql, bindConnection],
  );

  const onAddConnection = useCallback(() => {
    setEditingConfig(null);
    setDuplicatingConnection(false);
    setDialogOpen(true);
  }, []);

  const onImportLocalFile = useCallback(async () => {
    const path = await pickAnalysisImportPath();
    if (!path) return;
    const format = path.toLowerCase().endsWith(".parquet") ? "parquet" : path.toLowerCase().endsWith(".json") ? "json" : "csv";
    const delimiter = format === "csv" ? await requestCsvOptions(path) : undefined;
    if (delimiter === null) return;
    const name = path.split(/[\\/]/).at(-1)?.replace(/\.(csv|parquet|json)$/i, "") || "Imported data";
    setBusyMsg(`Importing ${name}…`);
    try {
      await backend.call("connection.add", { config: { id: "local-duckdb", label: "Local DuckDB", dialect: "duckdb", endpoint: "local.duckdb", user: "" } });
      await importAnalysisFile({ workspaceId: "local-duckdb", name, path, format, delimiter, selection: { mode: "full" } });
      await loadConnections();
      setSidebarCache((previous) => { const next = { ...previous }; delete next["local-duckdb"]; return next; });
      updateTab(activeTab.id, { connectionId: "local-duckdb" });
    } catch (error) {
      updateTab(activeTab.id, { error: `${t("error")}: ${error instanceof Error ? error.message : String(error)}` });
    } finally {
      setBusyMsg(null);
    }
  }, [activeTab.id, loadConnections, updateTab, t, requestCsvOptions]);

  const onDeleteLocalDataset = useCallback(async (relationName: string) => {
    try {
      const datasets = [...await listAnalysisDatasets("local-duckdb"), ...await listAnalysisDatasets("federated")];
      const dataset = datasets.find((item) => item.relationName === relationName);
      if (!dataset || !window.confirm(t("analysisDeleteDatasetConfirm").replace("{name}", dataset.name))) return;
      await dropAnalysisDataset(dataset.workspaceId, dataset.id);
      await loadSidebarData("local-duckdb");
    } catch (error) {
      updateTab(activeTab.id, { error: `${t("error")}: ${error instanceof Error ? error.message : String(error)}` });
    }
  }, [activeTab.id, loadSidebarData, t, updateTab]);

  const onRenameLocalDataset = useCallback(async (relationName: string) => {
    try {
      const datasets = [...await listAnalysisDatasets("local-duckdb"), ...await listAnalysisDatasets("federated")];
      const dataset = datasets.find((item) => item.relationName === relationName);
      if (!dataset) return;
      const name = window.prompt(t("analysisRenameDataset"), dataset.name)?.trim();
      if (!name || name === dataset.name) return;
      await renameAnalysisDataset(dataset.workspaceId, dataset.id, name);
      setLocalDatasetsRevision((value) => value + 1);
      setSidebarCache((previous) => {
        const next = { ...previous };
        for (const connection of connections) if (connection.dialect === "duckdb" || connection.dialect === "s3") delete next[connection.id];
        return next;
      });
      if (activeConnectionId) await loadSidebarData(activeConnectionId);
    } catch (error) {
      updateTab(activeTab.id, { error: `${t("error")}: ${error instanceof Error ? error.message : String(error)}` });
    }
  }, [activeConnectionId, activeTab.id, connections, loadSidebarData, t, updateTab]);

  const [dumpTarget, setDumpTarget] = useState<DumpTarget | null>(null);
  const [s3TableInfo, setS3TableInfo] = useState<S3TableInfoState | null>(null);
  const s3InfoRequestRef = useRef(0);
  const showS3TableInfo = useCallback(async (schema: string, table: string) => {
    const connection = activeConnection?.dialect === "s3" ? activeConnection : undefined;
    const source = connection ? s3Catalog[connection.id]?.find((item) => item.schema === schema && item.name === table) : undefined;
    if (!connection || !source) return;
    const request = ++s3InfoRequestRef.current;
    const title = `${schema}.${table}`;
    setS3TableInfo({ title, format: source.format });
    try {
      const credentials = await backend.call<S3DiscoveryCredentials>("connection.s3Credentials", { connectionId: connection.id });
      const resolved = resolveDuckLakeSource(source, credentials);
      const info = await getS3TableInfo({ uri: resolved.uri, format: resolved.format, tableSchema: resolved.tableSchema, tableName: resolved.tableName, catalog: resolved.catalog,
        region: String(connection.options?.region ?? ""), endpoint: String(connection.options?.endpoint ?? "") || undefined,
        accessKeyId: credentials.accessKeyId || undefined, secretAccessKey: credentials.secretAccessKey });
      if (request === s3InfoRequestRef.current) setS3TableInfo({ title, format: source.format, info });
    } catch (error) {
      if (request === s3InfoRequestRef.current) setS3TableInfo({ title, format: source.format, error: error instanceof Error ? error.message : String(error) });
    }
  }, [activeConnection, s3Catalog]);

  const onInsertLocalDataset = useCallback((relationName: string) => {
    const quoted = `"${relationName.replaceAll('"', '""')}"`;
    // S3 queries see local datasets under the "local" schema.
    editorRef.current?.insertAtCursor(activeConnection?.dialect === "s3" ? `"local".${quoted}` : quoted);
  }, [activeConnection?.dialect]);

  const onEditConnection = useCallback((id: string) => {
    const c = connections.find((x) => x.id === id);
    if (!c) return;
    setEditingConfig(c);
    setDuplicatingConnection(false);
    setDialogOpen(true);
  }, [connections]);

  const onDuplicateConnection = useCallback((id: string) => {
    const c = connections.find((x) => x.id === id);
    if (!c) return;
    setEditingConfig(c);
    setDuplicatingConnection(true);
    setDialogOpen(true);
  }, [connections]);

  const onRemoveConnections = useCallback(
    async (ids: string[]) => {
      if (ids.length === 0) return;
      if (!confirm(ids.length === 1 ? t("removeConnection") : t("removeConnectionsConfirm").replace("{count}", String(ids.length)))) return;
      try {
        for (const id of ids) await backend.call("connection.remove", { connectionId: id });
      } catch (e) {
        updateTab(activeTab.id, { error: `${t("error")}: ${e instanceof Error ? e.message : String(e)}` });
      } finally {
        await loadConnections();
      }
    },
    [activeTab.id, loadConnections, updateTab, t],
  );

  const onCreateConnectionGroup = useCallback(async (name: string) => {
    await backend.call("connectionGroup.create", { name });
    await loadConnectionGroups();
  }, [loadConnectionGroups]);

  const onRenameConnectionGroup = useCallback(async (id: string, name: string) => {
    await backend.call("connectionGroup.rename", { groupId: id, name });
    await loadConnectionGroups();
  }, [loadConnectionGroups]);

  const onDeleteConnectionGroup = useCallback(async (id: string) => {
    await backend.call("connectionGroup.delete", { groupId: id });
    await loadConnectionGroups();
    await loadConnections();
  }, [loadConnectionGroups, loadConnections]);

  const onMoveConnection = useCallback(async (id: string, groupId: string | null) => {
    await backend.call("connection.move", { connectionId: id, groupId });
    await loadConnections();
  }, [loadConnections]);

  const onConnectionSaved = useCallback(async (connectionId: string) => {
    setDialogOpen(false);
    const { configs } = await backend.call<{ configs: ConnectionEntry[] }>("connection.list", {});
    if (configs.some((config) => config.id === connectionId && config.dialect === "s3")) {
      await loadConnections();
      updateTab(activeTab.id, { connectionId });
      setSidebarCache((previous) => { const next = { ...previous }; delete next[connectionId]; return next; });
      return;
    }
    // A new connection opens where the user can use it: the empty tab, or a new tab
    // so the current tab keeps its connection. Editing keeps the tab as it is.
    let tabId = activeTab.id;
    if (!activeTab.connectionId) updateTab(activeTab.id, { connectionId });
    else if (activeTab.connectionId !== connectionId && !connections.some((known) => known.id === connectionId)) {
      tabId = addTab(connectionId);
    }
    showTransientStatus(t("connectionSaved"));
    await loadConnections();
    await introspectConnection(connectionId, tabId);
  }, [activeTab.connectionId, activeTab.id, addTab, connections, introspectConnection, loadConnections, showTransientStatus, t, updateTab]);

  const handleAutocomplete = useCallback(
    async (cursor: number, sql = "", signal?: AbortSignal): Promise<Suggestion[]> => {
      if (!activeConnectionId || !activeConnection) return [];
      if (activeDialect === "s3") {
        const data = sidebarCache[activeConnectionId];
        if (!data) return [];
        const referenced = s3ReferencedRelations(sql, data.relations);
        const resolved = await Promise.all(referenced.map(async (relation) => ({ ...relation,
          columns: relation.columns?.length ? relation.columns : await loadS3Columns(activeConnectionId, relation.schema, relation.name),
        })));
        const updated = data.relations.map((relation) => resolved.find((item) => item.schema === relation.schema && item.name === relation.name) ?? relation);
        return localizeSuggestionLabels(s3Suggestions(sql, cursor, updated), t("autocompleteAllColumns"));
      }
      if (activeConnection.dialect === "mongodb") {
        const relations = sidebarCache[activeConnectionId]?.relations ?? [];
        const commandSql = mongoCommandSql(sql);
        if (commandSql === null && !activeTab.mongoSqlMode) return mongoSuggestions(sql, cursor, relations);
        const completionSql = commandSql ?? sql;
        const completionCursor = commandSql === null ? cursor : Math.max(0, cursor - (sql.length - commandSql.length));
        let suggestions = s3Suggestions(completionSql, completionCursor, relations);
        if (/\bwith\b/i.test(completionSql)) {
          const result = await backend.call<{ suggestions: Suggestion[] }>("completion.get", {
              connectionId: activeConnectionId, sql: completionSql, cursor: completionCursor,
          }, signal).catch(() => ({ suggestions })); // Keep local suggestions when the backend is unavailable.
          suggestions = result.suggestions;
        }
        return localizeSuggestionLabels(suggestions, t("autocompleteAllColumns"));
      }
      if (activeDialect === "duckdb") return [];
      const r = await backend.call<{ suggestions: Suggestion[] }>("completion.get", {
        connectionId: activeConnectionId,
        sql,
        cursor,
      }, signal);
      return localizeSuggestionLabels(r.suggestions, t("autocompleteAllColumns"));
    },
    [activeConnectionId, activeConnection, activeDialect, activeTab.mongoSqlMode, loadS3Columns, sidebarCache, t],
  );
  const analysisSourceStreaming = activeConnection !== null && activeDialect !== "duckdb" && activeConnection.dialect !== "mongodb";

  const handleApplyTranspiled = useCallback((diagnostic: SqlDiagnostic) => {
    if (!diagnostic.transpiledSql) return;
    const statement = splitStatements(activeTab.sql, activeDialect).find(
      (candidate) => diagnostic.start >= candidate.start && diagnostic.start < candidate.end,
    );
    if (!statement) return;
    const confirmed = window.confirm(
      `Transpilar ${diagnostic.sourceDialect ?? "origem desconhecida"} → ${diagnostic.targetDialect ?? activeDialect}?\n\n` +
      `Original:\n${statement.text}\n\nResultado:\n${diagnostic.transpiledSql}`,
    );
    if (!confirmed) return;
    editorRef.current?.replaceTextRange(statement.start, statement.end, diagnostic.transpiledSql);
    updateTabSql(activeTab.id, editorRef.current?.getAllText() ?? activeTab.sql);
    setDiagnostics((current) => current.filter((item) => item !== diagnostic));
  }, [activeTab.id, activeTab.sql, updateTabSql, activeDialect]);

  const pushHistory = useCallback((sql: string, ok: boolean, connection?: { id: string; label: string }) => {
    const entry: HistoryEntry = {
      id: makeHistoryId(),
      sql,
      ok,
      executedAt: new Date().toISOString(),
      ...(connection ? { connectionLabel: connection.label, connectionId: connection.id } : {}),
    };
    setHistory((prev) => [entry, ...prev].slice(0, 50));
  }, []);

  const finishQuery = useCallback((activeQuery: ActiveQuery) => {
    if (!activeQuery.finished || (activeQuery.cancelPromise && !activeQuery.cancelSettled) || activeQueriesRef.current.get(activeQuery.tabId) !== activeQuery) return;
    activeQueriesRef.current.delete(activeQuery.tabId);
    setRunning(false, activeQuery.tabId);
    setBusyMsg(null);
  }, [setRunning]);

  const runSqlSequence = useCallback(
    async (sqls: string[], label: string, executionRiskAccepted = false, ctePreview?: string) => {
      if (!activeConnectionId || !activeConnection || !activeTab) return;
      const variables = activeConnection.dialect === "mongodb" ? [] : extractVariablesUnion(sqls, activeDialect);
      if (variables.length > 0) {
        setRunAfterVariables({ sqls, label, ctePreview });
        setVariableNames(variables);
        setVariablesOpen(true);
        return;
      }
      const joinedSql = sqls.join(";\n");
      const risk: ExecutionRiskAnalysis = activeConnection.dialect === "mongodb" && activeTab.mongoSqlMode
        ? { level: "none", findings: [] } : analyzeExecutionRisk(joinedSql, activeDialect);
      const warningTrusted = risk.level === "warning" && trustedWarningConnections.has(activeConnectionId);
      if (risk.level !== "none" && !executionRiskAccepted && !warningTrusted) {
        setPendingRiskRun({ sqls, label, analysis: risk, ctePreview });
        return;
      }
      const riskAccepted = executionRiskAccepted || warningTrusted;
      const tabId = activeTab.id;
      if (activeQueriesRef.current.has(tabId)) return;
      updateTab(tabId, { error: null, notice: null });
      const executionSequence = ++executionSequenceRef.current;
      latestSequenceRef.current.set(tabId, executionSequence);
      const isLatest = () => latestSequenceRef.current.get(tabId) === executionSequence;
      const activeQuery: ActiveQuery = {
        tabId,
        sequence: executionSequence,
        connectionId: activeConnectionId,
        engineOperationId: null,
        abortController: new AbortController(),
        cancelPromise: null,
        cancelSettled: false,
        finished: false,
      };
      activeQueriesRef.current.set(tabId, activeQuery);
      setRunning(true, tabId);
      setBusyMsg(label);
      setResult(null, tabId);
      setCtePreviewName(ctePreview ?? null, tabId);
      setAnalysisSourceSql(null, tabId);
      setEditability(null, tabId);
      setPlanText(null, tabId);
      const startedAt = Date.now();
      let outcome: "ok" | "error" | null = null;
      try {
        let lastResult: QueryResult | null = null;
        for (const sql of sqls) {
          if (activeDialect === "s3" && activeConnection) {
            activeQuery.engineOperationId = `s3-catalog-${crypto.randomUUID()}`;
            lastResult = await runS3Sql(activeConnection, sql, activeTab.queryLimit, activeTab.id, activeQuery.engineOperationId);
            const linkedFetches = (lastResult as { linkedFetches?: readonly LinkedFetch[] }).linkedFetches;
            if (linkedFetches?.length) {
              setBusyMsg(linkedFetches.map((fetch) => t("linkedFetchSummary")
                .replace("{name}", fetch.relationName)
                .replace("{rows}", fetch.rows.toLocaleString(language))
                .replace("{how}", [
                  fetch.strategy === "keys" ? t("linkedStrategyKeys").replace("{keys}", (fetch.keys ?? 0).toLocaleString(language))
                    : fetch.strategy === "join" ? t("linkedStrategyJoin")
                    : fetch.strategy === "filtered" ? t("linkedStrategyFiltered")
                      : fetch.strategy === "limited" ? t("linkedStrategyLimited") : t("linkedStrategyFull"),
                  `${fetch.fetchedColumns}/${fetch.totalColumns}`,
                  ...(fetch.cachedAgeMs === undefined ? [] : [t("linkedCached").replace("{minutes}", String(Math.floor(fetch.cachedAgeMs / 60_000)))]),
                ].join(", "))).join(" · "));
              window.setTimeout(() => setBusyMsg(null), 10_000);
            }
            continue;
          }
          if (activeConnection.dialect === "mongodb" && activeTab.mongoSqlMode) {
            activeQuery.engineOperationId = `mongo-query-${crypto.randomUUID()}`;
            lastResult = await runMongoSql(activeConnectionId, sql, activeTab.queryLimit, activeQuery.engineOperationId, false, activeQuery.abortController.signal);
            continue;
          }
          if (activeDialect === "duckdb") {
            activeQuery.engineOperationId = `local-query-${crypto.randomUUID()}`;
            lastResult = await runAnalysis("local-duckdb", sql, activeTab.queryLimit, activeQuery.engineOperationId);
            continue;
          }
          lastResult = await backend.call<QueryResult>("query.run", {
            connectionId: activeConnectionId,
            sql,
            limit: activeTab.queryLimit,
            ...(riskAccepted ? { executionRiskAccepted: true } : {}),
          }, activeQuery.abortController.signal);
        }
        if (!lastResult) return;
        outcome = "ok";
        setResult(lastResult, tabId);
        setAnalysisSourceSql(sqls.at(-1) ?? null, tabId);
        updateTab(activeTab.id, { error: null, notice: null, latestSqlExecutionError: null });
        ++connectionHealthCheckRef.current;
        setConnectionHealth("online");
        // A preview is generated SQL, not what the user wrote: keep it out of history and row editing.
        if (ctePreview !== undefined) return;
        pushHistory(sqls.join(";\n"), true, activeConnection);
        if (activeDialect !== "s3" && activeDialect !== "duckdb" && activeDialect !== "mongodb") void backend
          .call<RowEditability>("query.analyzeEditability", { connectionId: activeConnectionId, sql: joinedSql })
          .then((nextEditability) => {
            if (isLatest()) setEditability(nextEditability, tabId);
          })
          .catch((e: unknown) => {
            if (!isLatest()) return;
            const message = e instanceof Error ? e.message.trim() : "";
            const safeMessage = message.length > 0 && message.length <= 120 && !message.includes("\r") && !message.includes("\n") ? `: ${message}` : "";
            setEditability({
              editable: false,
              reason: `${t("editabilityCheckFailed")}${safeMessage}.`,
              table: null,
              pkColumns: [],
              selectStar: false,
              columns: [],
            }, tabId);
          });
      } catch (e) {
        if (activeQueriesRef.current.get(tabId) !== activeQuery) return;
        if (activeQuery.cancelPromise) {
          // The user asked for this; the driver's abort text ("signal is aborted…") is not an error.
          updateTab(activeTab.id, { error: null, notice: t("queryCancelled"), latestSqlExecutionError: null });
          return;
        }
        outcome = "error";
        const executionError = sqlExecutionErrorFrom(e);
        updateTab(activeTab.id, {
          error: e instanceof Error ? e.message : String(e),
          latestSqlExecutionError: executionError,
        });
        // Diagnostic positions would point into the generated preview SQL, not the editor.
        if (ctePreview !== undefined) return;
        const executedSql = sqls.join(";\n");
        if (activeDialect !== "s3" && activeDialect !== "duckdb" && activeDialect !== "mongodb") void backend
          .call<{ diagnostics: SqlDiagnostic[] }>("query.diagnose", {
            connectionId: activeConnectionId,
            sql: executedSql,
          })
          .then((response) => {
            if (!isLatest()) return;
            const diagnostic = matchingDiagnostic(response.diagnostics, executionError.message);
            const position = diagnostic ? diagnosticPosition(diagnostic) : undefined;
            if (position) updateTab(activeTab.id, { latestSqlExecutionError: { ...executionError, position } });
            if (executedSql === activeTab.sql) setDiagnostics(response.diagnostics);
          })
          .catch(() => undefined);
        pushHistory(executedSql, false, activeConnection);
      } finally {
        activeQuery.finished = true;
        finishQuery(activeQuery);
        if (outcome && Date.now() - startedAt >= LONG_QUERY_NOTIFY_MS) {
          void notifyDesktop({ title: t(outcome === "ok" ? "queryFinishedNotification" : "queryFailedNotification"), body: `${activeTab.title} · ${activeConnection.label}` });
        }
      }
    },
    [activeConnectionId, activeConnection, activeDialect, activeTab, finishQuery, language, pushHistory, runS3Sql, setAnalysisSourceSql, setCtePreviewName, setEditability, setPlanText, setResult, setRunning, trustedWarningConnections, updateTab, t],
  );

  const handleCancelRun = useCallback(() => {
    const activeQuery = activeQueriesRef.current.get(activeTab.id);
    if (!activeQuery || activeQuery.finished || activeQuery.cancelPromise) return;
    activeQuery.cancelPromise = (activeQuery.engineOperationId
      ? activeQuery.engineOperationId.startsWith("mongo-query-")
        ? Promise.allSettled([cancelAnalysis(activeQuery.engineOperationId), backend.call("query.cancel", { connectionId: activeQuery.connectionId })])
        : cancelAnalysis(activeQuery.engineOperationId)
      : backend
      .call("query.cancel", { connectionId: activeQuery.connectionId })
    )
      .then(() => undefined)
      .catch(() => undefined)
      .finally(() => {
        activeQuery.abortController.abort();
        activeQuery.cancelSettled = true;
        finishQuery(activeQuery);
      });
  }, [activeTab.id, finishQuery]);

  const exportFullLocalCsv = useCallback(async (delimiter: string) => {
    const tabId = activeTab.id;
    if (activeDialect !== "duckdb" || !activeConnectionId || !analysisSourceSql || activeQueriesRef.current.has(tabId)) return;
    const path = await pickAnalysisExportPath(activeTab.title.replaceAll(/[^a-zA-Z0-9_-]/g, "_"), "csv");
    if (!path || activeQueriesRef.current.has(tabId)) return;
    const operationId = `export-${crypto.randomUUID()}`;
    const activeQuery: ActiveQuery = {
      tabId,
      sequence: ++executionSequenceRef.current,
      connectionId: activeConnectionId,
      engineOperationId: operationId,
      abortController: new AbortController(),
      cancelPromise: null,
      cancelSettled: false,
      finished: false,
    };
    activeQueriesRef.current.set(tabId, activeQuery);
    setRunning(true, tabId);
    setBusyMsg(t("analysisExportCsv"));
    updateTab(activeTab.id, { error: null, notice: null });
    try {
      await exportAnalysis({ workspaceId: "local-duckdb", sql: analysisSourceSql, path, format: "csv", delimiter, operationId });
    } catch (cause) {
      if (activeQueriesRef.current.get(tabId) === activeQuery) updateTab(tabId, { error: cause instanceof Error ? cause.message : String(cause) });
    } finally {
      activeQuery.finished = true;
      finishQuery(activeQuery);
    }
  }, [activeConnectionId, activeDialect, activeTab.id, activeTab.title, analysisSourceSql, finishQuery, setRunning, t, updateTab]);

  const handleConvertMongo = useCallback(async () => {
    if (!activeConnectionId || activeDialect !== "mongodb" || running) return;
    const original = editorRef.current?.getAllText() ?? activeTab.sql;
    const revision = getTabRevision(activeTab.id);
    const sql = mongoCommandSql(original) ?? original;
    updateTab(activeTab.id, { error: null, notice: null });
    try {
      const response = await backend.call<{ query: string }>("query.mongoConvert", { connectionId: activeConnectionId, sql });
      const applied = compareAndSwapTabSql(activeTab.id, revision, original, response.query, () =>
        mcpStateRef.current.activeTab?.id === activeTab.id
        && mcpStateRef.current.activeConnection?.id === activeConnectionId
        && !mcpStateRef.current.activeTab?.mongoSqlMode,
      );
      if (!applied) updateTab(activeTab.id, { error: t("mongoConversionStale") });
    } catch (cause) {
      updateTab(activeTab.id, { error: cause instanceof Error ? cause.message : String(cause) });
    }
  }, [activeConnectionId, activeDialect, activeTab.id, activeTab.sql, running, getTabRevision, compareAndSwapTabSql, updateTab, t]);

  const handleRun = useCallback(() => {
    if (!activeConnectionId) return;
    if (activeDialect === "mongodb") {
      const text = editorRef.current?.getAllText() ?? activeTab.sql;
      if (mongoCommandSql(text) !== null) { void handleConvertMongo(); return; }
      // Native mode (SQL mode uses the duckdb path): `;` separates JSON commands; run the selection or the one under the cursor.
      const target = editorRef.current?.getSelectionOrCurrent().sql ?? text;
      if (splitStatements(target, activeDialect).length === 0) return;
      void runSqlSequence([target], t("running")); return;
    }
    const target = editorRef.current?.getSelectionOrCurrent();
    const sql = target?.sql ?? activeTab.sql;
    const statements = splitStatements(sql, activeDialect);
    if (statements.length > 1 && !target?.sql) {
      setPendingRun({ sqls: statements.map((s) => s.text), label: t("running"), runAll: false });
      return;
    }
    // A selection may hold several statements; drivers such as Oracle accept one per call.
    const sqls = statements.map((s) => s.text);
    if (sqls.length === 0 || sqls.every((s) => !s.trim())) return;
    void runSqlSequence(sqls, t("running"));
  }, [activeConnectionId, activeDialect, activeTab.sql, runSqlSequence, handleConvertMongo, t]);

  const handleRunAll = useCallback(() => {
    if (!activeConnectionId) return;
    if (activeDialect === "mongodb") {
      const text = editorRef.current?.getAllText() ?? activeTab.sql;
      if (mongoCommandSql(text) !== null) { void handleConvertMongo(); return; }
      const commands = splitStatements(text, activeDialect).map((s) => s.text);
      if (commands.length === 0) return;
      void runSqlSequence(commands, t("runningAll")); return;
    }
    const sqls = editorRef.current?.getStatements().map((s) => s.text) ?? splitStatements(activeTab.sql, activeDialect).map((s) => s.text);
    if (sqls.length === 0 || sqls.every((s) => !s.trim())) return;
    void runSqlSequence(sqls, t("runningAll"));
  }, [activeConnectionId, activeDialect, activeTab.sql, runSqlSequence, handleConvertMongo, t]);

  const handlePreviewCte = useCallback((statement: string, offset: number) => {
    if (!activeConnectionId) return;
    if (activeDialect === "mongodb") { updateTab(activeTab.id, { error: t("ctePreviewMongo") }); return; }
    // One query per tab: say so instead of ignoring the click.
    if (activeQueriesRef.current.has(activeTab.id)) { showTransientStatus(t("queryAlreadyRunning")); return; }
    const preview = buildCtePreview(statement, offset, activeDialect);
    if (!preview.ok) {
      const message = t(CTE_PREVIEW_ERRORS[preview.reason]).replace("{name}", "cteName" in preview ? preview.cteName : "");
      setCtePreviewName(null);
      updateTab(activeTab.id, { error: message });
      return;
    }
    void runSqlSequence([preview.sql], t("ctePreviewRunning").replace("{name}", preview.cteName), false, preview.cteName);
  }, [activeConnectionId, activeDialect, activeTab.id, runSqlSequence, setCtePreviewName, showTransientStatus, updateTab, t]);

  const handleRunChoice = useCallback(
    (choice: "current" | "all") => {
      if (!pendingRun) return;
      if (choice === "current" && pendingRun.runAll === false) {
        const current = editorRef.current?.getCurrentStatement();
        const sqls = current ? [current.text] : [pendingRun.sqls[0]!];
        void runSqlSequence(sqls, t("running"));
      } else {
        void runSqlSequence(pendingRun.sqls, t("runningAll"));
      }
      setPendingRun(null);
    },
    [pendingRun, runSqlSequence, t],
  );

  const handleRunChoiceCancel = useCallback(() => setPendingRun(null), []);

  const handleVariablesSubmit = useCallback(
    (values: Record<string, string>) => {
      setVariablesOpen(false);
      if (!runAfterVariables) return;
      const sqls = runAfterVariables.sqls.map((sql) => substituteVariables(sql, values, activeDialect));
      void runSqlSequence(sqls, runAfterVariables.label, false, runAfterVariables.ctePreview);
      setRunAfterVariables(null);
    },
    [runAfterVariables, runSqlSequence, activeDialect],
  );

  const handleExplain = useCallback(() => {
    if (!activeConnectionId) return;
    const sql = editorRef.current?.getSelectionOrCurrent().sql ?? activeTab.sql;
    if (!sql.trim()) return;
    const tabId = activeTab.id;
    setBusyMsg(t("explaining"));
    setPlanText(null, tabId);
    // The plan replaces the previous run's outcome; its status and rows no longer apply.
    setResult(null, tabId);
    setEditability(null, tabId);
    updateTab(tabId, { error: null, notice: null });
    const explanation = activeConnection?.dialect === "mongodb" && activeTab.mongoSqlMode
      ? runMongoSql(activeConnectionId, sql, activeTab.queryLimit, `mongo-explain-${crypto.randomUUID()}`, true).then((result) => ({ textual: result.rows.map((row) => row.join("\n")).join("\n") }))
      : backend.call<{ textual: string }>("query.explain", { connectionId: activeConnectionId, sql });
    explanation
      .then((res) => setPlanText(res.textual, tabId))
      .catch((e) => updateTab(activeTab.id, { error: e instanceof Error ? e.message : String(e) }))
      .finally(() => setBusyMsg(null));
  }, [activeConnectionId, activeConnection, activeTab, setEditability, setPlanText, setResult, updateTab, t]);

  const handleCellEdit = useCallback(
    async (rowIndex: number, colIndex: number, value: unknown) => {
      if (!activeConnectionId || !result || !editability?.editable) return;
      const tabId = activeTab.id;
      const row = result.rows[rowIndex];
      if (!row) return;
      let sourceColumn: string | undefined;
      if (editability.columns.length === 0) {
        sourceColumn = result.columns[colIndex]?.name;
      } else {
        const editableColumn = editability.columns[colIndex];
        if (!editableColumn || editableColumn.sourceColumn === null) return;
        sourceColumn = editableColumn.sourceColumn;
      }
      if (!sourceColumn) return;
      const pkValues: Record<string, unknown> = {};
      for (const pk of editability.pkColumns) {
        const pkColIndex = result.columns.findIndex((c) => c.name === pk);
        if (pkColIndex < 0) return;
        pkValues[pk] = row[pkColIndex];
      }
      try {
        await backend.call("row.update", {
          connectionId: activeConnectionId,
          table: editability.table,
          set: { [sourceColumn]: value },
          where: pkValues,
        });
        setResult((prev) => {
          if (!prev) return prev;
          const nextRows = prev.rows.map((r, i) =>
            i === rowIndex ? r.map((cell, j) => (j === colIndex ? value : cell)) : r,
          );
          return { ...prev, rows: nextRows };
        }, tabId);
      } catch (e) {
        updateTab(activeTab.id, { error: e instanceof Error ? e.message : String(e) });
        throw e;
      }
    },
    [activeConnectionId, activeTab.id, editability, result, setResult, updateTab],
  );

  const handleInsertRow = useCallback(async (valuesByColumn: Readonly<Record<number, unknown>>) => {
    if (!activeConnectionId || !result || !editability?.editable || !editability.table) return;
    const values: Record<string, unknown> = {};
    for (const [rawIndex, value] of Object.entries(valuesByColumn)) {
      const columnIndex = Number(rawIndex);
      const sourceColumn = editability.columns.length === 0
        ? result.columns[columnIndex]?.name
        : editability.columns[columnIndex]?.sourceColumn;
      if (sourceColumn) values[sourceColumn] = value;
    }
    try {
      await backend.call("row.insert", { connectionId: activeConnectionId, table: editability.table, values });
      await runSqlSequence([activeTab.sql], t("running"));
    } catch (e) {
      updateTab(activeTab.id, { error: e instanceof Error ? e.message : String(e) });
      throw e;
    }
  }, [activeConnectionId, activeTab.id, activeTab.sql, editability, result, runSqlSequence, t, updateTab]);

  const onSaveTab = useCallback(async () => {
    const tabId = activeTab.id;
    const sql = activeTab.sql;
    try {
      // One native dialog at most; a file picked earlier this session is written directly.
      const path = await saveSqlFile(activeTab.filePath ?? `${activeTab.title}.sql`, sql);
      if (!path) return;
      updateTab(tabId, { filePath: path, title: basenameNoExt(path), savedSql: sql, error: null });
    } catch (e) {
      updateTab(activeTab.id, { error: `${t("saveFailed")}: ${e instanceof Error ? e.message : String(e)}` });
    }
  }, [activeTab, updateTab, t]);

  const onOpenFile = useCallback(async () => {
    try {
      const opened = await openSqlFile();
      if (!opened) return;
      const { path, contents } = opened;
      const tab = { title: basenameNoExt(path), sql: contents, filePath: path, savedSql: contents, connectionId: activeTab.connectionId };
      addTab(tab.connectionId);
      // Update the newly added tab (last one) with file info
      setTabs((prev) => {
        const last = prev[prev.length - 1]!;
        return prev.map((t) => (t.id === last.id ? { ...t, ...tab } : t));
      });
    } catch (e) {
      updateTab(activeTab.id, { error: `${t("openFailed")}: ${e instanceof Error ? e.message : String(e)}` });
    }
  }, [activeTab.connectionId, activeTab.id, addTab, setTabs, updateTab, t]);

  const onSaveFormatSettings = useCallback(
    (settings: FormatterSettings) => {
      setFormatterSettings(settings);
      saveFormatterSettings(settings);
      setFormatSettingsOpen(false);
    },
    [],
  );

  const onClearHistory = useCallback(() => setHistory([]), []);

  const onOpenInNewTab = useCallback(
    (title: string, sql: string) => {
      const newTab = makeTab({ title, sql, connectionId: activeConnectionId, mongoSqlMode: activeTab.mongoSqlMode });
      setTabs((prev) => [...prev, newTab]);
      selectTab(newTab.id);
    },
    [activeConnectionId, activeTab.mongoSqlMode, setTabs, selectTab],
  );

  useEffect(() => {
    let cancelled = false;
    setLocalDatasetsLoading(true);
    setLocalDatasetsError(false);
    void Promise.all([listAnalysisDatasets("local-duckdb"), listAnalysisDatasets("federated")])
      .then((datasets) => { if (!cancelled) setLocalDatasets(datasets.flatMap((items) => items ?? [])); })
      .catch(() => { if (!cancelled) setLocalDatasetsError(true); })
      .finally(() => { if (!cancelled) setLocalDatasetsLoading(false); });
    return () => { cancelled = true; };
  }, [connections, analysisDataset, localDatasetsRevision]);

  const openLocalDataset = useCallback(async (dataset?: DatasetRef) => {
    // A linked table has no rows locally; only S3 queries fetch it, so open it there.
    const s3ConnectionId = dataset?.linked
      ? (activeConnection?.dialect === "s3" ? activeConnectionId : connections.find((connection) => connection.dialect === "s3")?.id)
      : undefined;
    if (dataset && s3ConnectionId) {
      const tab = makeTab({ title: dataset.name, connectionId: s3ConnectionId,
        sql: `SELECT * FROM "${dataset.relationName.replaceAll('"', '""')}" LIMIT 1000` });
      setTabs((previous) => [...previous, tab]);
      selectTab(tab.id);
      return;
    }
    try {
      await backend.call("connection.add", { config: { id: "local-duckdb", label: "Local DuckDB", dialect: "duckdb", endpoint: "local.duckdb", user: "" } });
      await loadConnections();
      const tab = makeTab({ title: dataset?.name ?? "DuckDB", connectionId: "local-duckdb",
        sql: dataset ? `SELECT * FROM "${dataset.relationName.replaceAll('"', '""')}" LIMIT 1000` : "SELECT 1" });
      setTabs((previous) => [...previous, tab]);
      selectTab(tab.id);
    } catch (error) {
      updateTab(activeTab.id, { error: `${t("error")}: ${error instanceof Error ? error.message : String(error)}` });
    }
  }, [activeConnection, activeConnectionId, activeTab.id, connections, loadConnections, selectTab, setTabs, t, updateTab]);

  useEffect(() => {
    void invoke("set_native_menu_language", { language }).catch(() => undefined);
  }, [language]);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void listen<string>(NATIVE_MENU_EVENT, ({ payload }) => {
      if (cancelled) return;
      switch (payload) {
        case "new-sql": addTab(activeConnectionId); break;
        case "open-sql": void onOpenFile(); break;
        case "save-sql": void onSaveTab(); break;
        case "toggle-sidebar": setSidebarOpen((open) => !open); break;
        case "show-history": setHistoryOpen(true); break;
        case "open-settings": setFormatSettingsOpen(true); break;
      }
    }).then((cleanup) => {
      if (cancelled) cleanup();
      else unlisten = cleanup;
    }).catch(() => undefined);
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [activeConnectionId, addTab, onOpenFile, onSaveTab]);


  // The MCP UI bridge resolves the target connection and rechecks it after each await.
  const getMcpSchemaSummary = useCallback(async (connectionId: string, args: McpToolArgsByName["getSchemaSummary"] = {}): Promise<McpToolResultByName["getSchemaSummary"]> => {
    const s3 = connectionsRef.current.find((connection) => connection.id === connectionId && connection.dialect === "s3");
    const local = connectionsRef.current.some((connection) => connection.id === connectionId && connection.dialect === "duckdb");
    // S3 tables come from the bucket listing; their columns are read lazily, so MCP gets names only.
    // Local DuckDB lives in the Rust engine, not the backend, so its tables are the local datasets.
    const response: { relations: RelationInfo[] } = local
      ? { relations: [...await listAnalysisDatasets("local-duckdb"), ...await listAnalysisDatasets("federated")]
        .map((dataset) => ({ schema: "main", name: dataset.relationName, kind: "table" as const,
          columns: dataset.columns.map((column) => ({ name: column.name, dataType: column.dataType, nullable: column.nullable, isPrimaryKey: false })) })) }
      : s3
      ? { relations: (s3CatalogRef.current[connectionId] ?? (await discoverS3CatalogRef.current(s3)).sources)
        .map((source) => ({ schema: source.schema, name: source.name, kind: "table" as const })) }
      : await backend.call<{ relations: RelationInfo[] }>("metadata.listRelations", {
        connectionId,
        includeColumns: true,
      });
    const schemas = new Map<string, { name: string; relations: McpSchemaSummaryRelation[] }>();
    // Catalog comments help clients pick columns; long ones are cut to keep the summary bounded.
    const comment = (text: string | undefined) => {
      const trimmed = text?.trim();
      return trimmed ? { description: trimmed.length > MCP_COMMENT_CHARS ? `${trimmed.slice(0, MCP_COMMENT_CHARS - 1)}…` : trimmed } : {};
    };
    const filtered = response.relations.filter((relation) => (!args.schema || relation.schema === args.schema) && (!args.table || relation.name === args.table));
    const offset = args.offset ?? 0;
    const limit = args.limit ?? 50;
    for (const relation of filtered.slice(offset, offset + limit)) {
      const schema = schemas.get(relation.schema) ?? { name: relation.schema, relations: [] };
      schema.relations.push({
        name: relation.name,
        kind: relation.kind,
        ...comment(relation.description),
        columns: (relation.columns ?? []).map((column) => ({ name: column.name, dataType: column.dataType, ...comment(column.description) })),
      });
      schemas.set(relation.schema, schema);
    }
    return { connectionId, schemas: [...schemas.values()], ...(offset + limit < filtered.length ? { nextOffset: offset + limit } : {}) };
  }, []);

  const executeMcpLocal = useCallback(async (connectionId: string, sql: string, limit: number) => {
    const connection = connectionsRef.current.find((candidate) => candidate.id === connectionId && candidate.dialect === "s3");
    if (!connection) throw new Error("S3 connection is unavailable");
    return runS3SqlRef.current(connection, sql, limit, "mcp-s3", `s3-mcp-${crypto.randomUUID()}`);
  }, []);

  const getMcpTableIndexes = useCallback(async (
    connectionId: string,
    schema: string,
    table: string,
  ): Promise<McpToolResultByName["getTableIndexes"]> => {
    if (connectionsRef.current.some((connection) => connection.id === connectionId && (connection.dialect === "s3" || connection.dialect === "duckdb"))) return { connectionId, indexes: [] };
    const response = await backend.call<{ indexes: McpToolResultByName["getTableIndexes"]["indexes"] }>(
      "metadata.listIndexes",
      { connectionId, schema, table },
    );
    return { connectionId, indexes: response.indexes };
  }, []);

  const explainMcpSql = useCallback(async (
    connectionId: string,
    sql: string,
  ): Promise<McpToolResultByName["explainSql"]> => {
    const state = mcpStateRef.current;
    // MongoDB SQL mode belongs to the active tab, so it only applies to the active connection.
    const mongoSql = state.activeConnection?.id === connectionId && state.activeConnection.dialect === "mongodb" && state.activeTab?.mongoSqlMode;
    const s3 = connectionsRef.current.find((connection) => connection.id === connectionId && connection.dialect === "s3");
    if (s3) {
      // EXPLAIN ANALYZE would run the statement, so only plain read-only SQL is explained.
      const readOnly = analyzeReadOnlySql(sql, "s3");
      if (!readOnly.readOnly || /^\s*analy[sz]e\b/iu.test(sql)) throw new Error(readOnly.readOnly ? "EXPLAIN ANALYZE is not available over MCP" : readOnly.reason);
      const plan = await runS3SqlRef.current(s3, `EXPLAIN ${sql}`, 100, "mcp-s3", `s3-mcp-explain-${crypto.randomUUID()}`);
      return { connectionId, textual: plan.rows.map((row) => row.map((cell) => String(cell ?? "")).join("\n")).join("\n"), format: "text" };
    }
    const response = mongoSql
      ? await runMongoSql(connectionId, sql, 100, `mongo-mcp-explain-${crypto.randomUUID()}`, true).then((result) => ({ textual: result.rows.map((row) => row.join("\n")).join("\n"), format: "text" as const }))
      : await backend.call<McpToolResultByName["explainSql"] & { raw: unknown }>("query.explain", { connectionId, sql });
    return { connectionId, textual: response.textual, format: response.format };
  }, []);

  const proposeMcpEdit = useCallback((args: { sql: string; rationale: string; tabId: string; originalSql: string; expiresAt?: number }) => {
    return new Promise<"approved" | "rejected" | "stale">((resolve) => {
      if (args.expiresAt !== undefined && args.expiresAt <= Date.now() + MCP_PROPOSAL_SAFETY_WINDOW_MS) {
        resolve("rejected");
        return;
      }
      if (mcpProposalResolverRef.current) { resolve("rejected"); return; }
      mcpProposalResolverRef.current = resolve;
      // The approval must be on top: a still-open MCP panel would cover it.
      setMcpDialogOpen(false);
      const { activeTab, activeConnection } = mcpStateRef.current;
      const isActiveTab = activeTab?.id === args.tabId;
      setMcpProposal({
        tabId: args.tabId,
        ...(isActiveTab ? { tabTitle: activeTab.title } : {}),
        ...(isActiveTab && activeConnection ? { connectionLabel: `${activeConnection.label} (${DIALECT_LABELS[activeConnection.dialect] ?? activeConnection.dialect})` } : {}),
        originalSql: args.originalSql,
        proposedSql: args.sql,
        rationale: args.rationale,
        expiresAt: args.expiresAt,
        revision: getTabRevision(args.tabId),
      });
      void notifyDesktop({ title: t("mcpEditTitle"), body: t("mcpApprovalNotificationBody") });
    });
  }, [getTabRevision, t]);

  const approveMcpExecution = useCallback((args: { sql: string; limit: number; connectionId: string; suggested: boolean; expiresAt: number }) => {
    return new Promise<McpExecutionOutcome>((resolve) => {
      if (mcpProposalResolverRef.current || args.expiresAt <= Date.now() + MCP_PROPOSAL_SAFETY_WINDOW_MS) { resolve({ outcome: "rejected" }); return; }
      mcpProposalResolverRef.current = (outcome, connectionId) => resolve(outcome === "approved" && connectionId ? { outcome, connectionId } : { outcome: outcome === "approved" ? "stale" : outcome });
      const state = mcpStateRef.current;
      const label = state.connections.find((connection) => connection.id === args.connectionId)?.label ?? args.connectionId;
      setMcpDialogOpen(false);
      setMcpProposal({
        kind: "execute",
        tabId: state.activeTab?.id ?? "",
        connectionId: args.connectionId,
        ...(args.suggested ? { suggestedConnectionId: args.connectionId } : {}),
        limit: args.limit,
        expiresAt: args.expiresAt,
        originalSql: "",
        proposedSql: args.sql,
        rationale: "",
        revision: 0,
      });
      void notifyDesktop({ title: t("mcpExecuteTitle"), body: `${t("mcpApprovalNotificationBody")}\n${label}` });
    });
  }, [t]);

  const resolveMcpProposal = useCallback((outcome: "approved" | "rejected" | "stale", connectionId?: string) => {
    const resolver = mcpProposalResolverRef.current;
    mcpProposalResolverRef.current = null;
    setMcpProposal(null);
    resolver?.(outcome, connectionId);
  }, []);

  const selectMcpExecutionConnection = useCallback((connectionId: string) => {
    setMcpProposal((current) => current?.kind === "execute" ? { ...current, connectionId } : current);
  }, []);

  const applyMcpProposal = useCallback(() => {
    if (!mcpProposal) return;
    if (mcpProposal.expiresAt !== undefined && mcpProposal.expiresAt <= Date.now() + MCP_PROPOSAL_SAFETY_WINDOW_MS) {
      resolveMcpProposal("rejected");
      return;
    }
    if (mcpProposal.kind === "execute") {
      const chosen = mcpStateRef.current.connections.find((connection) => connection.id === mcpProposal.connectionId);
      if (!chosen || chosen.mcpAccess === "off") { resolveMcpProposal("stale"); return; }
      resolveMcpProposal("approved", chosen.id);
      return;
    }
    const applied = compareAndSwapTabSql(
      mcpProposal.tabId,
      mcpProposal.revision,
      mcpProposal.originalSql,
      mcpProposal.proposedSql,
      () => mcpProposal.expiresAt === undefined || mcpProposal.expiresAt > Date.now() + MCP_PROPOSAL_SAFETY_WINDOW_MS,
    );
    if (!applied) {
      resolveMcpProposal("stale");
      return;
    }
    // The previous run's error was about the SQL that was just replaced.
    updateTab(mcpProposal.tabId, { error: null, notice: null });
    resolveMcpProposal("approved");
  }, [compareAndSwapTabSql, mcpProposal, resolveMcpProposal, updateTab]);

  useEffect(() => {
    if (!mcpProposal?.expiresAt) return;
    const delay = Math.max(0, mcpProposal.expiresAt - MCP_PROPOSAL_SAFETY_WINDOW_MS - Date.now());
    const timer = window.setTimeout(() => resolveMcpProposal("rejected"), delay);
    return () => window.clearTimeout(timer);
  }, [mcpProposal, resolveMcpProposal]);

  useEffect(() => {
    const bridge = new McpUiBridge({
      readState: () => ({ ...mcpStateRef.current, editor: editorRef.current }),
      getSchemaSummary: getMcpSchemaSummary,
      getTableIndexes: getMcpTableIndexes,
      explainSql: explainMcpSql,
      proposeEdit: proposeMcpEdit,
      approveExecution: approveMcpExecution,
      executeLocal: executeMcpLocal,
      onStatus: (status, error) => {
        setMcpStatus(status);
        setMcpError(error ?? null);
      },
    });
    setMcpStarted(true);
    bridge.start();
    void bridge.refresh();
    return () => {
      bridge.stop();
      setMcpStarted(false);
      mcpProposalResolverRef.current?.("rejected");
      mcpProposalResolverRef.current = null;
    };
  }, [approveMcpExecution, executeMcpLocal, explainMcpSql, getMcpSchemaSummary, getMcpTableIndexes, proposeMcpEdit]);

  const mcpActive = Boolean(mcpStatus?.uiConnected && (mcpStatus.queueSize > 0 || mcpStatus.inFlight > 0));
  const mcpState: McpVisualState = mcpError ? "error" : !mcpStarted ? "inactive" : mcpActive ? "connected" : "listening";

  const setMongoSqlMode = (enabled: boolean) => {
    if (running || activeConnection?.dialect !== "mongodb") return;
    if (enabled === (activeTab.mongoSqlMode === true)) return;
    updateTab(activeTab.id, { mongoSqlMode: enabled,
      ...(enabled ? { mongoNativeText: activeTab.sql, sql: activeTab.mongoSqlText ?? "SELECT 1" }
        : { mongoSqlText: activeTab.sql, sql: activeTab.mongoNativeText ?? initialMongoQuery(activeConnection.endpoint, sidebarCache[activeConnection.id]?.relations) }),
      error: null, latestSqlExecutionError: null });
    setResult(null); setCtePreviewName(null); setEditability(null); setPlanText(null); setDiagnostics([]);
  };

  const monacoTheme = useEditorMonacoTheme(name);

  const sidebarData = activeConnectionId ? sidebarCache[activeConnectionId] : undefined;
  const activeDatabase = connectionDatabase(activeConnection);
  let resultsTarget: string | null = null;
  if (activeConnection) resultsTarget = activeDatabase ? `${activeConnection.label} · ${activeDatabase}` : activeConnection.label;

  return (
    <div
      style={{
        display: "grid",
        gridTemplateColumns: "auto minmax(0, 1fr)",
        gridTemplateRows: `auto auto minmax(0, ${100 - resultsPercent}fr) 6px minmax(0, ${resultsPercent}fr) auto`,
        height: "100dvh",
        background: tokens.colorNeutralBackground1,
        color: tokens.colorNeutralForeground1,
      }}
      data-theme={name}
    >
      <header className="omni-app-header" style={{ gridColumn: "1 / -1", gridRow: 1 }} data-tauri-drag-region>
        <Menu>
          <MenuTrigger disableButtonEnhancement>
            <button type="button" className="omni-header-icon-button" aria-label={t("appMenu")} title={t("appMenu")}><NavigationRegular fontSize={18} /></button>
          </MenuTrigger>
          <MenuPopover>
            <MenuList>
              <MenuItem icon={<AddRegular />} onClick={() => addTab(activeConnectionId)}>{t("newSqlTab")}</MenuItem>
              <MenuItem icon={<FolderOpenRegular />} onClick={() => void onOpenFile()}>{t("openSavedTab")}</MenuItem>
              <MenuItem icon={<SaveRegular />} onClick={() => void onSaveTab()}>{t("saveTab")}</MenuItem>
              <MenuDivider />
              <MenuItem icon={<DatabaseRegular />} onClick={onAddConnection}>{t("newConnection")}</MenuItem>
              <MenuItem icon={<FolderRegular />} onClick={() => setManageConnectionsOpen(true)}>{t("manageConnectionsEllipsis")}</MenuItem>
              <MenuItem icon={<DocumentArrowUpRegular />} onClick={() => void onImportLocalFile()}>{t("analysisImportFile")}</MenuItem>
              <MenuDivider />
              <MenuItem icon={<HistoryRegular />} onClick={() => setHistoryOpen((v) => !v)}>{t("history")}</MenuItem>
              <MenuItem icon={<BookRegular />} onClick={() => setCommandLibraryOpen(true)}>{t("commandLibrary")}</MenuItem>
              <MenuItem icon={<PanelLeftRegular />} onClick={() => setSidebarOpen((v) => !v)}>{t("toggleSidebar")}</MenuItem>
              <MenuItem icon={<SettingsRegular />} onClick={() => setFormatSettingsOpen(true)}>{t("settings")}</MenuItem>
              <MenuDivider />
              <MenuItem icon={<AppsListRegular />} onClick={() => setBackgroundProcessesOpen(true)}>{t("backgroundProcesses")}</MenuItem>
              <MenuItem icon={<ArrowSyncRegular />} onClick={() => void emit(CHECK_FOR_UPDATES_EVENT).catch(() => undefined)}>{t("checkForUpdatesMenu")}</MenuItem>
              {usesCustomTitleBar() && <MenuItem icon={<SignOutRegular />} onClick={() => void getCurrentWindow().close()}>{t("exitApp")}</MenuItem>}
            </MenuList>
          </MenuPopover>
        </Menu>
        <div className="omni-logo">
          <img src="/omni-sql.svg" alt="" height={22} />
          <Title1 className="wordmark">omni-sql</Title1>
        </div>
        <ConnectionSwitcher
          connections={connections}
          groups={connectionGroups}
          activeConnectionId={activeConnectionId}
          activeDatabase={activeDatabase}
          health={connectionHealth}
          usage={connectionUsage}
          onSelect={(id) => void onSelectConnection(id)}
          onAdd={onAddConnection}
          onEdit={onEditConnection}
          onDuplicate={onDuplicateConnection}
          onRemove={(id) => void onRemoveConnections([id])}
          onMove={onMoveConnection}
          onManage={() => setManageConnectionsOpen(true)}
        />
        <span className="omni-header-spacer" data-tauri-drag-region />
        <button
          type="button"
          onClick={toggle}
          aria-label={name === "dark" ? t("switchToLightTheme") : t("switchToDarkTheme")}
          title={name === "dark" ? t("switchToLightTheme") : t("switchToDarkTheme")}
          className="omni-theme-toggle"
        >
          {name === "dark" ? <WeatherSunnyRegular fontSize={18} /> : <WeatherMoonRegular fontSize={18} />}
        </button>
        <WindowControls />
        <WindowResizeHandles />
      </header>

      <div className="omni-editor-controls" style={{ gridColumn: 2, gridRow: 2, minWidth: 0 }}>
        <TabBar
          tabs={tabs.map((tab) => {
            const tabConnection = tab.connectionId ? connections.find((connection) => connection.id === tab.connectionId) : undefined;
            return {
              id: tab.id,
              title: tab.title,
              dirty: tab.filePath != null && tab.sql !== tab.savedSql,
              dialect: tabConnection?.dialect,
              subtitle: tabConnection ? `${DIALECT_LABELS[tabConnection.dialect] ?? tabConnection.dialect} · ${tabConnection.label}` : undefined,
            };
          })}
          activeTabId={activeTabId}
          onSelect={selectTab}
          onClose={closeTab}
          onAdd={() => addTab(activeConnectionId)}
          onRename={renameTab}
        />
        <Toolbar
          mongoControls={activeConnection?.dialect === "mongodb" && <div className="omni-toolbar-mongo-controls">
            <div role="radiogroup" aria-label={t("mongoSqlMode")} className="omni-segmented">
              <button type="button" role="radio" aria-checked={activeTab.mongoSqlMode === true} disabled={running} title={t("mongoSqlMode")} onClick={() => setMongoSqlMode(true)}>SQL</button>
              <button type="button" role="radio" aria-checked={activeTab.mongoSqlMode !== true} disabled={running} onClick={() => setMongoSqlMode(false)}>Mongo JSON</button>
            </div>
            {!activeTab.mongoSqlMode && <Button size="small" appearance="transparent" icon={<ArrowSwapRegular />} disabled={running} onClick={() => void handleConvertMongo()} title={t("mongoConvertHint")}>
              {t("mongoConvert")}
            </Button>}
          </div>}
          activeConnectionId={activeConnectionId}
          busyMsg={busyMsg}
          running={running}
          limit={activeTab.queryLimit}
          onAdd={() => addTab(activeConnectionId)}
          onRun={handleRun}
          onExplain={handleExplain}
          explainAvailable={activeConnection?.dialect === "mongodb" || (activeDialect !== "s3" && activeDialect !== "duckdb")}
          onCancelRun={handleCancelRun}
          onRunChoice={handleRunChoice}
          onRunChoiceCancel={handleRunChoiceCancel}
          pendingRunCount={pendingRun ? pendingRun.sqls.length : null}
          onLimitChange={(limit) => updateTab(activeTab.id, { queryLimit: limit })}
          onSave={onSaveTab}
          onOpen={onOpenFile}
          onOpenFormatSettings={() => setFormatSettingsOpen(true)}
          sidebarOpen={sidebarOpen}
          onToggleSidebar={() => setSidebarOpen((v) => !v)}
          onToggleHistory={() => setHistoryOpen((v) => !v)}
          onOpenCommandLibrary={() => setCommandLibraryOpen(true)}
          onSendToAnalysis={activeDialect === "s3" || activeDialect === "duckdb" || activeDialect === "mongodb" ? undefined : sendCurrentSqlToAnalysis}
          onAnalyzeLocally={result ? () => { setAnalysisLoadOrigin(analysisSourceStreaming && analysisSourceSql ? "source" : "displayed"); setAnalysisImportError(null); setAnalysisImportOpen(true); } : undefined}
          analyzingLocally={analysisImporting}
          onImportLocalFile={onImportLocalFile}
        />
      </div>

      <aside style={{ gridColumn: 1, gridRow: "2 / span 4", minHeight: 0 }}>
        <Sidebar
          open={sidebarOpen}
          connections={connections}
          connection={activeConnection}
          connectionId={activeConnectionId}
          mongoSqlMode={activeTab.mongoSqlMode === true}
          relations={sidebarData?.relations ?? []}
          schemas={sidebarData?.schemas ?? []}
          functions={sidebarData?.functions ?? []}
          loading={sidebarLoading}
          metadataRefreshFailed={activeConnectionId !== null && metadataRefreshFailures[activeConnectionId] === true}
          metadataRefreshing={activeConnectionId !== null && metadataRefreshing[activeConnectionId] === true}
          onInsert={(text) => editorRef.current?.insertAtCursor(text)}
          onAddConnection={onAddConnection}
          onDeleteLocalDataset={(relationName) => void onDeleteLocalDataset(relationName)}
          onRenameLocalDataset={(relationName) => void onRenameLocalDataset(relationName)}
          onInsertLocalDataset={onInsertLocalDataset}
          onExportDump={(schema, table, schemaTables) => { if (activeConnectionId) setDumpTarget({ connectionId: activeConnectionId, schema, table, schemaTables }); }}
          onShowS3TableInfo={(schema, table) => void showS3TableInfo(schema, table)}
          onRefreshLinkedData={localDatasets.some((dataset) => dataset.linked) ? () => void refreshLinkedData() : undefined}
          onImportDatabaseTable={() => { setCrossSourceConnectionId(""); setCrossSourceSql(""); setCrossSourceSearch(""); setCrossSourceError(null); setCrossSourceOpen(true); }}
          onEditConnection={onEditConnection}
          onRefreshMetadata={onRefreshMetadata}
          onLoadS3Columns={activeConnectionId ? (schema, table) => loadS3Columns(activeConnectionId, schema, table) : undefined}
          s3Prefix={activeConnectionId ? s3Prefixes[activeConnectionId] ?? "" : ""}
          duckLakeCandidates={activeConnectionId ? s3DuckLakeCandidates[activeConnectionId] ?? [] : []}
          s3CatalogTruncated={activeConnectionId ? s3CatalogTruncated[activeConnectionId] ?? false : false}
          onS3PrefixChange={onS3PrefixChange}
          onOpenInNewTab={onOpenInNewTab}
          localDatasets={localDatasets}
          localDatasetsLoading={localDatasetsLoading}
          localDatasetsError={localDatasetsError}
          onOpenAnalysis={() => void openLocalDataset()}
          onOpenLocalDataset={(dataset) => void openLocalDataset(dataset)}
          onImportLocalFile={onImportLocalFile}
          onRefreshLocalDatasets={() => setLocalDatasetsRevision((value) => value + 1)}
        />
      </aside>

      <section
        style={{ gridColumn: 2, gridRow: 3, minHeight: 0, overflow: "hidden", display: "flex", flexDirection: "column" }}
      >
        <div style={{ flex: 1, minHeight: 0, display: "flex", flexDirection: "column" }}>
          <div style={{ flex: 1, minHeight: 0 }}><Editor
            ref={editorRef}
            value={activeTab.sql}
            onChange={(sql) => updateTabSql(activeTab.id, sql)}
            onRun={handleRun}
            onRunAll={handleRunAll}
            onPreviewCte={handlePreviewCte}
            onSave={onSaveTab}
            onCursorChange={setCursorPosition}
            onAutocomplete={handleAutocomplete}
            diagnostics={diagnostics}
            onApplyTranspiled={handleApplyTranspiled}
            dialect={activeDialect}
            theme={monacoTheme}
            formatterSettings={formatterSettings}
            onFormatError={(message) => {
              setBusyMsg(`${t("error")}: ${message}`);
              window.setTimeout(() => setBusyMsg(null), 4_000);
            }}
          /></div>
        </div>
      </section>

      <div
        className="omni-results-resize-handle"
        style={{ gridColumn: 2, gridRow: 4 }}
        role="separator"
        aria-orientation="horizontal"
        aria-label={t("resizeResultsPanel")}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={Math.round(resultsPercent)}
        tabIndex={0}
        onPointerDown={(event) => {
          const editor = event.currentTarget.previousElementSibling;
          const results = event.currentTarget.nextElementSibling;
          if (!editor || !results) return;
          resultsDrag.current = { y: event.clientY, height: results.getBoundingClientRect().height, total: editor.getBoundingClientRect().height + results.getBoundingClientRect().height };
          event.currentTarget.setPointerCapture(event.pointerId);
        }}
        onPointerMove={(event) => {
          const drag = resultsDrag.current;
          if (!drag) return;
          const height = Math.max(100, Math.min(drag.total - 100, drag.height + drag.y - event.clientY));
          setResultsPercent(100 * height / drag.total);
        }}
        onPointerUp={() => { resultsDrag.current = null; }}
        onPointerCancel={() => { resultsDrag.current = null; }}
        onKeyDown={(event) => {
          if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
          event.preventDefault();
          setResultsPercent((value) => Math.max(10, Math.min(90, value + (event.key === "ArrowUp" ? 5 : -5))));
        }}
      />

      <section style={{ gridColumn: 2, gridRow: 5, minHeight: 0, overflow: "hidden", display: "flex", flexDirection: "column" }}>
        {ctePreviewName !== null && <output className="omni-cte-preview-banner">{t("ctePreviewResult").replace("{name}", ctePreviewName)}</output>}
        <div style={{ flex: 1, minHeight: 0 }}><ResultsGrid running={running} result={result} error={activeTab.error} notice={activeTab.notice ?? null} planText={planText} editability={editability} relations={sidebarData?.relations ?? []} onLookupRelated={(source, value) => backend.call<QueryResult>("relation.lookup", { connectionId: activeConnectionId, source, value })} onCellEdit={handleCellEdit} onInsertRow={handleInsertRow} onExportFullCsv={activeDialect === "duckdb" && result && analysisSourceSql ? exportFullLocalCsv : undefined} emptyState={{ target: resultsTarget, limit: activeTab.queryLimit, onOpenHistory: () => setHistoryOpen(true) }} sourceSql={analysisSourceSql} onColumnSelect={onGridColumnSelect} /></div>
      </section>

      <div style={{ gridColumn: "1 / -1", gridRow: 6 }}>
        <StatusBar compactConnection connection={activeConnection} database={activeDatabase} result={result} cursorPosition={cursorPosition} busyMsg={busyMsg} health={connectionHealth} update={updateInfo} updateStatus={updateCheckStatus} onInstallUpdate={supportsInAppUpdate() && !portableInstall ? installUpdate : undefined} mcpState={mcpState} mcpStatus={mcpStatus} mcpError={mcpError} mcpOpen={mcpDialogOpen} onMcpOpenChange={setMcpDialogOpen} memoryLimitMb={usesAnalysisEngine ? memoryLimitMb : null} onMemoryLimitClick={() => setMemoryLimitOpen(true)} columnComment={columnComment} />
      </div>
      <DumpDialog target={dumpTarget} onClose={() => setDumpTarget(null)} />
      <S3TableInfoDialog state={s3TableInfo} onClose={() => { s3InfoRequestRef.current += 1; setS3TableInfo(null); }} />
      {memoryLimitOpen && <MemoryLimitDialog memoryLimitMb={memoryLimitMb} onClose={() => setMemoryLimitOpen(false)} onSave={saveMemoryLimit} />}

      {dialogOpen && <ConnectionDialog
        open={dialogOpen}
        editing={editingConfig}
        duplicating={duplicatingConnection}
        onClose={() => setDialogOpen(false)}
        onSaved={onConnectionSaved}
      />}

      <BackgroundProcessesDialog open={backgroundProcessesOpen} onClose={() => setBackgroundProcessesOpen(false)} language={language} />

      <Dialog open={crossSourceOpen} onOpenChange={(_, data) => { if (!crossSourceBusy) setCrossSourceOpen(data.open); }}>
        <DialogSurface className="omni-standard-dialog">
          <DialogBody className="omni-dialog-body">
            <DialogTitle>{t("addTableToJoin")}</DialogTitle>
            <DialogContent style={{ display: "flex", flexDirection: "column", gap: 12 }}>
              <div>{t("crossSourceHint")}</div>
              <Dropdown
                className="omni-cross-source-picker"
                aria-label={t("sourceDatabase")}
                placeholder={t("ducklakeSelectConnection")}
                value={selectedCrossSourceConnection?.text ?? ""}
                button={selectedCrossSourceConnection ? { children: <span className="omni-connection-option"><EnvironmentBadge connection={selectedCrossSourceConnection.connection} />{selectedCrossSourceConnection.label}</span> } : undefined}
                selectedOptions={crossSourceConnectionId ? [crossSourceConnectionId] : []}
                onOptionSelect={(_, data) => { setCrossSourceConnectionId(data.optionValue ?? ""); setCrossSourceSql(""); setCrossSourceSearch(""); setCrossSourceError(null); }}
              >
                {crossSourceConnectionOptions.map((option) => <Option key={option.id} value={option.id} text={option.text}><span className="omni-connection-option"><EnvironmentBadge connection={option.connection} />{option.label}</span></Option>)}
              </Dropdown>
              {crossSourceConnectionId && <>
                <Combobox
                  className="omni-cross-source-picker"
                  freeform
                  aria-label={t("availableTables")}
                  placeholder={t("searchSourceTable")}
                  value={crossSourceSearch}
                  onChange={(event) => setCrossSourceSearch(event.currentTarget.value)}
                  onOptionSelect={(_, data) => {
                    const relation = crossSourceRelations.find((item) => `${item.schema}.${item.name}` === data.optionValue);
                    if (!relation) return;
                    setCrossSourceSearch(`${relation.schema}.${relation.name}`);
                    selectCrossSourceRelation(relation);
                  }}
                >
                  {crossSourceTableOptions.map((qualified) => <Option key={qualified} value={qualified}>{qualified}</Option>)}
                </Combobox>
                <textarea className="omni-cross-source-sql" aria-label={t("sourceSql")} value={crossSourceSql} onChange={(event) => setCrossSourceSql(event.target.value)} rows={4} placeholder="SELECT * FROM schema.table WHERE ..." />
                {linkedTablesEnabled && <label><input type="checkbox" checked={crossSourceLink} onChange={(event) => setCrossSourceLink(event.target.checked)} /> {t("linkSourceTable")}</label>}
                {!(linkedTablesEnabled && crossSourceLink) && <label><input type="checkbox" checked={crossSourceAllRows} onChange={(event) => setCrossSourceAllRows(event.target.checked)} /> {t("importAllRows")}</label>}
                {!(linkedTablesEnabled && crossSourceLink) && !crossSourceAllRows && <Input type="number" min={1} max={1000000} aria-label={t("rowLimit")} value={String(crossSourceLimit)} onChange={(_, data) => setCrossSourceLimit(Math.max(1, Math.min(1000000, Number(data.value) || 1)))} />}
                <div>{t("crossSourceLocalHint")}</div>
              </>}
              {crossSourceError && <MessageBar intent="error"><MessageBarBody>{crossSourceError}</MessageBarBody></MessageBar>}
            </DialogContent>
            <DialogActions className="omni-dialog-actions">
              <Button appearance="secondary" disabled={crossSourceBusy} onClick={() => setCrossSourceOpen(false)}>{t("cancel")}</Button>
              <Button appearance="primary" disabled={crossSourceBusy || !crossSourceConnectionId || !crossSourceSql.trim()} onClick={() => void importCrossSource()}>{crossSourceBusy ? t("importing") : t("addToJoin")}</Button>
            </DialogActions>
          </DialogBody>
        </DialogSurface>
      </Dialog>

      <Dialog open={analysisImportOpen}>
        <DialogSurface className="omni-standard-dialog omni-analysis-import-dialog">
          <DialogBody className="omni-dialog-body">
            <DialogTitle className="omni-analysis-import-title"><DuckDbIcon size={18} /> {t("analysisImportHeading")}</DialogTitle>
            <DialogContent className="omni-analysis-import-content">
              <p className="omni-analysis-import-intro">{t("analysisImportIntro")}</p>
              <div className="omni-analysis-import-heading" id="omni-analysis-load-from">{t("analysisLoadFrom")}</div>
              <RadioGroup
                aria-labelledby="omni-analysis-load-from"
                className="omni-analysis-import-options"
                value={analysisLoadOrigin}
                onChange={(_, data) => setAnalysisLoadOrigin(data.value as "displayed" | "source")}
              >
                <Radio value="displayed" className="omni-analysis-import-option" label={<><strong>{t("analysisDisplayedResult")}</strong><span>{t("analysisDisplayedCount").replace("{count}", result?.rows.length.toLocaleString(language) ?? "0").replace("{more}", result?.rowsMoreAvailable ? t("analysisMoreRows") : "")}</span></>} />
                <Radio value="source" className="omni-analysis-import-option" disabled={!analysisSourceStreaming || !analysisSourceSql} label={<><strong>{t("analysisSourceQuery")}</strong><span>{t("analysisSourceQueryHint")}</span></>} />
              </RadioGroup>
              <div className="omni-analysis-import-heading" id="omni-analysis-rows">{t("analysisRowsToImport")}</div>
              <div role="radiogroup" aria-labelledby="omni-analysis-rows" className="omni-segmented omni-analysis-rows">
                {([
                  ["full", "analysisRowsAll", analysisLoadOrigin === "source" ? "analysisFullSnapshot" : "analysisDisplayedFull"],
                  ["first_n", "analysisRowsFirst", analysisLoadOrigin === "source" ? "analysisFirstN" : "analysisDisplayedFirstN"],
                  ["reservoir", "analysisRowsSample", analysisLoadOrigin === "source" ? "analysisReservoir" : "analysisDisplayedReservoir"],
                ] as const).map(([value, label, description]) => (
                  <button key={value} type="button" role="radio" aria-checked={analysisSelection === value} title={t(description)} onClick={() => setAnalysisSelection(value)}>{t(label)}</button>
                ))}
              </div>
              {analysisSelection !== "full" && (
                <label className="omni-analysis-sample-rows">
                  {t("analysisSampleRows")}
                  <Input
                    type="number"
                    min={1}
                    max={10_000}
                    value={String(analysisSampleRows)}
                    aria-label={t("analysisSampleRows")}
                    onChange={(_, data) => setAnalysisSampleRows(Math.max(1, Math.min(10_000, Number(data.value) || 1)))}
                  />
                  <span>{t("analysisRowsMax")}</span>
                </label>
              )}
              {analysisImportStatus && (
                <div role="status" aria-live="polite" className="omni-analysis-import-progress">
                  <span aria-hidden className="omni-analysis-import-bar"><span style={{ width: analysisImportStatus.scannedRows > 0 ? `${Math.min(100, Math.round((analysisImportStatus.retainedRows / Math.max(1, analysisSelection === "full" ? analysisImportStatus.scannedRows : analysisSampleRows)) * 100))}%` : "0%" }} /></span>
                  {analysisImportStatus.scannedRows.toLocaleString(language)} {t("analysisRowsScanned")} · {analysisImportStatus.retainedRows.toLocaleString(language)} {t("analysisRowsRetained")} · {(analysisImportStatus.processedBytes / 1_048_576).toFixed(1)} MiB
                </div>
              )}
              {analysisImportError && <MessageBar intent="error"><MessageBarBody>{analysisImportError}</MessageBarBody></MessageBar>}
            </DialogContent>
            <DialogActions className="omni-dialog-actions">
              <Button appearance="secondary" onClick={() => setAnalysisImportOpen(false)}>{t("cancel")}</Button>
              <Button appearance="primary" disabled={analysisImporting || (analysisLoadOrigin === "source" && (!analysisSourceStreaming || !analysisSourceSql))} onClick={() => void importCurrentResultForAnalysis()}>
                {analysisImporting ? t("analysisImporting") : t("analyzeLocally")}
              </Button>
              {analysisImporting && analysisImportOperationId && (
                <Button appearance="secondary" onClick={() => void cancelAnalysis(analysisImportOperationId)}>{t("stop")}</Button>
              )}
            </DialogActions>
          </DialogBody>
        </DialogSurface>
      </Dialog>

      <Dialog open={metadataRefreshConfirmOpen} onOpenChange={(_, data) => setMetadataRefreshConfirmOpen(data.open)}>
        <DialogSurface className="omni-standard-dialog omni-confirm-dialog">
          <DialogBody className="omni-dialog-body">
            <DialogTitle>{t("refreshMetadata")}</DialogTitle>
            <DialogContent>{t("refreshMetadataConfirm")}</DialogContent>
            <DialogActions className="omni-dialog-actions">
              <Button appearance="secondary" onClick={() => setMetadataRefreshConfirmOpen(false)}>{t("cancel")}</Button>
              <Button
                appearance="primary"
                onClick={() => {
                  setMetadataRefreshConfirmOpen(false);
                  void introspectActive();
                }}
              >
                {t("refresh")}
              </Button>
            </DialogActions>
          </DialogBody>
        </DialogSurface>
      </Dialog>

      <FormatSettings
        appVersion={appVersion}
        open={formatSettingsOpen}
        dialect={activeDialect}
        settings={formatterSettings}
        onClose={() => setFormatSettingsOpen(false)}
        onSave={onSaveFormatSettings}
        theme={name}
        onThemeChange={(next) => { if (next !== name) toggle(); }}
        density={density}
        onDensityChange={onDensityChange}
        desktopNotifications={desktopNotifications}
        onDesktopNotificationsChange={(enabled) => { setDesktopNotifications(enabled); saveDesktopNotificationsEnabled(enabled); }}
        linkedTables={linkedTablesEnabled}
        onLinkedTablesChange={(enabled) => { setLinkedTablesEnabled(enabled); saveLinkedTablesEnabled(enabled); }}
        columnComments={columnCommentsEnabled}
        onColumnCommentsChange={(enabled) => { setColumnCommentsEnabled(enabled); saveColumnCommentsEnabled(enabled); }}
        {...(supportsInAppUpdate() && !portableInstall ? {
          betaUpdates: updateChannel === "beta",
          onBetaUpdatesChange: (enabled: boolean) => { const channel = enabled ? "beta" : "stable"; setUpdateChannel(channel); saveUpdateChannel(channel); },
        } : {})}
        mcpSummary={mcpState === "connected" ? t("mcpConnected") : mcpState === "error" ? t("mcpError") : mcpState === "listening" ? t("mcpListening") : t("mcpInactive")}
        onOpenMcp={() => { setFormatSettingsOpen(false); setMcpDialogOpen(true); }}
      />

      <SqlCommandLibrary
        open={commandLibraryOpen}
        dialect={activeDialect}
        onClose={() => setCommandLibraryOpen(false)}
        onInsert={(sql) => editorRef.current?.insertAtCursor(sql, true)}
      />

      <ExecutionRiskDialog
        analysis={pendingRiskRun?.analysis ?? null}
        onCancel={() => setPendingRiskRun(null)}
        onConfirm={(suppressWarningsForConnection) => {
          if (!pendingRiskRun) return;
          const { sqls, label, ctePreview } = pendingRiskRun;
          if (suppressWarningsForConnection && activeConnectionId) {
            setTrustedWarningConnections((current) => {
              const next = new Set(current).add(activeConnectionId);
              saveTrustedWarningConnections(next);
              return next;
            });
          }
          setPendingRiskRun(null);
          void runSqlSequence(sqls, label, true, ctePreview);
        }}
      />

      <HistoryPanel open={historyOpen} entries={history} onClose={() => setHistoryOpen(false)} onClear={onClearHistory}
        onOpenInNewTab={(sql, connectionId) => { setHistoryOpen(false); const tab = makeTab({ title: t("history"), sql, connectionId: connectionId && connections.some((item) => item.id === connectionId) ? connectionId : activeConnectionId }); setTabs((previous) => [...previous, tab]); selectTab(tab.id); }} />

      <VariablesDialog
        open={variablesOpen}
        variables={variableNames}
        onClose={() => {
          setVariablesOpen(false);
          setRunAfterVariables(null);
        }}
        onSubmit={handleVariablesSubmit}
      />

      <ManageConnectionsDialog
        open={manageConnectionsOpen}
        onClose={() => setManageConnectionsOpen(false)}
        connections={connections}
        groups={connectionGroups}
        usage={connectionUsage}
        onAdd={onAddConnection}
        onImport={() => setConnectionImportOpen(true)}
        onExport={(ids) => exportConnectionsFile(buildConnectionExport(connections.filter((connection) => ids.includes(connection.id)), connectionGroups))}
        onEdit={onEditConnection}
        onDuplicate={onDuplicateConnection}
        onRemove={onRemoveConnections}
        onMove={onMoveConnection}
        onCreateGroup={onCreateConnectionGroup}
        onRenameGroup={onRenameConnectionGroup}
        onDeleteGroup={onDeleteConnectionGroup}
      />
      <ConnectionImportDialog
        open={connectionImportOpen}
        connections={connections}
        groups={connectionGroups}
        onClose={() => setConnectionImportOpen(false)}
        onImported={async () => { await loadConnectionGroups(); await loadConnections(); }}
      />
      <Dialog open={pendingConnectionSwitch !== null} onOpenChange={(_, data) => { if (!data.open) setPendingConnectionSwitch(null); }}>
        <DialogSurface className="omni-standard-dialog">
          <DialogBody className="omni-dialog-body">
            <DialogTitle>{t("switchConnectionTitle").replace("{connection}", connections.find((item) => item.id === pendingConnectionSwitch)?.label ?? "")}</DialogTitle>
            <DialogContent>
              <Text>{t("switchConnectionBody").replace("{tab}", activeTab.title).replace("{connection}", activeConnection?.label ?? "")}</Text>
            </DialogContent>
            <DialogActions className="omni-dialog-actions">
              <Button appearance="subtle" onClick={() => setPendingConnectionSwitch(null)}>{t("cancel")}</Button>
              <Button onClick={() => { if (pendingConnectionSwitch) void bindConnection(pendingConnectionSwitch, "this-tab"); }}>{t("switchConnectionThisTab")}</Button>
              <Button appearance="primary" onClick={() => { if (pendingConnectionSwitch) void bindConnection(pendingConnectionSwitch, "new-tab"); }}>{t("switchConnectionNewTab")}</Button>
            </DialogActions>
          </DialogBody>
        </DialogSurface>
      </Dialog>
      <McpEditDialog
        proposal={mcpProposal}
        connections={connections}
        activeConnectionId={activeConnection?.id ?? null}
        onSelectConnection={selectMcpExecutionConnection}
        onApply={applyMcpProposal}
        onReject={() => resolveMcpProposal("rejected")}
      />
      {csvOptionsDialog}
    </div>
  );
}
