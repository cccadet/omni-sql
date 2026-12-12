import { useEffect, useMemo, useRef, useState } from "react";
import {
  Button,
  Checkbox,
  Dialog,
  DialogSurface,
  DialogTitle,
  DialogBody,
  DialogActions,
  Field,
  Input,
  Select,
  Tab,
  TabList,
  Text,
  Textarea,
  tokens,
} from "@fluentui/react-components";
import { DismissRegular } from "@fluentui/react-icons";
import {
  DEFAULT_FORMATTER_SETTINGS,
  formatKeybindingForDisplay,
  formatSql,
  isValidKeybinding,
  type FormatterSettings,
} from "../lib/format-sql";
import type { DialectId } from "@omni-sql/ts-types";
import { useLanguage, type Language } from "../i18n";
import type { Density } from "../lib/density";

export interface FormatSettingsProps {
  open: boolean;
  dialect: DialectId;
  settings: FormatterSettings;
  onClose: () => void;
  onSave: (settings: FormatterSettings) => void;
  theme?: "light" | "dark";
  onThemeChange?: (theme: "light" | "dark") => void;
  density?: Density;
  onDensityChange?: (density: Density) => void;
  desktopNotifications?: boolean;
  onDesktopNotificationsChange?: (enabled: boolean) => void;
  /** Short MCP state shown under the "MCP server" section, e.g. "MCP ready · listening". */
  mcpSummary?: string;
  onOpenMcp?: () => void;
  /** Present only where in-app updates work (Windows); beta is opt-in. */
  betaUpdates?: boolean;
  onBetaUpdatesChange?: (enabled: boolean) => void;
  /** Experimental linked tables for S3 joins; off by default. */
  linkedTables?: boolean;
  onLinkedTablesChange?: (enabled: boolean) => void;
  /** Comment of the column under the cursor in the status bar; on by default. */
  columnComments?: boolean;
  onColumnCommentsChange?: (enabled: boolean) => void;
  /** Installed app version, shown in General. */
  appVersion?: string;
}

type SettingsSection = "general" | "editor" | "formatting" | "mcp";

const keywordCaseOptions = [
  { value: "preserve", label: "formatPreserve" },
  { value: "upper", label: "formatUpper" },
  { value: "lower", label: "formatLower" },
] as const;

const indentStyleOptions = [
  { value: "standard", label: "formatStandard" },
  { value: "tabularLeft", label: "formatTabularLeft" },
  { value: "tabularRight", label: "formatTabularRight" },
] as const;

const logicalOperatorOptions = [
  { value: "before", label: "formatBefore" },
  { value: "after", label: "formatAfter" },
] as const;

const PREVIEW_SQL = `GRANT SELECT, UPDATE, DELETE, INSERT ON DW.TEST_TABLE TO DREMIO;\n\nSELECT id, name, email FROM users WHERE active = 1 AND created_at >= '2024-01-01' ORDER BY created_at DESC LIMIT 100;`;

export function FormatSettings({ open, dialect, settings, onClose, onSave, theme, onThemeChange, density, onDensityChange, desktopNotifications, onDesktopNotificationsChange, mcpSummary, onOpenMcp, betaUpdates, onBetaUpdatesChange, linkedTables, onLinkedTablesChange, columnComments, onColumnCommentsChange, appVersion }: FormatSettingsProps) {
  const { t, language, setLanguage } = useLanguage();
  const [draft, setDraft] = useState<FormatterSettings>(() => ({ ...settings }));
  const [previewSql, setPreviewSql] = useState(PREVIEW_SQL);
  const [section, setSection] = useState<SettingsSection>("editor");
  // Appearance and general toggles apply live; Cancel/close restores them.
  const live = { language, theme, density, desktopNotifications, betaUpdates, linkedTables, columnComments };
  const snapshotRef = useRef<typeof live | null>(null);
  useEffect(() => {
    snapshotRef.current = open ? live : null;
  }, [open]); // eslint-disable-line react-hooks/exhaustive-deps

  const cancel = () => {
    const before = snapshotRef.current;
    if (before) {
      if (before.language !== language) setLanguage(before.language);
      if (before.theme && before.theme !== theme) onThemeChange?.(before.theme);
      if (before.density && before.density !== density) onDensityChange?.(before.density);
      if (before.desktopNotifications !== undefined && before.desktopNotifications !== desktopNotifications) onDesktopNotificationsChange?.(before.desktopNotifications);
      if (before.betaUpdates !== undefined && before.betaUpdates !== betaUpdates) onBetaUpdatesChange?.(before.betaUpdates);
      if (before.linkedTables !== undefined && before.linkedTables !== linkedTables) onLinkedTablesChange?.(before.linkedTables);
      if (before.columnComments !== undefined && before.columnComments !== columnComments) onColumnCommentsChange?.(before.columnComments);
    }
    onClose();
  };

  const keybindingError = useMemo(
    () => (isValidKeybinding(draft.keybinding) ? null : t("invalidShortcut")),
    [draft.keybinding, t],
  );

  const preview = useMemo(() => {
    try {
      return formatSql(previewSql, dialect, draft);
    } catch (e) {
      return `${t("error")}: ${e instanceof Error ? e.message : String(e)}`;
    }
  }, [dialect, draft, previewSql, t]);

  const update = <K extends keyof FormatterSettings>(key: K, value: FormatterSettings[K]) => {
    setDraft((prev) => ({ ...prev, [key]: value }));
  };

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (keybindingError) return;
    snapshotRef.current = null;
    onSave(draft);
  };

  return (
    <Dialog open={open} onOpenChange={(_, data) => !data.open && cancel()}>
      <DialogSurface className="omni-settings-dialog">
        <form onSubmit={handleSubmit} style={{ display: "flex", flex: "1 1 auto", flexDirection: "column", minHeight: 0, overflow: "hidden" }}>
          <div className="omni-settings-header">
            <DialogTitle className="omni-settings-title">{t("formatSettingsTitle")}</DialogTitle>
            <Button type="button" appearance="subtle" size="small" icon={<DismissRegular />} aria-label={t("close")} title={t("close")} onClick={cancel} />
          </div>
          <div className="omni-settings-layout">
          <TabList
            vertical
            selectedValue={section}
            onTabSelect={(_, data) => setSection(data.value as SettingsSection)}
            aria-label={t("settingsSections")}
            className="omni-settings-tabs"
          >
            <Tab value="general"><SectionLabel title={t("languageSettingsTab")} hint={t("settingsGeneralHint")} /></Tab>
            <Tab value="editor"><SectionLabel title={t("editorSettingsTab")} hint={t("settingsEditorHint")} /></Tab>
            <Tab value="formatting"><SectionLabel title={t("formattingSettingsTab")} hint={t("settingsFormattingHint")} /></Tab>
            {onOpenMcp && <Tab value="mcp"><SectionLabel title={t("mcpSettingsTab")} hint={mcpSummary ?? ""} /></Tab>}
          </TabList>
          <DialogBody className="omni-settings-body">
            {section === "mcp" ? (
              <div className="omni-settings-section omni-settings-language">
                <section className="omni-settings-card">
                  <Text weight="semibold">{t("mcpSettingsTab")}</Text>
                  {mcpSummary && <Text size={200}>{mcpSummary}</Text>}
                  <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>{t("mcpSettingsHelp")}</Text>
                  <Button type="button" appearance="secondary" onClick={onOpenMcp} style={{ justifySelf: "start" }}>{t("openMcpServer")}</Button>
                </section>
              </div>
            ) : section === "general" ? (
              <div className="omni-settings-section omni-settings-language">
              {appVersion && <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>{t("appVersion").replace("{version}", appVersion)}</Text>}
              <Field label={t("language")} className="omni-settings-language-field">
                <Select
                  aria-label={t("language")}
                  value={language}
                  onChange={(_, data) => setLanguage(data.value as Language)}
                >
                  <option value="en">{t("english")}</option>
                  <option value="pt-BR">{t("portugueseBrazil")}</option>
                  <option value="zh-CN">{t("simplifiedChinese")}</option>
                </Select>
              </Field>
              {theme && onThemeChange && <Field label={t("themeLabel")} className="omni-settings-language-field">
                <Select aria-label={t("themeLabel")} value={theme} onChange={(_, data) => onThemeChange(data.value as "light" | "dark")}>
                  <option value="dark">{t("themeDark")}</option>
                  <option value="light">{t("themeLight")}</option>
                </Select>
              </Field>}
              {density && onDensityChange && <Field label={t("densityLabel")} className="omni-settings-language-field">
                <Select aria-label={t("densityLabel")} value={density} onChange={(_, data) => onDensityChange(data.value as Density)}>
                  <option value="comfortable">{t("densityComfortable")}</option>
                  <option value="compact">{t("densityCompact")}</option>
                </Select>
              </Field>}
              {desktopNotifications !== undefined && onDesktopNotificationsChange && <div className="omni-settings-language-field">
                <Checkbox
                  checked={desktopNotifications}
                  label={t("desktopNotifications")}
                  onChange={(_, data) => onDesktopNotificationsChange(data.checked === true)}
                />
                <Text size={200} style={{ display: "block", color: tokens.colorNeutralForeground2 }}>
                  {t("desktopNotificationsHint")}
                </Text>
              </div>}
              {betaUpdates !== undefined && onBetaUpdatesChange && <div className="omni-settings-language-field">
                <Checkbox
                  checked={betaUpdates}
                  label={t("betaUpdates")}
                  onChange={(_, data) => onBetaUpdatesChange(data.checked === true)}
                />
                <Text size={200} style={{ display: "block", color: tokens.colorNeutralForeground2 }}>
                  {t("betaUpdatesHint")}
                </Text>
              </div>}
              {columnComments !== undefined && onColumnCommentsChange && <div className="omni-settings-language-field">
                <Checkbox
                  checked={columnComments}
                  label={t("columnComments")}
                  onChange={(_, data) => onColumnCommentsChange(data.checked === true)}
                />
                <Text size={200} style={{ display: "block", color: tokens.colorNeutralForeground2 }}>
                  {t("columnCommentsHint")}
                </Text>
              </div>}
              {linkedTables !== undefined && onLinkedTablesChange && <div className="omni-settings-language-field">
                <Checkbox
                  checked={linkedTables}
                  label={t("linkedTables")}
                  onChange={(_, data) => onLinkedTablesChange(data.checked === true)}
                />
                <Text size={200} style={{ display: "block", color: tokens.colorNeutralForeground2 }}>
                  {t("linkedTablesHint")}
                </Text>
              </div>}
              </div>
            ) : section === "editor" ? (
              <div className="omni-settings-section">
                <section className="omni-settings-card">
                  <Checkbox
                    checked={draft.wordBasedSuggestions}
                    label={t("wordBasedSuggestions")}
                    onChange={(_, data) => update("wordBasedSuggestions", data.checked === true)}
                  />
                  <Text size={200} style={{ display: "block", color: tokens.colorNeutralForeground2 }}>
                    {t("wordBasedSuggestionsHint")}
                  </Text>
                </section>
              </div>
            ) : (
              <div className="omni-settings-formatting">
              <div className="omni-settings-section">
            <section className="omni-settings-card">
              <Field label={t("shortcut")} validationState={keybindingError ? "error" : "none"} validationMessage={keybindingError ?? undefined}>
              <Input
                aria-label={t("shortcut")}
                value={draft.keybinding}
                onChange={(_, data) => update("keybinding", data.value)}
                placeholder="Ctrl+Alt+L"
                style={{ borderColor: keybindingError ? tokens.colorPaletteRedBorder1 : undefined }}
              />
              </Field>
              {!keybindingError && (
                <Text size={200} style={{ color: tokens.colorNeutralForeground2 }}>
                  {t("examples")}: Ctrl+Alt+L, Cmd+Shift+F, Ctrl+Shift+I
                </Text>
              )}
              <div style={{ marginTop: 4 }}>
                {t("displayedAs")}: <kbd>{formatKeybindingForDisplay(draft.keybinding)}</kbd>
              </div>
            </section>

            <section className="omni-settings-card">
              <Text weight="semibold">{t("capitalization")}</Text>
              <div className="omni-settings-fields">
                {[
                  ["keywordCase", t("keywords")], ["identifierCase", t("identifiers")], ["dataTypeCase", t("dataTypes")], ["functionCase", t("functionNames")],
                ].map(([key, label]) => (
                  <Field key={key} label={label}>
                    <Select
                      value={String(draft[key as keyof FormatterSettings])}
                      onChange={(_, data) => update(key as keyof FormatterSettings, data.value as never)}
                    >
                      {keywordCaseOptions.map((opt) => (
                        <option key={opt.value} value={opt.value}>
                          {t(opt.label)}
                        </option>
                      ))}
                    </Select>
                  </Field>
                ))}
              </div>
            </section>

            <section className="omni-settings-card">
              <Text weight="semibold">{t("layout")}</Text>
              <div className="omni-settings-fields">
                <Field label={t("indentationStyle")}>
                  <Select value={draft.indentStyle} onChange={(_, data) => update("indentStyle", data.value as FormatterSettings["indentStyle"])}>
                    {indentStyleOptions.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {t(opt.label)}
                      </option>
                    ))}
                  </Select>
                </Field>
                <Field label={t("expressionWidth")}>
                  <Input type="number" min={20} max={200} value={String(draft.expressionWidth)} onChange={(_, data) => update("expressionWidth", Number(data.value))} />
                </Field>
                <Field label={t("linesBetweenQueries")}>
                  <Input type="number" min={0} max={10} value={String(draft.linesBetweenQueries)} onChange={(_, data) => update("linesBetweenQueries", Number(data.value))} />
                </Field>
                <Field label={t("andOrBreak")}>
                  <Select value={draft.logicalOperatorNewline} onChange={(_, data) => update("logicalOperatorNewline", data.value as FormatterSettings["logicalOperatorNewline"])}>
                    {logicalOperatorOptions.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {t(opt.label)}
                      </option>
                    ))}
                  </Select>
                </Field>
              </div>
              <div style={{ display: "flex", flexWrap: "wrap", gap: 12, alignItems: "center" }}>
                <Field label={t("tabWidth")}>
                  <Input type="number" min={1} max={8} value={String(draft.tabWidth)} onChange={(_, data) => update("tabWidth", Number(data.value))} style={{ width: 80, marginTop: 4 }} />
                </Field>
                <Checkbox label={t("useTabs")} checked={draft.useTabs} onChange={(_, data) => update("useTabs", data.checked === true)} />
                <Checkbox label={t("denseOperators")} checked={draft.denseOperators} onChange={(_, data) => update("denseOperators", data.checked === true)} />
                <Checkbox label={t("newlineBeforeSemicolon")} checked={draft.newlineBeforeSemicolon} onChange={(_, data) => update("newlineBeforeSemicolon", data.checked === true)} />
              </div>
            </section>
              </div>

            <section className="omni-settings-card omni-settings-preview">
              <Text weight="semibold">{t("preview")} ({dialect})</Text>
              <Field label={t("previewInputSql")}>
              <Textarea
                value={previewSql}
                onChange={(_, data) => setPreviewSql(data.value)}
                resize="vertical"
                style={{ marginTop: 8, minHeight: 90, fontFamily: "ui-monospace, monospace" }}
              />
              </Field>
              <Text weight="semibold">{t("previewFormattedSql")}</Text>
              <pre
                aria-label={t("previewFormattedSql")}
                style={{
                  background: tokens.colorNeutralBackground1,
                  border: `1px solid ${tokens.colorNeutralStroke1}`,
                  borderRadius: 4,
                  padding: 10,
                  fontFamily: "ui-monospace, monospace",
                  fontSize: 12,
                  maxHeight: 220,
                  overflow: "auto",
                }}
              >
                {preview}
              </pre>
            </section>
              </div>
            )}
          </DialogBody>
          </div>
          <DialogActions className="omni-settings-actions">
            <Button type="button" appearance="transparent" className="omni-settings-reset" onClick={() => setDraft(DEFAULT_FORMATTER_SETTINGS)}>
              {t("resetToDefaults")}
            </Button>
            <div style={{ flex: 1 }} />
            <Button type="button" onClick={cancel}>
              {t("cancel")}
            </Button>
            <Button type="submit" appearance="primary" disabled={!!keybindingError}>
              {section === "formatting" ? t("saveFormatterSettings") : t("saveSettings")}
            </Button>
          </DialogActions>
        </form>
      </DialogSurface>
    </Dialog>
  );
}

function SectionLabel({ title, hint }: { title: string; hint: string }) {
  return <span className="omni-settings-nav-label">{title}{hint && <span aria-hidden className="omni-settings-nav-hint">{hint}</span>}</span>;
}
