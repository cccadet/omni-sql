# omni-sql nativo (Rust + GPUI)

Decisão de 2026-12-15: o omni-sql passa a ser um app desktop nativo em Rust
com UI em GPUI (`gpui-kit`). Não é uma tradução do código Tauri/React/Node:
o app atual serve só de referência de funcionalidades. A fase 0 que
sustenta a decisão está em [RUST_MIGRATION.md](RUST_MIGRATION.md).

## O que muda em relação ao app atual

| Hoje | Nativo | Por quê |
| --- | --- | --- |
| 3 processos (Tauri, Node `:41920`, JVM `:41921`) | **1 processo**; a JVM só sobe quando existe conexão JDBC | sem portas, tokens, health checks nem retries entre partes locais |
| JSON-RPC com 41 métodos, tipos duplicados em TS | chamadas Rust tipadas dentro do processo | o compilador garante o contrato |
| Resultado copiado em JSON, teto de 10 mil linhas | resultado em Arrow guardado no núcleo; o grid lê só as células visíveis | sem teto artificial, sem cópia; memória limitada por orçamento |
| Resultado e análise local separados (NDJSON Node → DuckDB) | qualquer resultado pode virar tabela DuckDB direto do Arrow | um formato só |
| Abas, histórico, tema e variáveis no `localStorage` do WebView | tudo no banco do app (`omni-sql.db`) com restauração de sessão | dados do usuário num lugar só, com backup simples |
| Autocomplete por RPC com debounce; CTE no Calcite com timeout de 250 ms | autocomplete síncrono a cada tecla; CTE e editabilidade via `polyglot-sql` | latência de microssegundos, sem fallback entre processos |
| Formatação com `sql-formatter` (JS) | formatador do `polyglot-sql` | um parser para tudo |
| Sidecar JVM por HTTP com token | JVM por stdio (linhas JSON), iniciada sob demanda | sem porta aberta |
| MCP como processo Node com bridge HTTP para o backend | servidor `rmcp` dentro do app; `omni-sql mcp` (stdio) só repassa para o app por named pipe/socket local | aprovação na UI sem bridge |
| Monaco + Fluent UI | editor e componentes do `gpui-kit`, layout em dock | nativo, sem WebView |

## Processos e concorrência

- **Thread da UI (GPUI):** estado das telas em `Entity`s; nunca bloqueia.
- **Runtime `tokio` do núcleo:** drivers, sincronização de metadados, MCP
  HTTP. A UI chama o núcleo por futures e recebe eventos (progresso de
  consulta, metadados prontos, pedido de aprovação do MCP) por canal.
- **JVM:** processo filho por demanda, protocolo stdio.

## Código

```text
Cargo.toml                  workspace
crates/
  omni-core                 tipos de domínio, registro de conexões, sessões,
                            execução de consultas, ResultSet (Arrow), eventos
  omni-drivers              trait Driver + Postgres, MySQL/MariaDB, SQL Server,
                            Oracle, SQLite, ODBC, MongoDB, JDBC (JVM), DuckDB
  omni-sql                  dialetos, lexer, autocomplete, polyglot-sql
                            (CTE, diagnósticos, editabilidade, formatação)
  omni-store                rusqlite (omni-sql.db) + keyring
  omni-engine               fachada que a UI usa: runtime tokio, conexões
                            abertas, execução/cancelamento, sincronização de
                            metadados; devolve futures que a UI aguarda
  omni-analysis             DuckDB local, S3, DuckLake (vem de src-tauri)
  omni-mcp                  rmcp: HTTP no app + ponte stdio
apps/omni-sql               pacote `omni-sql-app`, binário `omni-sql` (GPUI;
                            subcomando `mcp` para stdio)
services/jvm-sidecar        só JDBC, por stdio
```

## Dados do usuário

- Banco do app em `<dados do SO>/omni-sql/omni-sql.db` (Windows:
  `%APPDATA%\omni-sql`, macOS: `~/Library/Application Support/omni-sql`,
  Linux: `~/.local/share/omni-sql`).
- Na primeira execução, conexões e grupos são importados do
  `~/.local/share/omni-sql/metadata.db` do app antigo; o cache de metadados é
  refeito na primeira sincronização.
- Senhas continuam no keyring do SO com o mesmo serviço e slot
  (`dev.omnisql` / `connection:<id>`): nada a migrar (spike 1).

## Layout (etapa pendente)

A linha "layout em dock" acima ainda não está feita: o app usa divisões fixas
(barra lateral de 280 px, editor/resultados na vertical). A etapa de layout é:

0. **Avaliar o design do app antigo** (React/Fluent): o que funciona, o que
   não funciona e propostas concretas, com capturas de tela. **Ponto de
   parada:** nada desta etapa (dock incluído) é implementado antes da
   confirmação explícita do usuário sobre o design avaliado.
1. Dock do `gpui-kit` com painéis explorer, editor e resultados, que podem
   ser movidos e redimensionados.
2. Layout do dock e posição/tamanho da janela salvos no `omni-sql.db` (hoje a
   janela pode abrir parcialmente fora da tela).
3. Revisão visual comparando com o app antigo (toolbar, barra de status,
   grade, diálogos), com capturas de tela.
4. Testes manuais de acessibilidade e IME (NVDA), com o usuário.

A ordem desta etapa em relação às outras pendentes é decisão do usuário.

## Executar

```powershell
$env:CARGO_BUILD_JOBS=2; cargo run
```

`cargo run` na raiz roda o app (`default-members`); pelo nome do pacote,
`cargo run -p omni-sql-app`. `OMNI_SQL_LOG` ajusta o log (filtro do
`tracing-subscriber`, ex.: `omni_engine=debug`).

Testes reais contra os bancos do `docker/test-dbs` (Postgres, MySQL, SQL
Server, Oracle):

```powershell
$env:OMNI_SQL_LIVE=1; cargo test -p omni-drivers --test live
```

Requer Rust ≥1.100 (fixado em `rust-toolchain.toml`).
