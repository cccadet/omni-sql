# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

omni-sql: multi-database SQL IDE with contextual autocomplete (no LLM required) and local analysis. This is the single source of project guidance.

## Layout and stack

```text
apps/omni-sql          Native app (package omni-sql-app, binary omni-sql): GPUI via gpui-kit 1.0;
                       `omni-sql mcp` is the MCP stdio bridge
crates/omni-core       Domain types, Driver/Connection traits, ResultSet (Arrow)
crates/omni-drivers    tokio-postgres, mysql_async (MySQL/MariaDB), mssql-rs, oracledb (thin),
                       rusqlite, odbc-api, arrow-flight (Flight SQL), mongodb (+ SQL
                       translation), reqwest (BigQuery, Snowflake, Firestore,
                       ClickHouse, Trino), scylla (Cassandra), hdbconnect_async (SAP HANA),
                       JDBC through the JVM (also Db2)
crates/omni-sql        Dialects, lexer, completion, polyglot-sql (CTE scope, diagnostics,
                       editability, risk, formatting)
crates/omni-store      omni-sql.db (rusqlite) + OS keyring; import of the previous app's data
crates/omni-analysis   Embedded DuckDB (local.duckdb), S3, Delta, Iceberg, DuckLake
crates/omni-engine     Facade the UI uses: Tokio runtime, sessions, execution, metadata, edits
crates/omni-mcp        MCP server (rmcp 3.15): tools, skills, local pipe + Streamable HTTP
services/jvm-sidecar   Kotlin, JDBC only, over stdio; started on first JDBC use
docker/test-dbs        Database fixtures for the live tests
apps/docs              Astro Starlight docs site generated from docs/ (the only Node part)
website                Static landing page; Pages serves it with the docs under /docs
spikes                 Phase-0 experiments (excluded from the workspace)
```

Toolchain: Rust from `rust-toolchain.toml` (>= 1.100, edition 2024); Java 21 only
for JDBC. One process: the GPUI UI thread plus the engine's Tokio runtime; the
UI awaits engine futures and receives events through channels.

## Architecture (big picture)

- **Window** (`apps/omni-sql`): explorer, query tabs (editor + results grid),
  dialogs, MCP panel. State lives in GPUI `Entity`s; never block the UI thread.
- **Engine** (`omni-engine`): owns connections and per-tab sessions, runs and
  cancels queries, syncs metadata into `omni-sql.db`, applies grid edits, and
  drives local analysis. Results are Arrow kept in the core; the grid reads only
  visible cells.
- **Autocomplete** runs in process on every keystroke (lexer + cached catalog;
  CTE columns from `polyglot-sql`). No sidecar, no timeout.
- **JDBC** runs in a JVM started on demand, talking JSON lines over stdio.
- **MCP**: the server lives in the app. `omni-sql mcp` bridges a client's stdio
  to it over a named pipe / Unix socket with a per-run token; optional HTTP on
  `127.0.0.1:41922/mcp` with a Bearer token. SQL execution and edits need
  approval in the window; results are bounded.

Detail: `docs/NATIVE_ARCHITECTURE.md` (decisions, per-feature notes, pending
steps; Portuguese), `docs/ARCHITECTURE.md`, `docs/MCP.md`, `docs/MONGODB.md`;
index in `docs/README.md`. The migration plan is `docs/RUST_MIGRATION.md`.
Work left for the next versions is in `PENDENCIAS.md` (Portuguese): read it before
planning a release, add what is postponed, and remove what is done.

## Commands

- Build/run: `cargo run -p omni-sql-app` (window), `cargo run -p omni-sql-app -- mcp`
- Lint and tests: `cargo clippy --workspace --all-targets` and `cargo test --workspace`
- Live database tests: `OMNI_SQL_LIVE=1 cargo test --workspace --test live` (also
  `live_edit`, `live_dump`, `live_analysis`), fixtures from `docker/test-dbs`; full run with
  evidence: `bash scripts/integration-native.sh`
- JVM: `./gradlew test jar` in `services/jvm-sidecar` (`gradlew.bat` on Windows)
- Docs site: `pnpm install`, then `pnpm docs:build` (needs Node 22)
- Optional hooks: `git config core.hooksPath .githooks`

Dev builds link the prebuilt DuckDB that `DUCKDB_DOWNLOAD_LIB` in
`.cargo/config.toml` downloads (needs network on the first build) and use
`rust-lld` on Windows; only `--features omni-sql-app/bundled-duckdb` (release)
compiles DuckDB's C++. Prefer the same flags (`--workspace`) to reuse the
build. Single tests: `cargo test --workspace
<name filter>`; one live driver: `OMNI_SQL_LIVE=1 cargo test --workspace --test live postgres`.

To run the app without touching the user's data, set `OMNI_SQL_DB`,
`OMNI_SQL_ANALYSIS_DB`, `OMNI_SQL_DEV_KEYRING_FILE`, `OMNI_SQL_METADATA_DB`,
`OMNI_SQL_LEGACY_LOCAL_STORAGE`, `OMNI_SQL_LEGACY_ANALYSIS_DB`,
`OMNI_SQL_MCP_ENDPOINT` and `OMNI_SQL_MCP_SKILLS` to a temporary folder (see
`docs/DEVELOPMENT.md`).

## Development and tests

- Implement a coherent change before checking; do not run checks after every edit.
  Before nontrivial implementation, identify relevant observable failures and
  choose the smallest test level that detects them. A short note is enough.
- Prefer integration/E2E for user workflows; retain isolated tests for parsing,
  boundary validation, cancellation, rollback and costly failure combinations.
  Small changes do not require new E2E tests; regressions may be written after code.
- Assert observable behavior or meaningful public contracts, not constants,
  object identity or mock calls without a concrete failure. Coverage does not
  justify low-signal tests. Remove tests only with demonstrated redundancy or
  lack of protection, never by category alone.
- At completion, run affected clippy and tests once. Reproduce bugs before
  fixing when feasible. Repeat checks only after relevant edits, failures or
  unresolved concerns; do not repeat approved checks needlessly.
- Driver, persistence and protocol changes require the affected live test.
  All-database integration runs in CI on `main`; run it locally for changes
  affecting all drivers and before a beta (`--publish`).
- Required integrations fail on missing fixtures/prerequisites and unexpected skips.
  Optional external tests may skip locally; report skips accurately.
- Generate integration/E2E evidence automatically: command, commit/working-tree
  state, tool/fixture versions, results/skips and logs. Exclude production secrets/data.
- In-process tests (engine on SQLite, MCP over its local pipe) are not window →
  engine → database coverage; check UI changes in the running app.
- Limit local Rust builds to `CARGO_BUILD_JOBS=2` unless `CLAUDE.local.md` sets a
  machine-specific value.
  Keep precommit lightweight; when hooks are enabled, let the hook run it.

## Push and release gates

Read [docs/TESTING.md](docs/TESTING.md) before push validation or changing CI.

- Work branches start from `develop` and PRs target it; `main` receives only
  `develop`, for a stable release.
- The pre-push hook runs clippy (`-D warnings`) and the workspace tests on
  branches; CI on PRs and `develop` runs them on Windows, the core crates on Linux (with a
  `cargo llvm-cov` line-coverage floor), the OS keyring on Windows and macOS and the
  Kotlin tests. CI on `main`, and on the PR to it, adds real database integration; evidence in
  `artifacts/integration` is uploaded even on failure.
- Releases are for Windows, macOS and Linux (both beta), by `.github/workflows/release.yml`
  (separate from CI) on a `vX.Y.Z` or `vX.Y.Z-beta.N` tag: NSIS installer, portable zip,
  signed `latest.json` for the in-app updater (`apps/omni-sql/src/update.rs`),
  WinGet; a `.dmg` per processor for macOS, without an Apple certificate; a `.deb` for Linux. The workspace version must equal the tag; see `docs/BUILDING.md`.
  A beta needs, for the tagged commit, green CI on `develop` and the result of
  `bash scripts/integration-native.sh --publish`.
- Before tagging, commit `docs/releases/vX.Y.Z.md`
  (user-facing notes ending with a Full Changelog compare link); the pre-push
  hook refuses a `v*` tag without it.

## Conventions and constraints

- Rust edition 2024; `cargo clippy` clean. The code is not rustfmt-formatted:
  do not reformat files you only touch.
- Features increment minor/reset patch; fixes-only releases increment patch.
  Features plus fixes use minor. Never overwrite an already-pushed release tag.
- Credentials live in the OS keyring (`keyring`, service `dev.omnisql`, slot
  `connection:<id>`); the file fallback needs `OMNI_SQL_DEV_KEYRING_FILE` and is
  for development and tests only. Everything else (connections, tabs, history,
  settings, metadata cache) is in `omni-sql.db`.
- Ask before adding a library or approach that is not in
  `docs/RUST_MIGRATION.md` / `docs/NATIVE_ARCHITECTURE.md`.
- Query execution is bounded and cancellable where drivers support it. MCP
  transports enforce authentication, payload and concurrency bounds; approvals
  never widen a connection's MCP access.

## Module notes

- **Engine** (`crates/omni-engine/src/lib.rs`): `run` (tab sessions, streaming
  results), `run_bounded` (MCP: limit + 1 rows, own session, read-only path),
  `explain`, `refresh_metadata`, `indexes`, `apply_edit`, `editability`;
  local analysis in `analysis.rs`.
- **SQL formatter:** `polyglot-sql`'s formatter; default shortcut `Ctrl+Alt+L`.
- **MCP** (`crates/omni-mcp`): `lib.rs` holds the tools, limits and access rules
  (`Host` trait for what only the window knows), `transport.rs` the pipe/socket,
  HTTP and the stdio bridge; skills are `skills/*/SKILL.md`. The app side is
  `apps/omni-sql/src/mcp.rs`.
- **JDBC:** Rust side `crates/omni-drivers/src/jdbc.rs`; JVM side
  `services/jvm-sidecar` (`Main.kt`, `JdbcConnectionManager.kt`).
- **Languages:** UI texts go through `t("…")` / `tr!` (`apps/omni-sql/src/i18n.rs`);
  add each new text to `apps/omni-sql/locales/pt-BR.json` and `zh-CN.json`.
- **Reporting:** report only commands with observed output; preserve unrelated dirty/untracked work (don't stage or revert it).
