# Security policy

## Report a vulnerability

**[Report it privately on GitHub](https://github.com/cccadet/omni-sql/security/advisories/new)**,
not in a public issue. You need a GitHub account.

Please include:

- the omni-sql version and your Windows version;
- the type of database or MCP client involved;
- the steps to reproduce it, and what someone could do with it.

Use made-up data. Do not send passwords, tokens or rows from a real database, and
check screenshots and the log file before attaching them.

One person maintains omni-sql, so there is no guaranteed response time. You will
get an answer in the report itself. Please give the fix time to reach a release
before you publish the details; the advisory credits you unless you prefer not to
be named.

## Supported versions

Fixes go into the next release. Older versions do not get separate fixes, so
[update to the latest one](https://github.com/cccadet/omni-sql/releases/latest). If
you use beta versions, that means the latest beta.

## What to report

For example, a way to:

- read a saved password outside the operating system's keyring, or find a
  password, token or query result in the log file;
- run SQL through [MCP](docs/MCP.md) without the approval that the connection
  requires, or write to a connection that MCP can only read;
- use the MCP pipe or the HTTP listener without its token;
- make the updater run an installer that the project did not sign;
- run code by opening a file, a connection or a query result.

These are already known, or are not vulnerabilities in omni-sql:

- **"Unknown publisher" when installing:** releases are not code-signed yet. See
  the [code signing policy](docs/CODE-SIGNING-POLICY.md).
- **SQL that you ran or approved yourself.** Use a database user with only the
  permissions you need.
- **Read-only MCP access on SQL Server, Oracle, JDBC, ODBC and Flight SQL** relies
  on checking the SQL text, so a function with side effects can still run. See
  [per-connection access](docs/MCP.md#per-connection-access).
- **Programs already running under your Windows account**, which can read what you
  can.
- **Problems in a database server or its driver:** report them to that project. If
  omni-sql ships the affected version, tell us too.
