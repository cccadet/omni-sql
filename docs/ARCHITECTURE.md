# Architecture

omni-sql is a native desktop application in Rust: one process with a GPUI
interface (`gpui-kit`) and a Tokio core. A JVM starts only for JDBC
connections. The design decisions, the per-feature details and the history of
the migration from the previous Tauri/React/Node app are in
[NATIVE_ARCHITECTURE.md](NATIVE_ARCHITECTURE.md) and
[RUST_MIGRATION.md](RUST_MIGRATION.md) (Portuguese).

```mermaid
flowchart LR
  UI[GPUI window\napps/omni-sql] -->|futures and events| Engine[omni-engine\nTokio runtime]
  Engine --> Drivers[omni-drivers\nPostgres, MySQL/MariaDB, SQL Server,\nOracle, SQLite, ODBC, Flight SQL, MongoDB,\nBigQuery, Snowflake, Firestore, ClickHouse, Trino,\nCassandra, SAP HANA, Db2]
  Engine -->|stdio JSON lines, on demand| JVM[JVM\nservices/jvm-sidecar\nJDBC only]
  Engine --> Analysis[omni-analysis\nDuckDB local.duckdb, S3, DuckLake]
  Engine --> Store[(omni-store\nomni-sql.db + OS keyring)]
  Engine --> SQL[omni-sql\nlexer, completion, polyglot-sql]
  Client[MCP client] -->|stdio: omni-sql mcp| Pipe[local pipe / socket\nper-run token]
  Client -->|optional HTTP 127.0.0.1:41922/mcp\nBearer token| MCP
  Pipe --> MCP[omni-mcp\nrmcp server]
  MCP --> Engine
  MCP -->|approval, active tab, proposed edits| UI
  Drivers --> DB[(Databases)]
  JVM --> DB
  Analysis --> S3[(S3 objects)]
```

## Components

| Crate | Role |
| --- | --- |
| `crates/omni-core` | Domain types, connection configuration, the `Driver`/`Connection` traits and `ResultSet` (Arrow batches kept in the core; the grid reads only visible cells). |
| `crates/omni-drivers` | One driver per database: `tokio-postgres`, `mysql_async`, `mssql-rs`, Oracle's `oracledb` (thin), `rusqlite`, `odbc-api`, `arrow-flight` (Flight SQL), the official `mongodb` driver (with SQL translation), `reqwest` (BigQuery, Snowflake, ClickHouse, Trino), `scylla` (Cassandra), `hdbconnect_async` (SAP HANA), and JDBC through the JVM (also Db2). Compatible databases such as CockroachDB or TiDB reuse the PostgreSQL and MySQL drivers. |
| `crates/omni-sql` | Dialects, lexer, contextual completion, and `polyglot-sql` for CTE scope, diagnostics, editability, risk analysis and formatting. |
| `crates/omni-store` | `omni-sql.db` (SQLite): connections, tabs, history, settings, metadata cache; secrets in the OS keyring; import of the previous app's data. |
| `crates/omni-analysis` | Embedded DuckDB (`local.duckdb`): imports, exports, S3, Delta, Iceberg and DuckLake, linked sources. |
| `crates/omni-engine` | The facade the UI uses: Tokio runtime, open sessions, execution and cancellation, metadata sync, grid edits, analysis. |
| `crates/omni-mcp` | The MCP server (`rmcp`): tools, skills, local endpoint and Streamable HTTP. See [MCP.md](MCP.md). |
| `apps/omni-sql` | The window (`omni-sql` binary): explorer, query tabs, results grid, dialogs, MCP panel; `omni-sql mcp` is the stdio bridge for MCP clients. |
| `services/jvm-sidecar` | Kotlin, JDBC only, over stdin/stdout; started on first use. See its [README](../services/jvm-sidecar/README.md). |

## Autocomplete

Completion runs in process on each keystroke: the lexer and contextual engine
use the dialect and the cached catalog; CTE output columns come from
`polyglot-sql`. There is no second tier and no timeout between processes.

## Local analysis engine

DuckDB owns local datasets, analytical queries, file import/export and S3
scans. Query results are Arrow, so a result becomes a DuckDB table without a
text round trip.

Design rules:

- Grid preview limits are independent from ingestion: changing a preview limit
  never changes an aggregate over loaded rows.
- Full, first-N and reservoir imports have distinct semantics. A failed full
  import never becomes a partial dataset; datasets are published only after the
  table and registry entry commit together.
- Exact numbers, temporal precision, binary values and nulls are preserved, or
  the import fails with an explicit cast hint.
- Sampled/truncated provenance follows datasets through joins and exports.
- Engine-generated SQL always escapes identifiers; the editor may omit quotes.

Lifetimes: durable datasets and their registry live in `local.duckdb` in the
app data folder (private permissions on Unix). Federated datasets, result pages
and staging files are temporary.

Security: the local connection uses restricted configuration. S3 uses separate
reader connections that install and load extensions and register sources, then
disable extension autoloading and the local filesystem and lock configuration
before running editor SQL. S3 editor SQL must use registered sources; direct
file-reader functions and URI literals are rejected. S3 credentials never enter
provenance or logs.

Concurrency: local, S3 and MongoDB SQL queries run side by side, each on its own
DuckDB connection, and Cancel stops only its own query. Imports, and queries of
tables imported for a JOIN (TEMP tables, visible to one connection), take turns
on the engine's connection; a query started meanwhile waits and can be cancelled.
The memory limit changes only while no local query runs.

Resources: 512 MB DuckDB memory limit, two threads, a 4 GiB per-dataset budget
and a 32 MiB reservoir sample budget. These are not a process-wide memory or
disk guarantee.

Known gaps, tracked as validation work rather than confirmed defects:

- Real-source type-fidelity matrix for MariaDB and a modern ODBC driver.
- Offline extension installation failures and broader S3 credential cases.
- Forced-crash cleanup and cancellation of remote S3 scans.
- Peak temporary disk and low-disk behavior.
