import { useState } from "react";
import { Text, tokens } from "@fluentui/react-components";
import {
  PlugDisconnectedRegular,
  PlugConnectedRegular,
  ClockRegular,
  DocumentRegular,
  CursorRegular,
  PlugConnectedRegular as McpIcon,
  DeveloperBoardRegular as MemoryIcon,
} from "@fluentui/react-icons";
import { formatMemoryLimit } from "../lib/analysis-memory";
import type { QueryResult } from "@omni-sql/ts-types";
import { openUrl } from "@tauri-apps/plugin-opener";
import type { ConnectionEntry } from "../lib/backend";
import type { McpStatusResult } from "@omni-sql/ts-types";
import { DialectIcon } from "./DialectIcon";
import { useLanguage } from "../i18n";
import { McpStatusDialog } from "./McpStatusDialog";
import { formatDuration } from "../lib/format-duration";
export { createCopilotVsCodeMcpConfig } from "./McpStatusDialog";

export type ConnectionHealth = "unknown" | "verifying" | "online" | "offline";

export interface UpdateInfo {
  available: boolean;
  version?: string;
  releaseUrl?: string;
}

function displayUpdateVersion(version?: string): string {
  if (!version) return "";
  return ` ${version.startsWith("v") ? version : `v${version}`}`;
}

export type UpdateCheckStatus =
  | { state: "checking" }
  | { state: "up-to-date" }
  | { state: "available"; version: string }
  | { state: "downloading"; percent: number | null }
  | { state: "installing" }
  | { state: "error"; message: string };

export type McpVisualState = "inactive" | "listening" | "connected" | "error";

export interface StatusBarProps {
  compactConnection?: boolean;
  connection?: ConnectionEntry | null;
  result?: QueryResult | null;
  cursorPosition?: { line: number; column: number } | null;
  busyMsg?: string | null;
  database?: string | null;
  health?: ConnectionHealth;
  update?: UpdateInfo | null;
  updateStatus?: UpdateCheckStatus | null;
  onInstallUpdate?: () => void;
  mcpState?: McpVisualState;
  mcpStatus?: McpStatusResult | null;
  mcpError?: string | null;
  /** Controls the MCP dialog from outside (e.g. Settings); uncontrolled when omitted. */
  mcpOpen?: boolean;
  onMcpOpenChange?: (open: boolean) => void;
  /** DuckDB memory limit shown while the active connection runs on the analytical engine. */
  memoryLimitMb?: number | null;
  onMemoryLimitClick?: () => void;
  /** Catalog comment of the column under the editor cursor. */
  columnComment?: { label: string; comment: string } | null;
}

export function StatusBar({ compactConnection = false, connection, result, cursorPosition, busyMsg, database, health = "unknown", update, updateStatus, onInstallUpdate, mcpState = "inactive", mcpStatus, mcpError, mcpOpen: controlledMcpOpen, onMcpOpenChange, memoryLimitMb, onMemoryLimitClick, columnComment }: StatusBarProps) {
  const { t } = useLanguage();
  const [uncontrolledMcpOpen, setUncontrolledMcpOpen] = useState(false);
  const mcpOpen = controlledMcpOpen ?? uncontrolledMcpOpen;
  const setMcpOpen = (open: boolean) => { setUncontrolledMcpOpen(open); onMcpOpenChange?.(open); };
  const dialectLabels: Record<string, string> = {
    postgres: "PostgreSQL",
    mysql: "MySQL",
    mariadb: "MariaDB",
    sqlserver: "SQL Server",
    oracle: "Oracle",
    sqlite: "SQLite",
    "jdbc-generic": "JDBC",
    odbc: "ODBC",
    "flight-sql": "Flight SQL",
    s3: "S3",
    mongodb: "MongoDB",
    duckdb: "DuckDB",
  };
  const healthLabel = health === "online" ? t("headerConnected") : health === "verifying" ? t("headerVerifying") : health === "offline" ? t("headerOffline") : t("statusUnknown");
  const mcpLabel = mcpState === "connected" ? t("mcpConnected") : mcpState === "error" ? t("mcpError") : mcpState === "listening" ? t("mcpListening") : t("mcpInactive");
  const mcpColor = mcpState === "connected" ? tokens.colorPaletteGreenForeground1 : mcpState === "error" ? tokens.colorPaletteRedForeground1 : mcpState === "listening" ? tokens.colorPaletteYellowForeground1 : tokens.colorNeutralForeground2;

  return (
    <footer className="omni-status-bar">
      {!compactConnection && <span className="omni-status-connection omni-header-health" title={connection?.label}>
        {connection && health === "online" ? (
          <PlugConnectedRegular fontSize={12} />
        ) : (
          <PlugDisconnectedRegular fontSize={12} />
        )}
        <span>{connection?.label ?? t("noResults")}</span>
      </span>}
      {connection && (
        <span className="omni-status-detail">
          <DialectIcon dialect={connection.dialect} size={12} />
          {dialectLabels[connection.dialect] ?? connection.dialect}
        </span>
      )}
      {!compactConnection && connection && database && <span className="omni-status-detail"><span>{t("headerDatabase")}</span><strong>{database}</strong></span>}
      {!compactConnection && connection && <span className={`omni-status-detail omni-header-state-${health}`}>
        <span aria-hidden className="omni-header-state-dot" />{healthLabel}
      </span>}
      <button
        type="button"
        className="omni-status-mcp"
        aria-label={`${t("mcp")}: ${mcpLabel}`}
        onClick={() => setMcpOpen(true)}
        style={{ display: "flex", alignItems: "center", gap: 5, background: "transparent", color: mcpColor, cursor: "pointer", font: "inherit" }}
        title={mcpLabel}
      >
        <span aria-hidden style={{ width: 7, height: 7, borderRadius: "50%", background: mcpColor }} />
        <McpIcon fontSize={13} />
        <Text size={200}>{mcpLabel}</Text>
      </button>
      {busyMsg && (
        <Text size={200} style={{ color: tokens.colorPaletteYellowForeground1, display: "flex", alignItems: "center", gap: 4 }}>
          <ClockRegular fontSize={12} />
          {busyMsg}
        </Text>
      )}
      {columnComment
        ? <span className="omni-status-comment" title={`${columnComment.label}: ${columnComment.comment}`}>
          <strong>{columnComment.label}</strong> {columnComment.comment}
        </span>
        : <div style={{ flex: 1 }} />}
      {updateStatus?.state === "checking" && (
        <Text size={200} role="status" aria-live="polite">{t("checkingForUpdates")}</Text>
      )}
      {updateStatus?.state === "up-to-date" && (
        <Text size={200} role="status" aria-live="polite">{t("upToDate")}</Text>
      )}
      {updateStatus?.state === "downloading" && (
        <Text size={200} role="status" aria-live="polite">
          {updateStatus.percent === null
            ? t("downloadingUpdate")
            : t("downloadingUpdateProgress").replace("{percent}", String(updateStatus.percent))}
        </Text>
      )}
      {updateStatus?.state === "installing" && (
        <Text size={200} role="status" aria-live="polite">{t("installingUpdate")}</Text>
      )}
      {updateStatus?.state === "error" && (
        <Text size={200} role="status" aria-live="polite" style={{ color: tokens.colorPaletteRedForeground1 }}>
          {updateStatus.message}
        </Text>
      )}
      {update?.available && (
        <button
          type="button"
          aria-label={t("updateAvailable").replace("{version}", displayUpdateVersion(update.version))}
          onClick={() => {
            if (onInstallUpdate) {
              onInstallUpdate();
              return;
            }
            if (!update.releaseUrl) return;
            try {
              const url = new URL(update.releaseUrl);
              if (url.protocol !== "https:") return;
              if (!window.confirm(t("openReleasePrompt").replace("{version}", update.version ?? ""))) return;
              void openUrl(url.toString()).catch(() => {
                // Ignore opener failures.
              });
            } catch {
              // Ignore malformed release URLs.
            }
          }}
          className="omni-status-update"
          style={{ cursor: onInstallUpdate || update.releaseUrl ? "pointer" : "default" }}
        >
          {t("updateAvailable").replace("{version}", displayUpdateVersion(update.version))}
        </button>
      )}
      {memoryLimitMb != null && (
        <button
          type="button"
          className="omni-status-memory"
          aria-label={`${t("analysisMemoryLimit")}: ${formatMemoryLimit(memoryLimitMb)}`}
          title={t("analysisMemoryLimit")}
          onClick={onMemoryLimitClick}
          disabled={!onMemoryLimitClick}
        >
          <MemoryIcon fontSize={12} />
          DuckDB {formatMemoryLimit(memoryLimitMb)}
        </button>
      )}
      {result && (
        <Text size={200} style={{ display: "flex", alignItems: "center", gap: 4 }}>
          <DocumentRegular fontSize={12} />
          {result.rows.length} {t("rowCount")} · {result.columns.length} {t("columnCount")} · {formatDuration(result.elapsedMs)}
        </Text>
      )}
      {cursorPosition && (
        <Text size={200} style={{ display: "flex", alignItems: "center", gap: 4 }}>
          <CursorRegular fontSize={12} />
          {t("line")} {cursorPosition.line}, {t("column")} {cursorPosition.column}
        </Text>
      )}
      <McpStatusDialog open={mcpOpen} onOpenChange={setMcpOpen} state={mcpState} status={mcpStatus} error={mcpError} />
    </footer>
  );
}
