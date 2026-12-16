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
- Também na primeira execução, o `localStorage` do app antigo é importado:
  abas (acrescentadas às atuais), histórico (com horário e falha/sucesso),
  tema e idioma; toda chave `omni-sql:*` fica ainda guardada como
  `legacy:<chave>` em `settings`, para as etapas que vierem depois (layout,
  ambientes). Windows: LevelDB do WebView2 em
  `%LOCALAPPDATA%\dev.omnisql\EBWebView\Default\Local Storage\leveldb`, lido
  com `rusty-leveldb`; macOS/Linux: arquivos SQLite do WebKit (`ItemTable`).
  A leitura é feita numa cópia temporária, então o original não muda e o app
  antigo pode estar aberto. `OMNI_SQL_LEGACY_LOCAL_STORAGE` aponta outro
  local (testes). Testado só com LevelDB e SQLite gerados nos testes; macOS e
  Linux não foram testados com dados reais.
- Senhas continuam no keyring do SO com o mesmo serviço e slot
  (`dev.omnisql` / `connection:<id>`): nada a migrar (spike 1).

## Edição de linhas

- **Editável?** `omni_sql::analyze_editability` (polyglot-sql, no lugar do
  `QueryEditabilityAnalyzer` do Calcite): só um SELECT simples sobre uma
  tabela, sem JOIN, DISTINCT, GROUP BY, janela, UNION ou subconsulta no FROM.
  O engine confere no catálogo em cache: tabela (não view), chave primária
  conhecida e todas as colunas da chave presentes no resultado. Se não for
  editável, a barra do resultado mostra `read-only: <motivo>`.
- **Na UI:** duplo clique numa célula abre o diálogo da linha (foco na
  coluna clicada); botões `Edit row`, `Insert row` e `Delete row` na barra do
  resultado agem sobre a linha da célula selecionada. Só os campos alterados
  são gravados; cada campo pode virar NULL; na inserção, campo vazio fica
  com o default da coluna. Excluir pede confirmação mostrando a chave.
  O menu de contexto não é usado: com seleção de célula o `gpui-component`
  consome o clique direito antes do menu abrir.
- **Gravação:** `Engine::apply_edit` gera UPDATE/INSERT/DELETE com literais
  do dialeto (`omni_sql::edit`), numa sessão própria (não a da aba), dentro
  de uma transação que só faz commit se exatamente uma linha mudou. No Oracle,
  que faz commit a cada comando, a edição vai num bloco PL/SQL que levanta
  erro (e se desfaz) se `SQL%ROWCOUNT` não for 1. No MySQL o driver passa a
  contar linhas encontradas (`CLIENT_FOUND_ROWS`, como o `mysql2` antigo).
  Cada edição entra no histórico. Depois de gravar, a consulta mostrada roda
  de novo.
- Fora do escopo por ora: MongoDB, JDBC, ODBC e S3 (mensagem de não
  suportado), e edição em lote com uma transação para várias linhas.

## MongoDB

- Driver oficial `mongodb` (`omni-drivers/src/mongo.rs`). O plano previa
  3.8.x; usa 3.11, a versão atual da mesma linha 3.x (mesmo crate, sem
  mudança de API relevante). URI `mongodb://` ou `mongodb+srv://` no campo
  Servidor; usuário e senha só nos campos próprios (URI com credenciais é
  recusada). Se a URI nomeia um banco, só ele é listado (funciona sem
  permissão de `listDatabases`).
- Modo nativo como antes: envelope Extended JSON (`database`, `collection`,
  `operation`, `filter`, `projection`, `sort`, `pipeline`, `document`,
  `update`), nunca JavaScript; `$out`/`$merge` recusados; limite de 60 s no
  servidor; cancelar interrompe o cursor. Cada documento vira uma linha: os
  campos do primeiro nível são colunas, com tipo inferido dos valores
  (`VARCHAR[]`, `NUMERIC` para números mistos, `JSON` para o resto);
  ObjectId em hex, datas em ISO 8601 UTC, Int64 com todos os dígitos,
  subdocumentos e listas como Extended JSON relaxado. Os documentos ficam em
  memória para inferir as colunas; acima de 16 MiB ou 100 mil documentos o
  resultado é mostrado truncado (o app antigo dava erro).
- `/mongo` (e Ctrl+Enter sobre SQL numa aba Mongo) troca o SELECT pelo JSON
  nativo sem executar (`omni_sql::mongo_sql_to_native`), com o mesmo
  subconjunto do app antigo. A tradução percorre o JSON serde da AST do
  `polyglot-sql`, igual ao código TypeScript (o SDK era binding do mesmo
  crate); para manter a ordem das chaves (`$sort`, projeção) o `serde_json`
  do workspace passou a usar a feature `preserve_order`.
- Autocomplete dentro do JSON (chaves do envelope, bancos, coleções,
  operações, campos amostrados, operadores e estágios), porte do
  `mongo-autocomplete.ts`. Explain usa `explain` com `queryPlanner`.
- Pendente: modo SQL (DuckDB + extensão Mongo e o caminho combinado), na
  etapa 6; visão de documentos (árvore) fica para o layout.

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

## Ordem das etapas pendentes

Decidida pelo usuário em 2026-12-16: o layout fica por último, e o teste de
IME/NVDA vem depois dele.

1. **Feito (2026-12-16):** Oracle testado na janela do app (conexão,
   metadados, autocomplete, consulta, erro com linha/coluna, plano,
   cancelamento, edição de linhas). A confirmação de risco não foi repetida
   com Oracle (testada com Postgres).
2. **Feito (2026-12-16):** importação do `localStorage` do app antigo (ver
   "Dados do usuário"). Biblioteca `rusty-leveldb` aprovada pelo usuário em
   2026-12-16.
3. **Feito (2026-12-16):** edição de linhas na grade (ver "Edição de linhas").
4. **Feito (2026-12-16), exceto o modo SQL:** MongoDB (ver "MongoDB"). O
   modo SQL (consulta executada no DuckDB sobre o Mongo) fica para a etapa 6.
5. **Feito (2026-12-16):** ODBC com `odbc-api` 28.2 (`omni-drivers/src/odbc.rs`).
   DSN ou connection string no campo Servidor; usuário e senha viram
   `UID`/`PWD` entre chaves, e senhas são mascaradas nas mensagens. Valores
   lidos como texto UTF-16 (decimais exatos, acentos certos no Windows) e
   guardados no tipo Arrow da coluna; vírgula decimal de drivers que seguem
   as configurações regionais (o "SQL Server" do Windows no processo do app)
   vira ponto. Metadados por `SQLTables`/`SQLColumns`/`SQLPrimaryKeys`;
   explain, índices e definições não são portáveis (como antes). As chamadas
   bloqueiam e rodam no pool de bloqueio do Tokio; cancelar é checado entre
   blocos de linhas, e um comando que não devolve nada é interrompido pelo
   engine ao descartar a sessão. Sem a feature `prompt` do crate (que traria
   o `winit`). Teste ao vivo: no Windows usa o driver "SQL Server" contra o
   SQL Server do fixture; em outros sistemas exige
   `OMNI_SQL_ODBC_CONNECTION` e, sem ela, é pulado com aviso.
6. DuckDB/S3 (`omni-analysis`).
7. JDBC pela JVM via stdio.
8. MCP com `rmcp`.
9. Remoção de Node, Tauri e React.
10. Layout, itens 0 a 3 acima (o item 0 continua sendo um ponto de parada).
11. Testes manuais de IME e NVDA (item 4 acima). Continua sendo o critério
    eliminatório do spike 5: se o GPUI falhar só em acessibilidade/IME, a
    reserva é o egui, e os crates `omni-*` não mudam.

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
$env:OMNI_SQL_LIVE=1; cargo test --workspace --test live --test live_edit
```

`live` exercita cada driver; `live_edit` exercita a edição de linhas pelo
engine (editabilidade, update, insert, delete e a trava de uma linha). Use
`--workspace` mesmo para um teste só: com `-p` o Cargo unifica features de
outro jeito e recompila o `polyglot-sql` (~20 min).

Requer Rust ≥1.100 (fixado em `rust-toolchain.toml`).
