//! SQL command library (the old app's): ready snippets per dialect, with
//! search and category, inserted at the editor's cursor.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::Dialect;

#[derive(Clone, Copy, PartialEq)]
enum Category {
    Data,
    Schema,
    Indexes,
    Security,
    Transactions,
    Diagnostics,
}

impl Category {
    const ALL: [Category; 6] = [Self::Data, Self::Schema, Self::Indexes, Self::Security, Self::Transactions, Self::Diagnostics];

    fn label(self) -> &'static str {
        match self {
            Self::Data => t("Data"),
            Self::Schema => t("Schema"),
            Self::Indexes => t("Indexes"),
            Self::Security => t("Security"),
            Self::Transactions => t("Transactions"),
            Self::Diagnostics => t("Diagnostics"),
        }
    }
}

struct Command {
    title: &'static str,
    description: &'static str,
    category: Category,
    dialects: &'static [Dialect],
    search: &'static [&'static str],
    sql: &'static str,
}

use Dialect::*;
use crate::i18n::{n, t, t_dyn};
const MYSQL: &[Dialect] = &[MySql, MariaDb];
// Which databases take the ANSI form of each command; the others have their own.
const INSERT: &[Dialect] = &[Postgres, MySql, MariaDb, SqlServer, Oracle, Jdbc, Odbc, FlightSql, Sqlite, BigQuery, Snowflake, ClickHouse, Trino, Cassandra, Hana, Db2];
const UPDATE: &[Dialect] = &[Postgres, MySql, MariaDb, SqlServer, Oracle, Jdbc, Odbc, FlightSql, Sqlite, BigQuery, Snowflake, Trino, Cassandra, Hana, Db2];
const TABLE: &[Dialect] = &[Postgres, MySql, MariaDb, SqlServer, Oracle, Jdbc, Odbc, FlightSql, Sqlite, Snowflake, Hana, Db2];
const COLUMN: &[Dialect] = &[Postgres, MySql, MariaDb, Jdbc, Odbc, FlightSql, Sqlite, Snowflake, Trino, Db2];
const INDEX: &[Dialect] = &[Postgres, MySql, MariaDb, SqlServer, Oracle, Jdbc, Odbc, FlightSql, Sqlite, Cassandra, Hana, Db2];
const TRANSACTION: &[Dialect] = &[Postgres, MySql, MariaDb, Jdbc, Odbc, FlightSql, Sqlite, Hana, Db2];
const GRANT: &[Dialect] = &[Postgres, MySql, MariaDb, SqlServer, Oracle, Jdbc, Odbc, FlightSql, ClickHouse, Trino, Hana, Db2];
/// Read-only DuckDB SQL; MongoDB's SQL mode runs it too.
const ANALYSIS: &[Dialect] = &[DuckDb, S3];

const COMMANDS: &[Command] = &[
    Command { title: n("Insert row"), description: n("Insert a row with explicit columns and values."), category: Category::Data, dialects: INSERT, search: &["inserir dados", "inserir linha", "insert into"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value);" },
    Command { title: n("Create table"), description: n("Create a table with primary key and required columns."), category: Category::Schema, dialects: TABLE, search: &["criar tabela", "ddl"], sql: "CREATE TABLE table_name (\n  id INTEGER NOT NULL,\n  name VARCHAR(255) NOT NULL,\n  CONSTRAINT pk_table_name PRIMARY KEY (id)\n);" },
    Command { title: n("Add column"), description: n("Add a column to an existing table."), category: Category::Schema, dialects: COLUMN, search: &["adicionar coluna", "alter table"], sql: "ALTER TABLE table_name\nADD COLUMN column_name VARCHAR(255);" },
    Command { title: n("Create index"), description: n("Create an index for frequently filtered columns."), category: Category::Indexes, dialects: INDEX, search: &["criar índice", "performance"], sql: "CREATE INDEX idx_table_column\nON table_name (column_name);" },
    Command { title: n("Transaction"), description: n("Execute changes atomically with commit or rollback."), category: Category::Transactions, dialects: TRANSACTION, search: &["transação", "commit", "rollback"], sql: "BEGIN;\n\n-- SQL statements\n\nCOMMIT;\n-- ROLLBACK;" },
    Command { title: n("Update rows"), description: n("Update selected rows using an explicit predicate."), category: Category::Data, dialects: UPDATE, search: &["atualizar dados", "update where"], sql: "UPDATE table_name\nSET column_name = value\nWHERE id = value;" },
    Command { title: n("Delete rows"), description: n("Delete selected rows using an explicit predicate."), category: Category::Data, dialects: INSERT, search: &["excluir dados", "delete where"], sql: "DELETE FROM table_name\nWHERE id = value;" },
    Command { title: n("Upsert"), description: n("Insert a row or update it on key conflict."), category: Category::Data, dialects: &[Sqlite], search: &["insert conflict", "atualizar ou inserir"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value)\nON CONFLICT (id) DO UPDATE\nSET column_name = excluded.column_name;" },
    Command { title: n("Integrity check"), description: n("Check the SQLite file for corruption and broken foreign keys."), category: Category::Diagnostics, dialects: &[Sqlite], search: &["integridade", "corrupção", "foreign key"], sql: "PRAGMA integrity_check;\nPRAGMA foreign_key_check;" },
    Command { title: n("Upsert"), description: n("Insert a row or update it on key conflict."), category: Category::Data, dialects: &[Postgres], search: &["insert conflict", "atualizar ou inserir"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value)\nON CONFLICT (id) DO UPDATE\nSET column_name = EXCLUDED.column_name;" },
    Command { title: n("Upsert"), description: n("Insert a row or update it on duplicate key."), category: Category::Data, dialects: MYSQL, search: &["insert duplicate", "atualizar ou inserir"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value)\nON DUPLICATE KEY UPDATE\ncolumn_name = VALUES(column_name);" },
    Command { title: n("Upsert with MERGE"), description: n("Update a matching row or insert a new one."), category: Category::Data, dialects: &[SqlServer, Trino, Db2], search: &["merge", "atualizar ou inserir"], sql: "MERGE INTO table_name AS target\nUSING (VALUES (value, value)) AS source (id, column_name)\nON target.id = source.id\nWHEN MATCHED THEN UPDATE SET column_name = source.column_name\nWHEN NOT MATCHED THEN INSERT (id, column_name) VALUES (source.id, source.column_name);" },
    Command { title: n("Grant read access"), description: n("Grant SELECT permission on a table."), category: Category::Security, dialects: GRANT, search: &["permissão", "permission", "grant"], sql: "GRANT SELECT ON table_name TO user_name;" },
    Command { title: n("Active sessions"), description: n("Inspect active PostgreSQL sessions and SQL statements."), category: Category::Diagnostics, dialects: &[Postgres], search: &["sessões", "locks", "SQL em execução"], sql: "SELECT pid, usename, state, wait_event_type, wait_event, query_start, query\nFROM pg_stat_activity\nWHERE state <> 'idle'\nORDER BY query_start;" },
    Command { title: n("Active sessions"), description: n("Inspect active MySQL or MariaDB sessions."), category: Category::Diagnostics, dialects: MYSQL, search: &["sessões", "processos", "SQL em execução"], sql: "SHOW FULL PROCESSLIST;" },
    Command { title: n("Active requests"), description: n("Inspect SQL Server requests currently executing."), category: Category::Diagnostics, dialects: &[SqlServer], search: &["sessões", "requests", "SQL em execução"], sql: "SELECT session_id, status, command, wait_type, start_time\nFROM sys.dm_exec_requests\nWHERE session_id <> @@SPID;" },
    Command { title: n("Active sessions"), description: n("Inspect active Oracle user sessions."), category: Category::Diagnostics, dialects: &[Oracle], search: &["sessões", "locks", "SQL em execução"], sql: "SELECT sid, serial#, username, status, event, sql_id\nFROM v$session\nWHERE type = 'USER' AND status = 'ACTIVE';" },
    Command { title: n("Filter documents"), description: n("Read the documents that match a filter, in order."), category: Category::Data, dialects: &[Firestore], search: &["filtrar", "where", "order by"], sql: "SELECT *\nFROM collection_name\nWHERE status = 'active' AND created_at >= TIMESTAMP '2026-01-01 00:00:00'\nORDER BY created_at DESC\nLIMIT 100;" },
    Command { title: n("Document by ID"), description: n("Read one document by its ID, which costs one read."), category: Category::Data, dialects: &[Firestore], search: &["documento", "__name__", "id"], sql: "SELECT *\nFROM collection_name\nWHERE __name__ = 'document-id';" },
    Command { title: n("Count and sum"), description: n("Aggregate on the server, without reading every document."), category: Category::Data, dialects: &[Firestore], search: &["contar", "somar", "média", "count", "sum", "avg"], sql: "SELECT COUNT(*) AS total, SUM(amount) AS amount, AVG(amount) AS average\nFROM collection_name\nWHERE status = 'active';" },
    Command { title: n("Array contains"), description: n("Read the documents whose list field has a value."), category: Category::Data, dialects: &[Firestore], search: &["lista", "array_contains", "tags"], sql: "SELECT *\nFROM collection_name\nWHERE ARRAY_CONTAINS(tags, 'value')\nLIMIT 100;" },
    Command { title: n("Subcollection"), description: n("Read a collection inside one document; \"*/name\" reads all of that name."), category: Category::Data, dialects: &[Firestore], search: &["subcoleção", "collection group", "grupo"], sql: "SELECT *\nFROM \"collection_name/document-id/subcollection_name\"\nLIMIT 100;" },
    Command { title: n("Add column"), description: n("Add a column to an existing table."), category: Category::Schema, dialects: &[SqlServer], search: &["adicionar coluna", "alter table"], sql: "ALTER TABLE table_name\nADD column_name VARCHAR(255);" },
    Command { title: n("Add column"), description: n("Add a column to an existing table."), category: Category::Schema, dialects: &[Oracle, Hana], search: &["adicionar coluna", "alter table"], sql: "ALTER TABLE table_name\nADD (column_name VARCHAR(255));" },
    Command { title: n("Transaction"), description: n("Execute changes atomically with commit or rollback."), category: Category::Transactions, dialects: &[SqlServer], search: &["transação", "commit", "rollback"], sql: "BEGIN TRANSACTION;\n\n-- SQL statements\n\nCOMMIT TRANSACTION;\n-- ROLLBACK TRANSACTION;" },
    Command { title: n("Transaction"), description: n("Run changes in one block that commits, or undoes all of them on an error."), category: Category::Transactions, dialects: &[Oracle], search: &["transação", "commit", "rollback"], sql: "BEGIN\n  UPDATE table_name SET column_name = value WHERE id = value;\n  -- more statements\n\n  COMMIT;\nEXCEPTION\n  WHEN OTHERS THEN\n    ROLLBACK;\n    RAISE;\nEND;" },
    Command { title: n("Transaction"), description: n("Execute changes atomically with commit or rollback."), category: Category::Transactions, dialects: &[Trino], search: &["transação", "commit", "rollback"], sql: "START TRANSACTION;\n\n-- SQL statements\n\nCOMMIT;\n-- ROLLBACK;" },
    Command { title: n("Upsert with MERGE"), description: n("Update a matching row or insert a new one."), category: Category::Data, dialects: &[Oracle], search: &["merge", "atualizar ou inserir"], sql: "MERGE INTO table_name target\nUSING (SELECT value AS id, value AS column_name FROM dual) source\nON (target.id = source.id)\nWHEN MATCHED THEN UPDATE SET target.column_name = source.column_name\nWHEN NOT MATCHED THEN INSERT (id, column_name) VALUES (source.id, source.column_name);" },
    Command { title: n("Upsert with MERGE"), description: n("Update a matching row or insert a new one."), category: Category::Data, dialects: &[BigQuery, Snowflake], search: &["merge", "atualizar ou inserir"], sql: "MERGE INTO table_name AS target\nUSING (SELECT value AS id, value AS column_name) source\nON (target.id = source.id)\nWHEN MATCHED THEN UPDATE SET column_name = source.column_name\nWHEN NOT MATCHED THEN INSERT (id, column_name) VALUES (source.id, source.column_name);" },
    Command { title: n("Upsert"), description: n("Insert a row or update it on key conflict."), category: Category::Data, dialects: &[Hana], search: &["upsert", "atualizar ou inserir"], sql: "UPSERT table_name (id, column_name)\nVALUES (value, value)\nWITH PRIMARY KEY;" },
    Command { title: n("Create table"), description: n("Create a table partitioned by day and clustered, to read fewer bytes."), category: Category::Schema, dialects: &[BigQuery], search: &["criar tabela", "ddl", "partition", "cluster"], sql: "CREATE TABLE table_name (\n  id INT64 NOT NULL,\n  name STRING,\n  created_at TIMESTAMP\n)\nPARTITION BY DATE(created_at)\nCLUSTER BY id;" },
    Command { title: n("Create table"), description: n("Create a MergeTree table with its sorting key."), category: Category::Schema, dialects: &[ClickHouse], search: &["criar tabela", "ddl", "mergetree"], sql: "CREATE TABLE table_name (\n  id UInt64,\n  name String,\n  created_at DateTime\n)\nENGINE = MergeTree\nPARTITION BY toYYYYMM(created_at)\nORDER BY (id, created_at);" },
    Command { title: n("Create table"), description: n("Create a table with typed columns."), category: Category::Schema, dialects: &[Trino], search: &["criar tabela", "ddl"], sql: "CREATE TABLE table_name (\n  id BIGINT,\n  name VARCHAR(255),\n  created_at TIMESTAMP\n);" },
    Command { title: n("Create table"), description: n("Create a table with a partition key and a clustering key."), category: Category::Schema, dialects: &[Cassandra], search: &["criar tabela", "ddl", "partition key", "clustering"], sql: "CREATE TABLE table_name (\n  id int,\n  created_at timestamp,\n  name text,\n  PRIMARY KEY (id, created_at)\n) WITH CLUSTERING ORDER BY (created_at DESC);" },
    Command { title: n("Add column"), description: n("Add a column to an existing table."), category: Category::Schema, dialects: &[BigQuery, ClickHouse], search: &["adicionar coluna", "alter table"], sql: "ALTER TABLE table_name\nADD COLUMN column_name String;" },
    Command { title: n("Add column"), description: n("Add a column to an existing table."), category: Category::Schema, dialects: &[Cassandra], search: &["adicionar coluna", "alter table"], sql: "ALTER TABLE table_name\nADD column_name text;" },
    Command { title: n("Create index"), description: n("Add a skipping index and build it for the rows already saved."), category: Category::Indexes, dialects: &[ClickHouse], search: &["criar índice", "performance", "skip index"], sql: "ALTER TABLE table_name\nADD INDEX idx_column column_name TYPE bloom_filter GRANULARITY 4;\n\nALTER TABLE table_name\nMATERIALIZE INDEX idx_column;" },
    Command { title: n("Update rows"), description: n("Update selected rows with a mutation, which runs in the background."), category: Category::Data, dialects: &[ClickHouse], search: &["atualizar dados", "mutation"], sql: "ALTER TABLE table_name\nUPDATE column_name = value\nWHERE id = value;" },
    Command { title: n("Batch"), description: n("Apply several writes together; best within one partition."), category: Category::Transactions, dialects: &[Cassandra], search: &["lote", "transação", "batch"], sql: "BEGIN BATCH\n  INSERT INTO table_name (id, column_name) VALUES (value, value)\n  UPDATE table_name SET column_name = value WHERE id = value\nAPPLY BATCH;" },
    Command { title: n("Grant read access"), description: n("Grant SELECT permission to a role."), category: Category::Security, dialects: &[Snowflake], search: &["permissão", "permission", "grant"], sql: "GRANT SELECT ON TABLE table_name TO ROLE role_name;" },
    Command { title: n("Grant read access"), description: n("Grant SELECT permission to a role."), category: Category::Security, dialects: &[Cassandra], search: &["permissão", "permission", "grant"], sql: "GRANT SELECT ON TABLE table_name TO role_name;" },
    Command { title: n("Grant read access"), description: n("Let a user read a table."), category: Category::Security, dialects: &[BigQuery], search: &["permissão", "permission", "grant"], sql: "GRANT `roles/bigquery.dataViewer`\nON TABLE dataset_name.table_name\nTO 'user:name@example.com';" },
    Command { title: n("Running queries"), description: n("Inspect the queries running now."), category: Category::Diagnostics, dialects: &[ClickHouse], search: &["sessões", "processos", "SQL em execução"], sql: "SELECT query_id, user, elapsed, read_rows, memory_usage, query\nFROM system.processes\nORDER BY elapsed DESC;" },
    Command { title: n("Running queries"), description: n("Inspect the queries running now."), category: Category::Diagnostics, dialects: &[Trino], search: &["sessões", "processos", "SQL em execução"], sql: "SELECT query_id, \"user\", state, created, query\nFROM system.runtime.queries\nWHERE state NOT IN ('FINISHED', 'FAILED')\nORDER BY created;" },
    Command { title: n("Running queries"), description: n("Inspect the queries running now."), category: Category::Diagnostics, dialects: &[Db2], search: &["sessões", "processos", "SQL em execução"], sql: "SELECT application_handle, activity_state, elapsed_time_sec, stmt_text\nFROM sysibmadm.mon_current_sql\nORDER BY elapsed_time_sec DESC;" },
    Command { title: n("Active sessions"), description: n("Inspect the SAP HANA sessions running a statement."), category: Category::Diagnostics, dialects: &[Hana], search: &["sessões", "processos", "SQL em execução"], sql: "SELECT connection_id, user_name, connection_status, client_host, start_time\nFROM m_connections\nWHERE connection_status = 'RUNNING';" },
    Command { title: n("Table sizes"), description: n("Rows and disk space of each table."), category: Category::Diagnostics, dialects: &[ClickHouse], search: &["tamanho", "espaço em disco", "parts"], sql: "SELECT database, table, sum(rows) AS total_rows, formatReadableSize(sum(bytes_on_disk)) AS size\nFROM system.parts\nWHERE active\nGROUP BY database, table\nORDER BY sum(bytes_on_disk) DESC;" },
    Command { title: n("Query history"), description: n("List the latest queries and their state."), category: Category::Diagnostics, dialects: &[Snowflake], search: &["histórico", "SQL em execução"], sql: "SELECT query_id, user_name, execution_status, start_time, query_text\nFROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY())\nORDER BY start_time DESC;" },
    Command { title: n("Query history"), description: n("List the latest queries and their state."), category: Category::Diagnostics, dialects: &[BigQuery], search: &["histórico", "custo", "bytes"], sql: "SELECT job_id, user_email, state, creation_time, total_bytes_billed, query\nFROM `region-us`.INFORMATION_SCHEMA.JOBS_BY_PROJECT\nWHERE creation_time > TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 1 DAY)\nORDER BY creation_time DESC;" },
    Command { title: n("Latest row per group"), description: n("Keep only the newest row of each group."), category: Category::Data, dialects: ANALYSIS, search: &["última linha", "row_number", "window"], sql: "SELECT *\nFROM table_name\nQUALIFY ROW_NUMBER() OVER (PARTITION BY group_column ORDER BY created_at DESC) = 1;" },
    Command { title: n("Totals by month"), description: n("Count and sum rows by month."), category: Category::Data, dialects: ANALYSIS, search: &["totais por mês", "date_trunc", "group by"], sql: "SELECT date_trunc('month', created_at) AS month, COUNT(*) AS total, SUM(amount) AS amount\nFROM table_name\nGROUP BY ALL\nORDER BY month;" },
    Command { title: n("Expand a list"), description: n("Turn each item of a list column into a row."), category: Category::Data, dialects: ANALYSIS, search: &["unnest", "lista", "array"], sql: "SELECT id, unnest(list_column) AS item\nFROM table_name;" },
    Command { title: n("Find documents"), description: n("Read the documents that match a filter, in order."), category: Category::Data, dialects: &[MongoDb], search: &["buscar", "filtrar", "find"], sql: "{\n  \"database\": \"database_name\",\n  \"collection\": \"collection_name\",\n  \"operation\": \"find\",\n  \"filter\": { \"status\": \"active\" },\n  \"projection\": { \"name\": 1, \"status\": 1 },\n  \"sort\": { \"_id\": -1 }\n}" },
    Command { title: n("Aggregate documents"), description: n("Group documents and compute totals."), category: Category::Data, dialects: &[MongoDb], search: &["agrupar", "somar", "aggregate", "group"], sql: "{\n  \"database\": \"database_name\",\n  \"collection\": \"collection_name\",\n  \"operation\": \"aggregate\",\n  \"pipeline\": [\n    { \"$match\": { \"status\": \"active\" } },\n    { \"$group\": { \"_id\": \"$category\", \"total\": { \"$sum\": 1 }, \"amount\": { \"$sum\": \"$amount\" } } },\n    { \"$sort\": { \"total\": -1 } }\n  ]\n}" },
    Command { title: n("Join collections"), description: n("Bring the matching documents of another collection."), category: Category::Data, dialects: &[MongoDb], search: &["juntar", "lookup", "join"], sql: "{\n  \"database\": \"database_name\",\n  \"collection\": \"collection_name\",\n  \"operation\": \"aggregate\",\n  \"pipeline\": [\n    { \"$lookup\": { \"from\": \"other_collection\", \"localField\": \"other_id\", \"foreignField\": \"_id\", \"as\": \"other\" } }\n  ]\n}" },
    Command { title: n("Insert document"), description: n("Insert one document."), category: Category::Data, dialects: &[MongoDb], search: &["inserir dados", "insertOne"], sql: "{\n  \"database\": \"database_name\",\n  \"collection\": \"collection_name\",\n  \"operation\": \"insertOne\",\n  \"document\": { \"name\": \"value\", \"status\": \"active\" }\n}" },
    Command { title: n("Update documents"), description: n("Change fields of the documents that match a filter."), category: Category::Data, dialects: &[MongoDb], search: &["atualizar dados", "updateMany", "$set"], sql: "{\n  \"database\": \"database_name\",\n  \"collection\": \"collection_name\",\n  \"operation\": \"updateMany\",\n  \"filter\": { \"status\": \"active\" },\n  \"update\": { \"$set\": { \"status\": \"archived\" } }\n}" },
    Command { title: n("Delete documents"), description: n("Delete the documents that match a filter."), category: Category::Data, dialects: &[MongoDb], search: &["excluir dados", "deleteMany"], sql: "{\n  \"database\": \"database_name\",\n  \"collection\": \"collection_name\",\n  \"operation\": \"deleteMany\",\n  \"filter\": { \"status\": \"archived\" }\n}" },
    Command { title: n("Collection indexes"), description: n("List the indexes of a collection and how often each is used."), category: Category::Indexes, dialects: &[MongoDb], search: &["índices", "indexStats"], sql: "{\n  \"database\": \"database_name\",\n  \"collection\": \"collection_name\",\n  \"operation\": \"aggregate\",\n  \"pipeline\": [{ \"$indexStats\": {} }]\n}" },
];

fn matches(c: &Command, dialect: Dialect, query: &str, category: Option<Category>) -> bool {
    if !c.dialects.contains(&dialect) || category.is_some_and(|k| k != c.category) {
        return false;
    }
    let q = query.trim().to_lowercase();
    q.is_empty()
        || [c.title, c.description, t_dyn(c.title), t_dyn(c.description), c.category.label(), c.sql].iter().chain(c.search).any(|v| v.to_lowercase().contains(&q))
}

/// Inserts the chosen SQL at the editor's cursor.
pub type InsertSql = Rc<dyn Fn(&str, &mut Window, &mut App)>;

pub struct CommandLibrary {
    dialect: Dialect,
    search: Entity<InputState>,
    category: Option<Category>,
    insert: InsertSql,
    _sub: Subscription,
}

impl CommandLibrary {
    pub fn open(dialect: Dialect, insert: InsertSql, window: &mut Window, cx: &mut App) {
        let view = cx.new(|cx| {
            let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search commands")));
            let sub = cx.subscribe(&search, |_: &mut Self, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) {
                    cx.notify();
                }
            });
            CommandLibrary { dialect, search, category: None, insert, _sub: sub }
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Command library")).w(px(820.)).child(view.clone()));
    }
}

impl Render for CommandLibrary {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value().to_string();
        let list: Vec<&Command> = COMMANDS.iter().filter(|c| matches(c, self.dialect, &query, self.category)).collect();
        let this = cx.entity().downgrade();
        let current = self.category;
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.search)))
                    .child(
                        Button::new("cmd-category")
                            .outline()
                            .small()
                            .label(current.map_or(t("All"), Category::label))
                            .icon(IconName::ChevronDown)
                            .dropdown_menu(move |mut menu, _, _| {
                                for k in std::iter::once(None).chain(Category::ALL.into_iter().map(Some)) {
                                    let this = this.clone();
                                    menu = menu.item(PopupMenuItem::new(k.map_or(t("All"), Category::label)).checked(k == current).on_click(
                                        move |_, _, cx| {
                                            this.update(cx, |v, cx| {
                                                v.category = k;
                                                cx.notify();
                                            })
                                            .ok();
                                        },
                                    ));
                                }
                                menu
                            }),
                    ),
            )
            .child(
                div()
                    .id("cmd-list")
                    .max_h(px(520.))
                    .overflow_y_scroll()
                    .when(list.is_empty(), |el| el.child(div().p_3().text_sm().child(t("No commands for this connection."))))
                    .children(list.into_iter().enumerate().map(|(i, c)| {
                        let insert = self.insert.clone();
                        let sql = c.sql;
                        v_flex()
                            .mb_2()
                            .p_3()
                            .gap_2()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().font_weight(FontWeight::SEMIBOLD).child(t_dyn(c.title)))
                                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(format!("· {}", c.category.label()))),
                            )
                            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(t_dyn(c.description)))
                            .child(div().p_2().rounded_md().bg(cx.theme().secondary).font_family(cx.theme().mono_font_family.clone()).text_sm().child(c.sql))
                            .child(h_flex().justify_end().child(Button::new(("cmd-insert", i)).primary().small().label(t("Insert")).on_click(
                                move |_, window, cx| {
                                    window.close_dialog(cx);
                                    insert(sql, window, cx);
                                },
                            )))
                    })),
            )
    }
}

/// The dialect whose commands a tab offers: MongoDB's SQL mode runs DuckDB SQL.
pub fn catalog_dialect(dialect: Dialect, mongo_sql: bool) -> Dialect {
    if mongo_sql && dialect == MongoDb { DuckDb } else { dialect }
}

/// A command as `/catalog` lists it: title, description, SQL.
pub type CatalogCommand = (&'static str, &'static str, &'static str);

/// The commands `/catalog <query>` offers in the editor.
pub fn catalog(dialect: Dialect, query: &str) -> Vec<CatalogCommand> {
    COMMANDS.iter().filter(|c| matches(c, dialect, query, None)).map(|c| (t_dyn(c.title), t_dyn(c.description), c.sql)).collect()
}

#[cfg(test)]
mod tests {
    use omni_core::Dialect;

    use super::catalog;

    #[test]
    fn every_database_has_examples() {
        for dialect in Dialect::ALL {
            assert!(!catalog(dialect, "").is_empty(), "{dialect:?} has no example in /catalog");
        }
    }
}
