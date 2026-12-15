# Análise: omni-sql 100% Rust (exceto JVM)

Status: análise inicial (2026-12-15). Nada implementado ainda.

## Escopo

"Totalmente Rust" aqui significa eliminar o **backend Node** (e o runtime Node
empacotado) e mover tudo para o processo Tauri/Rust. Ficam fora:

- **Frontend React/TS/Monaco**: roda no webview; reescrever em Leptos/Dioxus não
  traz ganho proporcional. Continua TypeScript.
- **Sidecar JVM**: mantido para JDBC, drivers do usuário e Calcite.

## Estado atual (linhas de código, sem testes)

| Componente | Src | Testes | Observação |
| --- | ---: | ---: | --- |
| Rust (`src-tauri`) | 9.291 | — | DuckDB, S3, linked sources, processos, updater |
| `backend` | 5.027 | 3.550 | JSON-RPC :41920, 41 métodos, Mongo, keyring, dump, MCP bridge |
| `autocomplete-engine` | 1.535 | 899 | lógica pura |
| `mcp-server` | 1.323 | 1.020 | SDK MCP v2, stdio + HTTP :41922, skills |
| `adapters-oracle` | 1.112 | 639 | `oracledb` thin |
| `adapters-pg` | 1.079 | 521 | `pg`, cursores, EXPLAIN JSON |
| `adapters-mssql` | 939 | 434 | `mssql`/Tedious, SHOWPLAN_XML |
| `adapters-mysql` | 911 | 414 | `mysql2` |
| `metadata-cache` | 593 | 321 | `node:sqlite` |
| `ts-types` | 583 | 55 | contratos compartilhados com o frontend |
| `adapters-sqlite` | 494 | 237 | `node:sqlite` |
| `adapters-jdbc` | 389 | 244 | cliente HTTP do sidecar JVM |
| `adapters-core` | 268 | 74 | interface, registry, cache |
| `dialect-descriptors` | 235 | 43 | dados |
| `adapters-odbc` | 214 | 180 | `odbc` |
| **Total Node a portar** | **~14.700** | **~8.650** | |

Sidecar JVM: ~1.300 linhas Kotlin (fica).

## Mapeamento para crates Rust

| Hoje (Node) | Rust | Risco | Nota |
| --- | --- | --- | --- |
| HTTP JSON-RPC :41920 | comandos Tauri (`invoke`) + `axum` só para `/mcp` | baixo | Frontend muda só `apps/desktop/src/lib/backend.ts` |
| `ts-types` | crate `omni-types` + `specta-typescript`/`ts-rs` gerando os `.ts` | baixo | evita divergência de contrato (`tauri-specta` ainda RC) |
| `dialect-descriptors`, `autocomplete-engine` | crates puros | baixo | portar com os testes como oráculo |
| `metadata-cache`, `adapters-sqlite` | `rusqlite` (bundled) | baixo | mesmo arquivo SQLite, sem migração de dados |
| keyring (`@napi-rs/keyring`) | `keyring` | baixo-médio | o napi é binding do keyring-rs; compatibilidade das credenciais salvas a comprovar em spike |
| `pg` | `tokio-postgres` | baixo | cursores via `DECLARE`/portais, cancel via `CancelToken` |
| `mysql2` | `mysql_async` | médio | streaming ok; cancel via `KILL QUERY` em outra conexão |
| `mssql`/Tedious | `tiberius` ou fork `tiberius-ng` | **alto** | upstream sem cancel publicado e bug no 0.13.0 com SQL Server 2022; fork tem cancel; TLS/auth Windows a validar |
| `oracledb` thin | `oracledb` (oficial Oracle, *thin*, puro Rust) | **médio** | Oracle lançou o `rust-oracledb` (crate `oracledb`, 26.0.0-beta, DB 12c–26ai, sem Instant Client), mas ainda é **beta** e a API pode mudar. Alternativas comunitárias: `oraclemcp-driver-cx`, `oracle-rs`. Plano: adotar o crate oficial atrás de flag, com fallback JDBC no JVM até o GA |
| `odbc` | `odbc-api` | médio | bom, mas depende do driver manager da máquina |
| `adapters-jdbc` | `reqwest` para o sidecar | baixo | |
| `mongodb` + tradução SQL | crate `mongodb` oficial | médio | `@polyglot-sql/sdk` é o WASM do crate Rust `polyglot-sql`: usar o crate direto (confirmar paridade de API) |
| `@aws-sdk/client-s3` | `aws-sdk-s3` ou `object_store` | baixo | já há S3 em Rust (`s3_info.rs`, DuckDB) |
| `dump.ts` | port direto | baixo | |
| `mcp-server` | `rmcp` (SDK oficial Rust) | **médio** | spec 2026-07-28 e output schemas confirmados; falta a extensão Skills; stdio vira binário `omni-sql-mcp` (ou `app --mcp-stdio`) |

## Verificação na internet (2026-12-15)

| Ponto | Resultado | Efeito no plano |
| --- | --- | --- |
| Oracle `oracledb` | Oficial da Oracle, thin, Rust ≥1.89; última tag vista **26.0.0-beta.6**, sem GA; Oracle avisa que a API ainda muda ([repo](https://github.com/oracle/rust-oracledb), [beta.5](https://github.com/oracle/rust-oracledb/releases/tag/v26.0.0-beta.5)) | **Decidido: usar o oficial**, versão fixada (`=26.0.0-beta.N`), com fallback JDBC até o GA |
| SQL Server `tiberius` | Upstream 0.12.x/0.13 sem *attention* (cancel) publicado; 0.13.0 tem bug derrubando conexão no ack do SQL Server 2022 ([PR #460](https://github.com/tiberius-rs/tiberius/pull/460)); fork mantido `tiberius-ng` inclui cancel ([fork](https://github.com/MattJackson/tiberius-ng), [PR #442](https://github.com/tiberius-rs/tiberius/pull/442)) | Risco confirmado. Avaliar `tiberius-ng` num spike; senão cancel = descartar a conexão |
| MCP `rmcp` | SDK oficial; README diz implementar a spec **2026-07-28** (stateless, sem sessão), compatível com 2025-11-25; Streamable HTTP via feature; `Json<T>` gera output schema ([repo](https://github.com/modelcontextprotocol/rust-sdk), [crates.io](https://crates.io/crates/rmcp)) | Risco cai para **médio**; falta confirmar a extensão Skills |
| Keyring | `@napi-rs/keyring` é binding do `keyring-rs` ([npm meta](https://packages.ecosyste.ms/registries/npmjs.org/packages/@napi-rs%2Fkeyring/versions)); versão do crate que ele fixa não confirmada; `keyring` 4.x separou `keyring-core` ([docs.rs](https://docs.rs/crate/keyring/4.1.0)) | Compatibilidade **provável, não comprovada**: spike lendo credenciais já salvas no Windows antes de migrar |
| `polyglot-sql` | Crate Rust (core) com WASM/SDK TS derivados; `transpile` nativo, features por dialeto ([GitHub](https://github.com/tobilg/polyglot), [docs.rs](https://docs.rs/crate/polyglot-sql/0.6.3)) | Confirmado: usar o crate direto |
| Tipos TS | `tauri-specta` 2.x ainda **RC**; `specta-typescript` estável ([docs.rs](https://docs.rs/crate/tauri-specta/2.0.0-rc.9)) | Usar `specta`/`ts-rs` para gerar tipos; evitar depender de `tauri-specta` RC |
| PostgreSQL | `tokio-postgres` `CancelToken::cancel_query` (best-effort, igual ao protocolo) ([docs](https://docs.rs/crate/tokio-postgres/0.6.0/source/src/cancel_token.rs)) | Confirmado |
| MySQL | `mysql_async` 0.36/0.37, streaming via `query_iter`; sem cancel embutido (padrão `KILL QUERY` por outra conexão, como o `diesel-async`) ([docs.rs](https://docs.rs/crate/mysql_async/0.36.2/source/README.md), [diesel-async](https://docs.rs/crate/diesel-async/0.9.0/source/src/mysql/cancel_token.rs)) | Confirmado, cancel implementado por nós |
| ODBC | `odbc-api` ativo (28.x) ([docs.rs](https://docs.rs/crate/odbc-api/latest)) | Confirmado |
| MongoDB | Driver oficial 3.8.x, servidor ≥4.2, MSRV 1.88 ([release notes](https://www.mongodb.com/docs/drivers/rust/current/reference/release-notes/), [upgrade](https://www.mongodb.com/docs/drivers/rust/current/reference/upgrade/)) | Confirmado; checar se algum usuário usa Mongo < 4.2 |

Toolchain: `oracledb` exige Rust ≥1.89 (temos 1.98); subir `rust-version` do
`Cargo.toml` (hoje 1.77.2).

## Ganhos

- Remove o runtime Node do instalador e um processo inteiro (spawn, health-check,
  porta 41920, token, Job Objects para ele).
- Import para análise deixa de ser NDJSON Node → HTTP → Rust: os adapters
  escrevem direto no appender Arrow do DuckDB (ganho grande em volume).
- Um só toolchain para o núcleo; tipos do frontend gerados do Rust.

## Custos e riscos

- Cancel no SQL Server e o status beta do driver Oracle oficial (acima) são os
  pontos que ainda podem exigir JVM.
- MCP: paridade do SDK Rust com o que o SDK TS v2 oferece hoje.
- ~8.650 linhas de testes Node precisam ser portadas ou substituídas.
- Compilação mais pesada (daí o `CARGO_TARGET_DIR` compartilhado entre worktrees).

## Estratégia proposta (strangler, sem big-bang)

O contrato JSON-RPC (`packages/backend/src/protocol.ts`) é a fronteira estável;
cada método migra individualmente.

0. **Base**: transformar `src-tauri` em workspace Cargo (`crates/omni-types`,
   `omni-dialects`, `omni-autocomplete`, `omni-metadata`, `omni-adapters-*`,
   `omni-rpc`, `omni-mcp`). Gerar os tipos TS com `specta`. Criar testes de
   contrato no nível RPC que rodem contra as duas implementações (Node e Rust).
1. **Roteador**: comando Tauri `rpc(method, params)` que atende os métodos já
   migrados em Rust e faz proxy do resto para o Node. `backend.ts` passa a usar
   `invoke`.
2. **Lógica pura**: dialetos, autocomplete, diagnostics (polyglot), metadata-cache,
   keyring, `connection.*`.
3. **Adapters**: SQLite → PostgreSQL → MySQL/MariaDB → SQL Server → ODBC → cliente
   JDBC → Oracle (`oracledb` oficial, com fallback JDBC). Integração real no CI
   valida cada um.
4. **MongoDB** e tradução SQL → Mongo.
5. **MCP** (`rmcp`): stdio + HTTP :41922, bridge de aprovação na UI, skills.
6. **Remoção do Node**: runtime de `resources`, `prepare-resources`, workflows,
   `docs/ARCHITECTURE.md`, `CLAUDE.md`.

Ordem pensada para entregar valor cedo (fases 1–2 já tiram autocomplete e
metadata do caminho Node) e deixar os riscos (SQL Server, MCP) com o padrão já
estabelecido.

## Spikes antes da fase 0

1. Keyring: binário Rust lê as credenciais que o app atual gravou (Windows/macOS).
2. SQL Server: `tiberius` vs `tiberius-ng` com cancel contra SQL Server 2022.
3. MCP: servidor `rmcp` mínimo respondendo a um cliente 2026-07-28 e a um 2025-era,
   com skills.

## Decisões em aberto

1. ~~Oracle~~ **Decidido (2026-12-15):** crate oficial `oracledb`, com fallback
   JDBC no JVM até o GA. OCI/Instant Client descartado.
2. **Transporte UI ↔ núcleo**: só IPC Tauri (recomendado) ou manter HTTP :41920?
3. **JVM sob demanda**: subir o sidecar só quando houver conexão JDBC/Oracle ou
   quando o tier 2 de CTE for usado? (Opcional: substituir Calcite de scope por
   `sqlparser-rs`/`polyglot-sql` e deixar a JVM só para drivers.)
