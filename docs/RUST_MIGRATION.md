# Plano: omni-sql com núcleo 100% Rust (exceto JVM)

Status: plano revisado (2026-12-15). Nada implementado ainda.

## Decisão de escopo

Temos liberdade para reescrever qualquer parte, inclusive o contrato UI ↔ núcleo
e o frontend. Os critérios são: manutenção, performance e simplificação.

**Decisão:** todo o núcleo vai para Rust (Node removido); o **frontend continua
React + Fluent UI + Monaco**. A JVM fica só para JDBC/drivers do usuário.

### Frontend: React vs Rust (Leptos/Dioxus)

| Critério | React (manter) | Leptos/Dioxus (reescrever) |
| --- | --- | --- |
| Performance da UI | Grid e editor são limitados pelo DOM; com virtualização, React é competitivo ([20k linhas](https://theadnansaleem.com/articles/react-table-virtualization-20000-rows)). O gargalo real hoje é o transporte de dados (JSON via HTTP), que a migração do núcleo resolve | WASM ganha em computação, não em DOM; benchmarks públicos são autopublicados e sem metodologia neutra ([InfoQ/Warper](https://www.infoq.com/news/2026/02/warper-rust-react)) |
| Componentes | Fluent UI v9 completo, grid, a11y | `thaw` (Fluent-like para Leptos) sem data grid confirmado ([thaw](https://docs.rs/crate/thaw/latest/source/README.md)); grid e diálogos teriam de ser feitos por nós |
| Editor | Monaco nativo, `monaco-config.ts` já pronto | `monaco-wasm`/`monaco-leptos`/`monaco-dioxus` existem, mas são jovens; o Dioxus desktop exige cola via `eval` ([monaco-wasm](https://github.com/ctron/monaco-wasm)) |
| Unificação | Duas linguagens (TS na UI, Rust no núcleo): o padrão Tauri | Uma linguagem, mas dois toolchains no frontend (wasm-bindgen + JS do Monaco) ([avaliação de terceiros](https://github.com/setjoin/setjoin/issues/618)) |
| Maturidade | Estável | Leptos 0.8 / Dioxus 0.7, ainda pré-1.0 ([comparativo](https://rustify.rs/articles/leptos-vs-dioxus-rust-frontend-2026)) |
| Custo | ~0 na UI (só a camada de chamada) | Reescrever ~16 mil linhas de UI + testes, sem ganho funcional |

Reescrever a UI troca um código estável por dependências pré-1.0, com ganho de
performance que não está no DOM. O ganho real vem do núcleo e do transporte
(abaixo). Reavaliar quando Leptos/Dioxus chegarem a 1.0 com um grid maduro.

### Contrato UI ↔ núcleo (reescrito)

- Sai o JSON-RPC HTTP em `:41920`, o token de auth e o `backend.ts` genérico.
- Entram **comandos Tauri tipados** por domínio (`connections`, `metadata`,
  `query`, `completion`, `analysis`, `mcp`), e **`tauri::ipc::Channel`** para
  streaming (linhas de consulta, progresso, eventos de aprovação MCP).
- **Os resultados ficam no núcleo; a UI pede só a janela visível.** O grid
  virtualizado pede as linhas e colunas do viewport (como o
  `analysis_query_page` já faz para o DuckDB). O tráfego passa a ser
  proporcional à tela (~50 linhas), não ao tamanho do resultado. Exportação,
  import para análise e MCP leem o `RecordBatch` direto no núcleo, sem passar
  pela UI.

### E se a UI também for Rust? (transporte)

O transporte só some de verdade se a UI rodar **no mesmo processo nativo** do
núcleo:

| Opção | Transporte núcleo ↔ UI | Situação |
| --- | --- | --- |
| Leptos (WASM no webview) | **Continua**: o WASM roda no webview, separado do núcleo nativo; igual ao React | sem ganho |
| Dioxus desktop (webview) | Estado em Rust nativo; atravessam só as edições de DOM do que está visível ([dioxus-desktop](https://docs.rs/crate/dioxus-desktop/0.7.10/source/README.md)). O Monaco continua JS no webview, com cola via `eval` | mesmo efeito da janela visível no React, com mais risco |
| UI nativa (GPUI + `gpui-component`) | **Zero**: mesmo processo, mesma memória | ver panorama abaixo |
| Dioxus Native (Blitz) | Zero | beta, praticamente um mantenedor ([Blitz](https://github.com/DioxusLabs/blitz), [estado do ecossistema](https://github.com/GoldStrikeArch/rust-gui-desktop-ecosystem-state/blob/main/report/data/stack-rows.md)) |

### Panorama de UIs Rust nativas (pesquisa de 2026-12-15)

Critérios de um IDE SQL: editor de código (realce + popup de autocomplete,
arquivos grandes), grid virtualizado em linhas **e** colunas, IME (acentos,
teclas mortas), leitor de tela, Windows/macOS/Linux, estabilidade e licença.

| Framework | Editor de código | Grid virtualizado | IME / acessibilidade | Maturidade / licença |
| --- | --- | --- | --- | --- |
| **GPUI + `gpui-component`** | **Sim**: tree-sitter, LSP, ~200 mil linhas ([repo](https://github.com/longbridge/gpui-component)) | **Sim**, linhas e colunas | AccessKit/UIA chegou no GPUI 0.3 ([issue](https://github.com/2389-research/spaceport/issues/481), [spike Windows](https://github.com/stropdev/strop/issues/395)); lacunas de rótulos no `gpui-component`; levantamento de 2026 relata crash de IME no GPUI base ([survey](https://blog.wybxc.cc/blog/rust-gui-survey-2026/)) | GPUI virou projeto independente em 2026-12-09, **0.3.0 no crates.io**, Apache-2.0 ([crates.io](https://crates.io/crates/gpui), [notícia](https://appdevelopermagazine.com/rust-ui-framework-gpui-goes-standalone/)); pré-1.0 |
| Slint | **Não**: `TextEdit` sem realce nem completion ([docs](https://docs.slint.dev/latest/docs/slint/reference/std-widgets/views/textedit/), [discussão](https://github.com/slint-ui/slint/discussions/3401)) | Só linhas ([comparativo](https://gpui-kit.com/docs/comparison/)) | AccessKit em todos os desktops ([1.1](https://slint.dev/blog/slint-1.1-released)) | **Estável 1.x**; royalty-free exige atribuição (About + selo) ([licença](https://github.com/slint-ui/slint/blob/master/LICENSE.md)) |
| egui | Não virtualizado pronto; editor próprio necessário ([avaliação](https://github.com/quazardous/egui-pop/blob/main/docs/editors.md)) | Sim (`egui_extras`, `egui_table`) | Melhor acessibilidade entre os de wgpu ([survey](https://blog.wybxc.cc/blog/rust-gui-survey-2026/)); papéis de tabela em andamento ([#8806](https://github.com/emilk/egui/pull/8806)) | Pré-1.0, muito usado; visual menos nativo (modo imediato) |
| iced 0.14 | `text_editor` com realce, sem completion pronto ([changelog](https://github.com/iced-rs/iced/blob/master/CHANGELOG.md)) | Sem virtualização prometida ([comparativo](https://gpui-kit.com/docs/comparison/)) | Correções de IME na 0.14; acessibilidade não confirmada | Pré-1.0 |
| Dioxus Native (Blitz) | Não (seria HTML/CSS próprio) | A construir | — | Beta, praticamente um mantenedor ([Blitz](https://github.com/DioxusLabs/blitz)) |
| Freya | Não | A construir | Sem leitor de tela ([survey](https://blog.wybxc.cc/blog/rust-gui-survey-2026/)) | 0.5 RC ([0.5](https://freyaui.dev/posts/0.5)) |
| Floem (Lapce) | Base do Lapce | — | IME e acessibilidade quebrados; ~2 anos sem release ([survey](https://blog.wybxc.cc/blog/rust-gui-survey-2026/)) | Parado |
| Vizia, Makepad, Xilem | Não | — | — | Widgets fracos/crashes (Vizia), docs ruins (Makepad), experimental (Xilem) ([survey](https://blog.wybxc.cc/blog/rust-gui-survey-2026/), [Xilem](https://github.com/linebender/xilem)) |
| CXX-Qt (Qt) | Qt tem componentes maduros | Sim (Qt) | Sim (Qt) | Atrito de build persistente; licenciamento Qt; não é "Rust" na UI |

O levantamento de 2026 coloca **Slint, egui e GPUI Component** como os
melhores no geral ([survey](https://blog.wybxc.cc/blog/rust-gui-survey-2026/),
[Fission](https://fission.rs/blog/rust-gui-wrap-2026/)). Para o nosso caso:

- **GPUI + `gpui-component`** é o único que já tem editor de código **e** grid
  virtualizado em linhas e colunas. Riscos: pré-1.0, acessibilidade recém-chegada
  e o crash de IME relatado (crítico para acentos em pt-BR).
- **Slint** e **egui** são mais maduros em acessibilidade, mas exigiriam
  construir o editor SQL do zero (realce, autocomplete, seleção, desfazer, IME),
  que é a peça mais difícil de um IDE.
- O resto fica de fora por falta de editor, de grid, de acessibilidade ou de
  manutenção.

Conclusão: com a janela visível, o volume que atravessa para o React fica do
mesmo tamanho que o Dioxus desktop atravessaria. A única opção que zera o
transporte é a UI nativa (GPUI), e ela é atraente para um IDE SQL: o
autocomplete Rust plugaria direto no editor, sem Monaco. Mas significa
reescrever toda a UI sobre uma biblioteca pré-1.0. Por isso:

- O núcleo é escrito **sem depender do Tauri** (os crates `omni-*` não importam
  `tauri`), e a camada Tauri é fina. Uma UI GPUI futura usaria os mesmos crates
  sem refazer nada.
- O **spike 5** (fase 0) mede isso com dados em vez de opinião: protótipo GPUI
  com editor SQL + autocomplete do `omni-complete` + tabela de 1 milhão de
  linhas, comparado com o React no mesmo cenário. Se ganhar com folga e a API
  estiver estável o bastante, a UI nativa entra como fase própria depois do
  núcleo.
- **Tipos TS gerados das structs Rust com `ts-rs`** na build. Não é trabalho
  extra: substitui o pacote `ts-types` escrito à mão e faz o `typecheck` acusar
  quando o Rust muda um campo. (`tauri-specta` fica de fora porque ainda é RC.)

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
| `ts-types` | 583 | 55 | vira tipos gerados por `ts-rs` |
| `adapters-sqlite` | 494 | 237 | `node:sqlite` |
| `adapters-jdbc` | 389 | 244 | cliente HTTP do sidecar JVM |
| `adapters-core` | 268 | 74 | interface, registry, cache |
| `dialect-descriptors` | 235 | 43 | dados |
| `adapters-odbc` | 214 | 180 | `odbc` |
| **Total Node a reescrever** | **~14.700** | **~8.650** | |

Sidecar JVM: ~1.300 linhas Kotlin.

## Arquitetura alvo

```text
apps/desktop/src            React + Fluent UI + Monaco (chama comandos Tauri)
apps/desktop/src-tauri      app Tauri: comandos, Channels, ciclo de vida
crates/
  omni-model                tipos de domínio (+ ts-rs), erros
  omni-dialects             descritores de dialeto, quoting
  omni-complete             lexer + autocomplete contextual (tier 1)
  omni-sql                  polyglot-sql: diagnostics, transpile, escopo de CTE
  omni-store                rusqlite: conexões, metadata cache; keyring
  omni-drivers              trait Driver async + pg, mysql, mssql, oracle,
                            sqlite, odbc, mongo, jdbc (cliente do sidecar)
  omni-analysis             DuckDB (atual data_engine.rs, linked.rs, s3_info.rs)
  omni-mcp                  rmcp: stdio (binário omni-sql-mcp) + HTTP :41922
services/jvm-sidecar        só JDBC e drivers do usuário, iniciado sob demanda
```

Simplificações que a liberdade de reescrita permite:

- **Um processo** em vez de três: o núcleo roda dentro do app Tauri (runtime
  `tokio` do Tauri). A JVM só sobe quando houver conexão JDBC.
- **Calcite sai do caminho do autocomplete**: o tier 2 de CTE passa para o
  `polyglot-sql` (AST/semantic) em processo, sem timeout de 250 ms nem fallback
  entre processos. Remove `/scope/resolve` e `/query/editability` da JVM
  (editabilidade também via `polyglot-sql`). A JVM fica com ~400 linhas.
- **Um formato de dados**: drivers produzem Arrow `RecordBatch`; o grid, a
  exportação e o DuckDB consomem o mesmo formato. Some o NDJSON Node → Rust.
- **MCP sem bridge**: as ferramentas MCP chamam o núcleo direto; a aprovação na
  UI vira um evento por Channel. Some o `mcp-bridge.ts` (822 linhas) e o
  `BackendMcpClient`.

## Mapeamento para crates Rust

| Hoje (Node) | Rust | Risco | Nota |
| --- | --- | --- | --- |
| HTTP JSON-RPC :41920 | comandos Tauri + `Channel` | baixo | contrato redesenhado por domínio |
| `ts-types` | `omni-model` + `ts-rs` | baixo | tipos TS gerados na build |
| `dialect-descriptors`, `autocomplete-engine` | `omni-dialects`, `omni-complete` | baixo | testes atuais como oráculo |
| Calcite (scope/editability) | `polyglot-sql` | baixo | spike 4: paridade com os testes do sidecar |
| `metadata-cache`, `adapters-sqlite` | `rusqlite` (bundled) | baixo | mesmo arquivo SQLite, sem migração de dados |
| keyring (`@napi-rs/keyring`) | `keyring-core` + stores nativos | baixo | spike 1: mesmas entradas no Windows; macOS a repetir |
| `pg` | `tokio-postgres` | baixo | cursores via `DECLARE`/portais, cancel via `CancelToken` |
| `mysql2` | `mysql_async` | médio | streaming ok; cancel via `KILL QUERY` em outra conexão |
| `mssql`/Tedious | `mssql-rs` (oficial Microsoft, sobre `mssql-tds`) | médio-baixo | spike 2: TLS, streaming e cancel ATTENTION funcionando no SQL Server 2022; pré-1.0 (0.5.x), auth integrada Windows a testar |
| `oracledb` thin | `oracledb` (oficial Oracle, thin) | **médio** | 26.0.0-beta; versão fixada, fallback JDBC até o GA |
| `odbc` | `odbc-api` | médio | depende do driver manager da máquina |
| `adapters-jdbc` | `reqwest` para o sidecar | baixo | |
| `mongodb` + tradução SQL | crate `mongodb` + `polyglot-sql` | médio | |
| `@aws-sdk/client-s3` | o que `omni-analysis` já usa | baixo | |
| `dump.ts` | port direto | baixo | |
| `mcp-server` + `mcp-bridge` | `rmcp` ≥3.15 | baixo | spike 3: clientes 2025 e 2026, stdio e HTTP, skills |

## Verificação na internet (2026-12-15)

| Ponto | Resultado | Efeito no plano |
| --- | --- | --- |
| Oracle `oracledb` | Oficial da Oracle, thin, Rust ≥1.89; última tag vista **26.0.0-beta.6**, sem GA; Oracle avisa que a API ainda muda ([repo](https://github.com/oracle/rust-oracledb), [beta.5](https://github.com/oracle/rust-oracledb/releases/tag/v26.0.0-beta.5)) | **Decidido: usar o oficial**, versão fixada (`=26.0.0-beta.N`), com fallback JDBC até o GA. Em uso: `=26.0.0-beta.6`. O beta não expõe `break()`: cancelar libera o app na hora e pede `ALTER SYSTEM CANCEL SQL`; sem esse privilégio o servidor termina o comando na sessão abandonada |
| SQL Server `tiberius` | Upstream 0.12.x/0.13 sem *attention* (cancel) publicado; 0.13.0 tem bug derrubando conexão no ack do SQL Server 2022 ([PR #460](https://github.com/tiberius-rs/tiberius/pull/460)); fork mantido `tiberius-ng` inclui cancel ([fork](https://github.com/MattJackson/tiberius-ng), [PR #442](https://github.com/tiberius-rs/tiberius/pull/442)) | `tiberius` upstream descartado (sem manutenção, advisories de TLS sem patch segundo o [anúncio do tiberius-ng](https://users.rust-lang.org/t/tiberius-ng-a-maintained-continuation-of-the-tiberius-sql-server-driver/142157)) |
| SQL Server: alternativas | **Microsoft `mssql-rs`/`mssql-tds`** (0.5.x, API estilo tiberius; cancel via ATTENTION gerenciado pelo driver em [#637](https://github.com/microsoft/mssql-rs/issues/637)/[#638](https://github.com/microsoft/mssql-rs/pull/638)) ([repo](https://github.com/microsoft/mssql-rs)); `mssql-client` puro Rust, TDS 7.3–8.0, rustls ([repo](https://github.com/praxiomlabs/rust-mssql-driver)); `tiberius-ng` (fork drop-in 0.13.2); ODBC Driver 18 via `odbc-api` | Spike: `mssql-rs` primeiro, `tiberius-ng` como reserva; confirmar se o cancel já está numa release e auth integrada Windows |
| MCP `rmcp` | SDK oficial; README diz implementar a spec **2026-07-28** (stateless, sem sessão), compatível com 2025-11-25; Streamable HTTP via feature; `Json<T>` gera output schema ([repo](https://github.com/modelcontextprotocol/rust-sdk), [crates.io](https://crates.io/crates/rmcp)) | Risco **médio-baixo** |
| MCP: Skills | Extensão SEP-2640 implementada no rmcp ([PR #1286](https://github.com/modelcontextprotocol/rust-sdk/pull/1286): `skills/list`, `skills/get`, macro `#[skill]`); artigo recente cita rmcp **v3.9.0** com a extensão ([dev.to](https://dev.to/naditu/mcp-skills-extension-sep-2640-explained-sha-256-manifests-host-security-client-support-3m6g)); projeto terceiro já usa com rmcp 3.11 ([mstack](https://github.com/markustripp/mstack)) | Suportado; fixar rmcp ≥3.9 e conferir no changelog |
| Keyring | `@napi-rs/keyring` é binding do `keyring-rs` ([npm meta](https://packages.ecosyste.ms/registries/npmjs.org/packages/@napi-rs%2Fkeyring/versions)); versão do crate que ele fixa não confirmada; `keyring` 4.x separou `keyring-core` ([docs.rs](https://docs.rs/crate/keyring/4.1.0)) | Compatibilidade **provável, não comprovada**: spike lendo credenciais já salvas no Windows antes de migrar |
| `polyglot-sql` | Crate Rust (core) com WASM/SDK TS derivados; `transpile` nativo, features por dialeto, incluindo `ast-tools` e `semantic` ([GitHub](https://github.com/tobilg/polyglot), [docs.rs](https://docs.rs/crate/polyglot-sql/0.6.3)) | Confirmado: usar o crate direto |
| Tipos TS | `tauri-specta` 2.x ainda **RC**; `specta-typescript` estável ([docs.rs](https://docs.rs/crate/tauri-specta/2.0.0-rc.9)) | Usar `ts-rs`; não depender de `tauri-specta` |
| PostgreSQL | `tokio-postgres` `CancelToken::cancel_query` (best-effort, igual ao protocolo) ([docs](https://docs.rs/crate/tokio-postgres/0.6.0/source/src/cancel_token.rs)) | Confirmado |
| MySQL | `mysql_async` 0.36/0.37, streaming via `query_iter`; sem cancel embutido (padrão `KILL QUERY` por outra conexão, como o `diesel-async`) ([docs.rs](https://docs.rs/crate/mysql_async/0.36.2/source/README.md), [diesel-async](https://docs.rs/crate/diesel-async/0.9.0/source/src/mysql/cancel_token.rs)) | Confirmado, cancel implementado por nós |
| ODBC | `odbc-api` ativo (28.x) ([docs.rs](https://docs.rs/crate/odbc-api/latest)) | Confirmado |
| MongoDB | Driver oficial 3.8.x, servidor ≥4.2, MSRV 1.88 ([release notes](https://www.mongodb.com/docs/drivers/rust/current/reference/release-notes/), [upgrade](https://www.mongodb.com/docs/drivers/rust/current/reference/upgrade/)) | Confirmado; checar se algum usuário usa Mongo < 4.2 |
| Frontend Rust | Leptos 0.8 / Dioxus 0.7; Monaco via `monaco-wasm` (~1,4 MiB gzip); `thaw` sem grid confirmado (fontes na seção de frontend) | Frontend continua React |

Toolchain: `oracledb` exige Rust ≥1.89 e `mssql-rs` ≥1.95; o GPUI (fase 8) exige ≥1.100.
Subir `rust-version` do `Cargo.toml` (hoje 1.77.2).

## Resultados da fase 0 (2026-12-15)

Código em [`spikes/`](../spikes) (um projeto Cargo por spike, fora do
workspace). Rodados no Windows 11 com Rust 1.98 e os fixtures de
`docker/test-dbs`.

| Spike | Resultado | Decisão |
| --- | --- | --- |
| 1. Keyring | **Passou (Windows).** `keyring` 4.2 (modo `v1`) lê o que `@napi-rs/keyring` 1.3 gravou e vice-versa, no mesmo alvo `connection:<id>.dev.omnisql` do Credential Manager, com acentos e emoji. Teste com credencial própria, apagada no fim. macOS não testado. | Usar `keyring-core` + `windows-native-keyring-store` / `apple-native-keyring-store`, mesmo serviço e slot: sem migração. Repetir no macOS na fase 2. |
| 2. SQL Server | **Passou com `mssql-rs` 0.5 (Microsoft).** SQL Server 2022 (16.0.4335) com TLS (`encrypt_option = TRUE`); 1 milhão de linhas por streaming em **0,93 s** (`tiberius-ng`: 2,0 s). Cancel cooperativo (`CancelHandle` → ATTENTION) interrompe `WAITFOR 30s` em **1,01 s** e a conexão continua viva; ler as primeiras 1.000 linhas de um resultado de 100 milhões e cancelar leva 15 ms, conexão reutilizável. | `mssql-rs` é o driver; o cancel nativo passa por `inner_mut()` (`mssql-tds`), encapsular no `Driver`. Auth integrada Windows **não testada** (container Linux sem domínio): fica para um SQL Server Windows antes da fase 4. `tiberius-ng` sai do plano. |
| 3. MCP | **Passou.** Servidor `rmcp` 3.15 (tool com output schema e anotação, instruções, 4 skills SEP-2640 via `SkillCatalog`) respondeu ao SDK TypeScript oficial 2.4: stdio e Streamable HTTP, cliente 2025-era (negociou 2025-11-25) e moderno (2026-07-28); skills lidas com digest verificado; token Bearer errado → 401. | `rmcp` ≥3.15 com `skills-fs`. As skills viram arquivos `SKILL.md` no repositório em vez de strings no código. |
| 4. `polyglot-sql` | **Passou.** 0.14.8: os 12 casos dos testes do Calcite (escopo de CTE com a query externa inválida, lista explícita, UNION, `SELECT *`, lixo; editabilidade com JOIN, subconsulta, DISTINCT, GROUP BY, janela, aliases, expressões) passam, inclusive `INTERVAL '1 days'` do PostgreSQL **sem** a normalização manual do sidecar. Bônus: com o metadata cache como schema, `SELECT *` expande para as colunas reais com tipos (hoje é TODO). | Calcite sai: tier 2 e editabilidade em processo. A JVM fica só com JDBC. |
| 5. UI nativa (GPUI) | **Passou no que foi automatizável; acessibilidade parcial.** `gpui-kit` 1.0 (GPUI 0.3.0) **exige Rust ≥1.100** (`std::mem::DropGuard`): não compila no 1.98. Protótipo com editor SQL (tree-sitter) + autocomplete por catálogo + grid de 1 milhão × 40 com células sob demanda: binário release de 42 MB, janela em 4,4 s na primeira execução, **118 MB de working set / 85 MB privados**, estável após 400 giros de roda (6,4 s, janela respondendo). Teclas mortas reais no layout ABNT2 (´a `a ~a ^e ¨u ç ´E ~O) → `á à ã ê ü ç É Õ` exatos. Popup de autocomplete com detalhe e Enter aceitando. UI Automation: editor exposto como `Edit` com `ValuePattern`/`TextPattern` (texto completo legível), grid como `DataGrid` com só as colunas visíveis (virtualização de colunas confirmada). Lacunas: janela e editor sem nome acessível, grid sem `GridPattern` (leitor de tela não anuncia "linha N de 1.000.000"), Ctrl+End no grid não foi ao fim. **Não testado:** IME de idiomas asiáticos, escuta real com NVDA/Narrador, macOS, e comparação lado a lado com o React (o app atual limita a 10 mil linhas). Evidências em `spikes/gpui/evidence/`. | Viável: nenhum eliminatório falhou. Antes da fase 8: teste manual de IME e NVDA, e checar se as lacunas de acessibilidade se resolvem com rótulos nossos ou exigem mudança no `gpui-kit`. Toolchain do projeto sobe para Rust ≥1.100. |

## Fases

Cada fase é uma fatia vertical: comandos Rust + chamadas no frontend + remoção
do código Node correspondente. Enquanto houver fatias pendentes, o Node segue
rodando só para elas; ao fim de cada fase o app está lançável.

0. **Spikes** (decidem os riscos antes de escrever o núcleo):
   1. Keyring: binário Rust lê as credenciais que o app atual gravou (Windows/macOS).
   2. SQL Server: `mssql-rs` vs `tiberius-ng`, com cancel, TLS e auth integrada
      Windows contra SQL Server 2022.
   3. MCP: servidor `rmcp` ≥3.9 mínimo respondendo a um cliente 2026-07-28 e a
      um 2025-era, com skills.
   4. `polyglot-sql`: cobre os casos atuais de escopo de CTE e editabilidade
      (testes do sidecar como oráculo)?
   5. UI nativa: protótipo GPUI 0.3 (`gpui-component`) com editor SQL,
      autocomplete do `omni-complete` e tabela de 1 milhão de linhas vs React
      com janela visível. Medir memória, rolagem e latência de digitação, e
      testar como critério eliminatório: acentos e teclas mortas (ABNT2 e
      US-Internacional), IME, e leitor de tela (NVDA/VoiceOver). Se o GPUI
      falhar só em acessibilidade/IME, egui é a reserva (com editor próprio).
1. **Fundação**: workspace Cargo com os crates acima; `omni-analysis` extraído
   do `src-tauri` atual; `omni-model` + `ts-rs`; padrão de comando e `Channel`.
2. **Conexões e armazenamento**: `omni-store` (SQLite + keyring),
   `connection.*` na UI.
3. **Editor**: `omni-dialects`, `omni-complete`, `omni-sql` (diagnostics, CTE).
   Remove o tier 2 da JVM.
4. **Consulta**: trait `Driver` + Arrow; SQLite e PostgreSQL primeiro, depois
   MySQL/MariaDB, SQL Server, ODBC, Oracle, cliente JDBC. Grid pedindo a janela
   visível. Import para análise direto no DuckDB.
5. **MongoDB** e tradução SQL → Mongo.
6. **MCP** em `rmcp`, sem bridge; aprovação por Channel.
7. **Remoção do Node**: `packages/*`, runtime de `resources`,
   `prepare-resources`, workflows, `docs/ARCHITECTURE.md`, `CLAUDE.md`. JVM
   enxuta e sob demanda.
8. **UI nativa (condicional)**: reescrever a UI em GPUI (`gpui-kit`) sobre os
   mesmos crates `omni-*`, eliminando o transporte núcleo ↔ UI. Só depois dos
   testes manuais de IME e leitor de tela do spike 5.

Na prática a UI em GPUI já existe (adiantada por decisão do usuário) e as
fases 4–7 seguem sobre ela. A ordem do que falta está em
[NATIVE_ARCHITECTURE.md](NATIVE_ARCHITECTURE.md#ordem-das-etapas-pendentes):
layout por último, e o teste de IME/NVDA depois do layout.

### Arrow Flight SQL (decidido e feito em 2026-12-23)

O app antigo tinha conexões Flight SQL por um addon Node em Rust (commit
`ac0efdb`, PR #80, nunca na `main`). No app nativo virou um driver em
`omni-drivers/src/flight.rs` com o `arrow-flight` direto.

- **Por que `arrow-flight`:** é o crate oficial do Apache Arrow, na mesma
  versão do Arrow do workspace, sobre Tokio. Os resultados já são Arrow no
  núcleo, então os lotes entram sem conversão. Custo: 7 crates novos.
- **ADBC, descartado:** o driver Flight SQL do ADBC é em Go; seria uma DLL a
  mais no instalador. Reavaliar só se o app quiser vários bancos via ADBC.
- **JDBC pela JVM:** continua possível como alternativa do usuário, mas exige
  Java e converte linha a linha.

O que mudou em relação ao addon:

1. **Sem ping HTTP/2.** O addon mandava um a cada 30 s; servidores gRPC
   aceitam um a cada 5 minutos e derrubam a conexão (`too_many_pings`), o que
   matava no Dremio as consultas com mais de 90 s. Fica só o keepalive de TCP.
2. Mensagens de até 256 MB (o padrão do tonic, 4 MB, é menor que lotes reais).
3. Tempo limite só para conectar e entrar. Um limite em INSERT/UPDATE podia
   mostrar erro com a gravação feita no servidor.
4. Cancelar pede ao servidor (`CancelFlightInfo`) e fecha o stream.
5. Metadados pelo `information_schema`, em duas consultas, com o GetTables
   como alternativa. Pedir as colunas pelo GetTables pode fazer o servidor
   abrir tabela por tabela (suspeita para os 44 s do Dremio; a correção
   original se perdeu).
6. Só o catálogo atual aparece quando há mais de um: `schema.tabela` não
   distingue catálogos.
7. Dialeto genérico, id `flight-sql` (o do beta antigo), sem edição na grade,
   plano nem definições. Acesso MCP de leitura depende só da análise do texto.

Falta testar com um Dremio real: os testes usam o GizmoSQL (DuckDB).

### Novas bases (decidido e feito em 2026-12-23)

| Bases | Como | Crates |
| --- | --- | --- |
| CockroachDB, YugabyteDB, TimescaleDB, Supabase, Neon | driver do PostgreSQL | — |
| TiDB, SingleStore | driver do MySQL | — |
| BigQuery, Snowflake, ClickHouse, Trino | HTTP (`http.rs` comum) | `reqwest`; `ring` e `base64` para assinar os JWTs |
| Cassandra, ScyllaDB | CQL nativo | `scylla` |
| SAP HANA | protocolo nativo | `hdbconnect_async` |
| IBM Db2 | JDBC pela JVM, com o jar da IBM escolhido pelo usuário | — |

- **Produto, não dialeto:** uma base compatível é salva como o dialeto de base
  mais a opção `product` (`PRODUCTS` em `omni-core`), que muda porta padrão,
  nome, logotipo e exigência de TLS. O resto do app não precisa conhecê-la.
- **Sem edição na grade nem dump** nos sete dialetos novos
  (`Dialect::edits_rows` e `Dialect::dumps`).
- **MCP de leitura:** `Dialect::enforces_read_only` abre uma sessão própria com
  a opção `readOnly`, e o driver recusa a escrita.
- **Descartados:** Databricks e Redshift ficaram fora da lista; o driver da IBM
  não pode ser distribuído com o app.
- **Limite dos testes:** BigQuery e Snowflake só rodam contra emuladores, que
  não validam credenciais; Supabase é testado pela imagem do Postgres deles, e
  o Neon não tem imagem.

### Firestore (decidido e feito em 2026-12-25)

- **API REST (`reqwest`), somente leitura**, edição Standard. O login do Google
  é o do BigQuery (`google.rs`). O SQL vira `StructuredQuery` em
  `omni-sql/src/firestore.rs`; o que a API não faz é recusado com o motivo.
- **Custo por documento lido:** conectar só lista coleções. Campos vêm de 20
  documentos ao abrir a coleção, ou de graça de um `SELECT *`; a contagem só com
  **Atualizar estatísticas**. Tudo fica no cache e sobrevive ao refresh.
- **Avisos antes de rodar** (`Connection::preflight`): índice ausente, por um
  Explain sem execução, e leitura grande, por um `COUNT` limitado. A checagem
  nunca impede a consulta e pode ser desligada (`costChecks`, `warnReads`).
- **Limite dos testes:** o emulador não exige índices, não os lista e não
  devolve plano; isso só foi testado contra respostas simuladas.

## Testes

- Os testes Node atuais servem de oráculo de comportamento durante o port e
  são apagados junto com cada pacote.
- Integração real por banco no CI continua obrigatória, agora em `cargo test`
  com os mesmos fixtures.
- Vitest do frontend continua; a camada de chamada passa a mockar `invoke`.

## Ganhos

- Instalador sem runtime Node; um processo em vez de três no caso comum.
- Sem porta 41920, token de backend nem bridge MCP.
- Resultados ficam no núcleo; a UI recebe só a janela visível.
- Autocomplete de CTE em processo, sem timeout entre processos.
- Um formato de dados e um toolchain no núcleo.

## Custos e riscos

- Drivers oficiais ainda pré-1.0 (Oracle `oracledb` beta, Microsoft `mssql-rs`
  0.5.x): fixar versões e manter JDBC no JVM como fallback para ambos até
  estabilizarem.
- `polyglot-sql` pode não cobrir todo o escopo de CTE que o Calcite cobre: o
  spike 0.4 decide; senão o tier 2 fica na JVM.
- ~8.650 linhas de testes Node a substituir por testes Rust.
- Compilação mais pesada (daí o `CARGO_TARGET_DIR` compartilhado entre worktrees).
