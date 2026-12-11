import { expect, test, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { formatBytes, S3TableInfoDialog, type S3TableInfoState } from "./S3TableInfoDialog";
import { LanguageProvider } from "../i18n";

const renderDialog = (state: S3TableInfoState | null, onClose = vi.fn()) => {
  render(<LanguageProvider><S3TableInfoDialog state={state} onClose={onClose} /></LanguageProvider>);
  return onClose;
};

test("formats byte sizes with binary units", () => {
  expect([formatBytes(512), formatBytes(1536), formatBytes(150 * 1024 ** 2), formatBytes(3 * 1024 ** 5)]).toEqual(["512 B", "1.5 KB", "150 MB", "3072 TB"]);
});

test("shows the details a table has, its columns and why others are missing", () => {
  const onClose = renderDialog({
    title: "lake.orders", format: "Delta",
    info: {
      location: "s3://lake/orders", columns: [{ name: "id", dataType: "BIGINT" }], partitionColumns: ["year", "month"],
      fileCount: 1200, totalBytes: 2048, rowCount: 5000, version: "42", lastModified: "2026-12-01 10:00:00",
      notes: ["files: the Delta log was checkpointed, so active files are not counted"],
    },
  });
  const text = document.body.textContent ?? "";
  for (const expected of ["s3://lake/orders", "year, month", "2.0 KB", "42", "id", "BIGINT", "checkpointed"]) expect(text).toContain(expected);
  // Snapshot count and format version are not known for this table and are left out.
  expect(text).not.toContain("Snapshots");
  fireEvent.click(screen.getByRole("button", { name: "Close" }));
  expect(onClose).toHaveBeenCalled();
});

test("shows a load error", () => {
  renderDialog({ title: "lake.orders", format: "CSV", error: "access denied" });
  expect(screen.getByRole("alert").textContent).toContain("access denied");
});

test("says when a table is not partitioned", () => {
  renderDialog({ title: "lake.raw", format: "CSV", info: { location: "s3://lake/raw.csv", columns: [], partitionColumns: [], notes: [] } });
  expect(document.body.textContent).toMatch(/not partitioned/i);
});
