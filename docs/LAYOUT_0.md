# Layout 0: avaliação do design antigo e propostas

Etapa 10, item 0 do plano ([NATIVE_ARCHITECTURE.md](NATIVE_ARCHITECTURE.md),
"Layout"). Base: capturas do app antigo (React/Fluent, em `website/assets`) e
do app nativo atual (2026-12-16, perfil de teste, fixture Oracle).

**Decidido em 2026-12-16** (seção [Decisões](#decisões-2026-12-16)): a base é
a tela do app antigo, com seis mudanças pontuais; as propostas P1–P9 abaixo
ficam só como registro da avaliação. Implementado em 2026-12-16 (seção
[Implementação](#implementação-2026-12-16)).

## O que comparar

| App antigo (Tauri/React) | App nativo hoje (GPUI) |
| --- | --- |
| ![Resultado no app antigo](../website/assets/features/query-results.png) | ![App nativo, tema escuro](images/layout/native-dark.png) |
| ![Proposta do MCP e explorer no app antigo](../website/assets/features/mcp-review.png) | ![App nativo, tema claro](images/layout/native-light.png) |

(A marca "Ativar o Windows" no canto da captura nativa é do Windows, não do app.)

## App antigo: o que funcionava

1. **Conexão sempre visível com ambiente:** cabeçalho com
   `Sales (PostgreSQL) · omni_demo · Development · Connected`; o selo de
   ambiente avisava onde se estava.
2. **Aba com contexto:** título e subtítulo (`SQL 1 / PostgreSQL · Sales`).
3. **Explorer rico:** tabelas abrem colunas com PK/FK e tipo alinhado à
   direita, e índices; ações por tabela no hover; "synced 6m ago" e busca com
   `Ctrl+P`.
4. **Grade:** ícone de tipo no cabeçalho (`abc`, `123`), lápis em colunas
   editáveis, "Pending changes", resultados em abas Data / Messages / Plan.
5. **Run como ação primária** (cor de destaque), limite de linhas visível.
6. **Barra de status útil:** linhas · colunas · tempo, `Ln/Col`, MCP com ponto
   de estado.
7. **Revisão do MCP** lado a lado (original × proposto), resumo "8 removidas ·
   4 adicionadas" e o aviso "nada roda até Apply".

## App antigo: o que não funcionava

1. **Informação repetida três vezes:** conexão e estado no cabeçalho, de novo na
   toolbar ("DuckDB") e de novo na barra de status.
2. **Cabeçalho de marca** ("omni-sql / One IDE for every database") gastava
   ~50 px verticais em toda tela.
3. **Toolbar lotada e mista:** Run, Explain, limite, Open saved tab, Save Tab,
   conexão, Import file e cinco ícones sem rótulo à direita (configurações,
   painéis, histórico, menu) que ninguém sabe o que fazem.
4. **Barra da grade pesada:** cinco botões grandes (Columns, Apply, Analyze
   locally, Export, Export full CSV) disputando com o filtro.
5. **Truncamento:** subtítulos de aba (`Sales (Postgı`), nomes de índice
   (`idx_orders_c...`), sem tooltip consistente.
6. **Contraste baixo** em textos secundários ("Row limit", "synced 6m ago",
   tipos no explorer).
7. **Diff do MCP com blocos inteiros vermelho/verde**, que escondem o que mudou.

## App nativo hoje: diagnóstico

Bom: uma linha de toolbar, carrega rápido, tema escuro coerente na área do app,
`NULL` em itálico, motivo de "somente leitura" visível, chip de conexão por aba.

Problemas encontrados:

1. **Barra de título do Windows branca no tema escuro** (não segue o tema).
2. **Abas sem contexto e com nomes repetidos** ("Plan", "Plan"); Explain abre
   uma aba nova em vez de mostrar o plano nos resultados.
3. **Sem ambiente nem cor de produção** em lugar nenhum da tela principal
   (só no diálogo do MCP).
4. **Botão Run claro/pálido no escuro**, parece desabilitado; `Cancel` aparece
   desabilitado o tempo todo.
5. **Sem limite de linhas** na toolbar.
6. **Grade:** números alinhados à esquerda, sem ícone de tipo no cabeçalho, sem
   coluna de número de linha, linhas vazias listradas preenchendo o painel.
7. **Explorer:** começa com 280 px e pode ser redimensionado (180–600 px), mas o
   tamanho não é salvo; tabelas abrem colunas, mas sem PK/FK,
   tipo nem índices; sem agrupamento Tabelas/Views/Funções; sem estado da conexão
   (ponto) nem sincronização por conexão.
8. **`MCP` e tema espremidos** no canto da barra de abas.
9. **Barra de status:** só conexão e versão; sem `Ln/Col`, linhas/tempo, MCP.
10. **Diálogos:** rótulo do dropdown de conexão centralizado com o chevron;
    histórico do MCP sem alinhamento monoespaçado.
11. **Janela** pode abrir parcialmente fora da tela e não guarda tamanho
    (item 2 do plano).

## Propostas (para aprovar, mudar ou recusar uma a uma)

**P1. Estrutura em dock** (itens 1 e 2 do plano). Explorer à esquerda, abas de
editor no centro, painel de resultados embaixo; todos redimensionáveis e
recolhíveis; layout, tamanho e posição da janela salvos no `omni-sql.db` e
corrigidos se ficarem fora da tela.

**P2. Barra de título própria, no tema.** Uma faixa única de ~36 px com logo,
menu (Arquivo/Editar/Ver/Ajuda), conexão ativa com selo de ambiente, MCP com
ponto de estado e alternador de tema, mais os botões da janela. Some o
cabeçalho de marca e a duplicação. *Alternativa mais simples:* manter a barra
do Windows e só pedir o modo escuro dela.

**P3. Abas com contexto.** Título + ponto colorido do ambiente + ícone do
banco; subtítulo/tooltip com `conexão · banco`; indicador de não salvo; nomes
únicos ("Query 8"), nada de abas "Plan".

**P4. Toolbar do editor enxuta.** Esquerda: `Run` (cor de destaque, com
`Ctrl+Enter` no tooltip), `Run script`, `Explain`, `Format`; `Cancel` só
aparece durante a execução. Depois: limite de linhas. Direita: seletor de
conexão com selo de ambiente. Salvar/abrir/importar vão para menu e paleta de
comandos, não para a toolbar.

**P5. Painel de resultados com abas** Data / Messages / Plan. Cabeçalho com
ícone de tipo e lápis quando editável; números à direita com dígitos de
largura fixa; coluna de número de linha; sem linhas vazias falsas. Rodapé:
`5 linhas · 96 ms · somente leitura: JOIN` à esquerda; ações compactas
(Filtrar, Para DuckDB, Exportar) à direita, com ícone e rótulo curto.

**P6. Explorer completo.** Conexão (ponto de estado + cor do ambiente) →
schema → Tabelas/Views/Funções com contagem → colunas (PK/FK, tipo à direita)
→ índices. Busca `Ctrl+P` no topo; "sincronizado há X" no hover da conexão;
ações da tabela (abrir, SELECT, para DuckDB) no hover e no menu de contexto.

**P7. Barra de status única.** Esquerda: conexão · ambiente · sincronização.
Direita: `Ln/Col`, linhas · tempo da última execução, MCP (ponto + pedidos
pendentes), versão. É o único lugar com essas informações, além da barra de
título.

**P8. Diálogos.** Revisão do MCP lado a lado com destaque por linha (fundo
suave só nas linhas alteradas) e SQL colorido; dropdowns com rótulo à esquerda;
histórico do MCP em colunas alinhadas.

**P9. Linguagem visual.** Manter o âmbar da marca como cor de destaque (Run,
aba ativa, foco). Cores de ambiente fixas: produção vermelho, homologação
âmbar, desenvolvimento verde, outros cinza. Texto secundário com contraste
AA (4,5:1). Densidade compacta (linhas de 24 px) como padrão.

## Decisões (2026-12-16)

As propostas P1–P9 foram recusadas como pacote: reorganizavam a tela. O
usuário escolheu manter a disposição do app antigo e mudar só o que for
explicado ponto a ponto.

**Base:** a tela do app antigo abaixo, parte por parte e no mesmo lugar.

![Base: app antigo](images/layout/old-app-base.png)

- Barra de cima própria: menu, logo, conexão em pílula
  (`nome | engine | banco | ● Connected ⌄`), tema e botões da janela.
- Barra lateral: `OBJECTS` com "synced há X" e botão de sincronizar; busca
  `Ctrl+P`; árvore schema → Tables/Views/Functions com contagem; seção
  `LOCAL ANALYSIS` recolhível embaixo.
- Abas em duas linhas (título e subtítulo), ícone do banco, sublinhado âmbar
  na ativa, `+`.
- Toolbar: `Run` âmbar com `Ctrl+↵`, `EXPLAIN`, `Row limit`; à direita
  `Analyze locally`, salvar e menu `⋮`.
- Editor com minimapa e régua de erros.
- Resultados: abas, "Completed · tempo", filtro, `Columns`; à direita
  `Add row` e exportar; linha de "Pending changes"; grade com ícone de tipo e
  lápis no cabeçalho; rodapé "N of N rows" e paginação.
- Barra de status: engine, `MCP ready · listening`, aviso de atualização,
  `Ln/Col`.

**Mudanças aprovadas sobre a base:**

1. **Selo de ambiente** na pílula de conexão do topo (Development verde,
   Production vermelho), entre o banco e o estado.
2. **Subtítulo das abas** passa a ser `conexão · banco` (hoje
   `engine · conexão`, cortado no nome da conexão; o ícone já diz o engine).
3. **Aba Plan nos resultados**, ao lado de Data e Messages: o Explain mostra o
   plano ali, sem abrir aba de editor.
4. **Atalhos da grade em tooltip:** a frase "Cells: arrow keys to move…" vira
   um `ⓘ Atalhos`; "Pending changes" fica no mesmo lugar.
5. **Contagem de linhas uma vez só:** sai `N row(s) · N column(s) · tempo` da
   barra de status; a barra dos resultados mostra "Completed · tempo · N
   linhas".
6. **Minimapa no editor** (o app antigo tinha, pelo Monaco; o nativo não tem):
   miniatura das linhas, área visível, clique/arraste para rolar e marcas de
   erro na régua. Pesquisa em 2026-12-16: não há pacote maduro para GPUI
   (`gpui-component`/`gpui-kit` e `gpuikit-editor` não têm; o do Zed é GPL-3 e
   interno ao editor dele), então é um componente nosso.

**Ícone:** buraco negro em "disco de acreção" (proposta A): disco âmbar
passando na frente, luz de trás curvada por cima, núcleo preto com anel de
fótons. O rascunho vetorial precisa de acabamento antes de virar `.ico`/PNG.

**Loading:** o mesmo disco com um brilho girando (`apps/omni-sql/src/loading.rs`,
quadro "Loading animado" do mockup), no painel de resultados, no
"Executando…" e na atualização de metadados. Fica parado quando o Windows está
com os efeitos de animação desligados.

**Mockup** com a base, as seis mudanças numeradas (chave base/proposta) e as
três propostas de ícone: artefato privado
<https://claude.ai/artifact/7kD5EAJwPj6vKvFfW1EESQ>.

**Ainda em aberto:** como os itens 1 e 2 do plano (dock e persistência) se
encaixam na base; a ordem de implementação. (Os testes de IME e NVDA não
serão feitos, decidido em 2026-12-16.)

## Implementação (2026-12-16)

![App nativo com o layout decidido](images/layout/native-layout-0.jpg)

Conferido na janela (perfil temporário, fixture PostgreSQL): conexão nova,
consulta, script com quatro instruções, EXPLAIN, busca por coluna, Ctrl+P,
LOCAL ANALYSIS, tema, minimapa (clicar rola o editor) e régua de erros.

- **Barra de cima** (`TitleBar` do gpui-kit, `workspace.rs`): menu ☰ (nova
  aba, histórico, MCP, processos, configurações, versão), logo, pílula
  `nome | engine | banco | ambiente | ● estado ⌄` (mudança 1) cujo menu troca
  a conexão da aba e reúne novo/editar/sincronizar/excluir e
  importar/exportar conexões, tema e botões da janela. No Windows a área de
  arrastar engole o soltar do mouse: botões ali agem no apertar.
- **Explorer** (`explorer.rs`): só a conexão da aba ativa, como o antigo:
  `OBJECTS`, "synced há X" (aviso após 24 h), sincronizar, busca por tabela
  ou coluna (`Ctrl+P`), schema → Tables/Views/Functions (n) → colunas; menus
  de contexto de antes, mais DDL de função. `LOCAL ANALYSIS` recolhível com os
  datasets, `+` para importar, clique abre na conexão DuckDB.
- **Abas** em duas linhas com ícone do banco, `conexão · banco` (mudança 2),
  sublinhado âmbar.
- **Toolbar** (`query_tab.rs`): Run âmbar com `Ctrl+↵` (vira Cancel ao
  rodar), EXPLAIN, SQL mode no MongoDB; à direita Analyze locally (o antigo
  "To DuckDB") e ⋮ (Run script, Format, Command library, History).
- **Editor**: minimapa nosso (`chrome::minimap`, mudança 6) e marcas dos
  diagnósticos na barra de rolagem (`OverviewRulerDecoration` do gpui-kit).
- **Resultados**: Data / Messages / Plan (mudança 3; "Open in a tab" mantém
  o comportamento antigo), "Completed · tempo · N rows" como única contagem
  (mudança 5), seletor de instrução quando há várias, Add row, editar,
  excluir e exportar; linha "Editable/Read-only" com `ⓘ Shortcuts` em
  tooltip (mudança 4); cabeçalho com tipo (`123`, `abc`, `date`…) e lápis
  nas colunas editáveis.
- **Barra de status**: engine, `MCP ready · listening` (abre o painel),
  comentário da coluna, memória do DuckDB, `Ln, Col`. O selo de ambiente saiu
  daqui para a pílula.
- **Ícone**: disco de acreção em `apps/omni-sql/assets/omni-sql.svg`, na barra
  de cima. Ícones Lucide além dos 101 padrão do gpui-kit são embutidos um a
  um (`icon_assets!` em `chrome.rs`).

O que faltava em relação à base (`Row limit`, salvar a aba em `.sql`, filtro,
`Columns`, paginação e "Pending changes" na grade, marcas de erro na borda
direita do minimapa) foi feito junto com o dock e a posição da janela (item 1
do Layout em NATIVE_ARCHITECTURE.md). O dock acrescenta uma faixa de título
em cada painel (Explorer, Editor, Results), por onde eles são arrastados. O aviso de atualização vai
com o atualizador (item 23 das lacunas). O ícone do executável e da janela
vem de `assets/omni-sql.ico` (`build.rs`, `embed-resource`).
