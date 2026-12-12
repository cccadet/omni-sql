import { useEffect, useState } from "react";
import { Button, Dialog, DialogActions, DialogBody, DialogContent, DialogSurface, DialogTitle, Field, Input, Textarea, Tab, TabList, Text, tokens } from "@fluentui/react-components";
import { ArrowClockwiseRegular, ChevronDownRegular, ChevronUpRegular, CopyRegular, DismissRegular, PlugConnectedRegular } from "@fluentui/react-icons";
import { invoke } from "@tauri-apps/api/core";
import type { McpHttpStatus, McpHistoryEntry, McpHistoryResult, McpStatusResult } from "@omni-sql/ts-types";
import { backend } from "../lib/backend";
import { useLanguage } from "../i18n";
import type { McpVisualState } from "./StatusBar";

interface McpLauncherConfig { command: string; args: string[]; endpoint?: string }

export function createCopilotVsCodeMcpConfig(config: Pick<McpLauncherConfig, "command" | "args">): string {
  return JSON.stringify({ servers: { "omni-sql": { command: config.command, args: config.args } } }, null, 2);
}

interface McpStatusDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  state: McpVisualState;
  status?: McpStatusResult | null;
  error?: string | null;
}

export function McpStatusDialog({ open, onOpenChange, state, status, error }: McpStatusDialogProps) {
  const { t } = useLanguage();
  const [section, setSection] = useState<"configuration" | "activity">("configuration");
  const [client, setClient] = useState<"copilot" | "stdio" | "http">("copilot");
  const [config, setConfig] = useState<McpLauncherConfig | null>(null);
  const [http, setHttp] = useState<McpHttpStatus>({ endpoint: null, activeRequests: 0 });
  const [httpToken, setHttpToken] = useState("");
  const [httpPort, setHttpPort] = useState("41922");
  const [httpOrigins, setHttpOrigins] = useState("");
  const [httpBusy, setHttpBusy] = useState(false);
  const [httpError, setHttpError] = useState<string | null>(null);
  const [configError, setConfigError] = useState<string | null>(null);
  const [history, setHistory] = useState<readonly McpHistoryEntry[] | null>(null);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set());
  const [historyFilter, setHistoryFilter] = useState<"all" | "pending" | "error">("all");
  const label = state === "connected" ? t("mcpConnected") : state === "error" ? t("mcpError") : state === "listening" ? t("mcpListening") : t("mcpInactive");
  const color = state === "connected" ? tokens.colorPaletteGreenForeground1 : state === "error" ? tokens.colorPaletteRedForeground1 : state === "listening" ? tokens.colorPaletteYellowForeground1 : tokens.colorNeutralForeground2;
  const endpoint = safeHttpEndpoint(http.endpoint);
  const refreshHttp = () => backend.call<McpHttpStatus>("mcp.http.status", undefined).then((value) => setHttp({ endpoint: value.endpoint ?? null, activeRequests: value.activeRequests ?? 0 })).catch((reason: unknown) => setHttpError(reason instanceof Error ? reason.message : String(reason)));
  const changeHttp = async () => {
    setHttpBusy(true);
    setHttpError(null);
    try {
      const result = endpoint
        ? await backend.call<McpHttpStatus>("mcp.http.stop", undefined)
        : await backend.call<McpHttpStatus>("mcp.http.start", { token: httpToken, port: Number(httpPort), allowedOrigins: httpOrigins.split(/\r?\n/u).map((item) => item.trim()).filter(Boolean) });
      setHttp(result);
      setHttpToken("");
    } catch (reason) { setHttpError(reason instanceof Error ? reason.message : String(reason)); }
    finally { setHttpBusy(false); }
  };

  const loadHistory = () => {
    setHistoryError(null);
    setHistoryLoading(true);
    void backend.call<McpHistoryResult>("mcp.history", undefined)
      .then((result) => setHistory(result.entries))
      .catch((reason: unknown) => { setHistory(null); setHistoryError(reason instanceof Error ? reason.message : String(reason)); })
      .finally(() => setHistoryLoading(false));
  };

  useEffect(() => {
    if (!open) return;
    setSection("configuration");
    setConfig(null);
    setConfigError(null);
    setHistory(null);
    setHistoryError(null);
    setExpanded(new Set());
    setHistoryFilter("all");
    setHttpToken("");
    setHttpError(null);
    void refreshHttp();
    const timer = window.setInterval(() => void refreshHttp(), 5_000);
    void invoke<McpLauncherConfig>("get_mcp_launcher_config")
      .then((value) => { setConfig(value); setClient("copilot"); })
      .catch((reason: unknown) => setConfigError(reason instanceof Error ? reason.message : String(reason)));
    return () => { window.clearInterval(timer); };
  }, [open]);

  // Keep Activity live: reload when the request counters change and every few seconds.
  useEffect(() => {
    if (!open || section !== "activity") return;
    loadHistory();
    const timer = window.setInterval(loadHistory, 5_000);
    return () => { window.clearInterval(timer); };
  }, [open, section, status?.inFlight, status?.queueSize]);

  const visibleHistory = (history ?? []).filter((entry) => historyFilter === "all" || (historyFilter === "error" ? entry.status === "error" : entry.status !== "completed" && entry.status !== "error"));

  const selectSection = (value: "configuration" | "activity") => {
    setSection(value);
  };

  return (
    <Dialog open={open} onOpenChange={(_, data) => onOpenChange(data.open)}>
      <DialogSurface className="omni-standard-dialog omni-mcp-status-dialog">
        <DialogBody className="omni-dialog-body">
          <div className="omni-mcp-dialog-header">
            <DialogTitle>{t("mcpStatusTitle")}</DialogTitle>
            <Button appearance="subtle" size="small" icon={<DismissRegular />} aria-label={t("close")} title={t("close")} onClick={() => onOpenChange(false)} />
          </div>
          <DialogContent className="omni-mcp-dialog-content">
            <section className="omni-mcp-summary" data-state={state} aria-label={label}>
              <span className="omni-mcp-status-dot" style={{ background: color }} />
              <span className="omni-mcp-summary-icon" style={{ color }}><PlugConnectedRegular /></span>
              <div className="omni-mcp-summary-copy">
                <Text weight="semibold">{label}</Text>
                <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>{state === "connected" ? t("mcpActiveClient") : t("mcpNoClient")}</Text>
              </div>
            </section>
            <div className="omni-mcp-stats">
              <div className="omni-mcp-stat"><span>{t("mcpDesktopUi")}</span><strong className={status?.uiConnected ? "is-ok" : undefined}>{status?.uiConnected ? t("mcpReady") : t("mcpNotReady")}</strong></div>
              <div className="omni-mcp-stat"><span>{t("mcpQueue")}</span><strong>{status?.queueSize ?? 0}</strong></div>
              <div className="omni-mcp-stat"><span>{t("mcpInFlight")}</span><strong>{status?.inFlight ?? 0}</strong></div>
              <div className="omni-mcp-stat"><span>{t("mcpHttpActiveRequests")}</span><strong>{http.activeRequests}</strong></div>
            </div>

            {(error || configError) && <div className="omni-mcp-error" role="alert">{error ?? configError}</div>}

            <TabList selectedValue={section} onTabSelect={(_, data) => selectSection(data.value as "configuration" | "activity")} aria-label={t("mcpStatusTitle")}>
              <Tab value="configuration">{t("mcpConfigurationTab")}</Tab>
              <Tab value="activity">{t("mcpActivityTab")}{history && history.length > 0 && <span className="omni-mcp-tab-count">{history.length}</span>}</Tab>
            </TabList>

            {section === "configuration" && (
              <div className="omni-mcp-section">
                <div>
                  <Text weight="semibold">{t("configureClient")}</Text>
                  <Text block size={200} style={{ color: tokens.colorNeutralForeground2 }}>{t("mcpStartFirst")}</Text>
                </div>
                {config ? (
                  <>
                    <div role="radiogroup" aria-label={t("configureClient")} className="omni-segmented omni-mcp-client">
                      {([["copilot", t("mcpCopilotVsCodeConfig")], ["http", "HTTP"], ["stdio", t("mcpStdioTab")]] as const).map(([value, text]) => (
                        <button key={value} type="button" role="radio" aria-checked={client === value} onClick={() => setClient(value)}>{text}</button>
                      ))}
                    </div>
                    {client === "copilot" && <McpValue label="mcp.json" value={createCopilotVsCodeMcpConfig(config)} copyLabel={t("copyCopilotVsCodeConfig")} copiedLabel={t("copied")} multiline help={t("mcpCopilotVsCodeHelp")} />}
                    {client === "http" && <div className="omni-mcp-section">
                      <Text>{t("mcpHttpHelp")}</Text>
                      {endpoint ? <McpValue label={t("mcpHttpEndpoint")} value={endpoint} copyLabel={t("copyEndpoint")} copiedLabel={t("copied")} /> : <>
                        <Field label={t("mcpHttpToken")}><Input type="password" autoComplete="new-password" value={httpToken} onChange={(_, data) => setHttpToken(data.value)} /></Field>
                        <Field label={t("mcpHttpPort")}><Input type="number" min={1} max={65535} value={httpPort} onChange={(_, data) => setHttpPort(data.value)} /></Field>
                        <Field label={t("mcpHttpOrigins")}><Textarea value={httpOrigins} onChange={(_, data) => setHttpOrigins(data.value)} /></Field>
                      </>}
                      {httpError && <Text role="alert">{httpError}</Text>}
                      <Button onClick={() => void changeHttp()} disabled={httpBusy || (!endpoint && (httpToken.length < 16 || !Number.isInteger(Number(httpPort)) || Number(httpPort) < 1 || Number(httpPort) > 65535))}>{t(endpoint ? "mcpHttpStop" : "mcpHttpStart")}</Button>
                    </div>}
                    {client === "stdio" && <div className="omni-mcp-stdio-list">
                      <McpValue label={t("mcpCommand")} value={config.command} copyLabel={t("copyCommand")} copiedLabel={t("copied")} />
                      {config.args.map((argument, index) => <McpValue key={`${index}-${argument}`} label={`${t("mcpArgument")} ${index + 1}`} value={argument} copyLabel={`${t("copyArgument")} ${index + 1}`} copiedLabel={t("copied")} />)}
                    </div>}
                  </>
                ) : !configError && <div className="omni-empty-state">{t("loading")}</div>}
              </div>
            )}

            {section === "activity" && (
              <div className="omni-mcp-section">
                <div className="omni-mcp-section-heading">
                  <div><Text weight="semibold">{t("mcpRecentRequests")}</Text><Text block size={200} style={{ color: tokens.colorNeutralForeground2 }}>{t("mcpActivityHelp")}</Text></div>
                  <div role="radiogroup" aria-label={t("mcpFilterLabel")} className="omni-segmented omni-mcp-filter">
                    {([["all", "mcpFilterAll"], ["pending", "mcpFilterPending"], ["error", "mcpFilterErrors"]] as const).map(([value, key]) => (
                      <button key={value} type="button" role="radio" aria-checked={historyFilter === value} onClick={() => setHistoryFilter(value)}>{t(key)}</button>
                    ))}
                  </div>
                  <Button appearance="subtle" size="small" icon={<ArrowClockwiseRegular />} aria-label={t("mcpHistoryRefresh")} title={t("mcpHistoryRefresh")} onClick={loadHistory} disabled={historyLoading} />
                </div>
                {historyLoading && history === null && <div className="omni-empty-state">{t("loading")}</div>}
                {historyError && <div className="omni-mcp-error" role="alert">{historyError}</div>}
                {!historyLoading && !historyError && (history ?? []).length === 0 && <div className="omni-empty-state">{t("mcpHistoryEmpty")}</div>}
                {(history ?? []).length > 0 && visibleHistory.length === 0 && <div className="omni-empty-state">{t("mcpFilterEmpty")}</div>}
                <div className="omni-mcp-history">
                  {visibleHistory.map((entry) => <HistoryEntry key={entry.id} entry={entry} expanded={expanded.has(entry.id)} onToggle={() => setExpanded((current) => {
                    const next = new Set(current);
                    if (next.has(entry.id)) next.delete(entry.id);
                    else next.add(entry.id);
                    return next;
                  })} />)}
                </div>
              </div>
            )}
          </DialogContent>
          <DialogActions className="omni-dialog-actions omni-mcp-dialog-actions"><Button appearance="secondary" onClick={() => onOpenChange(false)}>{t("close")}</Button></DialogActions>
        </DialogBody>
      </DialogSurface>
    </Dialog>
  );
}

function HistoryEntry({ entry, expanded, onToggle }: { entry: McpHistoryEntry; expanded: boolean; onToggle: () => void }) {
  const { t } = useLanguage();
  const statusLabel = entry.status === "completed" ? t("success") : entry.status === "error" ? t("failure") : t("mcpHistoryPending");
  const statusColor = entry.status === "completed" ? tokens.colorPaletteGreenForeground1 : entry.status === "error" ? tokens.colorPaletteRedForeground1 : tokens.colorPaletteYellowForeground1;
  const statusKind = entry.status === "completed" ? "ok" : entry.status === "error" ? "error" : "pending";
  return <article className="omni-mcp-history-item">
    <div className="omni-mcp-history-heading"><span className={`omni-mcp-history-badge is-${statusKind}`} style={{ color: statusColor }}>{statusLabel}</span><Text weight="semibold" className="omni-mcp-history-tool">{entry.tool}</Text><Text size={200} className="omni-mcp-history-time">{new Date(entry.receivedAt).toLocaleTimeString()}</Text></div>
    {entry.completedAt !== undefined && <Text size={200}>{entry.completedAt - entry.receivedAt} ms</Text>}
    {entry.rationale && <Text size={200} className="omni-mcp-history-rationale">{entry.rationale}</Text>}
    {entry.sql && <button type="button" className="omni-mcp-sql-toggle" onClick={onToggle} aria-expanded={expanded}>{expanded ? <ChevronUpRegular /> : <ChevronDownRegular />} {expanded ? t("mcpHideSql") : t("mcpShowSql")}</button>}
    {expanded && <pre className="omni-mcp-history-sql">{entry.sql}</pre>}
    {entry.errorMessage && <Text size={200} style={{ color: tokens.colorPaletteRedForeground1, overflowWrap: "anywhere" }}>{entry.errorMessage}</Text>}
  </article>;
}

function McpValue({ label, value, copyLabel, copiedLabel, multiline, help }: { label?: string; value: string; copyLabel: string; copiedLabel: string; multiline?: boolean; help?: string }) {
  const [copied, setCopied] = useState(false);
  const copy = async () => { if (!navigator.clipboard?.writeText) return; try { await navigator.clipboard.writeText(value); setCopied(true); window.setTimeout(() => setCopied(false), 1500); } catch { /* do not report false success */ } };
  return <div className="omni-mcp-config-card">
    <div className="omni-mcp-config-heading">
      <div>{label && <Text weight="semibold">{label}</Text>}{help && <Text block size={200} style={{ color: tokens.colorNeutralForeground2 }}>{help}</Text>}</div>
      <Button appearance="secondary" size="small" icon={<CopyRegular />} onClick={() => void copy()}>{copied ? copiedLabel : copyLabel}</Button>
    </div>
    {multiline ? <pre className="omni-mcp-config-value">{value}</pre> : <code className="omni-mcp-config-value">{value}</code>}
  </div>;
}

function safeHttpEndpoint(value?: string | null): string | null { if (!value) return null; try { const url = new URL(value); return /^https?:$/.test(url.protocol) && !url.username && !url.password ? `${url.origin}${url.pathname || "/"}` : null; } catch { return null; } }
