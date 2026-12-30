# Local analysis with DuckDB

omni-sql embeds DuckDB for local analysis. Import query results, local files and
S3 objects as datasets, then query and join them with DuckDB SQL in the
tab of the **Local analysis** connection, which is ready from the first start.
MCP clients may read it and add files or query results to it, each with your approval
([details](MCP.md#importing-data)); edit the connection to change that.

![Six steps: run a query, choose Analyze locally, copy the result into DuckDB, import a CSV, write a join, and read the combined result](images/app/local-analysis.gif)

## Analyses

An analysis groups what answers one question, such as "Sales 2026": its datasets and
the queries over them. They are listed under **Analyses** in the sidebar, whatever
the active connection; a click opens one in a tab of its own.

- **Create one** with **+ → New analysis…** beside **Analyses**.
- **Add data** with **Add file** in its tab, or right-click a dataset in the sidebar
  and choose **Add to an analysis…**. A dataset can be in several analyses.
- **Save a query** from a query tab with **⋮ → Save to an analysis…**. **Open** in the
  analysis brings it back in a new tab, on the connection it was saved with; changes
  in that tab do not change the saved query. A long one shows its first lines, and
  **Show all** the rest.
- **Open** beside a dataset, or a click on it in the sidebar, shows its first 100 rows
  in a new tab.
- **Refresh** beside a dataset reads its file, or runs its source query, again. The
  table keeps its name, so the saved queries go on working; if reading fails, the old
  rows stay. Source queries that are not read-only are not run again. Files imported
  by an earlier version with their own delimiter, sheet or cells are read again with
  the detected ones.
- **Deleting an analysis** deletes its saved queries. Its datasets stay, under
  **Data without an analysis**.

[Agents connected by MCP](MCP.md#analyses) can create analyses and save queries in them too.

## Importing data

| Source | How |
| --- | --- |
| Query result | Run a query and choose **Analyze locally → Copy into DuckDB…**, then name the dataset; **Open** in the notice shows it in a new tab. Your tab keeps its SQL and connection. |
| Local file | **+** beside **Analyses** in the sidebar, or **Add file** in an analysis, accepts CSV, Excel, JSON and Parquet. CSV imports show a preview of up to 20 rows and let you pick comma, semicolon, Tab or a custom single-character delimiter. Excel imports read one sheet (`.xlsx` only) and let you choose the sheet, the cells and whether the first row has the column names; the first one downloads DuckDB's `excel` extension. |
| S3 | Create an S3 connection; buckets appear as schemas in **Objects**. CSV and Parquet work out of the box; Delta, Iceberg and DuckLake depend on DuckDB extensions that may need network access on first use. |

A query result is copied whole. When the grid stopped at the row or memory limit,
the source query runs again and streams to the end, within the local limits, so the
grid's row limit does not limit the copy. A MongoDB result is copied as it is in the
grid.

**DuckLake:** configure a catalog on the S3 connection for a bucket or table
prefix. The catalog can be a saved PostgreSQL connection or a SQLite/DuckDB
file; the longest matching prefix wins when a bucket contains mixed data.

## Storage

Datasets are saved in the application's `local.duckdb` and survive restarts.
They are listed under **Analyses** in the explorer: a click opens one in a
new tab, and its menu deletes it with its table and metadata. Datasets used only
for a session's joins and staging files are cleared when the app exits.

## Exporting

- **Export** in the result grid writes the displayed rows to a CSV file with the
  delimiter you choose. Raise the tab's row limit (up to 10,000) to export more.
- Direct S3 query results are bounded previews. To export every row, import the
  object as a dataset first.

## Coverage and provenance

Each dataset records where it came from (connection and SQL, file path or S3
address) and whether it is `complete`, or `truncated` because the source had more
rows. Datasets sampled in the previous app stay marked `sampled`.

Different datasets may reflect different moments of the source. To work on a
repeatable sample, use DuckDB's `USING SAMPLE reservoir(1000 ROWS) REPEATABLE (42)`
on each input subquery. Sampling both sides of a join can drop matching rows.

## Type fidelity

Results travel in Arrow from the driver to DuckDB, with no text file in between:

- Integers, decimals and binary values keep every digit. A decimal column whose
  type gives precision and scale, such as `NUMERIC(12,2)`, becomes a DuckDB
  `DECIMAL`. One without them, such as Oracle's plain `NUMBER`, arrives as text.
- Dates and times from most SQL databases arrive as text. Cast them in the local
  query, for example `CAST(created_at AS TIMESTAMP)`. Arrow Flight SQL keeps the
  server's types, and MongoDB dates become `TIMESTAMP`.
- A value that does not fit its column's type fails the import, and no partial
  dataset is left. Cast that column to text in the source SQL.

Nested DuckDB values appear as JSON in previews, with decimal members kept as
strings.
