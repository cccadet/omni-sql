<p align="center">
  <img src="docs/images/brand/banner.svg" alt="omni-sql: query your databases and your files together" />
</p>

<h1 align="center">omni-sql</h1>

<p align="center">A native SQL IDE for Windows, with macOS and Linux in beta. Write queries with completion that knows your schema,<br />and join the results with files on your computer. Free and open source, no account.</p>

<p align="center">
  <a href="https://github.com/cccadet/omni-sql/releases/latest"><strong>Download for Windows</strong></a> ·
  <strong>Microsoft Store</strong> (coming soon) ·
  <a href="docs/INSTALL.md#macos"><strong>macOS</strong></a> (beta) ·
  <a href="docs/INSTALL.md#linux"><strong>Linux</strong></a> (beta) ·
  <a href="https://cccadet.github.io/omni-sql/docs/">Documentation</a> ·
  <a href="#databases">Databases</a>
</p>
<p align="center">
  <strong>English</strong> ·
  <a href="README.pt-BR.md">Português</a> ·
  <a href="README.zh-CN.md">简体中文</a>
</p>
<p align="center">
  <a href="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml"><img src="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI" /></a>
  <a href="https://github.com/cccadet/omni-sql/releases/latest"><img src="https://img.shields.io/github/v/release/cccadet/omni-sql" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT" /></a>
  <a href="https://glama.ai/mcp/servers/cccadet/omni-sql"><img src="https://glama.ai/mcp/servers/cccadet/omni-sql/badges/score.svg" alt="Glama MCP" /></a>
</p>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/images/app/workspace-light.png" />
  <img src="docs/images/app/workspace-dark.png" alt="The omni-sql window: database objects on the left, a query in the editor and its results in the grid" />
</picture>

## What you can do with it

### Join a query result with a file

Your sales are in the database and the targets are in a CSV. Copy the result into
the built-in [DuckDB](https://duckdb.org), import the file, and join them with SQL.
It all happens on your computer, and nothing is written to the source database.
[How it works](docs/LOCAL-ANALYSIS.md) · [Try this example](docs/demo/README.md)

![A query result copied into DuckDB, a CSV imported, and the two joined](docs/images/app/local-analysis.gif)

<table>
  <tr>
    <td width="50%" valign="top"><h3>Write SQL faster</h3><p>Completion knows your tables, keys and types, and even the columns of a CTE. No AI involved. <a href="docs/SQL-EDITOR.md">More</a></p><img src="docs/images/app/cte-completion.png" alt="" /></td>
    <td width="50%" valign="top"><h3>Move between databases</h3><p>Paste SQL written for another database and <strong>Ctrl+.</strong> converts it to yours.</p><img src="docs/images/app/dialect-quick-fix.png" alt="" /></td>
  </tr>
  <tr>
    <td width="50%" valign="top"><h3>Edit rows safely</h3><p>Change cells in the grid. Nothing is written until you choose <strong>Apply</strong>.</p><img src="docs/images/app/row-editing.png" alt="" /></td>
    <td width="50%" valign="top"><h3>Work with your AI assistant</h3><p>Claude, Codex, VS Code and others connect through MCP. By default they only read, and you approve every query. <a href="docs/MCP.md">More</a></p><img src="docs/images/app/mcp-approval.png" alt="" /></td>
  </tr>
</table>

## Databases

| <img src="docs/images/database-icons/postgres.svg" width="18" height="18" alt="" /> PostgreSQL | <img src="docs/images/database-icons/mysql.svg" width="18" height="18" alt="" /> MySQL | <img src="docs/images/database-icons/mariadb.svg" width="18" height="18" alt="" /> MariaDB | <img src="docs/images/database-icons/sqlserver.svg" width="18" height="18" alt="" /> SQL Server |
| --- | --- | --- | --- |
| <img src="docs/images/database-icons/oracle.svg" width="18" height="18" alt="" /> Oracle | <img src="docs/images/database-icons/sqlite.svg" width="18" height="18" alt="" /> SQLite | <img src="docs/images/database-icons/mongodb.svg" width="18" height="18" alt="" /> MongoDB | <img src="docs/images/database-icons/duckdb.svg" width="18" height="18" alt="" /> DuckDB |
| <img src="docs/images/database-icons/snowflake.svg" width="18" height="18" alt="" /> Snowflake <sup>beta</sup> | <img src="docs/images/database-icons/bigquery.svg" width="18" height="18" alt="" /> BigQuery <sup>beta</sup> | <img src="docs/images/database-icons/clickhouse.svg" width="18" height="18" alt="" /> ClickHouse <sup>beta</sup> | <img src="docs/images/database-icons/trino.svg" width="18" height="18" alt="" /> Trino <sup>beta</sup> |
| <img src="docs/images/database-icons/cockroachdb.svg" width="18" height="18" alt="" /> CockroachDB <sup>beta</sup> | <img src="docs/images/database-icons/supabase.svg" width="18" height="18" alt="" /> Supabase <sup>beta</sup> | <img src="docs/images/database-icons/neon.svg" width="18" height="18" alt="" /> Neon <sup>beta</sup> | <img src="docs/images/database-icons/timescaledb.svg" width="18" height="18" alt="" /> TimescaleDB <sup>beta</sup> |
| <img src="docs/images/database-icons/yugabytedb.svg" width="18" height="18" alt="" /> YugabyteDB <sup>beta</sup> | <img src="docs/images/database-icons/tidb.svg" width="18" height="18" alt="" /> TiDB <sup>beta</sup> | <img src="docs/images/database-icons/singlestore.svg" width="18" height="18" alt="" /> SingleStore <sup>beta</sup> | <img src="docs/images/database-icons/cassandra.svg" width="18" height="18" alt="" /> Cassandra <sup>beta</sup> |
| <img src="docs/images/database-icons/scylladb.svg" width="18" height="18" alt="" /> ScyllaDB <sup>beta</sup> | <img src="docs/images/database-icons/hana.svg" width="18" height="18" alt="" /> SAP HANA <sup>beta</sup> | <img src="docs/images/database-icons/db2.svg" width="18" height="18" alt="" /> IBM Db2 <sup>beta</sup> | <img src="docs/images/database-icons/flightsql.svg" width="18" height="18" alt="" /> Arrow Flight SQL <sup>beta</sup> |
| <img src="docs/images/database-icons/firestore.svg" width="18" height="18" alt="" /> Firestore <sup>beta</sup> | | | |

CSV, Excel, JSON, Parquet and S3 work too, and other databases connect through JDBC or ODBC
(experimental). [What works in each one](docs/DATABASE-SUPPORT.md)

## Install

- **Windows 10 and 11 (x64):** use the WinGet command below, or the
  [installer or the portable zip](https://github.com/cccadet/omni-sql/releases/latest).
  **Coming soon** to the Microsoft Store, signed and kept up to date by Microsoft.
- **macOS 12 or later (beta):** a [disk image](docs/INSTALL.md#macos) for Apple silicon or Intel.
- **Ubuntu 22.04 or later and Debian 12 (x64, beta):** a [`.deb` package](docs/INSTALL.md#linux).

```powershell
winget install cccadet.omni-sql
```

The Windows packages are not code-signed yet, so Windows may warn about them. Upgrades
are in the [installation guide](docs/INSTALL.md).

omni-sql is young: try it with development data before a database that matters.

## Your first query

**From a file:** click **+** beside **Analyses**, import a CSV, and query it
from the **Local analysis** connection.

**From a database:** press **Ctrl+Alt+O**, create a connection, write SQL and press
**Ctrl+Enter**.

[Step by step](docs/GETTING-STARTED.md) · [Shortcuts](docs/SHORTCUTS.md) ·
[Questions and answers](docs/FAQ.md)

## Help it grow

[Report a problem](https://github.com/cccadet/omni-sql/issues/new/choose), tell us
[how your first run went](https://github.com/cccadet/omni-sql/issues/new?template=first_run.yml),
or [contribute code](CONTRIBUTING.md): it is written in Rust, and
[Development](docs/DEVELOPMENT.md) shows how to build it. A star helps others find
the project.

[MIT license](LICENSE) · [Code signing policy](docs/CODE-SIGNING-POLICY.md)
