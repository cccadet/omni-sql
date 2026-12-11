import { Button, Dialog, DialogActions, DialogBody, DialogContent, DialogSurface, DialogTitle, Spinner, Text } from "@fluentui/react-components";
import { useLanguage } from "../i18n";
import type { S3TableInfo } from "../lib/analysis";

export interface S3TableInfoState {
  readonly title: string;
  readonly format: string;
  readonly info?: S3TableInfo;
  readonly error?: string;
}

export function formatBytes(bytes: number): string {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit += 1; }
  return `${unit === 0 ? value : value.toFixed(value >= 100 ? 0 : 1)} ${units[unit]}`;
}

export function S3TableInfoDialog({ state, onClose }: { state: S3TableInfoState | null; onClose: () => void }) {
  const { t, language } = useLanguage();
  const info = state?.info;
  const number = (value: number) => value.toLocaleString(language);
  const rows: [string, string | undefined][] = info ? [
    [t("s3TableInfoFormat"), state.format],
    [t("s3TableInfoLocation"), info.location],
    [t("s3TableInfoPartitions"), info.partitionColumns.length ? info.partitionColumns.join(", ") : t("s3TableInfoNotPartitioned")],
    [t("s3TableInfoFiles"), info.fileCount === undefined ? undefined : number(info.fileCount)],
    [t("s3TableInfoSize"), info.totalBytes === undefined ? undefined : formatBytes(info.totalBytes)],
    [t("s3TableInfoRows"), info.rowCount === undefined ? undefined : number(info.rowCount)],
    [t("s3TableInfoVersion"), info.version],
    [t("s3TableInfoSnapshots"), info.snapshotCount === undefined ? undefined : number(info.snapshotCount)],
    [t("s3TableInfoModified"), info.lastModified],
    [t("s3TableInfoFormatVersion"), info.formatVersion],
  ] : [];
  return (
    <Dialog open={state !== null} onOpenChange={(_, data) => { if (!data.open) onClose(); }}>
      <DialogSurface style={{ maxWidth: 640 }}>
        <DialogBody>
          <DialogTitle>{t("s3TableInfo")}: {state?.title}</DialogTitle>
          <DialogContent>
            {!info && !state?.error && <Spinner size="small" label={t("s3TableInfoLoading")} />}
            {state?.error && <Text role="alert">{t("error")}: {state.error}</Text>}
            {info && <>
              <dl className="omni-s3-info">
                {rows.filter((row): row is [string, string] => row[1] !== undefined).map(([label, value]) => (
                  <div key={label} style={{ display: "grid", gridTemplateColumns: "180px 1fr", gap: 8, padding: "2px 0" }}>
                    <dt style={{ fontWeight: 600 }}>{label}</dt>
                    <dd style={{ margin: 0, overflowWrap: "anywhere" }}>{value}</dd>
                  </div>
                ))}
              </dl>
              {info.columns.length > 0 && <>
                <Text weight="semibold" block style={{ marginTop: 12 }}>{t("s3TableInfoColumns")} ({info.columns.length})</Text>
                <div style={{ maxHeight: 220, overflow: "auto", fontFamily: "var(--fontFamilyMonospace, monospace)", fontSize: 12 }}>
                  {info.columns.map((column) => <div key={column.name}>{column.name} <span style={{ opacity: 0.7 }}>{column.dataType}</span></div>)}
                </div>
              </>}
              {info.notes.length > 0 && <>
                <Text weight="semibold" block style={{ marginTop: 12 }}>{t("s3TableInfoNotes")}</Text>
                <ul style={{ margin: "4px 0", paddingLeft: 18, fontSize: 12 }}>{info.notes.map((note) => <li key={note}>{note}</li>)}</ul>
              </>}
            </>}
          </DialogContent>
          <DialogActions>
            <Button appearance="primary" onClick={onClose}>{t("close")}</Button>
          </DialogActions>
        </DialogBody>
      </DialogSurface>
    </Dialog>
  );
}
