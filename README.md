<p align="center"><img src="omni-sql.svg" alt="" width="88" /></p>
<h1 align="center">omni-sql</h1>
<p align="center"><strong>Your databases and your files in one SQL workspace.</strong></p>
<p align="center">A native SQL IDE written in Rust, with DuckDB built in.<br />Open source, runs on your computer, no account.</p>
<p align="center">
  <a href="#install"><strong>Install</strong></a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#databases">Databases</a> ·
  <a href="https://cccadet.github.io/omni-sql/docs/">Documentation</a>
</p>
<p align="center">
  <a href="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml"><img src="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI status" /></a>
  <a href="https://github.com/cccadet/omni-sql/releases"><img src="https://img.shields.io/github/v/release/cccadet/omni-sql?include_prereleases" alt="Newest release, betas included" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT license" /></a>
  <a href="https://glama.ai/mcp/servers/cccadet/omni-sql"><img src="https://glama.ai/mcp/servers/cccadet/omni-sql/badges/score.svg" alt="omni-sql MCP server on Glama" /></a>
</p>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/images/app/workspace-light.png" />
  <img src="docs/images/app/workspace-dark.png" alt="The omni-sql window: database objects on the left, a query with a CTE in the editor, and its 240 rows in the results grid" />
</picture>

<!-- Remove this note, and the beta wording under Install, when v0.30.0 is published. -->
> [!NOTE]
> omni-sql was rewritten in Rust. The native app is **v0.30, in beta**. The
> latest stable release, v0.28, is still the previous app (Tauri and Node).
> This page describes v0.30.

## What it does

### Join a database result with a file

The database has the sales and a CSV has the targets. Copy the query result into
the embedded DuckDB, import the file, and join them with SQL. Nothing is uploaded
to the source database.

![Six steps: run a query, choose Analyze locally, copy the result into DuckDB, import a CSV, write a join, and read the combined result](docs/images/app/local-analysis.gif)

CSV, JSON and Parquet files work, and so do S3 objects, including Delta, Iceberg
and DuckLake tables. Datasets stay on your computer between sessions.
[Local analysis guide](docs/LOCAL-ANALYSIS.md) ·
[Repeat this example](docs/demo/README.md)

### Write SQL with your schema at hand

<table>
  <tr>
    <td width="50%"><img src="docs/images/app/cte-completion.png" alt="Completion listing the three columns of a CTE, with their types" /></td>
    <td width="50%"><img src="docs/images/app/dialect-quick-fix.png" alt="A PostgreSQL cast flagged on SQLite, with an offer to convert it" /></td>
  </tr>
  <tr>
    <td>Completion knows your tables, foreign keys and types, and the columns a CTE produces. It runs on every keystroke, with no AI model involved.</td>
    <td>SQL pasted from another database is flagged, and <strong>Ctrl+.</strong> converts it to the dialect you are connected to.</td>
  </tr>
</table>

You can also preview one CTE without running the whole query, see execution
plans, format, insert templates with `/catalog`, and search your history.
Statements that can destroy data ask first.
[SQL editor guide](docs/SQL-EDITOR.md)

### Read and edit results

![A customers table in the grid with one changed cell, waiting for Apply or Discard](docs/images/app/row-editing.png)

Filter, sort and export any result. When it comes from one table with a primary
key, edit it in place: changes wait until you choose **Apply**, and an update
that would not touch exactly one row is rolled back.

### Let an AI client help, and keep the last word

<img src="docs/images/app/mcp-approval.png" alt="Approval dialog showing an UPDATE sent by an MCP client, the target connection, and Reject and Run buttons" width="560" />

omni-sql is also a local [MCP](https://modelcontextprotocol.io) server. Claude,
Codex, VS Code and other clients can read schemas and plans, propose edits to the
open tab and ask to run SQL. By default connections are read-only for them and
every execution waits for your approval. You can turn access off, or relax it,
for each connection. No tool can read your credentials.
[MCP guide](docs/MCP.md)

## Databases

| | Databases | Edit rows in the grid | Plans |
| --- | --- | :---: | :---: |
| **Supported** | PostgreSQL, MySQL, MariaDB, SQL Server, Oracle, SQLite | Yes | Yes |
| | MongoDB (native queries and read-only SQL) | No | Yes |
| **Beta** | CockroachDB, YugabyteDB, TimescaleDB, Supabase, Neon, TiDB, SingleStore | Yes | Yes |
| | BigQuery, Snowflake, ClickHouse, Trino, SAP HANA, IBM Db2 | No | Yes |
| | Cassandra, ScyllaDB, Arrow Flight SQL (Dremio, GizmoSQL and others) | No | No |
| **Experimental** | Any other database, through JDBC or ODBC | No | No |

DuckDB and S3 are connections too. Only IBM Db2, JDBC and ODBC need a driver from
you; the others are built in. BigQuery and Snowflake were tested only against
emulators, and Neon was not tested.
[Setup and limits of each database](docs/DATABASE-SUPPORT.md)

Keep connections in folders and mark each one as development, staging,
production or an environment of your own. You can bring them from DBeaver.
Passwords stay in the operating system's keyring.
[Connections guide](docs/CONNECTIONS.md)

## Install

omni-sql runs on **Windows 10 and 11 (x64)**.

1. Open the [releases page](https://github.com/cccadet/omni-sql/releases) and
   pick the newest **v0.30 beta**.
2. Download `…_x64-setup.exe` (installer) or `…_x64-portable.zip` (extract and
   run).

Installed copies update themselves. The executable is not code-signed yet, so
Windows or an antivirus may warn about it; each release includes `SHA256SUMS`.

WinGet has stable versions only, which today means the previous app:

```powershell
winget install cccadet.omni-sql
```

Coming from v0.28 or earlier? The native app replaces it in place and imports
your connections, tabs, history, settings and datasets. MCP clients need a
[new configuration](docs/MCP.md#connecting-a-client-stdio).
More in the [installation guide](docs/INSTALL.md).

Linux and macOS have no packages; the source is the way to try it there, and the
window has not been built on Linux yet. See [Building](docs/BUILDING.md).

> [!IMPORTANT]
> This is early-stage software. Try it with development data before pointing it
> at a database that matters.

## Quick start

**With a file:** click **+** beside **Local analysis** in the sidebar and choose
a CSV, JSON or Parquet file. Create a **DuckDB** connection once (there is
nothing to fill in), click the new dataset, and query it.

**With a database:** open the connection menu at the top (**Ctrl+Alt+O**), choose
**New connection**, pick the type and use **Test connection**. After saving, load
the metadata in the sidebar so completion knows your tables, then write SQL and
press **Ctrl+Enter**.

Next: [Getting started](docs/GETTING-STARTED.md),
[shortcuts](docs/SHORTCUTS.md), [troubleshooting](docs/TROUBLESHOOTING.md).

## Is it for you?

omni-sql is for writing queries and analyzing what they return. For heavy
administration, data modeling, a plugin ecosystem or vendor support, DBeaver and
DataGrip go much further, and you can use omni-sql beside them.

## How it is built

One process, with no browser engine:
[GPUI](https://www.gpui.rs) draws the window, a Tokio core runs the queries and
keeps results in Apache Arrow, and [DuckDB](https://duckdb.org) does the local
analysis. A JVM starts only when you open a JDBC or Db2 connection.
[Architecture](docs/ARCHITECTURE.md)

```bash
cargo run -p omni-sql-app
```

[Development](docs/DEVELOPMENT.md) has the prerequisites and how to run it apart
from your own data. The interface is in English, Portuguese and Simplified
Chinese.

## Contributing

[Report a bug](https://github.com/cccadet/omni-sql/issues/new/choose), tell us how
[your first run](https://github.com/cccadet/omni-sql/issues/new?template=first_run.yml)
went, or say whether your database worked: results on BigQuery, Snowflake and Neon
help most right now. Pull requests are welcome; start with
[CONTRIBUTING.md](CONTRIBUTING.md). If omni-sql is useful to you, a star helps
others find it.

[MIT license](LICENSE)
