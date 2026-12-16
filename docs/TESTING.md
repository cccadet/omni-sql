# Testing and CI

Read this before push validation or when changing CI. Day-to-day rules for
choosing tests live in [CLAUDE.md](../CLAUDE.md).

## Where checks run

| Stage | Checks |
| --- | --- |
| Commit (optional hooks, `git config core.hooksPath .githooks`) | `git diff --cached --check` (whitespace in what is staged) |
| Push of a branch (pre-push hook) | `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` |
| Push of a `v*` tag (pre-push hook) | Only checks that `docs/releases/vX.Y.Z.md` exists in the tagged commit |
| PR CI | Clippy and tests of the whole workspace on Windows, core crate tests on Linux, JDBC bridge tests and jar (Kotlin) |
| CI on `main` | The PR checks plus real database integration |

## Unit and in-process tests

`cargo test --workspace` runs everything that needs no database server:
parsing, completion, risk and editability analysis, the app database, DuckDB
and S3 logic with local files, SQLite through the engine, and the MCP server
end to end over its local pipe and HTTP (in process, with a real `rmcp`
client). The JDBC bridge has its own Gradle tests (`./gradlew test`).

## Database integration

The live tests are opt-in with `OMNI_SQL_LIVE=1` and use the fixtures in
[docker/test-dbs](../docker/test-dbs/README.md) on their default ports:

| Test | What it covers |
| --- | --- |
| `omni-drivers/tests/live.rs` | Each driver: types, paging, cancellation, errors, introspection (PostgreSQL, MySQL, SQL Server, Oracle, MongoDB, ODBC, JDBC/H2) |
| `omni-engine/tests/live_edit.rs` | Grid edits and MCP's read-only path on PostgreSQL, MySQL, SQL Server and Oracle |
| `omni-engine/tests/live_analysis.rs` | DuckDB imports, S3 (MinIO) formats and joins with linked sources |

`bash scripts/integration-native.sh` starts the fixtures, builds the JDBC jar,
runs the live tests and writes evidence (commit and working-tree state, tool
and image versions, database logs, the test log and a summary) to
`artifacts/integration`; CI uploads it even on failure. A live test fails when
its fixture is missing; the ODBC test on Linux runs only with
`OMNI_SQL_ODBC_CONNECTION` and prints that it was skipped otherwise.

## Not covered automatically

- The window itself (rendering, dialogs, keyboard, IME, screen readers): checked
  by hand, with screenshots, at each step; IME and NVDA tests are scheduled
  after the layout step (see [NATIVE_ARCHITECTURE.md](NATIVE_ARCHITECTURE.md)).
- Coverage reporting and SonarCloud were TypeScript-based and were removed;
  a Rust coverage gate is not defined yet.
