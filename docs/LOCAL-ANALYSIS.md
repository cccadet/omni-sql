# Local analysis with DuckDB

omni-sql embeds DuckDB for local analysis. Import query results, local files and
S3 objects as datasets, then query and join them with DuckDB SQL in the
tab of a DuckDB connection (create one once: **New connection → DuckDB**).

![PostgreSQL sales result imported into DuckDB and joined with a local targets CSV](images/release-visuals/local-analysis-demo.gif)

## Importing data

| Source | How |
| --- | --- |
| Query result | Run a query and choose **Analyze locally → Copy to DuckDB…**. Your tab keeps its SQL and connection. |
| Local file | **Import file** accepts CSV, JSON and Parquet. CSV imports show a preview of up to 20 rows and let you pick comma, semicolon, Tab or a custom single-character delimiter. |
| S3 | Create an S3 connection; buckets appear as schemas in **Objects**. CSV and Parquet work out of the box; Delta, Iceberg and DuckLake depend on DuckDB extensions that may need network access on first use. |

A query result is copied whole: the source query runs again and streams to
completion within local resource budgets. The result grid's row limit is a
display preview and does not limit the copy.

**DuckLake:** configure a catalog on the S3 connection for a bucket or table
prefix. The catalog can be a saved PostgreSQL connection or a SQLite/DuckDB
file; the longest matching prefix wins when a bucket contains mixed data.

## Storage

Datasets are saved in the application's `local.duckdb` and survive restarts.
They are listed under **Local analysis** in the explorer: a click opens one in a
new tab, and its menu deletes it with its table and metadata. Datasets used only
for a session's joins and staging files are cleared when the app exits.

## Exporting

- **Export** in the result grid writes the displayed rows to a CSV file with the
  delimiter you choose. Raise the tab's row limit (up to 10,000) to export more.
- Direct S3 query results are bounded previews. To export every row, import the
  object as a dataset first.

## Coverage and provenance

Each dataset records what it holds and where it came from.

| Entry point | Recorded coverage | Origin recorded |
| --- | --- | --- |
| Displayed grid | `truncated` if more rows existed, otherwise `complete` | Connection and SQL; the original execution time is unknown |
| Streamed query | `complete` only after the source signals completion; samples are `sampled` | Connection, SQL, and the stream's start/finish times |
| Local file | `complete` for the file as read; samples are `sampled` | File path |
| S3 object | `complete` for the registered scan; samples are `sampled` | S3 URI |

Different datasets may reflect different source snapshots. An aggregate over a
sample describes the sample, not the source.

To compare repeatable samples inside a local query, use DuckDB's
`USING SAMPLE reservoir(1000 ROWS) REPEATABLE (42)` on each input subquery.
Sampling both sides of a join can drop matching rows.

## Type fidelity

The backend streams rows to DuckDB as newline-delimited JSON batches followed by
a completion frame. A missing completion frame, an oversized or malformed frame,
or a source disconnect fails the import without publishing a partial dataset.
Exact decimals and integers beyond JavaScript's safe range travel as strings;
dates and times travel as text when the driver preserves their precision.

When a driver has already lost precision, the import fails and asks for an
explicit cast in the source SQL:

| Source | Problem | Workaround |
| --- | --- | --- |
| SQL Server | Very large `DECIMAL`/`NUMERIC` values | Cast to `VARCHAR` |
| SQL Server, Oracle | Sub-millisecond timestamps | Cast to text (`VARCHAR`, or `TO_CHAR(col, 'YYYY-MM-DD HH24:MI:SS.FF6')` on Oracle) |
| ODBC | Decimal and date/time values of uncertain precision | Cast to text |

MySQL and Oracle return large numeric values as text automatically. Nested
DuckDB values appear as JSON in previews, with decimal members kept as strings.
