# Development

Install the host dependencies in [Building](BUILDING.md#host-dependencies).
The workspace is plain Cargo; [CLAUDE.md](../CLAUDE.md) lists the common
commands, including how to run a single test.

## Run the app

```bash
cargo run -p omni-sql-app            # the window
cargo run -p omni-sql-app -- mcp     # the MCP stdio bridge (needs the window running)
```

Limit local builds to two jobs (`CARGO_BUILD_JOBS=2`, or
`$env:CARGO_BUILD_JOBS='2'` in PowerShell) unless the machine has room for more.
Use the same flags for every command (for example always `--workspace`): a
different feature set rebuilds DuckDB, which takes several minutes.

To try the app without touching your own data, point it at a temporary folder:

| Variable | What it replaces |
| --- | --- |
| `OMNI_SQL_DB` | the app database (`omni-sql.db`) |
| `OMNI_SQL_ANALYSIS_DB` | the local DuckDB (`local.duckdb`) |
| `OMNI_SQL_DEV_KEYRING_FILE` | the OS keyring (a JSON file; development only) |
| `OMNI_SQL_METADATA_DB`, `OMNI_SQL_LEGACY_LOCAL_STORAGE`, `OMNI_SQL_LEGACY_ANALYSIS_DB` | the previous app's data imported on first run |
| `OMNI_SQL_MCP_ENDPOINT`, `OMNI_SQL_MCP_SKILLS` | the MCP endpoint file and skills folder |

Test databases are in [docker/test-dbs](../docker/test-dbs/README.md).

## JDBC

JDBC needs the jar from `services/jvm-sidecar` and Java 21:

```bash
cd services/jvm-sidecar
./gradlew jar              # gradlew.bat jar on Windows
```

See its [README](../services/jvm-sidecar/README.md). The other databases do
not use Java.

## Checks

Run the affected checks once after a coherent change: `cargo clippy --workspace
--all-targets` and `cargo test --workspace`; for the JVM, `./gradlew test`.
[Testing](TESTING.md) covers hooks, live database tests and CI.

## Documentation site

The site at https://cccadet.github.io/omni-sql/docs/ is built with Astro
Starlight from the Markdown in `docs/`, which stays the single source. It is
the only part of the repository that uses Node.
`apps/docs/pages.mjs` maps each file to a page and a sidebar section; add an
entry there when you add a page. `scripts/sync-docs.mjs` copies the files into
the site, moves the `# Title` into frontmatter, rewrites links between mapped
pages, and sends other repository links to GitHub.

```bash
pnpm install
pnpm docs:build   # sync + build into apps/docs/dist
pnpm docs:dev     # sync once, then a live dev server
pnpm docs:test    # link-rewriting and website language tests
```

Astro needs Node 22.23.4 or newer. The Pages workflow builds the docs on every
push to `main` that touches `docs/`, `apps/docs/` or `website/`, and publishes
them under `/docs` next to the landing page. Portuguese pages fall back to
English until a translation exists.

## MCP clients during development

Point the client at the built executable with the argument `mcp` (the MCP
panel in the app shows the exact configuration). The app must be running; the
bridge tells the client when it is not. See [MCP.md](MCP.md).
