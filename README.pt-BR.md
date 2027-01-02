<p align="center">
  <img src="docs/images/brand/banner.svg" alt="omni-sql: consulte seus bancos e seus arquivos juntos" />
</p>

<h1 align="center">omni-sql</h1>

<p align="center">Uma IDE SQL nativa para Windows, com macOS e Linux em beta. Escreva consultas com um autocomplete que conhece o seu esquema<br />e combine os resultados com arquivos do seu computador. Gratuita, de código aberto e sem conta.</p>

<p align="center">
  <a href="https://github.com/cccadet/omni-sql/releases/latest"><strong>Baixar para Windows</strong></a> ·
  <strong>Microsoft Store</strong> (em breve) ·
  <a href="docs/INSTALL.md#macos"><strong>macOS</strong></a> (beta) ·
  <a href="docs/INSTALL.md#linux"><strong>Linux</strong></a> (beta) ·
  <a href="https://cccadet.github.io/omni-sql/docs/">Documentação (em inglês)</a> ·
  <a href="#bancos-de-dados">Bancos de dados</a>
</p>
<p align="center">
  <a href="README.md">English</a> ·
  <strong>Português</strong> ·
  <a href="README.zh-CN.md">简体中文</a>
</p>
<p align="center">
  <a href="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml"><img src="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI" /></a>
  <a href="https://github.com/cccadet/omni-sql/releases/latest"><img src="https://img.shields.io/github/v/release/cccadet/omni-sql" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT" /></a>
  <a href="https://glama.ai/mcp/servers/cccadet/omni-sql"><img src="https://glama.ai/mcp/servers/cccadet/omni-sql/badges/score.svg" alt="Glama MCP" /></a>
</p>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/images/app/workspace-light.png" />
  <img src="docs/images/app/workspace-dark.png" alt="Janela do omni-sql: objetos do banco à esquerda, uma consulta no editor e os resultados na grade" />
</picture>

## O que dá para fazer

### Combinar o resultado de uma consulta com um arquivo

As vendas estão no banco e as metas, em um CSV. Copie o resultado para o
[DuckDB](https://duckdb.org) que já vem integrado, importe o arquivo e combine os
dois com SQL. Tudo acontece no seu computador, e nada é gravado no banco de origem.
[Como funciona](docs/LOCAL-ANALYSIS.md) · [Repita este exemplo](docs/demo/README.md)

![Resultado de uma consulta copiado para o DuckDB, um CSV importado e os dois combinados](docs/images/app/local-analysis.gif)

<table>
  <tr>
    <td width="50%" valign="top"><h3>Escreva SQL mais rápido</h3><p>O autocomplete conhece suas tabelas, chaves e tipos, e até as colunas de uma CTE. Sem IA. <a href="docs/SQL-EDITOR.md">Saiba mais</a></p><img src="docs/images/app/cte-completion.png" alt="" /></td>
    <td width="50%" valign="top"><h3>Mude de banco sem reescrever</h3><p>Cole SQL feito para outro banco e <strong>Ctrl+.</strong> converte para o seu.</p><img src="docs/images/app/dialect-quick-fix.png" alt="" /></td>
  </tr>
  <tr>
    <td width="50%" valign="top"><h3>Edite linhas com segurança</h3><p>Altere células na grade. Nada é gravado até você escolher <strong>Aplicar</strong>.</p><img src="docs/images/app/row-editing.png" alt="" /></td>
    <td width="50%" valign="top"><h3>Trabalhe com seu assistente de IA</h3><p>Claude, Codex, VS Code e outros se conectam por MCP. Por padrão eles só leem, e você aprova cada consulta. <a href="docs/MCP.md">Saiba mais</a></p><img src="docs/images/app/mcp-approval.png" alt="" /></td>
  </tr>
</table>

## Bancos de dados

| <img src="docs/images/database-icons/postgres.svg" width="18" height="18" alt="" /> PostgreSQL | <img src="docs/images/database-icons/mysql.svg" width="18" height="18" alt="" /> MySQL | <img src="docs/images/database-icons/mariadb.svg" width="18" height="18" alt="" /> MariaDB | <img src="docs/images/database-icons/sqlserver.svg" width="18" height="18" alt="" /> SQL Server |
| --- | --- | --- | --- |
| <img src="docs/images/database-icons/oracle.svg" width="18" height="18" alt="" /> Oracle | <img src="docs/images/database-icons/sqlite.svg" width="18" height="18" alt="" /> SQLite | <img src="docs/images/database-icons/mongodb.svg" width="18" height="18" alt="" /> MongoDB | <img src="docs/images/database-icons/duckdb.svg" width="18" height="18" alt="" /> DuckDB |
| <img src="docs/images/database-icons/snowflake.svg" width="18" height="18" alt="" /> Snowflake <sup>beta</sup> | <img src="docs/images/database-icons/bigquery.svg" width="18" height="18" alt="" /> BigQuery <sup>beta</sup> | <img src="docs/images/database-icons/clickhouse.svg" width="18" height="18" alt="" /> ClickHouse <sup>beta</sup> | <img src="docs/images/database-icons/trino.svg" width="18" height="18" alt="" /> Trino <sup>beta</sup> |
| <img src="docs/images/database-icons/cockroachdb.svg" width="18" height="18" alt="" /> CockroachDB <sup>beta</sup> | <img src="docs/images/database-icons/supabase.svg" width="18" height="18" alt="" /> Supabase <sup>beta</sup> | <img src="docs/images/database-icons/neon.svg" width="18" height="18" alt="" /> Neon <sup>beta</sup> | <img src="docs/images/database-icons/timescaledb.svg" width="18" height="18" alt="" /> TimescaleDB <sup>beta</sup> |
| <img src="docs/images/database-icons/yugabytedb.svg" width="18" height="18" alt="" /> YugabyteDB <sup>beta</sup> | <img src="docs/images/database-icons/tidb.svg" width="18" height="18" alt="" /> TiDB <sup>beta</sup> | <img src="docs/images/database-icons/singlestore.svg" width="18" height="18" alt="" /> SingleStore <sup>beta</sup> | <img src="docs/images/database-icons/cassandra.svg" width="18" height="18" alt="" /> Cassandra <sup>beta</sup> |
| <img src="docs/images/database-icons/scylladb.svg" width="18" height="18" alt="" /> ScyllaDB <sup>beta</sup> | <img src="docs/images/database-icons/hana.svg" width="18" height="18" alt="" /> SAP HANA <sup>beta</sup> | <img src="docs/images/database-icons/db2.svg" width="18" height="18" alt="" /> IBM Db2 <sup>beta</sup> | <img src="docs/images/database-icons/flightsql.svg" width="18" height="18" alt="" /> Arrow Flight SQL <sup>beta</sup> |
| <img src="docs/images/database-icons/firestore.svg" width="18" height="18" alt="" /> Firestore <sup>beta</sup> | | | |

CSV, Excel, JSON, Parquet e S3 também funcionam, e outros bancos se conectam por JDBC ou
ODBC (experimental). [O que funciona em cada um](docs/DATABASE-SUPPORT.md)

## Instalação

- **Windows 10 e 11 (x64):** use o comando do WinGet abaixo, ou o
  [instalador ou o zip portátil](https://github.com/cccadet/omni-sql/releases/latest).
  **Em breve** na Microsoft Store, assinado e atualizado pela Microsoft.
- **macOS 12 ou mais novo (beta):** [imagem de disco](docs/INSTALL.md#macos) para Apple Silicon ou Intel.
- **Ubuntu 22.04 ou mais novo e Debian 12 (x64, beta):** [pacote `.deb`](docs/INSTALL.md#linux).

```powershell
winget install cccadet.omni-sql
```

Os pacotes para Windows ainda não têm assinatura digital, então o Windows pode exibir um
aviso. As atualizações estão no [guia de instalação](docs/INSTALL.md).

O omni-sql é recente: experimente com dados de desenvolvimento antes de usar em um
banco importante.

## Sua primeira consulta

**Com um arquivo:** clique em **+** ao lado de **Análises**, importe um CSV e
consulte-o na conexão **Análise local**.

**Com um banco:** pressione **Ctrl+Alt+O**, crie uma conexão, escreva o SQL e
pressione **Ctrl+Enter**.

[Passo a passo](docs/GETTING-STARTED.md) · [Atalhos](docs/SHORTCUTS.md) ·
[Perguntas e respostas](docs/FAQ.md) (em inglês)

## Ajude o projeto a crescer

[Relate um problema](https://github.com/cccadet/omni-sql/issues/new/choose), conte
[como foi seu primeiro uso](https://github.com/cccadet/omni-sql/issues/new?template=first_run.yml)
ou [contribua com código](CONTRIBUTING.md): o projeto é escrito em Rust, e
[Development](docs/DEVELOPMENT.md) mostra como compilar. Uma estrela ajuda outras
pessoas a encontrar o projeto.

[Licença MIT](LICENSE) · [Política de assinatura de código (Code signing policy)](docs/CODE-SIGNING-POLICY.md)
