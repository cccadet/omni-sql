# Questions and answers

## Is it free?

Yes. omni-sql is open source under the MIT license and needs no account.

## How does it compare with DBeaver or DataGrip?

omni-sql is for writing queries and analyzing what they return. For heavy
administration, data modeling, a plugin ecosystem or vendor support, DBeaver and
DataGrip go much further. You can use omni-sql beside them, and import your
connections [from DBeaver](CONNECTIONS.md).

## Does it work on Linux or macOS?

On macOS, yes, in beta: see [Installation](INSTALL.md#macos). There is no package
for Linux. You can build from source, but the window has not been built there
yet. See [Building](BUILDING.md).

## Does completion use AI?

No. It runs on your computer from the schema you loaded, on every keystroke.

## Can an AI client change my data?

Not by default: connections are read-only for MCP clients, and every execution
waits for your approval. You can turn access off, or relax it, for each
connection. No tool can read your credentials. See [MCP](MCP.md).

## Where are my passwords and data?

Passwords stay in the operating system's keyring. Connections, tabs, history and
local datasets are files on your computer; see
[where data is stored](INSTALL.md#where-data-is-stored).

## Do I need to install drivers?

Only for IBM Db2, JDBC and ODBC. The other databases are built in. See
[Database support](DATABASE-SUPPORT.md).

## What does beta mean beside a database?

It connects and runs queries, but has had less use and testing. BigQuery,
Snowflake and Firestore were tested only against emulators, and Neon was not tested. If you use
one of them, [tell us how it went](https://github.com/cccadet/omni-sql/issues/new/choose).

## Why does Windows warn about the installer?

The executable is not code-signed yet. Each release includes `SHA256SUMS` to
verify the download. See
[Troubleshooting](TROUBLESHOOTING.md#an-antivirus-closes-omni-sql).

## I used v0.28 or earlier. What changes?

The app was rewritten in Rust. It replaces the old one in place and imports your
connections, tabs, history, settings and datasets. MCP clients need a new
configuration. See
[Coming from v0.28 or earlier](INSTALL.md#coming-from-v028-or-earlier).
