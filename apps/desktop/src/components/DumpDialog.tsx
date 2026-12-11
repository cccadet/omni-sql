import { useEffect, useState } from "react";
import { Button, Checkbox, Dialog, DialogActions, DialogBody, DialogContent, DialogSurface, DialogTitle, Field, Input, Radio, RadioGroup, Spinner, Text } from "@fluentui/react-components";
import { useLanguage } from "../i18n";
import { backend } from "../lib/backend";
import { pickSqlDumpPath } from "../lib/file-io";

export interface DumpTarget {
  readonly connectionId: string;
  readonly schema: string;
  /** Set when started from a table; the dialog can still widen to the schema. */
  readonly table?: string;
  readonly schemaTables: readonly string[];
}

interface DumpResult { path: string; tables: number; rows: number; truncatedTables: string[] }

export function DumpDialog({ target, onClose }: { target: DumpTarget | null; onClose: () => void }) {
  const { t, language } = useLanguage();
  const [scope, setScope] = useState<"table" | "schema">("table");
  const [structure, setStructure] = useState(true);
  const [data, setData] = useState(true);
  const [rowLimit, setRowLimit] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<{ ok: boolean; text: string } | null>(null);
  const [controller, setController] = useState<AbortController | null>(null);

  useEffect(() => {
    if (!target) return;
    setScope(target.table ? "table" : "schema");
    setMessage(null);
  }, [target]);

  const limit = rowLimit.trim() === "" ? undefined : Number(rowLimit);
  const limitValid = limit === undefined || (Number.isSafeInteger(limit) && limit > 0);

  const run = async () => {
    if (!target) return;
    const tables = scope === "table" && target.table ? [target.table] : [...target.schemaTables];
    const path = await pickSqlDumpPath(scope === "table" && target.table ? `${target.schema}.${target.table}` : target.schema);
    if (!path) return;
    const abort = new AbortController();
    setController(abort);
    setBusy(true);
    setMessage(null);
    try {
      const result = await backend.call<DumpResult>("export.dump", {
        connectionId: target.connectionId, schema: target.schema, tables, includeStructure: structure, includeData: data,
        ...(limit === undefined ? {} : { rowLimit: limit }), path,
      }, abort.signal);
      const done = t("exportDumpDone").replace("{tables}", result.tables.toLocaleString(language))
        .replace("{rows}", result.rows.toLocaleString(language)).replace("{file}", result.path);
      setMessage({ ok: true, text: result.truncatedTables.length ? `${done} · ${t("exportDumpTruncated").replace("{tables}", result.truncatedTables.join(", "))}` : done });
    } catch (error) {
      if (!abort.signal.aborted) setMessage({ ok: false, text: `${t("error")}: ${error instanceof Error ? error.message : String(error)}` });
    } finally {
      setBusy(false);
      setController(null);
    }
  };

  const close = () => {
    controller?.abort();
    onClose();
  };

  const title = target ? (target.table && scope === "table" ? `${target.schema}.${target.table}` : target.schema) : "";
  return (
    <Dialog open={target !== null} onOpenChange={(_, state) => { if (!state.open) close(); }}>
      <DialogSurface style={{ maxWidth: 520 }}>
        <DialogBody>
          <DialogTitle>{t("exportDumpTitle").replace("{target}", title)}</DialogTitle>
          <DialogContent style={{ display: "grid", gap: 12 }}>
            {target?.table && <Field label={t("exportDumpScope")}>
              <RadioGroup value={scope} onChange={(_, value) => setScope(value.value as "table" | "schema")} disabled={busy}>
                <Radio value="table" label={t("exportDumpScopeTable")} />
                <Radio value="schema" label={t("exportDumpScopeSchema").replace("{count}", String(target.schemaTables.length))} />
              </RadioGroup>
            </Field>}
            <Checkbox checked={structure} onChange={(_, value) => setStructure(value.checked === true)} label={t("exportDumpStructure")} disabled={busy} />
            <Checkbox checked={data} onChange={(_, value) => setData(value.checked === true)} label={t("exportDumpData")} disabled={busy} />
            {data && <Field label={t("exportDumpRowLimit")} validationState={limitValid ? "none" : "error"}>
              <Input type="number" min={1} value={rowLimit} onChange={(_, value) => setRowLimit(value.value)} disabled={busy} />
            </Field>}
            {busy && <Spinner size="tiny" label={t("exportDumpRunning")} />}
            {message && <Text role={message.ok ? "status" : "alert"} style={{ overflowWrap: "anywhere" }}>{message.text}</Text>}
          </DialogContent>
          <DialogActions>
            <Button onClick={close}>{busy ? t("cancel") : t("close")}</Button>
            <Button appearance="primary" onClick={() => void run()} disabled={busy || (!structure && !data) || !limitValid || (target?.schemaTables.length === 0 && scope === "schema")}>
              {t("exportDumpChoose")}
            </Button>
          </DialogActions>
        </DialogBody>
      </DialogSurface>
    </Dialog>
  );
}
