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
                            Oracle, SQLite, ODBC, Flight SQL, MongoDB,
                            BigQuery, Snowflake, Firestore, ClickHouse,
                            Trino, Cassandra, SAP HANA, Db2 (JVM),
                            JDBC (JVM), DuckDB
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

- **Qual tabela?** Antes de um SELECT de uma tabela só, o engine pergunta à
  sessão da aba de que schema ela vem (`source_schema`): `SET search_path`,
  `USE` ou uma tabela temporária mudam o sentido do nome, e a edição roda em
  outra sessão. Sem resposta segura, o resultado fica só para leitura.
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
- Fora do escopo por ora: MongoDB, JDBC, ODBC, DuckDB e S3 (mensagem de não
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
- Modo SQL (botão "SQL mode" na barra de uma aba Mongo): o DuckDB roda SQL
  somente leitura sobre as coleções (`<banco>.<coleção>`) pela extensão
  `mongo` da comunidade, anexada `READ_ONLY`, como no app antigo; o
  resultado vem em Arrow para a grade, com o limite de memória da grade.
  O caminho combinado do app antigo (filtro empurrado para o Mongo por
  `mongoSqlSourcePlan` e só os documentos filtrados no DuckDB) não foi
  portado: `Sources::mongo_source` devolve `None` e a extensão lê a coleção.
  A extensão devolve 0 para Decimal128 dentro de listas: as coleções lidas
  viram views no catálogo em memória `mongo`, e essas listas são lidas como
  VARIANT e convertidas (`create_mongo_views`). A extensão só existe para
  certas versões do DuckDB: conferir antes de subir a versão.
  Visão de documentos (árvore) fica para o layout.

## Análise local (DuckDB e S3)

- `omni-analysis` é o antigo `data_engine.rs` + `linked.rs` + `s3_info.rs`
  do Tauri, com as mesmas regras (orçamentos, cancelamento, SQL só leitura,
  amostras, proveniência, DuckLake, tabelas vinculadas). O que mudou: as
  linhas não chegam mais como NDJSON do Node. A trait `Sources` (no crate)
  entrega Arrow; o engine a implementa abrindo uma conexão própria por
  leitura, numa thread com runtime Tokio de uma thread, e passa os blocos
  por um canal de 2 posições (o DuckDB lento freia a origem; soltar o
  iterador cancela a consulta). `ResultSet::streaming` repassa os blocos em
  vez de guardá-los.
- `local.duckdb` em `<dados>/omni-sql/analysis/` (ou `OMNI_SQL_ANALYSIS_DB`),
  aberto no primeiro uso; o do app antigo (`<dados>/dev.omnisql/analysis/`,
  ou `OMNI_SQL_LEGACY_ANALYSIS_DB`) é copiado uma vez.
- Conexão **Análise local** (DuckDB; criada na abertura se não houver, MCP só
  leitura, a última não sai): os datasets locais (workspace `local-duckdb`) como
  tabelas de `main`, consulta só leitura em Arrow direto para a grade.
  Explorer: "Import file…" (CSV com `;`, tab ou `,` detectado no cabeçalho,
  TSV, Excel, Parquet, JSON) e "Delete dataset…". O Excel (`.xlsx`) é lido pela
  extensão `excel` do DuckDB, baixada no primeiro uso, numa conexão própria em
  memória que grava um Parquet temporário (como o JSON): a conexão do
  `local.duckdb` segue sem acesso a arquivos.
- **Análises** (`omni-store/src/analyses.rs`, telas em `apps/omni-sql/src/analyses.rs`):
  título, observações, consultas salvas e os ids dos datasets, no `omni-sql.db`; um
  dataset pode estar em várias. "Atualizar" importa de novo com outro nome e troca a
  tabela numa transação (`replace_dataset`), que mantém id e nome; as opções de
  leitura do arquivo ficam no registro do dataset, e a consulta de origem só roda de
  novo se for somente leitura. As abas de análise ficam depois das de consulta.
- Conexão **S3**: buckets, região, endpoint opcional (MinIO/compatível),
  chave de acesso no usuário e segredo no keyring; o formato das opções é o
  do app antigo (`buckets`, `region`, `endpoint`, `ducklakeMappings`), então
  conexões importadas funcionam. Tabelas detectadas como no
  `detectS3Tables` (CSV, Parquet, Delta, Iceberg, DuckLake por mapeamento,
  inclusive catálogo numa conexão PostgreSQL salva); a consulta só registra
  as tabelas que cita (`selectReferencedS3Sources`). Datasets de junção
  aparecem em `local`.
- Grade: "To DuckDB" copia o resultado direto do Arrow (um resultado
  truncado pelo limite de memória é lido de novo da conexão, inteiro);
  "Copy for S3 joins" e "Link for S3 joins" rodam a consulta de novo na
  conexão (cópia para a sessão, ou vínculo que busca só as linhas que cada
  consulta S3 usa).
- Desvios: os tipos da origem para as chaves de tabelas vinculadas vêm do
  metadado `db_type` dos campos Arrow (antes, da resposta do backend). As
  prévias em JSON (`query`, `query_page`, `query_s3`…) continuam no crate,
  usadas por testes e pelo explain; a grade usa os caminhos Arrow. Os
  mapeamentos DuckLake se editam no diálogo da conexão S3 ("DuckLake
  catalogs": prefixo, catálogo PostgreSQL por conexão salva, SQLite ou DuckDB
  local ou em `s3://`); "Configure catalog" no aviso do explorer abre o
  diálogo com um catálogo já preenchido com a raiz sugerida do lake (dois
  níveis acima de `<schema>/<tabela>`). O JSON e o Parquet do DuckDB vêm de extensões baixadas
  no primeiro uso, como no app antigo.

## JDBC (JVM)

- `services/jvm-sidecar` ficou só com JDBC: `Main.kt` lê pedidos JSON, um
  por linha, no stdin e responde no stdout (`{"id", "ok", …}`, ou
  `{"ok": false, "causeTag", "message", "sqlState"}`). Operações: `connect`,
  `ping`, `execute`, `fetch`, `cancel`, `close`, `schemas`, `introspect`.
  Saíram Calcite (escopo de CTE e editabilidade, já no `polyglot-sql`), o
  servidor HTTP, o token e o CORS. O que um driver imprime no `System.out`
  vai para o stderr, para não corromper o protocolo. Fim do stdin fecha as
  conexões e encerra a JVM. Cerca de 580 linhas de Kotlin (o plano estimava
  ~400; ficaram a introspecção do OpenEdge e a leitura por páginas).
- `omni-drivers/src/jdbc.rs`: uma JVM para todas as conexões JDBC, iniciada
  no primeiro uso (`java -jar omni-sql-sidecar.jar`) e de novo se parar. Os
  pedidos levam `id` e rodam em paralelo na JVM, então o cancelamento chega
  ao comando em execução. O resultado vem em páginas de 1.000 linhas que o
  app pede uma de cada vez (a JVM não lê à frente da grade); ao encher o
  limite da grade, o cursor é fechado.
- Java: o runtime empacotado com o app (`runtime/jre`), `OMNI_SQL_JAVA_HOME`,
  `JAVA_HOME`, as pastas comuns de instalação e o `PATH`, exigindo Java 21+
  como antes. O jar: `OMNI_SQL_JDBC_JAR`, ao lado do executável, ou o build
  do Gradle num checkout.
- Valores como antes (decimais e inteiros grandes como texto exato, bytes em
  base64); o tipo do resultado leva precisão e escala (`DECIMAL(20,2)`), e
  então a cópia para o DuckDB mantém decimais. Metadados por
  `DatabaseMetaData` (com o caminho do OpenEdge). Explain, índices e
  definições não são portáveis, como antes.
- Diálogo: URL JDBC, `.jar` do driver (com seletor de arquivo) e classe do
  driver, nas mesmas opções do app antigo (`jarPath`, `driverClassName`).
- Desvios: a tabela de mapeamento do plano dizia "`reqwest` para o sidecar";
  vale a decisão desta arquitetura (stdio, sem porta). O "fallback JDBC" do
  Oracle continua possível pela conexão JDBC genérica com o jar da Oracle,
  sem caminho dedicado.

## MCP

- `crates/omni-mcp` (`rmcp` 3.15, `schemars`, `axum`, como no spike 3): o
  servidor fica dentro do app e as ferramentas chamam o `Engine` direto. O
  que só a janela sabe (aba ativa, aprovação, proposta de edição) passa pelo
  trait `Host`, que o app implementa com um canal para a thread da UI. Sem
  porta 41920, sem `mcp-bridge.ts` e sem `BackendMcpClient`.
- As 9 ferramentas do servidor antigo, com os mesmos nomes, anotações,
  output schema (`Json<T>`), limites (SQL 32 KiB, justificativa 8 KiB,
  resultado 256 KiB, 100 linhas por padrão e no máximo 1.000, aprovação em
  até 120 s) e erros (`isError` com `{"code","message"}`). As instruções e
  as skills (5 com `local-analysis`, agora `crates/omni-mcp/skills/*/SKILL.md`, embutidas no
  binário e gravadas em `<dados>/omni-sql/mcp-skills` ao abrir o app).
- Acesso por conexão, como antes: `mcpAccess` (off/read/write) e
  `mcpApproval` (ask/autoRead/auto), agora no diálogo de conexão. Off some
  da lista e recusa tudo; Read exige SQL somente leitura antes do diálogo e
  executa em transação `READ ONLY` com `ROLLBACK`, aberta pelo driver numa
  sessão com `readOnly` (PostgreSQL, MySQL, MariaDB), ou com o arquivo aberto só para leitura (SQLite); nos outros
  bancos vale só a verificação do texto, como antes (o SQL Server não tem
  transação só de leitura, e o driver Oracle confirma cada comando, como o
  adaptador antigo). SQL destrutivo sempre
  pede aprovação. Na aprovação o usuário pode trocar a conexão (avisos de
  produção, de outra conexão e de comando destrutivo); o acesso da conexão
  escolhida é conferido de novo. Execuções do MCP usam uma sessão própria
  (`__omni_mcp__`) e entram no histórico.
- Transportes:
  - **Local (sempre ligado):** named pipe no Windows, socket Unix nos
    outros, com nome e token novos a cada execução, gravados em
    `<dados>/omni-sql/mcp-endpoint.json` (só o usuário lê; apagado ao sair).
    O cliente MCP configura `omni-sql` com o argumento `mcp`; esse processo
    só repassa stdin/stdout para o app, então a configuração sobrevive a
    reinícios e a senha nunca vai para o arquivo do cliente.
  - **Streamable HTTP (opcional, pelo painel MCP):** `127.0.0.1`, `/mcp`,
    Bearer com 16+ caracteres sem espaço (não fica salvo), sem sessão,
    resposta JSON, corpo até 64 KiB, até 16 pedidos simultâneos, Host
    restrito a loopback (proteção contra DNS rebinding).
- `importFile` e `importQueryResult` copiam arquivos e consultas para a Análise
  local. Sempre pedem aprovação; o caminho é resolvido antes de mostrar e
  caminhos de rede são recusados sem abrir (abrir um UNC envia a credencial do
  Windows). A consulta roda com `readOnly` no driver, quando ele impõe leitura.
- `listAnalyses`, `getAnalysis`, `saveAnalysis` e `saveAnalysisQuery`: histórico de
  análises para o agente. Salvar não pede aprovação porque não executa nem
  substitui nada; consultas de conexões com acesso Off não são devolvidas.
- Painel MCP (botão "MCP" na barra de abas): estado do endpoint local,
  configuração do cliente para copiar, iniciar/parar HTTP e as últimas
  chamadas (ferramenta, conexão, resultado, se foi automática; nunca as
  linhas devolvidas).
- Testes: `omni-mcp/src/tests.rs` passa por pipe e token reais com o
  cliente do `rmcp` (ferramentas, schemas, skills, acesso Off/Read/Write,
  aprovação recusada, troca de conexão, proposta, token errado) e pelo HTTP
  (401 sem token ou com token errado, 200 com ele, Host estranho recusado).
  O caminho somente leitura roda ao vivo nos quatro bancos do fixture
  (`omni-engine/tests/live_edit.rs`): PostgreSQL e MySQL recusam a escrita;
  SQL Server e Oracle só limitam a leitura.
- Desvios: o plano citava "binário `omni-sql-mcp`" e "aprovação por
  Channel" (Tauri); ficou o subcomando `omni-sql mcp` e um canal para o
  GPUI, como diz esta arquitetura. O token HTTP não vem mais de
  `OMNI_SQL_MCP_HTTP_TOKEN`: é digitado no painel. Origens extras
  (túneis) existem na API, mas não no painel. No SQLite, colunas sem tipo
  declarado (`count(*)`, expressões) ganham o tipo dos valores das primeiras
  1000 linhas, como no app antigo (item 1 de "Lacunas de paridade").
- Correção encontrada no teste da janela (vale também para a etapa 6): num
  bucket com duas tabelas do mesmo nome (`delta/orders` e `iceberg/orders`),
  toda consulta que carregava as duas falhava (`View with name "orders"
  already exists`), também no app antigo. Agora cada nome repetido ganha o
  formato (`orders_delta`, `orders_iceberg`); nomes únicos não mudam.
## Layout (etapa pendente)

A linha "layout em dock" acima ainda não está feita: o app usa divisões fixas
(barra lateral de 280 px, editor/resultados na vertical). A etapa de layout é:

0. **Avaliar o design do app antigo** (React/Fluent): o que funciona, o que
   não funciona e propostas concretas, com capturas de tela. **Ponto de
   parada:** nada desta etapa (dock incluído) é implementado antes da
   confirmação explícita do usuário sobre o design avaliado.
   **Feito (2026-12-16):** avaliação em [LAYOUT_0.md](LAYOUT_0.md).
   **Decidido (2026-12-16):** a base é a tela do app antigo, com seis
   mudanças (selo de ambiente, subtítulo das abas, aba Plan, atalhos da grade
   em tooltip, contagem de linhas uma vez só, minimapa) e ícone de buraco
   negro em disco de acreção; detalhes em LAYOUT_0.md, "Decisões".
   **Implementado (2026-12-16):** LAYOUT_0.md, "Implementação" (o que
   faltou está no item 1 abaixo).
1. Paridade que faltou na lista de lacunas (conferido no código antigo,
   `f7525bd~1`, `Toolbar.tsx`, `ResultsGrid.tsx`, `Editor.tsx`), feita junto
   com o dock e a posição da janela (decidido pelo usuário em 2026-12-16):
   - `Row limit` na toolbar (10, 100, 500, 1000, 5000, 10000);
   - salvar a aba num arquivo `.sql` e "Open saved tab";
   - grade: filtro, `Columns` (mostrar/ocultar colunas), paginação (100 por
     página) e edições pendentes salvas juntas ("Pending changes");
   - marcas de erro e aviso na borda direita do editor, junto do minimapa,
     como no Monaco;
   - dock do `gpui-kit` com painéis explorer, editor e resultados, que podem
     ser movidos e redimensionados;
   - layout do dock e posição/tamanho da janela salvos no `omni-sql.db` (hoje
     a janela pode abrir parcialmente fora da tela).
   **Feito (2026-12-16):** limite por aba (`tabs.query_limit`, o motor para
   em `run_limited`); salvar com `Ctrl+S` e "Open saved tab…" (`file_path`,
   `saved_sql`, `●` na aba alterada); grade com filtro, `Columns`, páginas
   de 100 e alterações pendentes (duplo clique na célula, "Apply n" grava
   tudo numa transação com `Engine::apply_edits`, que desfaz tudo se uma
   linha falhar); marcas na borda direita do minimapa; dock em `dock.rs`
   (Explorer à esquerda, Editor sobre Results, com títulos para arrastar;
   "Reset layout" no menu ☰), salvo em `layout.dock`, e a janela em
   `layout.window`, ajustada à tela visível ao abrir.
2. Revisão visual comparando com o app antigo (toolbar, barra de status,
   grade, diálogos), com capturas de tela.
   **Revisão feita (2026-12-20):** [LAYOUT_2.md](LAYOUT_2.md), v0.28.0 e
   nativo lado a lado em 12 telas; 5 defeitos, 6 itens de paridade e 6 de
   acabamento. **Ponto de parada:** nada implementado antes da escolha do
   usuário, item a item.

Os testes manuais de IME e NVDA não serão feitos (decidido pelo usuário em
2026-12-16). O tema de um banco novo continua claro (idem).

## Remoção do app antigo

Saíram `apps/desktop` (Tauri + React), `packages/*` (backend Node, adaptadores,
servidor MCP em Node, protocolo), as configurações de TypeScript/ESLint/Sonar,
os scripts de cobertura, recursos e release, os testes de integração em
TypeScript de `docker/test-dbs` e `docker/odbc-test`, e os workflows de
release, preflight e winget. Ficam: `apps/docs` e `website` (o site de
documentação é a única parte em Node; `package.json` e `pnpm-workspace.yaml`
agora só servem a ele), `services/jvm-sidecar` (só JDBC), `spikes` e os
manifestos antigos em `distribution/winget`.

- **CI** (`.github/workflows/ci.yml`): clippy `-D warnings` e testes do
  workspace no Windows; testes dos crates de núcleo no Linux; testes e jar do
  Kotlin; no `main`, `scripts/integration-native.sh` sobe as fixtures, roda os
  testes live (`OMNI_SQL_LIVE=1`) e grava evidência em `artifacts/integration`.
- **Hooks:** pre-commit só `git diff --cached --check`; pre-push roda clippy e
  `cargo test --workspace` em branches e mantém a exigência de notas para tags
  `v*`.
- Documentação reescrita para o app nativo: `CLAUDE.md`, `ARCHITECTURE.md`,
  `BUILDING.md`, `DEVELOPMENT.md`, `MCP.md`, `TESTING.md`,
  `TROUBLESHOOTING.md`, os READMEs de `docker/test-dbs` e da JVM.

Desvios e pendências:

- **Feito (2026-12-19), só Windows:** empacotamento e release do app nativo
  (instalador, updater, WinGet, JRE + jar embutidos), que eram do Tauri; ver o
  item 23 e `docs/BUILDING.md`.
- **Feito (2026-12-19):** `pnpm-lock.yaml` regenerado sem os pacotes
  removidos; `pnpm install --frozen-lockfile --filter @omni-sql/docs` e o
  build do site (35 páginas) passam.
- **Feito (2026-12-19):** gate de cobertura para Rust com `cargo-llvm-cov`
  (item 24); o SonarCloud não voltou.
- **Feito (2026-12-19):** o CI de integração instala o `msodbcsql18` e define
  `OMNI_SQL_ODBC_CONNECTION` (item 22). Fora dele, no Linux, o teste ODBC
  continua pulando com aviso sem a variável. Os workflows novos ainda não
  rodaram no GitHub.
- O README e as páginas de usuário descrevem o app nativo desde 2026-12-21
  (passo 3 de "Até o primeiro release nativo").
## Lacunas de paridade com o app antigo (conferência de 2026-12-16)

A lista de etapas acima veio do mapeamento de pacotes do `RUST_MIGRATION.md`,
não das funções que o usuário via. Comparando com os métodos do backend antigo
(`protocol.ts`) e os componentes React (último estado em `f7525bd~1`), faltam
os itens abaixo. Decidido pelo usuário em 2026-12-16: os itens 1 a 18 entram
antes do layout (etapa 9a); os itens 19 a 25 ficam para o fim (etapa 12).
O layout (P1–P9 em [LAYOUT_0.md](LAYOUT_0.md)) deve reservar lugar para o que
os itens 3 a 18 criarem.

Drivers (igualar ao app antigo):

1. **Feito (2026-12-16):** SQLite: colunas sem tipo declarado (`count(*)`, expressões) ganham o tipo
   dos valores das primeiras linhas, como o antigo.
2. **Feito (2026-12-16):** Oracle: cancelar interrompe a consulta no servidor,
   como o `break()` do `node-oracledb`. O `oracledb` 26.0.0-beta.6 não expõe
   isso; cópia alterada em `vendor/oracledb` (`[patch.crates-io]`, ver
   `OMNI_PATCH.md`), aprovada pelo usuário. A interrupção vai na própria
   conexão; a sessão continua. Chamadas que não a checam (`dbms_session.sleep`)
   e TLS caem, após 2 s, no caminho anterior (`ALTER SYSTEM CANCEL SQL` e
   sessão abandonada).

Funções:

3. Painel de histórico de consultas (os dados já estão no `omni-sql.db`). **Feito (2026-12-16):** botão History na barra da aba; busca, copiar, abrir em nova aba, limpar.
4. Variáveis de SQL (diálogo e substituição antes de executar). **Feito (2026-12-16):** `:nome` fora de strings, comentários e `::`; valores como literal de texto (não em MongoDB).
5. Biblioteca de comandos SQL. **Feito (2026-12-16):** menu More → Command library; mesmos 17 comandos, busca e categoria, insere no cursor.
6. Dump de esquema e dados (`export.dump`). **Feito (2026-12-16):** `Engine::dump` em conexão própria, arquivo `.part` renomeado ao final, limite de linhas; menu do explorer (tabela e esquema). **Desde 2026-12-22** o arquivo roda de cima a baixo num banco vazio: tabelas referenciadas primeiro, linhas, índices e comentários, depois as chaves estrangeiras e, no dump do esquema, as views (`Connection::dump_table`; testes em `live_dump.rs`). Funções e procedures não entram.
    **Fechar o app (2026-12-22):** com alterações pendentes na grade ou algo em andamento, a janela pergunta; ao fechar, cancela no servidor o que roda e espera até 3 s (`Engine::shutdown`). As abas são gravadas por diferença (`Store::update_tabs`), para duas cópias do app não apagarem as abas uma da outra. O Explain aceita uma instrução só e usa consulta preparada no PostgreSQL e no MySQL: na consulta simples o servidor executaria o que vem depois.
7. Transpilar SQL entre dialetos (`polyglot-sql`). **Feito (2026-12-16):** junto com o item 8, como no app antigo (`omni_sql::diagnostics`).
8. Diagnósticos no editor (`query.diagnose`). **Feito (2026-12-16):** funções de outro dialeto sublinhadas ao digitar; erro de sintaxe do banco oferece conversão; Ctrl+. mostra original e resultado antes de substituir.
9. Opções de CSV na importação. **Feito (2026-12-16):** delimitador (vírgula, ponto e vírgula, tab, outro) com prévia na importação; o mesmo diálogo na exportação da grade.
10. Importar conexões de arquivo. **Feito (2026-12-16):** menu "…" do explorer: importar (arquivo do omni-sql ou `data-sources.json` do DBeaver, duplicados desmarcados, pastas viram grupos) e exportar (sem senhas). Usuários e senhas do `credentials-config.json` do DBeaver (AES-128-CBC, crates `aes` e `cbc`, aprovadas em 2026-12-16) vão direto para o keyring.
11. Informações de tabela S3. **Feito (2026-12-16):** menu da tabela S3 → Table info… (formato, local, partições, arquivos, tamanho, linhas, versão, snapshots, colunas, notas).
12. Diálogo de processos em segundo plano. **Feito (2026-12-16):** menu "…" da barra de abas; mostra o JVM do JDBC (PID, parar com confirmação) e o próprio app; atualiza a cada 2 s. Não há mais backend Node para listar.
13. Diálogo de limite de memória do DuckDB. **Feito (2026-12-16):** botão na barra de status em conexões DuckDB, S3 e MongoDB; 256 MB a 32 GB; salvo em `omni-sql.db` e aplicado ao abrir o motor.
14. Navegar pela chave estrangeira a partir da grade (`relation.lookup`). **Feito (2026-12-16):** em resultado editável, células de coluna com FK de uma coluna ganham um link; abre a linha relacionada (até 2, avisa se não for única) e "Open as query".
15. Diálogo de criar tabela (`CREATE TABLE` por dialeto). **Feito (2026-12-16):** menu do schema "Create table…"; colunas com tipo e default sugeridos por dialeto, PK, NULL; mostra o SQL e abre numa aba.
16. Diálogo de estrutura da tabela (colunas e índices, gera o SQL). **Feito (2026-12-16):** menu da tabela "Structure…": abas Columns (com descrição, FK e uma linha de exemplo), Indexes e DDL; "Edit…" gera ALTER TABLE ou os comandos de índice por dialeto e abre numa aba.
17. Configurações: formatação (caixa, indentação), densidade, notificações,
    versões beta, tabelas vinculadas, comentários de coluna. **Feito (2026-12-16), em parte:** "…" → "Settings…": caixa de palavras-chave, funções, tipos e identificadores e indentação (2, 4 ou tab, aplicados sobre a saída do polyglot com o lexer; o estilo "tabular" do sql-formatter não existe), densidade da grade, comentário da coluna sob o cursor na barra de status, tabelas vinculadas (esconde "Link for S3 joins…" quando desligado). Lê os valores do app anterior. Notificações do sistema (`notify-rust`, aprovada em 2026-12-16): com a janela em segundo plano, avisa e pisca a barra de tarefas quando uma consulta de 10 s ou mais termina ou um cliente MCP pede aprovação. Versões beta **feitas (2026-12-19)** com o item 23: "Receive beta versions" (lê o `updateChannel` do app anterior) faz o app ler também `beta-channel/latest.json`; a oferta mais nova vence.
18. Ambientes com cor por ambiente. **Feito (2026-12-16):** development, staging e production (ids fixos) e ambientes próprios, 9 cores; diálogo "Manage environments…" no seletor da conexão (renomear, cor, ordem, remover com contagem de conexões); ponto colorido no explorer, selo e fundo na barra de status. Lê a lista do app anterior; valor antigo em texto livre casa pelo nome.

Para o fim:

19. Idiomas (o antigo tinha inglês, português e chinês simplificado).
    **Feito (2026-12-19):** módulo próprio `i18n.rs` (sem biblioteca de
    tradução): o texto em inglês é a chave (`t`, `tr!`, `n`/`t_dyn`), as
    traduções ficam em `locales/pt-BR.json` e `zh-CN.json`, embutidas no
    executável, e um teste confere que todo texto do código tem as duas e com
    os mesmos `{valores}`. 213 dos ~630 textos vieram do dicionário do app
    antigo. Settings → General → Language; o primeiro idioma vem do valor
    salvo, do `omni-sql:language` do app antigo, de inglês para quem veio do
    app antigo sem escolha, ou do idioma do sistema (`sys-locale`, aprovado
    em 2026-12-19). Os componentes do gpui-kit seguem pelo
    `set_locale`. Ficam em inglês os erros do engine e dos drivers e o que
    vai para clientes MCP; dicas de campos criadas na abertura mudam só ao
    reiniciar.
20. Binário MCP só de introspecção, sem a interface, e Dockerfile para o
    Glama (o antigo tinha `--standalone`). **Feito (2026-12-19):** binário
    `omni-sql-mcp --standalone` em `crates/omni-mcp` (sem GPUI), com as mesmas
    ferramentas e instruções do servidor do app (o mesmo `tool_router`) e toda
    chamada respondendo `unavailable`; `crates/omni-mcp/Dockerfile` (Debian,
    DuckDB pré-compilado). Ver `docs/MCP.md`, "Standalone mode". O Glama
    usa passos de build próprios, registrados nessa mesma seção.
21. Quando a versão sair: aviso no app explicando que o cliente MCP precisa
    ser reconfigurado para `omni-sql mcp`. **Feito (2026-12-19):** na primeira
    abertura depois de importar os dados do app anterior, um diálogo mostra a
    entrada `mcpServers` com o caminho deste executável e abre o painel do
    servidor MCP; aparece uma vez (`notice.mcpReconfigure`).
22. ODBC no CI do Linux (driver ODBC do SQLite e `OMNI_SQL_ODBC_CONNECTION`).
    **Feito (2026-12-19):** com o `msodbcsql18` da Microsoft em vez do driver
    do SQLite (decidido pelo usuário): o mesmo teste do Windows, contra o SQL
    Server da fixture, no job de integração do `main`. Rodar no Linux revelou
    um bug: fora do Windows o `odbc-api` usava as funções "estreitas", e o
    driver convertia o SQL pela locale "C" do processo (`três` chegava como
    `trÃªs`). Com a feature `wide` (UTF-16, como no Windows) o teste passa
    no Linux (msodbcsql18 num contêiner Debian 12) e continua passando no
    Windows.
23. Empacotamento, release e atualização automática (`update.check`), com o
    aviso de nova versão na barra de status como no app antigo (decidido pelo
    usuário em 2026-12-16: fica para o fim). **Feito (2026-12-19), só Windows
    (decidido pelo usuário):** instalador NSIS por usuário
    (`distribution/windows/omni-sql.nsi`) que substitui o app Tauri no mesmo
    lugar (mesma pasta, chave de desinstalação e atalho; remove `resources`),
    zip portátil, JRE Temurin 21 embutido (`jre.json`, com SHA-256),
    `scripts/package-windows.ps1`. Atualizador em `update.rs`: mesmo
    `latest.json`, mesma chave minisign e mesmos flags (`/P /UPDATE /R`) do
    app anterior, então a v0.28 atualiza sozinha para o app nativo; botão na
    barra de status com progresso e erro; cópia portátil abre a página da
    release. Bibliotecas aprovadas: `reqwest` (native-tls, como os drivers) e
    `minisign-verify`; o CLI do Tauri só no workflow, para assinar.
    `.github/workflows/release.yml`, separado do CI: gate de CI no `main`
    (estável), teste do instalador por cima da v0.28.0, assinatura conferida
    com a chave do app, release, canal beta e WinGet. Rodou no GitHub no PR
    #84 (2026-12-20, execuções 50559773665 e 50568849336): validação da
    versão e build/teste do instalador passaram; gate do `main`, publicação e
    WinGet ficam de fora em PR (não assina nem publica). Falta o primeiro
    release de verdade, que depende de `develop` estar no `main`.
24. SonarQube (ou outro gate de qualidade/cobertura para Rust).
    **Feito (2026-12-19):** `cargo-llvm-cov` no job Linux do CI (decidido
    pelo usuário), mínimo de 65% de linhas nos crates de núcleo (68% medido),
    relatório lcov como artifact. Ver `docs/TESTING.md`, "Coverage".
25. Testes que não rodaram: MariaDB live; autenticação integrada do Windows
    no SQL Server; keyring no macOS; lacunas de acessibilidade do spike 5
    (nome acessível da janela e do editor, `GridPattern` da grade).
    **Feito em parte (2026-12-19):** MariaDB ao vivo (`live.rs` e
    `live_edit.rs`, fixture na porta 3307, passou contra o MariaDB 11.4);
    keyring real em `omni-store/tests/os_keyring.rs` (opt-in
    `OMNI_SQL_OS_KEYRING=1`), no CI do Windows.
    **Autenticação integrada do Windows: fora (decidido pelo usuário em
    2026-12-20).** O app antigo não tinha; o que ele tinha para SQL Server
    está no nativo: "Encrypt" (padrão ligado), "Trust server certificate"
    (certificado autoassinado), `serverName` (nome no certificado, nas
    opções), e a dica no erro de certificado. O nativo ainda aceita
    `host\instância`. A integrada existe no driver (usuário e senha vazios ou
    `integratedSecurity`), mas sem teste ao vivo.
    **Acessibilidade (2026-12-20), medida com `spikes/gpui/uia-dump.ps1`
    no app rodando:** a janela já se chama "omni-sql" (título do
    `TitlebarOptions`); o editor agora tem nome ("SQL editor, Query 1",
    traduzido); a grade se chama "Query results, N rows, M columns", com o
    total de linhas carregadas (o `DataTable` só expõe a contagem da página).
    Achado no caminho: o botão Executar era um `div` sem papel e não aparecia
    para leitores de tela; agora é `Role::Button` com nome e responde ao
    Invoke (testado: a consulta roda pela UI Automation). **`GridPattern`
    não tem solução no app:** o `accesskit_windows` (0.34, usado pelo GPUI
    0.3, e a 0.35.3 mais recente no registro) não implementa
    `IGridProvider`; a grade aparece como `DataGrid` só com
    `SelectionPattern`. Depende do AccessKit.
    **Keyring no macOS (2026-12-20):** o job travou mais de 1h30 no PR #84
    e saiu do CI. Causa provável: o item gravado pelo `security` pertence ao
    `security`, e o binário de teste, ao lê-lo, abre o diálogo de acesso do
    Keychain, que ninguém responde no runner. O teste agora grava com `-T`
    (o binário de teste como app confiável, como o "Sempre permitir" de quem
    vem do app antigo) e cada chamada ao keyring falha após 60 s em vez de
    travar; o job voltou com `timeout-minutes: 25` (5 nos testes) e o build
    numa etapa separada. Primeira execução no PR #85: gravar, ler e apagar
    passou no macOS; ler o item do `security` ainda esperava o diálogo mesmo
    com `-T`, porque desde o macOS 10.12 o item também tem uma lista de
    partições (`apple-tool:` só). O teste agora acrescenta o `cdhash` do
    binário com `set-generic-password-partition-list`, usando a senha do
    keychain temporário (`OMNI_SQL_KEYCHAIN_PASSWORD`, só no CI). **Passou no
    PR #85 (2026-12-20, execução 50636640017): os dois testes.**
    **App no macOS (2026-12-25):** pacote `.dmg` por processador, pedido pelo
    usuário para a beta.16 (`scripts/package-macos.sh`, testado pelo
    `scripts/test-macos-app.sh` no `release.yml`). Assinatura ad hoc, sem
    certificado da Apple nem notarização; a atualização abre a página da
    versão. unixODBC compilado do fonte e a biblioteca oficial do DuckDB vão
    dentro do app.
    **App no Linux (2026-12-31):** pacote `.deb` x64, pedido pelo usuário para
    a 1.0.0 (`scripts/package-linux.sh`, testado pelo
    `scripts/test-linux-package.sh` no `release.yml` em Ubuntu 22.04 e 24.04 e
    Debian 12, em X11 e Wayland). Compilado no Ubuntu 22.04 por causa da glibc;
    a atualização abre a página da versão.
## Ordem das etapas pendentes

Decidida pelo usuário em 2026-12-16: o layout fica por último; o teste de
IME/NVDA não será feito.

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
6. **Feito (2026-12-16):** DuckDB/S3 (ver "Análise local"), com o modo SQL do
   MongoDB. Testes ao vivo: `omni-engine/tests/live_analysis.rs`.
7. **Feito (2026-12-16):** JDBC pela JVM via stdio (ver "JDBC"). Testes do
   Kotlin (12) num contêiner `eclipse-temurin:21-jdk`; teste ao vivo `jdbc` em
   `omni-drivers/tests/live.rs` contra o H2 do fixture, com o Temurin 21.
8. **Feito (2026-12-16):** MCP com `rmcp` 3.15 dentro do app (ver "MCP").
9. **Feito (2026-12-16):** remoção de Node, Tauri e React (ver "Remoção do
   app antigo").
9a. Paridade com o app antigo, itens 1 a 18 de "Lacunas de paridade".
10. Layout, itens 0 a 2 acima (o item 0 continua sendo um ponto de parada).
11. ~~Testes manuais de IME e NVDA~~: não serão feitos (decidido pelo usuário
    em 2026-12-16).
12. Itens 19 a 25 de "Lacunas de paridade".

### Até o primeiro release nativo (decidido pelo usuário em 2026-12-20)

A branch `rust-version` passou a se chamar `develop` em 2026-12-24. O `main` está
na v0.28.0 (app Tauri); a `develop` contém o `main` inteiro
(66 commits à frente, nenhum atrás). Ordem:

1. **Feito (2026-12-20):** keyring do macOS verde no CI (item 25).
2. **Feito (2026-12-20):** layout, item 2: revisão visual contra o app
   antigo ([LAYOUT_2.md](LAYOUT_2.md), PR #86).
3. **Feito (2026-12-21):** README, páginas de usuário (instalação,
   atalhos, editor, primeiros passos) e o site descrevendo o app nativo, só
   Windows. Antes do merge: o `pages.yml` publica o site a cada push no
   `main` que toque `docs/`.
4. **Beta primeiro:** versão do workspace `0.30.0-beta.1`, tag
   `v0.30.0-beta.1` na `develop`. Desde 2026-12-24 um beta exige o CI verde na
   `develop` e a integração publicada para o commit ([TESTING.md](TESTING.md)).
   Vai só para quem marcou "Receive beta versions"; serve para ver uma v0.28
   instalada se atualizar sozinha para o app nativo. A versão é 0.30, não
   0.29 (decidido pelo usuário em 2026-12-21): a tag `v0.29.0-beta.1` já
   existia, publicada a partir do PR #80 (Arrow Flight SQL por um addon
   napi-rs no app Tauri), e tags publicadas não se reescrevem. O beta do
   Flight foi abandonado e o PR #80 fechado. O Flight SQL voltou ao app
   nativo em 2026-12-23, como driver (ver RUST_MIGRATION.md).
5. Versão `1.0.0` e `docs/releases/v1.0.0.md` (link de comparação
   `v0.28.0...v1.0.0`). Decidido pelo usuário em 2026-12-31: a versão estável sai
   como 1.0.0, e não 0.30.0, e as seguintes são 1.x.x.
6. PR `develop` → `main` com **merge commit** (não squash, para manter
   o histórico). Esperar o CI do `main` (integração com bancos reais) verde.
7. Tag `v1.0.0` no merge commit, no mesmo dia do merge (entre os dois, o
   site já descreve o app nativo e o download ainda é o Tauri).
8. Depois: Glama no novo Dockerfile (item 20) e conferir a atualização
   automática a partir da v0.28.

`GridPattern` (item 25) fica como lacuna do AccessKit, fora desta lista.

## Executar

```powershell
$env:CARGO_BUILD_JOBS=2; cargo run
```

`cargo run` na raiz roda o app (`default-members`); pelo nome do pacote,
`cargo run -p omni-sql-app`. `OMNI_SQL_LOG` ajusta o log do console (filtro do
`tracing-subscriber`, ex.: `omni_engine=debug`).

O app também grava `logs/omni-sql.log` ao lado do `omni-sql.db`
(`apps/omni-sql/src/logs.rs`): início, fim, avisos dos nossos crates e o local de
um pânico, em até dois arquivos de 1 MB. Um `tracing::info!`/`warn!` novo vai para
esse arquivo: não coloque nele SQL, dados nem senhas.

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
