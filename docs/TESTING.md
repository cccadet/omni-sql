# Testing and CI

Read this before push validation or when changing CI. Day-to-day rules for
choosing tests live in [CLAUDE.md](../CLAUDE.md).

## Where checks run

| Stage | Checks |
| --- | --- |
| Commit (optional hooks, `git config core.hooksPath .githooks`) | `git diff --cached --check` (whitespace in what is staged) |
| Push of a branch (pre-push hook) | `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` |
| PR CI | Clippy and tests (two parallel jobs) of the whole workspace on Windows, with the real Credential Manager; core crate tests on Linux with the coverage gate; the macOS Keychain; JDBC bridge tests and jar (Kotlin). A PR that touches only documentation skips the Rust jobs |
| CI on `develop` | The same checks for each push. It also writes the caches that PRs read |
| Database integration, before a beta | On a developer's machine: `bash scripts/integration-native.sh --publish` |
| PR `develop` → `main`, and CI on `main` | The same checks plus real database integration on GitHub |
| Push of a `v*` tag (pre-push hook) | Only checks that `docs/releases/vX.Y.Z.md` exists in the tagged commit |
| Release workflow | Beta: green CI on `develop` and the published integration, both for the tagged commit. Stable: green CI on `main`, integration included. Then the installer is built and tested before it is published ([BUILDING.md](BUILDING.md)) |

`develop` is the integration branch: work branches start from it and PRs target
it. A small fix can be pushed to it directly; CI runs the same way, and a beta
cannot be released while it is red.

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
| `omni-drivers/tests/live.rs` | Each driver: types, paging, cancellation, errors, introspection (PostgreSQL, MySQL, MariaDB, SQL Server, Oracle, MongoDB, ODBC, JDBC/H2, Flight SQL/GizmoSQL). `OMNI_SQL_LIVE_ENGINES` adds the ones that start one at a time (`docker/test-dbs/README.md`) |
| `omni-engine/tests/live.rs`, `omni-mcp/tests/live.rs` | Firestore through the engine (fields, counts, warnings) and through MCP (tools, approval when a query is warned about); only with `OMNI_SQL_LIVE_ENGINES=firestore` |
| `omni-engine/tests/live_dump.rs` | A dump restored on PostgreSQL, MySQL, MariaDB, SQL Server and Oracle: foreign keys, index, view, comments |
| `omni-engine/tests/live_edit.rs` | Grid edits and MCP's read-only path on PostgreSQL, MySQL, MariaDB, SQL Server and Oracle |
| `omni-engine/tests/live_analysis.rs` | DuckDB imports, S3 (MinIO) formats and joins with linked sources |

`bash scripts/integration-native.sh` builds the JDBC jar and the tests, starts
the fixtures, runs the live tests and writes evidence (commit and working-tree state, tool
and image versions, database logs, the test log and a summary) to
`artifacts/integration`; CI uploads it even on failure. A live test fails when
its fixture is missing; the ODBC test on Linux runs only with
`OMNI_SQL_ODBC_CONNECTION` and prints that it was skipped otherwise. CI on
`main` installs Microsoft's `msodbcsql18` and sets it to the SQL Server
fixture, so ODBC runs on Linux as on Windows (bundled "SQL Server" driver).

After the main set, the script runs ClickHouse, the BigQuery, Snowflake and
Firestore emulators, Trino and Cassandra, one at a time because of memory.
`OMNI_SQL_INTEGRATION_ENGINES` changes that list (names from
`docker-compose.engines.yml`; empty runs none). SAP HANA, Db2, SingleStore and
the PostgreSQL and MySQL compatible databases are not in it: run them when
their driver changes.

With `--publish` the script records the result on the commit, which a beta tag
requires. The checkout must be clean and the commit already on GitHub. Only
`summary.md` is sent (commit, test counts, databases, tool versions), as a
commit comment linked from the `integration/local` status. A failed run is
recorded as a failure, and one that stops before the end stays pending; neither
approves a beta. GitHub does not verify this result: it trusts whoever can
push. That is why stable releases use the run on `main` instead.

## OS keyring

`omni-store/tests/os_keyring.rs` writes, reads and deletes a fresh slot in the
real keyring (Credential Manager, Keychain), not the development file. It is
opt-in with `OMNI_SQL_OS_KEYRING=1` (and `OMNI_SQL_DEV_KEYRING_FILE` unset),
because it writes to the user's keyring. On macOS it also reads a password
written with `security add-generic-password`, as the previous app stored it.
That item is written with `-T` for the test binary: otherwise reading it opens
a Keychain access dialog, which nobody answers on a runner. Every keyring call
in the test fails after 60 s instead of hanging. CI runs it on Windows and on
macOS (a throwaway unlocked keychain, 5-minute step limit). Linux runners have
no Secret Service, so it does not run there.

## Coverage

The Linux job runs the core crate tests through `cargo llvm-cov` and fails
below 65% line coverage (68% on 2026-12-19); the lcov report is uploaded as
an artifact. It counts unit and in-process tests only: the live database
tests and the app (GPUI) are outside it. Raise the floor as coverage grows.
Locally: `cargo install cargo-llvm-cov`, `rustup component add
llvm-tools-preview`, then `cargo llvm-cov -p omni-core -p omni-sql -p
omni-store -p omni-drivers -p omni-analysis -p omni-engine -p omni-mcp
--summary-only`.

## Not covered automatically

- The window itself (rendering, dialogs, keyboard, IME, screen readers): checked
  by hand, with screenshots, at each step; IME and NVDA tests are scheduled
  after the layout step (see [NATIVE_ARCHITECTURE.md](NATIVE_ARCHITECTURE.md)).
- Windows integrated authentication on SQL Server (needs a configured
  Windows host).
