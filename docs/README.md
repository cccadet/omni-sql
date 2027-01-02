# Documentation

These files are published as the documentation site at
**https://cccadet.github.io/omni-sql/docs/**, with navigation and search. They
also read fine here on GitHub.

## Using omni-sql

| Guide | What it covers |
| --- | --- |
| [Installation](INSTALL.md) | WinGet, installer, portable copy and Microsoft Store (coming soon), upgrading from v0.28, beta versions, data locations |
| [Getting started](GETTING-STARTED.md) | From a file or a connection to your first query |
| [SQL editor](SQL-EDITOR.md) | Running SQL, completion, CTE preview, templates, results and plans |
| [Connections](CONNECTIONS.md) | Switcher, folders, environments, export and import |
| [Local analysis](LOCAL-ANALYSIS.md) | DuckDB datasets, files, S3, exports and data provenance |
| [MongoDB](MONGODB.md) | Native queries, `/mongo` conversion and SQL mode |
| [MCP integration](MCP.md) | Connecting AI clients, permissions and security model |
| [Database support](DATABASE-SUPPORT.md) | Supported databases, generic JDBC and ODBC limits |
| [Keyboard shortcuts](SHORTCUTS.md) | Editor, workspace and results grid |
| [Questions and answers](FAQ.md) | Comparison with other tools, privacy, AI, systems |
| [Code signing policy](CODE-SIGNING-POLICY.md) | What is signed, who approves it, and privacy |
| [Troubleshooting](TROUBLESHOOTING.md) | Connection, JDBC, MCP and build problems |
| [Tutorial: database + CSV](demo/README.md) | Reproducible local-analysis example |
| [Tutorial: MongoDB com SQL](TUTORIAL-MONGODB-SQL.md) | MongoDB walkthrough (in Portuguese) |

## Contributing

| Guide | What it covers |
| --- | --- |
| [Development](DEVELOPMENT.md) | Local setup, dev workflows and the docs site |
| [Architecture](ARCHITECTURE.md) | Crates, components and the local analysis engine |
| [Testing and CI](TESTING.md) | Hooks, CI, live database tests and evidence |
| [Building and releasing](BUILDING.md) | Building the native app; release rules |
| [Release notes](releases/) | One file per version; [template](releases/TEMPLATE.md) |
| [Native architecture](NATIVE_ARCHITECTURE.md), [migration to Rust](RUST_MIGRATION.md) | Decisions and history of the rewrite (in Portuguese) |

Project conventions for contributors and coding agents live in
[CLAUDE.md](../CLAUDE.md). Other READMEs cover the
[JDBC bridge](../services/jvm-sidecar/README.md),
[test databases](../docker/test-dbs/README.md),
[website](../website/README.md) and
[WinGet manifests](../distribution/winget/README.md).
