# Spikes da fase 0 (migração para Rust)

Projetos Cargo independentes (cada um com `[workspace]` próprio), fora da build
do app. Resultados e decisões em [docs/RUST_MIGRATION.md](../docs/RUST_MIGRATION.md#resultados-da-fase-0-2026-12-15).

| Pasta | Como rodar |
| --- | --- |
| `keyring` | `cargo run -- set\|get\|delete <slot> [senha]` (serviço `dev.omnisql`) |
| `mssql` | `docker compose -f docker/test-dbs/docker-compose.yml up -d mssql`, depois `cargo run --release --bin microsoft` e `--bin tiberius_ng` |
| `mcp` | `cargo build`; o cliente TS roda de `packages/mcp-server`: `Get-Content ../../spikes/mcp/client.mjs -Raw \| node --input-type=module - <spike-mcp.exe> <pasta-de-skills> <porta>` |
| `polyglot` | `cargo test` |
| `gpui` | Rust 1.100.1 (fixado em `rust-toolchain.toml`): `cargo run --release`; `drive-gpui.ps1` testa teclas mortas e rolagem, `uia-dump.ps1` lista a árvore de UI Automation |
