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
const ALL: &[Dialect] = &[Postgres, MySql, MariaDb, SqlServer, Oracle, Jdbc, Odbc, FlightSql];
const MYSQL: &[Dialect] = &[MySql, MariaDb];
/// ANSI commands SQLite also accepts (it has no GRANT nor sessions).
const PORTABLE: &[Dialect] = &[Postgres, MySql, MariaDb, SqlServer, Oracle, Jdbc, Odbc, FlightSql, Sqlite];

const COMMANDS: &[Command] = &[
    Command { title: n("Insert row"), description: n("Insert a row with explicit columns and values."), category: Category::Data, dialects: PORTABLE, search: &["inserir dados", "inserir linha", "insert into"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value);" },
    Command { title: n("Create table"), description: n("Create a table with primary key and required columns."), category: Category::Schema, dialects: PORTABLE, search: &["criar tabela", "ddl"], sql: "CREATE TABLE table_name (\n  id INTEGER NOT NULL,\n  name VARCHAR(255) NOT NULL,\n  CONSTRAINT pk_table_name PRIMARY KEY (id)\n);" },
    Command { title: n("Add column"), description: n("Add a column to an existing table."), category: Category::Schema, dialects: PORTABLE, search: &["adicionar coluna", "alter table"], sql: "ALTER TABLE table_name\nADD COLUMN column_name VARCHAR(255);" },
    Command { title: n("Create index"), description: n("Create an index for frequently filtered columns."), category: Category::Indexes, dialects: PORTABLE, search: &["criar índice", "performance"], sql: "CREATE INDEX idx_table_column\nON table_name (column_name);" },
    Command { title: n("Transaction"), description: n("Execute changes atomically with commit or rollback."), category: Category::Transactions, dialects: PORTABLE, search: &["transação", "commit", "rollback"], sql: "BEGIN;\n\n-- SQL statements\n\nCOMMIT;\n-- ROLLBACK;" },
    Command { title: n("Update rows"), description: n("Update selected rows using an explicit predicate."), category: Category::Data, dialects: PORTABLE, search: &["atualizar dados", "update where"], sql: "UPDATE table_name\nSET column_name = value\nWHERE id = value;" },
    Command { title: n("Delete rows"), description: n("Delete selected rows using an explicit predicate."), category: Category::Data, dialects: PORTABLE, search: &["excluir dados", "delete where"], sql: "DELETE FROM table_name\nWHERE id = value;" },
    Command { title: n("Upsert"), description: n("Insert a row or update it on key conflict."), category: Category::Data, dialects: &[Sqlite], search: &["insert conflict", "atualizar ou inserir"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value)\nON CONFLICT (id) DO UPDATE\nSET column_name = excluded.column_name;" },
    Command { title: n("Integrity check"), description: n("Check the SQLite file for corruption and broken foreign keys."), category: Category::Diagnostics, dialects: &[Sqlite], search: &["integridade", "corrupção", "foreign key"], sql: "PRAGMA integrity_check;\nPRAGMA foreign_key_check;" },
    Command { title: n("Upsert"), description: n("Insert a row or update it on key conflict."), category: Category::Data, dialects: &[Postgres], search: &["insert conflict", "atualizar ou inserir"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value)\nON CONFLICT (id) DO UPDATE\nSET column_name = EXCLUDED.column_name;" },
    Command { title: n("Upsert"), description: n("Insert a row or update it on duplicate key."), category: Category::Data, dialects: MYSQL, search: &["insert duplicate", "atualizar ou inserir"], sql: "INSERT INTO table_name (id, column_name)\nVALUES (value, value)\nON DUPLICATE KEY UPDATE\ncolumn_name = VALUES(column_name);" },
    Command { title: n("Upsert with MERGE"), description: n("Update a matching row or insert a new one."), category: Category::Data, dialects: &[SqlServer], search: &["merge", "atualizar ou inserir"], sql: "MERGE INTO table_name AS target\nUSING (VALUES (value, value)) AS source (id, column_name)\nON target.id = source.id\nWHEN MATCHED THEN UPDATE SET column_name = source.column_name\nWHEN NOT MATCHED THEN INSERT (id, column_name) VALUES (source.id, source.column_name);" },
    Command { title: n("Grant read access"), description: n("Grant SELECT permission on a table."), category: Category::Security, dialects: ALL, search: &["permissão", "permission", "grant"], sql: "GRANT SELECT ON table_name TO user_name;" },
    Command { title: n("Active sessions"), description: n("Inspect active PostgreSQL sessions and SQL statements."), category: Category::Diagnostics, dialects: &[Postgres], search: &["sessões", "locks", "SQL em execução"], sql: "SELECT pid, usename, state, wait_event_type, wait_event, query_start, query\nFROM pg_stat_activity\nWHERE state <> 'idle'\nORDER BY query_start;" },
    Command { title: n("Active sessions"), description: n("Inspect active MySQL or MariaDB sessions."), category: Category::Diagnostics, dialects: MYSQL, search: &["sessões", "processos", "SQL em execução"], sql: "SHOW FULL PROCESSLIST;" },
    Command { title: n("Active requests"), description: n("Inspect SQL Server requests currently executing."), category: Category::Diagnostics, dialects: &[SqlServer], search: &["sessões", "requests", "SQL em execução"], sql: "SELECT session_id, status, command, wait_type, start_time\nFROM sys.dm_exec_requests\nWHERE session_id <> @@SPID;" },
    Command { title: n("Active sessions"), description: n("Inspect active Oracle user sessions."), category: Category::Diagnostics, dialects: &[Oracle], search: &["sessões", "locks", "SQL em execução"], sql: "SELECT sid, serial#, username, status, event, sql_id\nFROM v$session\nWHERE type = 'USER' AND status = 'ACTIVE';" },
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
                            .child(div().p_2().rounded_md().bg(cx.theme().secondary).font_family("monospace").text_sm().child(c.sql))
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

/// A command as `/catalog` lists it: title, description, SQL.
pub type CatalogCommand = (&'static str, &'static str, &'static str);

/// The commands `/catalog <query>` offers in the editor.
pub fn catalog(dialect: Dialect, query: &str) -> Vec<CatalogCommand> {
    COMMANDS.iter().filter(|c| matches(c, dialect, query, None)).map(|c| (t_dyn(c.title), t_dyn(c.description), c.sql)).collect()
}
