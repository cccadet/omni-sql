# MCP integration

omni-sql includes a local MCP server that lets compatible AI clients work with
the SQL tab you have open. The server runs inside the app. Clients reach it
through `omni-sql mcp` over STDIO (the default), or through an opt-in Streamable
HTTP listener on loopback.

The server is built on the official MCP Rust SDK (`rmcp`) and speaks the
2026-07-28 revision of the protocol as well as the 2025 revisions that most
clients still use. It reports its release version and short usage instructions
to every client.

![Review an SQL edit proposed through MCP before applying it](images/app/mcp-proposal.png)

```text
AI client ──STDIO──▶ omni-sql mcp ──local pipe + per-run token──▶ omni-sql app ──▶ active tab
AI client ──HTTP 127.0.0.1:41922/mcp + Bearer token─────────────▶ omni-sql app
                                                    edits and execution require approval
```

## Tools

| Tool | What it does |
| --- | --- |
| `getActiveSql` | SQL and dialect of the active tab (dialect is `null` without a connection) |
| `getActiveConnectionContext` | Active connection: id, label, dialect, MCP access level and environment; never endpoint, user or credentials |
| `listConnections` | Every connection whose MCP access is not Off, with the same safe fields, plus `activeConnectionId` |
| `getSchemaSummary` | Schemas, relations with their `primaryKey`, and columns; accepts `connectionId`, `schema`, `table`, `offset`, `limit` (default 50, max 100) and returns `nextOffset` when more exist |
| `getTableIndexes` | Indexes of one table; accepts `connectionId` |
| `explainSql` | Query plan without executing the query; accepts `connectionId` |
| `getLatestSqlExecutionError` | Latest execution error in the active tab |
| `proposeSqlEdit` | Before/after proposal that you apply or reject in the desktop; stale proposals are rejected |
| `executeSql` | Runs SQL after desktop approval; accepts `sql`, `limit` (default 100, max 1,000) and a suggested `connectionId`, and returns the `connectionId` actually used, columns, rows, timing, affected count and `truncated`/`rowsMoreAvailable`, capped at 256 KiB |
| `importFile` | Copies a local CSV, TSV, Excel (`.xlsx`), Parquet or JSON file into Local analysis after desktop approval; accepts `path`, `name`, `delimiter` (CSV) and `sheet`, `range`, `header` (Excel), and `analysisId` |
| `importQueryResult` | Copies the rows of one read-only query into Local analysis after desktop approval; accepts `connectionId`, `sql`, `name` and `analysisId` |
| `listAnalyses` | The [analyses](LOCAL-ANALYSIS.md#analyses) kept in the app, the last one changed first (up to 50); accepts `search`, over titles, notes and saved SQL |
| `getAnalysis` | One analysis: notes, datasets with their source and `copiedAt`, and saved SQL; accepts `analysisId` |
| `saveAnalysis` | Creates an analysis; accepts `title` and `notes`. With an existing title it returns that analysis unchanged |
| `saveAnalysisQuery` | Keeps SQL in an analysis without running it; accepts `analysisId`, `title`, `sql`, `notes` and `connectionId` (default: Local analysis) |

Both imports return the `relation` to query, the `connectionId` of Local analysis,
`rowCount`, `coverage` (`complete` or `truncated`), the columns and the first five
rows.

Every tool declares an output schema, so clients receive typed
`structuredContent`, and annotations: only `proposeSqlEdit`, `executeSql`,
`importFile`, `importQueryResult`, `saveAnalysis` and `saveAnalysisQuery` are not
read-only, and only `executeSql` is
marked destructive. A failed call
returns `isError` with `{"code", "message"}` (`invalid`, `rejected`,
`read_only`, `unavailable`, `timeout`, `stale`, `backend_error`).

### Skills

Clients that support the MCP Skills extension (`io.modelcontextprotocol/skills`,
for example Claude Code and VS Code) also get five skills that teach complete
workflows with these tools. They are plain instructions bundled with the app
(`crates/omni-mcp/skills`); clients list their names and load a skill only when
they use it.

| Skill | Workflow |
| --- | --- |
| `safe-execution` | Check environment and access, confirm names, explain first, limit rows, one change per approval |
| `fix-failed-query` | Latest error → active SQL → schema check → validated fix proposed with `proposeSqlEdit` |
| `optimize-query` | Read the plan per dialect, compare with indexes, propose rewrites; index DDL only when asked |
| `explore-schema` | Page through schemas, relations, columns and indexes without flooding the context |
| `local-analysis` | Find or create an analysis, import files and query results into it, check types and coverage, join them in DuckDB, validate the totals and save the queries |

Skills never contain credentials, connection details or data, and clients that
do not support the extension simply ignore them.

### Choosing a connection

Tools work on the active connection unless they receive a `connectionId` from
`listConnections`, so an agent can work on several databases without you
switching tabs. Each connection carries its environment (`id` such as
`development`, `staging` or `production`, or a custom id, and its display
`name`), which helps the agent pick the right homologation or production
database. An unknown id is rejected, and an id with MCP access Off is refused
exactly as on the active tab.

For `executeSql` the id is only a suggestion: the approval dialog preselects it
(or the active connection) and you can run the SQL on another connection
instead. The dialog warns when the target is not the active connection, is a
production environment, or the SQL is destructive, and disables **Run** when
the chosen connection is read-only and the SQL is not.

There are no tools to read stored credentials, connection endpoints, the shell or
processes. Files are read only by `importFile`, one at a time and after you approve
its path (see [Importing data](#importing-data)). SQL, schema names, metadata and permitted results returned
by the tools are visible to the connected client; use the integration only when
that exposure is acceptable.

## Importing data

`importFile` and `importQueryResult` let an agent analyze files and join data from
different connections in [Local analysis](LOCAL-ANALYSIS.md), without passing the
rows through the conversation. They always show an approval window, whatever the
approval mode of the connection:

- **Files:** the window shows the full path, with links resolved, and that is the
  file read. Only `.csv`, `.tsv`, `.xlsx`, `.parquet`, `.json`, `.jsonl` and
  `.ndjson` are accepted. Network and device paths (`\\server\share`, `//server`) are
  refused before they are opened.
- **Queries:** a single read-only statement, even where the connection allows
  writes, run on a separate session where the driver refuses writes when it can
  (see below). All its rows are copied. MongoDB, Firestore and S3 results do not
  stream, so about 10,000 rows are kept and `coverage` says `truncated`.

An import only adds a dataset: it never replaces or deletes one, and it does not
need write access to Local analysis. Setting **MCP access** to Off on the Local
analysis connection refuses both tools.

## Analyses

An agent can create an [analysis](LOCAL-ANALYSIS.md#analyses), import data into it and
save the queries that gave the answer, so that you, or a later conversation, can
find them. Creating an analysis and saving a query need no approval: they run
nothing, read no data, and never replace or delete what is there. The tab of the
analysis says which queries an agent saved. Editing and deleting happen only in the
app.

Titles, notes and saved SQL are returned to the client. Queries saved for a
connection whose MCP access is Off, or that was removed, are left out, and
**MCP access** Off on the Local analysis connection refuses all four tools.

## Per-connection access

Each connection has an **MCP access** setting in the connection dialog
(`options.mcpAccess`):

| Level | Effect |
| --- | --- |
| Off | No tool answers for a tab on this connection, not even `getActiveSql`; the connection is left out of `listConnections` and cannot be targeted by `connectionId` |
| Read-only (default) | Schema, indexes and plans. `executeSql` accepts only read-only SQL (`SELECT`, `WITH`, `VALUES`, `TABLE`, `SHOW`, `DESCRIBE`, `EXPLAIN` without `ANALYZE`) |
| Read and write | Any SQL, with desktop approval unless the approval mode below allows it |

Connections without an explicit choice are read-only. Disallowed SQL is refused
with the code `read_only` before the approval dialog, and the chosen connection is checked again after
you approve, so an approval never widens a connection's permission.

Read-only mode rejects statements that write, lock rows or change the session
anywhere in the text, ignoring strings, comments and quoted identifiers.
Side-effecting functions cannot be detected from text, so on PostgreSQL, MySQL
and MariaDB the statement also runs inside a read-only transaction that is
always rolled back, and on SQLite it runs on a connection opened read-only.
On those three, and on BigQuery, Snowflake, Firestore, ClickHouse, Trino, Cassandra, SAP HANA
and Db2, it runs on a separate session where the driver refuses writes as well,
including known functions with effects outside the transaction. TiDB and
SingleStore have no read-only transaction: the driver's check is their only one.
SQL Server, Oracle, JDBC, ODBC and Flight SQL rely on the text check alone; use a
least-privilege database user anyway.

## Approvals

![Approval dialog with the SQL, the target connection, and Reject and Run](images/app/mcp-approval.png)

`executeSql` can change data and structure. An approval is bound to the request
and to the connection chosen in the dialog and expires with the request
(120 s): the dialog closes by itself and the client receives `timeout`.
Rejecting, closing the dialog or the client cancelling the request starts no
SQL. Cancellation after the SQL started reaches the driver when it supports
cancellation; it does not undo statements already committed. Over HTTP the
endpoint keeps no sessions, so clients cancel by closing the request.

### Approval modes

Each connection with MCP access also has an **MCP approval** setting
(`options.mcpApproval`) for non-critical databases such as dev or staging:

| Mode | Effect |
| --- | --- |
| Always ask (default) | Every `executeSql` shows the approval dialog |
| Auto-approve SELECT | SQL that passes the read-only check runs without the dialog, through the read-only path described above; anything else asks |
| Full permission | Any SQL the access level allows runs without the dialog; needs **Read and write** access (with **Read-only** it behaves as the previous mode) |

Destructive SQL (`DROP`, `TRUNCATE`, `DELETE`/`UPDATE` without `WHERE`, MongoDB
deletes and updates without a filter) always shows the dialog, whatever the
mode. So does a Firestore query that lacks its index or may read many documents,
which Google bills: the dialog says why, and checks again when you choose another
connection. The same settings as in the editor apply (**Warn before reading this
many documents** and **Check indexes and size before large queries**); a client
gets at most 1,000 rows, so with the default limit of 10,000 documents only a
large `OFFSET` reaches the second warning. Auto-approved runs appear in the MCP history marked as such.

**☰ → MCP server…**, or the MCP state in the status bar, opens the MCP panel: the
local endpoint's state, the configuration for each client, the HTTP listener and,
under **Activity**, the recent tool calls (tool, connection, outcome and timing,
never the rows returned). A pending
approval does not block read tools.

## Connecting a client (STDIO)

1. Start omni-sql.
2. Open the **MCP** panel and copy the configuration. It is the omni-sql
   executable with the single argument `mcp`.
3. Paste it into your client. It keeps working after omni-sql restarts or
   updates in place, and holds no token or password.

`omni-sql mcp` does not open a window or any database: it passes the client's
messages to the running app through a local named pipe (Windows) or Unix
socket, using a token created for each run of the app and kept in
`mcp-endpoint.json` in the app's data folder (readable only by you). When the
app is not running, the client gets a message saying so; start the app and
reconnect the client.

**Codex** (`~/.codex/config.toml`):

```toml
[mcp_servers.omni_sql]
command = "<path to omni-sql>"
args = ["mcp"]
```

or `codex mcp add omni-sql -- "<path to omni-sql>" mcp`.
See [Codex MCP](https://developers.openai.com/codex/extend/mcp).

**Claude Desktop** (**Settings → Developer → Edit Config**):

```json
{
  "mcpServers": {
    "omni-sql": {
      "command": "<path to omni-sql>",
      "args": ["mcp"]
    }
  }
}
```

Merge into an existing `mcpServers` object rather than adding a second one, and
double each backslash in Windows paths. The same entry works in Claude Code
(`.mcp.json`), Cursor and most clients. Restart Claude Desktop completely; the
server should appear as **Running** under **Connectors**.

**VS Code / GitHub Copilot** (`.vscode/mcp.json`, or the user `mcp.json`):

```json
{
  "servers": {
    "omni-sql": {
      "command": "<path to omni-sql>",
      "args": ["mcp"]
    }
  }
}
```

**ChatGPT Desktop:** in its apps/connectors settings choose **STDIO** and paste
the command and argument. ChatGPT in the browser cannot reach a local STDIO
server; it needs a remote HTTPS integration, which is outside this feature.

## Streamable HTTP

In the **MCP** panel enter a port (default 41922) and a token of at least 16
characters without spaces, and choose **Start HTTP**. Configure the client
with the displayed endpoint (`http://127.0.0.1:41922/mcp`) and an
`Authorization: Bearer <token>` header. The token is not saved; **Stop HTTP**
ends the requests in progress, and closing omni-sql stops the listener.

The listener binds `127.0.0.1` only and accepts only loopback `Host` headers
(protection against DNS rebinding). It is stateless: no sessions, request
bodies up to 64 KiB, JSON responses, and at most 16 requests at once (`503`
beyond that). Wrong or missing tokens get `401`.

## Standalone mode

`omni-sql-mcp --standalone` (or `OMNI_SQL_MCP_STANDALONE=1`) serves MCP over
STDIO without the app. It exists so registries and catalogs such as Glama can
build the server and run introspection (`initialize`, `tools/list`) without a
desktop. It is not a way to use omni-sql:

- It lists the same fifteen tools with the same input/output schemas, annotations
  and instructions as the app's server (both come from the same tool router).
- Every tool call returns an `unavailable` error ("omni-sql desktop is not
  running") without doing anything; there is no engine, endpoint, token,
  credential or database access in this mode. Skills are not offered.
- Without the flag or the variable, or with any other argument, it prints how
  to configure `omni-sql mcp` and exits with code 2.

The binary is built from `crates/omni-mcp` and has no interface (no GPUI).
[`crates/omni-mcp/Dockerfile`](../crates/omni-mcp/Dockerfile) builds it on
Debian and runs it in this mode. From the repository root:

```bash
docker build -f crates/omni-mcp/Dockerfile -t omni-sql-mcp .
```

```bash
docker run -i --rm omni-sql-mcp
```

Glama does not read that Dockerfile. It generates its own from the values on the
server's admin page (Dockerfile tab), so change them there when the build of this
binary changes. The build there is unoptimized on purpose: the optimized one was
aborted at 25 minutes, and this binary only lists the tools. Base image
`debian:trixie-slim`; build steps:

```json
[
  "apt-get update && apt-get install -y --no-install-recommends build-essential clang cmake pkg-config unixodbc-dev libssl-dev && rm -rf /var/lib/apt/lists/*",
  "curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.1",
  "PATH=/root/.cargo/bin:$PATH CARGO_PROFILE_RELEASE_OPT_LEVEL=0 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=256 CARGO_PROFILE_RELEASE_STRIP=true cargo build --release --locked -p omni-mcp --bin omni-sql-mcp",
  "cp target/release/omni-sql-mcp /usr/local/bin/ && find target/release -name libduckdb.so -exec cp {} /usr/local/lib/ \\; -quit && test -f /usr/local/lib/libduckdb.so && ldconfig",
  "rm -rf target /root/.cargo/registry"
]
```

CMD arguments:

```json
["mcp-proxy", "--", "/usr/local/bin/omni-sql-mcp", "--standalone"]
```

## Coming from v0.28 or earlier

The client configuration changed once and is now fixed: the app's executable and
`mcp`, with no runtime descriptor. HTTP starts only from the panel; there is no
`OMNI_SQL_MCP_HTTP_TOKEN` launcher and no list of allowed origins for tunnels.

While the window is in the background, a desktop notification announces an approval
request or a proposed edit (**Settings → General → Desktop notifications**).

## Verifying the setup

1. Open a connected SQL tab.
2. From the client, list the fifteen tools and call `getActiveSql`.
3. Call `proposeSqlEdit` with, for example,
   `{"sql": "SELECT id, name FROM customers ORDER BY name;", "rationale": "Make the columns and order explicit."}`.
   The desktop shows the current and proposed SQL without changing the tab.
4. Apply or reject it and check the result returned to the client. If the tab
   changes while the dialog is open, the proposal is rejected as stale.
