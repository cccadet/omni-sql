# Layout 2: revisão visual contra o app antigo

Item 2 do Layout em [NATIVE_ARCHITECTURE.md](NATIVE_ARCHITECTURE.md). Base e
decisões em [LAYOUT_0.md](LAYOUT_0.md).

**Como foi feito (2026-12-20):** v0.28.0 portátil (zip da release, SHA-256
conferido) e o app nativo (debug, `rust-version` em `cdb050b`), lado a lado,
janela de 1440×900, pt-BR, tema claro, dados em pastas temporárias. Mesmo
banco SQLite de exemplo (500 clientes, 3000 pedidos), mesma conexão "Loja"
(ambiente Desenvolvimento) e as mesmas ações nos dois: consulta com JOIN,
EXPLAIN, menu ☰, menu de conexões, configurações, histórico, cliente MCP,
edição de célula sem salvar, `DELETE` sem `WHERE` e tema escuro. Em cada
imagem, o antigo à esquerda e o nativo à direita.

**Ponto de parada:** nada abaixo foi mudado no código. Cada item é para
aprovar, mudar ou recusar.

## Resumo

O nativo segue a base decidida: barra de cima, pílula de conexão com
ambiente, abas em duas linhas, toolbar, minimapa, Dados/Mensagens/Plano,
contagem única de linhas e barra de status estão no lugar e conferem com o
antigo. As diferenças que sobram são de três tipos: **defeitos** (texto
vazando, sem tradução, valor interno na tela), **paridade** (coisas que o
antigo tinha e sumiram) e **acabamento** (diálogos, botões, grade).

## Telas

### Tela inicial e resultado

![Tela inicial](images/layout/review/01-empty.jpg)

![Consulta com resultado](images/layout/review/03-results.jpg)

### Nova conexão

![Nova conexão](images/layout/review/02-new-connection.jpg)

### Menu ☰ e menu de conexões

![Menu](images/layout/review/05-menu.jpg)

![Menu de conexões](images/layout/review/06-connections.jpg)

### Configurações, histórico e MCP

![Configurações](images/layout/review/07-settings.jpg)

![Histórico](images/layout/review/08-history.jpg)

![Cliente MCP](images/layout/review/09-mcp.jpg)

### Edição, SQL destrutivo, plano e tema escuro

![Alteração pendente](images/layout/review/10-edit.jpg)

![SQL destrutivo](images/layout/review/11-risk.jpg)

![Plano](images/layout/review/04-explain.jpg)

![Tema escuro](images/layout/review/12-dark.jpg)

## Achados

### A. Defeitos (correção direta)

**Feito (2026-12-20)**, conferido no app: A1 com `⋯` (Gerenciar, Importar,
Exportar) no rodapé; A2 e A3 traduzidos ("1 · TIPO DE BANCO", "2 resultados",
"1 linha"); A4 com o selo do ambiente; A5 com 260 px no layout padrão e em
"Restaurar layout" (um layout já salvo mantém a largura dele).

| # | Onde | O que acontece | Correção proposta |
| --- | --- | --- | --- |
| A1 | Menu de conexões | O botão "Exportar…" sai do popup e fica por cima do editor (são quatro botões numa linha que cabia dois) | Quebrar a linha ou passar Importar/Exportar para o menu `…` do rodapé |
| A2 | Nova conexão | "1 · DATABASE TYPE" e "2 · DETAILS" em inglês: `section()` recebe o texto sem `t()`, por isso o teste de tradução não pegou | Passar por `t()` e traduzir ("Tipo de banco", "Detalhes") |
| A3 | Histórico | "1 results" e "· 3 lines" em inglês (`format!` direto em `history.rs`) | `tr!` com plural, nos dois idiomas |
| A4 | SQL destrutivo | "Ambiente da conexão: development": mostra o id do ambiente, não o nome | Mostrar o nome do ambiente ("Desenvolvimento"), com a cor dele |
| A5 | Explorer | Barra lateral de ~200 px corta "sincronizado agora…" e o placeholder da busca ("Buscar tabelas, co") | Largura inicial de 260 px como o antigo (o dock continua redimensionável) |

### B. Paridade (o antigo tinha)

**Feito (2026-12-20)**, conferido no app: B1 com "Procurar…" e "Abrir
somente leitura" (um `UPDATE` falha com "readonly database"); B2 com setas
nas pastas e, no hover de tabela ou view, abrir em nova aba e inserir o nome
no cursor; B3 com ícones, "Alternar painel lateral", "Verificar
atualizações" (só onde a atualização está ligada) e "Sair"; B4 com
"Descartar" e "Aplicar N" âmbar no fim da barra e o cabeçalho da coluna
alterada destacado; B5 decidido: diálogo, agora da altura da janela; B6 com
"Restaurar padrão" (idioma e canal de atualização ficam; tema só no botão da
barra de cima). Junto: "COLUMNS (n)" do explorer traduzido.

| # | Onde | Antigo | Nativo | Proposta |
| --- | --- | --- | --- | --- |
| B1 | Nova conexão, SQLite | Botão "Procurar…" e "Abrir somente leitura" | Só o campo do caminho; o driver já aceita `readOnly` | Botão de arquivo e caixa de somente leitura |
| B2 | Explorer | Setas de expandir em cada nível e, ao passar o mouse numa tabela, abrir `SELECT` e inserir o nome no editor | Sem setas (só clique no nome) e ações só no menu de contexto | Setas e as duas ações rápidas no hover |
| B3 | Menu ☰ | Ícones; Alternar painel lateral; Verificar atualizações; Sair (Nova conexão, Gerenciar, Importar arquivo, Biblioteca e aba salva existem em outros lugares no nativo) | Sem ícones e sem esses três | Ícones Lucide e os três itens que não existem em outro lugar |
| B4 | Alteração pendente | "Descartar" e "Aplicar 1" grandes na barra dos resultados (âmbar); coluna da célula editada destacada | Pequenos, espremidos ao lado do filtro, "Aplicar" preto | Mesmo lugar e destaque do antigo |
| B5 | Histórico | Painel lateral à direita, altura inteira | Diálogo central, baixo | Manter o diálogo (menos intrusivo), ou voltar ao painel: escolha |
| B6 | Configurações | "Restaurar padrão"; tema também nas configurações | Sem os dois (tema só no botão da barra de cima) | "Restaurar padrão"; tema pode ficar só no botão |

### C. Acabamento

**Feito (2026-12-20)**, conferido no app nos temas claro e escuro: C1 com
fundo escurecido e todos os diálogos e avisos centralizados; C2 com o
`primary` do tema em âmbar e texto preto (botões principais, caixas,
interruptores); C3 com o botão de perigo em vermelho cheio; C5 com os
motivos de somente leitura como tipos (`omni_sql::NotEditableReason`,
`omni_engine::NotEditable`) traduzidos na tela. **Recusado pelo usuário:**
C4 (a faixa vazia à direita da grade não incomoda). **C6:** fica "Online".

| # | O que | Proposta |
| --- | --- | --- |
| C1 | Diálogos sem fundo escurecido e abrindo no topo da janela (o de SQL destrutivo fica colado na toolbar); o antigo escurecia e centralizava | Fundo escurecido e diálogos centralizados (`gpui-kit` já tem as duas opções) |
| C2 | Botão principal preto ("Salvar conexão", "Salvar", "Aplicar"), enquanto o destaque do app é âmbar (Executar, Nova conexão) | Âmbar no botão principal, como no antigo |
| C3 | "Entendo, executar" em vermelho claro, parece desativado | Vermelho cheio (ação destrutiva) ou âmbar como no antigo |
| C4 | Colunas da grade não ocupam a largura e sobra uma faixa vazia à direita; o antigo distribuía | Última coluna estica até a borda |
| C5 | "Somente leitura: Queries with JOIN cannot be edited." mistura idiomas (o motivo vem do engine em inglês) | Traduzir os motivos de editabilidade na UI (são poucos e fixos) |
| C6 | Estado da conexão "Online" (antigo: "Conectada") | Escolha: manter ou voltar a "Conectada" |

### Iguais ou melhores (sem mudança)

Barra de cima e pílula (agora com o banco), abas, toolbar, minimapa,
Plano como aba dos resultados, contagem única "Concluído · tempo · N linhas",
barra de status, ícones coloridos dos bancos na nova conexão, cliente MCP,
tema escuro. "Funções (0)" no SQLite contra "Funções (168)" do antigo: o
antigo listava as funções embutidas do SQLite, o nativo não; sem proposta.
