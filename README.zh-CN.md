<p align="center">
  <img src="docs/images/brand/banner.svg" alt="omni-sql: 将数据库与文件放在一起查询" />
</p>

<h1 align="center">omni-sql</h1>

<p align="center">面向 Windows 的原生 SQL IDE，另有 macOS 和 Linux 测试版。自动补全了解你的数据库结构，<br />查询结果可以直接与本地文件关联分析。免费开源，无需注册账号。</p>

<p align="center">
  <a href="https://apps.microsoft.com/detail/9PF4NQLD6DF6"><strong>Microsoft Store</strong></a> ·
  <a href="docs/INSTALL.md#macos"><strong>macOS</strong></a> (测试版) ·
  <a href="docs/INSTALL.md#linux"><strong>Linux</strong></a> (测试版) ·
  <a href="https://cccadet.github.io/omni-sql/docs/">文档（英文）</a> ·
  <a href="#支持的数据库">支持的数据库</a>
</p>
<p align="center">
  <a href="README.md">English</a> ·
  <a href="README.pt-BR.md">Português</a> ·
  <strong>简体中文</strong>
</p>
<p align="center">
  <a href="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml"><img src="https://github.com/cccadet/omni-sql/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI" /></a>
  <a href="https://github.com/cccadet/omni-sql/releases/latest"><img src="https://img.shields.io/github/v/release/cccadet/omni-sql" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT" /></a>
  <a href="https://glama.ai/mcp/servers/cccadet/omni-sql"><img src="https://glama.ai/mcp/servers/cccadet/omni-sql/badges/score.svg" alt="Glama MCP" /></a>
</p>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/images/app/workspace-light.png" />
  <img src="docs/images/app/workspace-dark.png" alt="omni-sql 窗口：左侧是数据库对象，编辑器中是查询，下方表格显示结果" />
</picture>

## 它能做什么

### 将查询结果与文件关联

销售数据在数据库里，目标数据在 CSV 里。把查询结果复制到内置的
[DuckDB](https://duckdb.org)，导入文件，再用 SQL 关联两者。
一切都在你的电脑上完成，不会向源数据库写入任何内容。
[工作原理](docs/LOCAL-ANALYSIS.md) · [动手试试这个示例](docs/demo/README.md)

![将查询结果复制到 DuckDB，导入 CSV，然后关联两者](docs/images/app/local-analysis.gif)

<table>
  <tr>
    <td width="50%" valign="top"><h3>更快地编写 SQL</h3><p>自动补全了解你的表、键和类型，甚至 CTE 产生的列。不依赖 AI。 <a href="docs/SQL-EDITOR.md">了解更多</a></p><img src="docs/images/app/cte-completion.png" alt="" /></td>
    <td width="50%" valign="top"><h3>在不同数据库之间迁移 SQL</h3><p>粘贴为其他数据库编写的 SQL，按 <strong>Ctrl+.</strong> 即可转换为当前数据库的方言。</p><img src="docs/images/app/dialect-quick-fix.png" alt="" /></td>
  </tr>
  <tr>
    <td width="50%" valign="top"><h3>安全地编辑数据</h3><p>直接在表格中修改单元格。选择<strong>应用</strong>之前，不会写入任何内容。</p><img src="docs/images/app/row-editing.png" alt="" /></td>
    <td width="50%" valign="top"><h3>与 AI 助手协作</h3><p>Claude、Codex、VS Code 等客户端可通过 MCP 连接。默认只读，且每次查询都需要你批准。 <a href="docs/MCP.md">了解更多</a></p><img src="docs/images/app/mcp-approval.png" alt="" /></td>
  </tr>
</table>

## 支持的数据库

| <img src="docs/images/database-icons/postgres.svg" width="18" height="18" alt="" /> PostgreSQL | <img src="docs/images/database-icons/mysql.svg" width="18" height="18" alt="" /> MySQL | <img src="docs/images/database-icons/mariadb.svg" width="18" height="18" alt="" /> MariaDB | <img src="docs/images/database-icons/sqlserver.svg" width="18" height="18" alt="" /> SQL Server |
| --- | --- | --- | --- |
| <img src="docs/images/database-icons/oracle.svg" width="18" height="18" alt="" /> Oracle | <img src="docs/images/database-icons/sqlite.svg" width="18" height="18" alt="" /> SQLite | <img src="docs/images/database-icons/mongodb.svg" width="18" height="18" alt="" /> MongoDB | <img src="docs/images/database-icons/duckdb.svg" width="18" height="18" alt="" /> DuckDB |
| <img src="docs/images/database-icons/snowflake.svg" width="18" height="18" alt="" /> Snowflake <sup>beta</sup> | <img src="docs/images/database-icons/bigquery.svg" width="18" height="18" alt="" /> BigQuery <sup>beta</sup> | <img src="docs/images/database-icons/clickhouse.svg" width="18" height="18" alt="" /> ClickHouse <sup>beta</sup> | <img src="docs/images/database-icons/trino.svg" width="18" height="18" alt="" /> Trino <sup>beta</sup> |
| <img src="docs/images/database-icons/cockroachdb.svg" width="18" height="18" alt="" /> CockroachDB <sup>beta</sup> | <img src="docs/images/database-icons/supabase.svg" width="18" height="18" alt="" /> Supabase <sup>beta</sup> | <img src="docs/images/database-icons/neon.svg" width="18" height="18" alt="" /> Neon <sup>beta</sup> | <img src="docs/images/database-icons/timescaledb.svg" width="18" height="18" alt="" /> TimescaleDB <sup>beta</sup> |
| <img src="docs/images/database-icons/yugabytedb.svg" width="18" height="18" alt="" /> YugabyteDB <sup>beta</sup> | <img src="docs/images/database-icons/tidb.svg" width="18" height="18" alt="" /> TiDB <sup>beta</sup> | <img src="docs/images/database-icons/singlestore.svg" width="18" height="18" alt="" /> SingleStore <sup>beta</sup> | <img src="docs/images/database-icons/cassandra.svg" width="18" height="18" alt="" /> Cassandra <sup>beta</sup> |
| <img src="docs/images/database-icons/scylladb.svg" width="18" height="18" alt="" /> ScyllaDB <sup>beta</sup> | <img src="docs/images/database-icons/hana.svg" width="18" height="18" alt="" /> SAP HANA <sup>beta</sup> | <img src="docs/images/database-icons/db2.svg" width="18" height="18" alt="" /> IBM Db2 <sup>beta</sup> | <img src="docs/images/database-icons/flightsql.svg" width="18" height="18" alt="" /> Arrow Flight SQL <sup>beta</sup> |
| <img src="docs/images/database-icons/firestore.svg" width="18" height="18" alt="" /> Firestore <sup>beta</sup> | | | |

同样支持 CSV、Excel、JSON、Parquet 和 S3；其他数据库可通过 JDBC 或 ODBC 连接（实验性）。
[各数据库支持的功能](docs/DATABASE-SUPPORT.md)

## 安装

- **Windows 10 和 11（x64）：** 从 [Microsoft Store](https://apps.microsoft.com/detail/9PF4NQLD6DF6) 安装，由 Microsoft 签名并负责更新。
- **macOS 12 或更高版本（测试版）：** 适用于 Apple 芯片或 Intel 的[磁盘映像](docs/INSTALL.md#macos)。
- **Ubuntu 22.04 或更高版本、Debian 12（x64，测试版）：** [`.deb` 软件包](docs/INSTALL.md#linux)。

在 Windows 上，也可以使用[安装程序或便携版 zip](https://github.com/cccadet/omni-sql/releases/latest)，或通过 WinGet 安装：

```powershell
winget install cccadet.omni-sql
```

这三种方式目前没有代码签名，Windows 可能会显示警告。升级的说明见[安装指南](docs/INSTALL.md)。

omni-sql 仍处于早期阶段：请先使用开发数据试用，再连接重要的数据库。

## 第一次查询

**从文件开始：**点击**分析**旁边的 **+**，导入一个 CSV，然后在**本地分析**连接中查询。

**从数据库开始：**按 **Ctrl+Alt+O** 新建连接，编写 SQL，然后按 **Ctrl+Enter** 运行。

[分步指南](docs/GETTING-STARTED.md) · [快捷键](docs/SHORTCUTS.md) ·
[常见问题](docs/FAQ.md)（英文）

## 参与项目

欢迎[报告问题](https://github.com/cccadet/omni-sql/issues/new/choose)、分享
[首次使用体验](https://github.com/cccadet/omni-sql/issues/new?template=first_run.yml)，或
[贡献代码](CONTRIBUTING.md)：项目使用 Rust 编写，构建方法见
[Development](docs/DEVELOPMENT.md)。点一个 Star 也能帮助更多人发现它。

[MIT 许可证](LICENSE) · [代码签名政策（Code signing policy）](docs/CODE-SIGNING-POLICY.md)
