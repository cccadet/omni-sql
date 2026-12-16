# omni-sql patch to oracledb 26.0.0-beta.6

Copy of the crates.io package `oracledb` 26.0.0-beta.6 (UPL-1.0 OR
Apache-2.0), used through `[patch.crates-io]` in the workspace `Cargo.toml`.
Approved by the user on 2026-12-16 so cancel works as in the old app
(node-oracledb `connection.break()`).

Changes, all marked `omni-sql patch`:

- `src/transport.rs`: `BreakHandle` keeps a clone of the plain TCP socket
  (none under TLS) and writes an interrupt marker packet on it, so another
  thread can stop the running call. The blocked call then gets ORA-01013
  through the driver's existing marker/reset handling, and the session stays.
- `src/client/mod.rs`, `src/connection/conn_impl.rs`, `src/connection/mod.rs`:
  `Connection::break_handle()`.
- `src/lib.rs`: re-exports `BreakHandle`.

When upgrading the driver, check whether upstream has a public break; if it
does, drop this copy and the `[patch]` entry.
