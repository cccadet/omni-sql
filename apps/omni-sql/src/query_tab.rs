//! One query tab: the SQL editor bound to a connection, and the results of
//! its last run below it.

use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, OverviewRulerDecoration, OverviewRulerDecorationCollection, OverviewRulerLane, RopeExt as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::Selectable as _;
use omni_core::{Dialect, ResultSet, ResultState};
use omni_engine::{EditableResult, Engine, Run};
use omni_sql::{RiskKind, RiskLevel, RowEdit};
use parking_lot::Mutex;

use crate::completion::{ConnSlot, SqlCompletion};
use crate::results::ResultTable;
use crate::row_editor::RowEditor;
use crate::workspace::{Cancel, Explain, FormatSql, RunAll, RunStatement};

pub enum QueryTabEvent {
    /// Title, connection or text changed: persist the session.
    Changed,
    /// Open text (an execution plan, a definition) in a new tab.
    Open { title: String, text: String },
    /// A dataset was added to local analysis: reload the DuckDB and S3 tables.
    DatasetsChanged,
    /// Show the query history.
    OpenHistory,
    /// The column comment under the cursor changed (status bar).
    ColumnComment,
}

/// Where a result goes in local analysis.
#[derive(Clone, Copy, PartialEq)]
enum Destination {
    /// A dataset of the DuckDB connection.
    Local,
    /// A copy of its rows S3 queries can join, as `local.<name>`.
    JoinCopy,
    /// Linked for S3 joins: each S3 query reads the rows it needs.
    JoinLink,
}

/// What the results area shows.
#[derive(Clone, Copy, PartialEq)]
enum ResultView {
    Data,
    Messages,
    Plan,
}

pub struct QueryTab {
    pub id: String,
    pub title: String,
    engine: Engine,
    conn: ConnSlot,
    pub editor: Entity<EditorState>,
    /// Diagnostic marks on the editor's scrollbar.
    ruler: OverviewRulerDecorationCollection,
    view: ResultView,
    /// The last EXPLAIN, shown in the Plan view.
    plan: Option<Result<String, String>>,
    plan_loading: bool,
    run: Option<Run>,
    selected_result: usize,
    /// The failed statement was already brought to front for this run.
    shown_failure: bool,
    table: Option<(ResultSet, Entity<TableState<ResultTable>>)>,
    /// Whether the shown result can be edited, once it has finished.
    editable: Option<Result<EditableResult, String>>,
    /// MongoDB tab: run read-only SQL over the collections in DuckDB.
    mongo_sql: bool,
    /// Last values typed for `:name` variables.
    var_values: std::collections::HashMap<String, String>,
    /// Diagnostics shown in the editor, with their conversions.
    diags: crate::sql_diagnostics::Shared,
    /// Comment of the column under the cursor, for the status bar.
    pub column_comment: Option<String>,
    /// Cursor and text length the comment was computed for.
    comment_at: Option<(usize, usize)>,
    _table_sub: Option<Subscription>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<QueryTabEvent> for QueryTab {}

impl Focusable for QueryTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl QueryTab {
    pub fn new(
        engine: Engine,
        id: String,
        title: String,
        conn: Option<String>,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let slot: ConnSlot = Arc::new(Mutex::new(conn));
        let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").default_value(sql));
        let provider = Rc::new(SqlCompletion { engine: engine.clone(), conn: slot.clone() });
        let diags: crate::sql_diagnostics::Shared = Default::default();
        let convert = {
            let (engine, slot) = (engine.clone(), slot.clone());
            Rc::new(crate::sql_diagnostics::ConvertAction {
                placed: diags.clone(),
                dialect: Rc::new(move |_| slot.lock().clone().and_then(|id| engine.connection(&id)).map_or(Dialect::Postgres, |c| c.dialect)),
            })
        };
        let ruler = editor.update(cx, |state, cx| {
            state.lsp_mut().completion_provider = Some(provider);
            state.lsp_mut().code_action_providers.push(convert);
            cx.notify();
            state.create_overview_ruler_decorations_collection(vec![], cx)
        });
        let sub = cx.subscribe(&editor, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.comment_at = None;
                this.check_sql(None, cx);
                cx.emit(QueryTabEvent::Changed);
            }
        });
        let mut this = Self {
            id,
            title,
            engine,
            conn: slot,
            editor,
            ruler,
            view: ResultView::Data,
            plan: None,
            plan_loading: false,
            run: None,
            selected_result: 0,
            shown_failure: false,
            table: None,
            editable: None,
            mongo_sql: false,
            var_values: Default::default(),
            diags,
            column_comment: None,
            comment_at: None,
            _table_sub: None,
            focus: cx.focus_handle(),
            _subs: vec![sub],
        };
        // Also repaints the minimap and the cursor position on scroll and edits.
        let observe = cx.observe(&this.editor, |this: &mut Self, _, cx| {
            this.update_column_comment(cx);
            cx.notify();
        });
        this._subs.push(observe);
        this.check_sql(None, cx);
        this
    }

    /// Dialect diagnostics for the editor text, plus `extra` (a conversion
    /// offered after the database rejected a statement's syntax).
    fn check_sql(&mut self, extra: Option<crate::sql_diagnostics::Placed>, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let mut placed = if self.connection().is_some() && !self.mongo_sql { crate::sql_diagnostics::check(&text, self.dialect()) } else { vec![] };
        placed.extend(extra);
        *self.diags.borrow_mut() = placed.clone();
        self.editor.update(cx, |e, cx| crate::sql_diagnostics::show(e, &placed, cx));
        let (danger, warning) = (cx.theme().danger, cx.theme().warning);
        let marks = placed
            .iter()
            .map(|p| {
                let color = if p.diagnostic.severity == omni_sql::Severity::Error { danger } else { warning };
                OverviewRulerDecoration::new(p.range.clone()).with_lane(OverviewRulerLane::Full).with_color(color)
            })
            .collect();
        self.ruler.set(marks, cx);
    }

    /// After `rs` failed: offer a conversion when the database rejected its syntax.
    fn check_failure(&mut self, rs: &ResultSet, msg: &str, cx: &mut Context<Self>) {
        let Some(d) = omni_sql::syntax_error_diagnostic(&rs.sql, self.dialect(), msg) else { return };
        let text = self.editor.read(cx).value().to_string();
        let stmt = rs.sql.trim();
        let Some(start) = text.find(stmt) else { return };
        let range = start..start + stmt.len();
        self.check_sql(Some(crate::sql_diagnostics::Placed { range: range.clone(), statement: range, diagnostic: d }), cx);
    }

    pub fn connection(&self) -> Option<String> {
        self.conn.lock().clone()
    }

    /// Looks up the comment of the column under the cursor in the cached catalog.
    fn update_column_comment(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let key = (editor.cursor(), editor.value().len());
        if self.comment_at == Some(key) {
            return;
        }
        self.comment_at = Some(key);
        let comment = match self.connection() {
            Some(conn) if crate::settings::Settings::get(cx).column_comments => {
                let text = editor.value().to_string();
                let catalog = self.engine.catalog(&conn);
                omni_sql::column_at(&text, key.0.min(text.len()), self.dialect(), &catalog)
                    .and_then(|c| c.description.filter(|d| !d.trim().is_empty()).map(|d| format!("{}: {}", c.name, d.trim())))
            }
            _ => None,
        };
        if comment != self.column_comment {
            self.column_comment = comment;
            cx.emit(QueryTabEvent::ColumnComment);
        }
    }

    pub fn sql(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    /// The error of the latest run, if it failed.
    pub fn last_error(&self) -> Option<String> {
        self.results().into_iter().find_map(|r| match r.state() {
            ResultState::Failed(msg) => Some(msg.to_string()),
            _ => None,
        })
    }

    /// Replaces the whole SQL (an accepted MCP proposal); undo restores it.
    pub fn replace_sql(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        let sql = sql.to_string();
        self.editor.update(cx, |e, cx| e.replace_all(sql, window, cx));
    }

    pub fn set_connection(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        let old = self.conn.lock().clone();
        if old == id {
            return;
        }
        if let Some(old) = old {
            self.engine.close_session(&old, &self.id);
        }
        *self.conn.lock() = id;
        self.check_sql(None, cx);
        cx.emit(QueryTabEvent::Changed);
        cx.notify();
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.focus(window, cx));
    }

    fn dialect(&self) -> Dialect {
        self.connection().and_then(|id| self.engine.connection(&id)).map_or(Dialect::Postgres, |c| c.dialect)
    }

    /// Selection, else the statement under the cursor.
    fn current_sql(&self, cx: &App) -> String {
        let editor = self.editor.read(cx);
        let selected = editor.selected_text().to_string();
        if !selected.trim().is_empty() {
            return selected;
        }
        let text = editor.value().to_string();
        let cursor = editor.cursor().min(text.len());
        omni_sql::statement_at(&text, cursor, omni_sql::SqlDialect::get(self.dialect()))
            .map(|s| text[s.range].to_string())
            .unwrap_or_default()
    }

    /// MongoDB tab: SQL (with or without `/mongo`) under the cursor or in the
    /// selection is replaced by its native JSON query, without running it.
    /// Returns false when the statement is already JSON.
    fn convert_mongo_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let editor = self.editor.read(cx);
        let text = editor.value().to_string();
        let selection = editor.selected_range();
        let range = if selection.start < selection.end && text.get(selection.clone()).is_some_and(|s| !s.trim().is_empty()) {
            selection
        } else {
            let cursor = editor.cursor().min(text.len());
            match omni_sql::statement_at(&text, cursor, omni_sql::SqlDialect::get(Dialect::MongoDb)) {
                Some(s) => s.range,
                None => return false,
            }
        };
        let statement = text[range.clone()].trim();
        if statement.is_empty() || statement.starts_with('{') {
            return false;
        }
        let sql = omni_sql::mongo_command_sql(statement).unwrap_or(statement);
        let database = self.connection().and_then(|id| self.engine.connection(&id)).and_then(|c| {
            let path = c.endpoint.split_once("://")?.1.split_once('/')?.1.split('?').next()?.to_string();
            Some(path).filter(|p| !p.is_empty())
        });
        match omni_sql::mongo_sql_to_native(sql, database.as_deref(), false) {
            Ok(native) => {
                let replaced = format!("{}{}{}", &text[..range.start], native, &text[range.end..]);
                self.editor.update(cx, |e, cx| e.replace_all(replaced, window, cx));
            }
            Err(e) => window.push_notification(e, cx),
        }
        true
    }

    pub fn run_statement(&mut self, _: &RunStatement, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialect() == Dialect::MongoDb && !self.mongo_sql && self.convert_mongo_sql(window, cx) {
            return;
        }
        let sql = self.current_sql(cx);
        self.confirm_and_run(sql, window, cx);
    }

    pub fn run_all(&mut self, _: &RunAll, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let selected = editor.selected_text().to_string();
        let sql = if selected.trim().is_empty() { editor.value().to_string() } else { selected };
        self.confirm_and_run(sql, window, cx);
    }

    pub fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(run) = &self.run {
            run.cancel.cancel();
        }
        cx.notify();
    }

    pub fn format(&mut self, _: &FormatSql, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.sql(cx);
        let formatted = omni_sql::format_sql_with(&text, self.dialect(), &crate::settings::Settings::get(cx).format);
        if formatted != text {
            self.editor.update(cx, |e, cx| e.replace_all(formatted, window, cx));
        }
    }

    pub fn explain(&mut self, _: &Explain, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.connection() else {
            window.push_notification("Choose a connection first.", cx);
            return;
        };
        let sql = self.current_sql(cx);
        if sql.trim().is_empty() {
            return;
        }
        // The plan shows in the results' Plan view, not in a new tab.
        self.view = ResultView::Plan;
        self.plan_loading = true;
        cx.notify();
        let rx = self.engine.explain(&conn, &self.id, &sql);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update(cx, |this, cx| {
                this.plan_loading = false;
                match result {
                    Ok(Ok(plan)) => this.plan = Some(Ok(plan.text)),
                    Ok(Err(e)) => this.plan = Some(Err(format!("Explain failed: {e:#}"))),
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_commands(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.downgrade();
        let insert: crate::commands::InsertSql = Rc::new(move |sql, window, cx| {
            editor
                .update(cx, |e, cx| {
                    e.insert(sql.to_string(), window, cx);
                    e.focus(window, cx);
                })
                .ok();
        });
        crate::commands::CommandLibrary::open(self.dialect(), insert, window, cx);
    }

    fn confirm_and_run(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        // A confirmation is already waiting: shortcuts must not stack another.
        if sql.trim().is_empty() || window.has_active_dialog(cx) {
            return;
        }
        if self.connection().is_none() {
            window.push_notification("Choose a connection for this tab first.", cx);
            return;
        }
        let names = if self.mongo_sql { vec![] } else { omni_sql::variables(&sql, self.dialect()) };
        if names.is_empty() {
            self.confirm_risk(sql, window, cx);
        } else {
            self.ask_variables(sql, names, window, cx);
        }
    }

    /// Asks a value for each `:name`, then runs the SQL with the values in
    /// place (as quoted text literals). Values are kept for the next run.
    fn ask_variables(&mut self, sql: String, names: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let inputs: Vec<(String, Entity<InputState>)> = names
            .into_iter()
            .map(|name| {
                let value = self.var_values.get(&name).cloned().unwrap_or_default();
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(format!("Value for :{name}")).default_value(value));
                (name, input)
            })
            .collect();
        if let Some((_, first)) = inputs.first() {
            first.update(cx, |s, cx| s.focus(window, cx));
        }
        let this = cx.entity().downgrade();
        let dialect = self.dialect();
        window.open_dialog(cx, move |dialog, _, _| {
            let (this, inputs, sql) = (this.clone(), inputs.clone(), sql.clone());
            let fields = inputs.iter().map(|(name, input)| {
                v_flex().gap_1().child(div().text_sm().child(format!(":{name}"))).child(Input::new(input))
            });
            dialog
                .title("Run")
                .w(px(420.))
                .child(
                    v_flex()
                        .gap_3()
                        .children(fields)
                        .child(div().text_xs().child("Each value is sent as a quoted text literal; the database converts it to the column type.")),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("vars-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("vars-run").primary().label("Run").on_click(move |_, window, cx| {
                            let values: std::collections::HashMap<String, String> =
                                inputs.iter().map(|(n, i)| (n.clone(), i.read(cx).value().to_string())).collect();
                            if values.values().any(|v| v.trim().is_empty()) {
                                window.push_notification("Fill in every variable.", cx);
                                return;
                            }
                            window.close_dialog(cx);
                            let sql = omni_sql::substitute_variables(&sql, dialect, &values);
                            this.update(cx, |tab, cx| {
                                tab.var_values.extend(values);
                                tab.confirm_risk(sql, window, cx);
                            })
                            .ok();
                        })),
                )
        });
    }

    fn confirm_risk(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.connection() else { return };
        let risk = omni_sql::analyze_risk(&sql, self.dialect());
        if risk.level() == RiskLevel::None {
            self.start(conn, sql, window, cx);
            return;
        }
        let env = self.engine.connection(&conn).and_then(|c| c.environment().map(str::to_string));
        let lines: Vec<String> = risk
            .findings
            .iter()
            .map(|f| {
                let what = match f.kind {
                    RiskKind::Truncate => "TRUNCATE removes every row",
                    RiskKind::Drop => "DROP removes the object",
                    RiskKind::DeleteWithoutWhere => "DELETE without WHERE removes every row",
                    RiskKind::UpdateWithoutWhere => "UPDATE without WHERE changes every row",
                    RiskKind::AlterDrop => "ALTER … DROP removes part of the object",
                    RiskKind::MongoUpdate => "update without a filter changes every document",
                    RiskKind::MongoDelete => "delete without a filter removes every document",
                };
                format!("• {what}{}", f.object.as_ref().map(|o| format!(": {o}")).unwrap_or_default())
            })
            .collect();
        let description = format!(
            "{}{}",
            env.map(|e| format!("Connection environment: {e}\n")).unwrap_or_default(),
            lines.join("\n")
        );
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, conn, sql) = (this.clone(), conn.clone(), sql.clone());
            // Own buttons: the default ones dispatch through an anchor that
            // misses the first click.
            alert.title("Run a destructive statement?").description(description.clone()).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("risk-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("risk-run").danger().label("Run").on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        this.update(cx, |tab, cx| tab.start(conn.clone(), sql.clone(), window, cx)).ok();
                    })),
            )
        });
    }

    fn start(&mut self, conn: String, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(old) = &self.run {
            old.cancel.cancel();
        }
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        let notify: omni_engine::Notify = Arc::new(move || {
            let _ = tx.unbounded_send(());
        });
        let run = if self.mongo_sql && self.dialect() == Dialect::MongoDb {
            self.engine.run_mongo_sql(&conn, &sql, notify)
        } else {
            self.engine.run(&conn, &self.id, &sql, notify)
        };
        self.run = Some(run);
        self.view = ResultView::Data;
        self.selected_result = 0;
        self.shown_failure = false;
        self.table = None;
        self.editable = None;
        cx.notify();
        let started = std::time::Instant::now();
        let mut announced = false;
        cx.spawn_in(window, async move |this, cx| {
            while rx.next().await.is_some() {
                // Coalesce bursts of progress into one repaint.
                while rx.try_recv().is_ok() {}
                let updated = this.update_in(cx, |this, window, cx| {
                    this.refresh_results(window, cx);
                    // A long run that finished while the window was in the background.
                    let results = this.results();
                    if !announced && !results.is_empty() && !this.running() && started.elapsed() >= crate::notify::LONG_QUERY {
                        announced = true;
                        let failed = results.iter().any(|r| matches!(r.state(), ResultState::Failed(_)));
                        let secs = started.elapsed().as_secs();
                        let body = format!("{} {} after {secs} s.", this.title, if failed { "failed" } else { "finished" });
                        crate::notify::desktop("Query finished", &body, window, cx);
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn results(&self) -> Vec<ResultSet> {
        self.run.as_ref().map(|r| r.results.lock().clone()).unwrap_or_default()
    }

    fn running(&self) -> bool {
        self.results().iter().any(|r| !r.state().is_finished())
    }

    fn refresh_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let results = self.results();
        // A failure is shown once, as soon as it happens; otherwise follow the
        // running statement while the selected one has nothing to show.
        if let Some(i) = results.iter().position(|r| matches!(r.state(), ResultState::Failed(_))) {
            if !self.shown_failure {
                self.shown_failure = true;
                self.selected_result = i;
                self.table = None;
                if let ResultState::Failed(msg) = results[i].state() {
                    self.check_failure(&results[i], &msg, cx);
                }
            }
        } else if let Some(i) = results.iter().position(|r| r.state() == ResultState::Running)
            && results.get(self.selected_result).is_none_or(|r| r.state().is_finished() && !r.has_columns()) {
                self.selected_result = i;
                self.table = None;
            }
        if let Some(rs) = results.get(self.selected_result).cloned() {
            match &self.table {
                Some((current, table)) if Arc::ptr_eq(&current.sql, &rs.sql) && current.row_count() <= rs.row_count() => {
                    table.update(cx, |t, cx| {
                        t.delegate_mut().sync_columns();
                        t.refresh(cx);
                        cx.notify();
                    });
                }
                _ => {
                    let table = cx.new(|cx| TableState::new(ResultTable::new(rs.clone()), window, cx).cell_selectable(true));
                    let sub = cx.subscribe_in(&table, window, |this, _, event: &TableEvent, window, cx| {
                        if let TableEvent::DoubleClickedCell(row, col) = event {
                            this.edit_row(*row, Some(*col), window, cx);
                        }
                    });
                    self._table_sub = Some(sub);
                    self.editable = None;
                    self.table = Some((rs, table));
                }
            }
        }
        self.update_editability(cx);
        cx.notify();
    }

    /// Once the shown result has finished, decides whether it can be edited
    /// and enables the grid's row actions.
    fn update_editability(&mut self, cx: &mut Context<Self>) {
        let Some((rs, _)) = &self.table else { return };
        if self.editable.is_some() || !rs.has_columns() || !matches!(rs.state(), ResultState::Done | ResultState::Truncated) {
            return;
        }
        let Some(conn) = self.connection() else { return };
        let editable = self.engine.editability(&conn, rs);
        // Columns of the source table that reference another table's key get a link.
        if let (Ok(target), Some((_, table))) = (&editable, &self.table) {
            let keys: Vec<Option<omni_core::ColumnRef>> = target
                .columns
                .iter()
                .map(|c| c.as_ref().and_then(|name| target.table_columns.iter().find(|t| &t.name == name)).and_then(|t| t.foreign_key_to.clone()))
                .collect();
            if keys.iter().any(Option::is_some) {
                let this = cx.entity().downgrade();
                let open: crate::results::OnRelated = Rc::new(move |row, col, window, cx| {
                    this.update(cx, |this, cx| this.open_related(row, col, window, cx)).ok();
                });
                table.update(cx, |t, cx| {
                    t.delegate_mut().set_foreign_keys(keys, open);
                    cx.notify();
                });
            }
        }
        if let (Ok(target), Some((_, table))) = (&editable, &self.table) {
            let columns: Vec<bool> = target.columns.iter().map(Option::is_some).collect();
            table.update(cx, |t, cx| {
                t.delegate_mut().set_editable(columns);
                cx.notify();
            });
        }
        self.editable = Some(editable);
        cx.notify();
    }

    /// Shows the row the foreign-key cell (`row`, `col`) points to.
    fn open_related(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(conn), Some((rs, table))) = (self.connection(), &self.table) else { return };
        let Some(target) = table.read(cx).delegate().foreign_key(col).cloned() else { return };
        let value = rs.cell_value(row, col);
        let title = format!("{}.{} · {} = {}", target.schema, target.table, target.column, value.to_display());
        let rx = self.engine.lookup_related(&conn, target, value);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |_, window, cx| match result {
                Ok(Ok((sql, rs))) => {
                    let tab = cx.entity().downgrade();
                    let open: crate::related::OpenSql = Rc::new(move |sql, _, cx| {
                        tab.update(cx, |_, cx| cx.emit(QueryTabEvent::Open { title: "Related".into(), text: sql })).ok();
                    });
                    crate::related::show(title, sql, rs, open, window, cx)
                }
                Ok(Err(e)) => window.push_notification(format!("{e:#}"), cx),
                Err(_) => {}
            })
            .ok();
        })
        .detach();
    }

    /// Row of the selected cell, for the row buttons.
    fn selected_row(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<usize> {
        let row = self.table.as_ref().and_then(|(_, t)| t.read(cx).selected_cell().map(|(r, _)| r));
        if row.is_none() {
            window.push_notification("Select a cell of the row first.", cx);
        }
        row
    }

    fn edit_target(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<(String, EditableResult, ResultSet)> {
        let (rs, _) = self.table.as_ref()?;
        match &self.editable {
            Some(Ok(t)) => Some((self.connection()?, t.clone(), rs.clone())),
            Some(Err(reason)) => {
                window.push_notification(format!("This result cannot be edited: {reason}"), cx);
                None
            }
            None => None,
        }
    }

    fn edit_row(&mut self, row: usize, col: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((conn, target, rs)) = self.edit_target(window, cx) else { return };
        let focus = col.and_then(|c| target.columns.get(c).cloned().flatten());
        let this = cx.entity().downgrade();
        RowEditor::open(self.engine.clone(), conn, target, Some((rs, row)), focus, window, cx, move |window, cx| {
            this.update(cx, |tab, cx| tab.rerun_shown(window, cx)).ok();
        });
    }

    fn insert_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((conn, target, _)) = self.edit_target(window, cx) else { return };
        let this = cx.entity().downgrade();
        RowEditor::open(self.engine.clone(), conn, target, None, None, window, cx, move |window, cx| {
            this.update(cx, |tab, cx| tab.rerun_shown(window, cx)).ok();
        });
    }

    fn delete_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((conn, target, rs)) = self.edit_target(window, cx) else { return };
        let key = target.row_key(&rs, row);
        let described = key.iter().map(|(k, v)| format!("{k} = {}", v.to_display())).collect::<Vec<_>>().join(", ");
        let description = format!("Delete the row of {} where {described}?", target.table);
        let (this, engine) = (cx.entity().downgrade(), self.engine.clone());
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, engine, conn, target, key) = (this.clone(), engine.clone(), conn.clone(), target.clone(), key.clone());
            alert.title("Delete row?").description(description.clone()).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("delete-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("delete-run").danger().label("Delete").on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        let rx = engine.apply_edit(&conn, &target, RowEdit::Delete { key: key.clone() });
                        let this = this.clone();
                        window
                            .spawn(cx, async move |cx| {
                                let result = rx.await;
                                cx.update(|window, cx| match result {
                                    Ok(Ok(_)) => {
                                        this.update(cx, |tab, cx| tab.rerun_shown(window, cx)).ok();
                                    }
                                    Ok(Err(e)) => window.push_notification(format!("Delete failed: {e:#}"), cx),
                                    Err(_) => {}
                                })
                                .ok();
                            })
                            .detach();
                    })),
            )
        });
    }

    /// Runs the shown statement again to show the table after an edit.
    fn rerun_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(conn), Some((rs, _))) = (self.connection(), &self.table) else { return };
        let sql = rs.sql.to_string();
        self.start(conn, sql, window, cx);
    }

    fn select_result(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_result = ix;
        self.table = None;
        self.refresh_results(window, cx);
    }

    fn export_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((rs, _)) = &self.table else { return };
        let rs = rs.clone();
        let on_done: crate::csv_dialog::OnDelimiter = Rc::new(move |delimiter, window, cx| Self::write_csv(rs.clone(), delimiter, window, cx));
        crate::csv_dialog::CsvOptions::open(self.engine.clone(), None, on_done, window, cx);
    }

    fn write_csv(rs: ResultSet, delimiter: String, window: &mut Window, cx: &mut App) {
        let path = cx.prompt_for_new_path(&std::env::current_dir().unwrap_or_default(), Some("result.csv"));
        window.spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = path.await else { return };
            let res = (|| -> anyhow::Result<usize> {
                let file = std::fs::File::create(&path)?;
                let mut w = arrow::csv::WriterBuilder::new().with_header(true).with_delimiter(delimiter.as_bytes()[0]).build(file);
                let mut n = 0;
                rs.for_each_batch(|b| {
                    n += b.num_rows();
                    Ok(w.write(b)?)
                })?;
                Ok(n)
            })();
            cx.update(|window, cx| match res {
                Ok(n) => window.push_notification(format!("Exported {n} rows to {}", path.display()), cx),
                Err(e) => window.push_notification(format!("Export failed: {e:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Asks for a dataset name, then sends the shown result to `to`.
    fn send_to_analysis(&mut self, to: Destination, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(conn), Some((rs, _))) = (self.connection(), &self.table) else { return };
        let rs = rs.clone();
        let suggested: String = self.title.chars().map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
        let name = cx.new(|cx| InputState::new(window, cx).default_value(suggested.trim_matches('_').to_string()));
        let (title, note) = match to {
            Destination::Local => ("Copy into DuckDB", "Every row of this result becomes a table of the DuckDB connection. A result cut short by the memory limit is read again from its connection, in full."),
            Destination::JoinCopy => ("Copy for S3 joins", "The statement runs again on its connection and its rows are copied, for this session, as local.<name> in S3 queries."),
            Destination::JoinLink => ("Link for S3 joins", "Only its columns are read now. Each S3 query that uses local.<name> reads the rows it needs from the connection, with its filters and join keys."),
        };
        let engine = self.engine.clone();
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let (name, engine, this, rs, conn) = (name.clone(), engine.clone(), this.clone(), rs.clone(), conn.clone());
            dialog
                .title(title)
                .w(px(460.))
                .child(v_flex().gap_2().child(div().text_sm().child(note)).child(Input::new(&name)))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("to-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("to-ok").primary().label(title).on_click(move |_, window, cx| {
                            let name = name.read(cx).value().trim().to_string();
                            if name.is_empty() {
                                return;
                            }
                            window.close_dialog(cx);
                            let rx = match to {
                                Destination::Local => engine.import_result(&conn, &rs, &name),
                                _ => engine.add_join_table(&conn, &rs.sql, &name, to == Destination::JoinLink),
                            };
                            window.push_notification(format!("{title}: {name}…"), cx);
                            let this = this.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    let result = rx.await;
                                    this.update_in(cx, |_, window, cx| match result {
                                        Ok(Ok(d)) => {
                                            let what = if d.linked { "linked".to_string() } else { format!("{} rows", d.row_count) };
                                            window.push_notification(format!("{} ready: {what}", d.relation_name), cx);
                                            cx.emit(QueryTabEvent::DatasetsChanged);
                                        }
                                        Ok(Err(e)) => window.push_notification(format!("{title} failed: {e:#}"), cx),
                                        Err(_) => {}
                                    })
                                    .ok();
                                })
                                .detach();
                        })),
                )
        });
    }

    fn open_history(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(QueryTabEvent::OpenHistory);
    }

    fn run_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_all(&RunAll, window, cx);
    }

    fn format_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.format(&FormatSql, window, cx);
    }

    /// Line and column of the cursor, from 1, for the status bar.
    pub fn line_col(&self, cx: &App) -> (u32, u32) {
        let e = self.editor.read(cx);
        let p = e.text().offset_to_position(e.cursor().min(e.text().len()));
        (p.line + 1, p.character + 1)
    }

    /// Run (or Cancel while running), EXPLAIN; on the right Analyze locally
    /// and the tab's menu, as in the old app.
    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running();
        let has_conn = self.connection().is_some();
        let run: AnyElement = if running {
            Button::new("cancel")
                .danger()
                .small()
                .icon(IconName::Square)
                .label("Cancel")
                .tooltip("Cancel (Ctrl+Shift+C)")
                .on_click(cx.listener(|this, _, window, cx| this.cancel(&Cancel, window, cx)))
                .into_any_element()
        } else {
            div()
                .id("run")
                .flex()
                .items_center()
                .gap_2()
                .h(px(28.))
                .px_3()
                .rounded_md()
                .bg(crate::chrome::amber())
                .text_color(black())
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .when(has_conn, |d| d.cursor_pointer().hover(|s| s.bg(rgb(0xffc94d))))
                .when(!has_conn, |d| d.opacity(0.5))
                .child(Icon::new(IconName::Play).xsmall())
                .child("Run")
                .child(div().text_xs().font_weight(FontWeight::NORMAL).opacity(0.7).child("Ctrl+↵"))
                .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Run statement or selection (Ctrl+Enter)").build(window, cx))
                .on_click(cx.listener(|this, _, window, cx| this.run_statement(&RunStatement, window, cx)))
                .into_any_element()
        };
        let local = matches!(self.dialect(), Dialect::DuckDb | Dialect::S3);
        let ready = self.table.as_ref().is_some_and(|(rs, _)| rs.has_columns() && rs.state().is_finished());
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(run)
            .child(
                Button::new("explain")
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::Wrench))
                    .label("EXPLAIN")
                    .tooltip("Show the plan of the statement (Ctrl+E)")
                    .disabled(!has_conn || running)
                    .on_click(cx.listener(|this, _, window, cx| this.explain(&Explain, window, cx))),
            )
            .when(self.dialect() == Dialect::MongoDb, |el| {
                el.child(
                    Button::new("mongo-sql")
                        .ghost()
                        .small()
                        .label("SQL mode")
                        .selected(self.mongo_sql)
                        .tooltip("Run read-only SQL over the collections (DuckDB). Off: SQL is converted to a MongoDB query.")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mongo_sql = !this.mongo_sql;
                            cx.notify();
                        })),
                )
            })
            .child(div().flex_1())
            .when(!local, |el| {
                let view = cx.entity().downgrade();
                // Mongo SQL mode's statement runs in DuckDB, not on the connection.
                let rerunnable = !(self.mongo_sql && self.dialect() == Dialect::MongoDb);
                let linked = crate::settings::Settings::get(cx).linked_tables;
                el.child(
                    Button::new("analyze")
                        .outline()
                        .small()
                        .icon(crate::chrome::dialect_icon(Dialect::DuckDb))
                        .label("Analyze locally")
                        .tooltip(if ready { "Send this result to local analysis (DuckDB)" } else { "Run a query first" })
                        .disabled(!ready || running)
                        .dropdown_menu(move |menu, _, _| {
                            let item = |label: &'static str, to: Destination| {
                                let view = view.clone();
                                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| this.send_to_analysis(to, window, cx)).ok();
                                })
                            };
                            menu.item(item("Copy into DuckDB…", Destination::Local)).when(rerunnable, |menu| {
                                menu.separator()
                                    .item(item("Copy for S3 joins…", Destination::JoinCopy))
                                    .when(linked, |menu| menu.item(item("Link for S3 joins…", Destination::JoinLink)))
                            })
                        }),
                )
            })
            .child({
                let view = cx.entity().downgrade();
                Button::new("more")
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::EllipsisVertical))
                    .tooltip("More actions")
                    .dropdown_menu(move |menu, _, _| {
                        let item = |label: &'static str, f: fn(&mut QueryTab, &mut Window, &mut Context<QueryTab>)| {
                            let view = view.clone();
                            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                view.update(cx, |this, cx| f(this, window, cx)).ok();
                            })
                        };
                        menu.item(item("Run script (F5)", Self::run_script))
                            .item(item("Format SQL (Ctrl+Alt+L)", Self::format_menu))
                            .separator()
                            .item(item("Command library…", Self::open_commands))
                            .item(item("History…", Self::open_history))
                    })
            })
    }

    fn result_label(i: usize, r: &ResultSet) -> String {
        match r.state() {
            ResultState::Failed(_) => format!("Statement {} · failed", i + 1),
            ResultState::Running => format!("Statement {} · running", i + 1),
            ResultState::Cancelled => format!("Statement {} · cancelled", i + 1),
            _ if r.has_columns() => format!("Statement {} · {} rows", i + 1, r.row_count()),
            _ => format!("Statement {} · {} affected", i + 1, r.rows_affected().unwrap_or(0)),
        }
    }

    /// Data / Messages / Plan, the run's state with its row count (the only
    /// place it is shown), and the row actions.
    fn render_results(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let results = self.results();
        if !results.is_empty() && self.table.is_none() {
            self.refresh_results(window, cx);
        }
        let selected = self.selected_result.min(results.len().saturating_sub(1));
        let rs = results.get(selected).cloned();
        let theme = cx.theme().clone();
        let amber = crate::chrome::amber();
        let view_tab = |id: &'static str, view: ResultView, label: &'static str, icon: Lucide, cx: &mut Context<Self>| {
            let active = self.view == view;
            div()
                .id(id)
                .h_full()
                .px_2()
                .flex()
                .items_center()
                .gap_1p5()
                .text_sm()
                .border_b_2()
                .border_color(if active { amber } else { transparent_black() })
                .text_color(if active { theme.foreground } else { theme.muted_foreground })
                .when(active, |d| d.font_weight(FontWeight::SEMIBOLD))
                .cursor_pointer()
                .child(Icon::new(icon).small())
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.view = view;
                    cx.notify();
                }))
        };
        let (status_icon, status_color, status) = match rs.as_ref().map(|r| r.state()) {
            None => (None, theme.muted_foreground, String::new()),
            Some(ResultState::Running) => (Some(Lucide::LoaderCircle), theme.muted_foreground, format!("Running… {} rows", rs.as_ref().map_or(0, |r| r.row_count()))),
            Some(ResultState::Failed(_)) => (Some(Lucide::CircleX), theme.danger, "Failed".into()),
            Some(ResultState::Cancelled) => (Some(Lucide::CircleX), theme.muted_foreground, format!("Cancelled after {} rows", rs.as_ref().map_or(0, |r| r.row_count()))),
            Some(state) => {
                let r = rs.as_ref().expect("result");
                let ms = r.elapsed().as_millis();
                let count = if r.has_columns() { format!("{} rows", r.row_count()) } else { format!("{} rows affected", r.rows_affected().unwrap_or(0)) };
                let note = if state == ResultState::Truncated { " (memory limit reached; more rows on the server)" } else { "" };
                (Some(Lucide::CircleCheck), theme.success, format!("Completed · {ms} ms · {count}{note}"))
            }
        };
        let statements = (results.len() > 1).then(|| {
            let view = cx.entity().downgrade();
            let labels: Vec<String> = results.iter().enumerate().map(|(i, r)| Self::result_label(i, r)).collect();
            Button::new("statement")
                .ghost()
                .xsmall()
                .label(format!("Statement {} of {}", selected + 1, results.len()))
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |mut menu, _, _| {
                    for (i, label) in labels.iter().enumerate() {
                        let view = view.clone();
                        menu = menu.item(PopupMenuItem::new(label.clone()).checked(i == selected).on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| this.select_result(i, window, cx)).ok();
                        }));
                    }
                    menu
                })
        });
        let has_rows = rs.as_ref().is_some_and(|r| r.has_columns());
        let actions = h_flex()
            .gap_1()
            .when_some(match &self.editable {
                Some(Ok(t)) if self.view == ResultView::Data => Some(format!("{}.{}", t.schema, t.table)),
                _ => None,
            }, |el, table| {
                el.child(
                    Button::new("insert-row")
                        .outline()
                        .small()
                        .icon(IconName::Plus)
                        .label("Add row")
                        .tooltip(format!("Insert a row into {table}"))
                        .on_click(cx.listener(|this, _, window, cx| this.insert_row(window, cx))),
                )
                .child(
                    Button::new("edit-row")
                        .ghost()
                        .small()
                        .icon(Icon::new(Lucide::Pencil))
                        .tooltip("Edit the selected row (or double-click a cell)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(row) = this.selected_row(window, cx) {
                                this.edit_row(row, None, window, cx);
                            }
                        })),
                )
                .child(
                    Button::new("delete-row")
                        .ghost()
                        .small()
                        .icon(Icon::new(Lucide::Trash))
                        .tooltip("Delete the selected row")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(row) = this.selected_row(window, cx) {
                                this.delete_row(row, window, cx);
                            }
                        })),
                )
            })
            .child(
                Button::new("export")
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::Download))
                    .tooltip("Export CSV")
                    .disabled(!has_rows)
                    .on_click(cx.listener(|this, _, window, cx| this.export_csv(window, cx))),
            );
        let header = h_flex()
            .h(px(38.))
            .flex_shrink_0()
            .px_3()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(view_tab("view-data", ResultView::Data, "Data", Lucide::Table, cx))
            .child(view_tab("view-messages", ResultView::Messages, "Messages", Lucide::MessageSquare, cx))
            .child(view_tab("view-plan", ResultView::Plan, "Plan", Lucide::Network, cx))
            .children(statements)
            .child(
                h_flex()
                    .gap_1p5()
                    .min_w_0()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .children(status_icon.map(|i| Icon::new(i).small().text_color(status_color)))
                    .child(div().truncate().child(status)),
            )
            .child(div().flex_1())
            .child(actions);
        let body: AnyElement = match self.view {
            ResultView::Data => self.render_data(rs.as_ref(), cx),
            ResultView::Messages => self.render_messages(&results, cx),
            ResultView::Plan => self.render_plan(cx),
        };
        v_flex().size_full().child(header).child(div().flex_1().min_h_0().child(body)).into_any_element()
    }

    fn render_data(&self, rs: Option<&ResultSet>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some(rs) = rs else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child("Run a query with Ctrl+Enter")
                .into_any_element();
        };
        match (rs.state(), &self.table) {
            (ResultState::Failed(msg), _) => div().p_3().text_color(theme.danger).child(msg).into_any_element(),
            (_, Some((_, table))) if rs.has_columns() => {
                let shortcuts = "Arrow keys, Home/End and Page Up/Down move between cells. Double-click a cell to edit its row. Escape clears the selection.";
                let editable: Option<AnyElement> = match &self.editable {
                    Some(Ok(t)) => Some(div().child(format!("Editable: {}.{}", t.schema, t.table)).into_any_element()),
                    Some(Err(reason)) => Some(
                        div()
                            .id("read-only")
                            .max_w(px(520.))
                            .truncate()
                            .child(format!("Read-only: {reason}"))
                            .tooltip({
                                let reason = reason.clone();
                                move |window, cx| gpui_kit::component::tooltip::Tooltip::new(reason.clone()).build(window, cx)
                            })
                            .into_any_element(),
                    ),
                    None => None,
                };
                v_flex()
                    .size_full()
                    .child(
                        h_flex()
                            .h(px(26.))
                            .flex_shrink_0()
                            .px_3()
                            .gap_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .border_b_1()
                            .border_color(theme.border)
                            .child(div().flex_1().min_w_0().children(editable))
                            .child(
                                h_flex()
                                    .id("shortcuts")
                                    .gap_1()
                                    .cursor_default()
                                    .child(Icon::new(Lucide::Info).xsmall())
                                    .child("Shortcuts")
                                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(shortcuts).build(window, cx)),
                            ),
                    )
                    .child(
                        div().flex_1().min_h_0().child(
                            DataTable::new(table)
                                .stripe(true)
                                .with_size(if crate::settings::Settings::get(cx).compact { gpui_kit::component::Size::XSmall } else { gpui_kit::component::Size::Small }),
                        ),
                    )
                    .into_any_element()
            }
            _ => div().p_3().text_color(theme.muted_foreground).child(rs.messages().join("\n")).into_any_element(),
        }
    }

    /// Every statement of the run with its outcome and the database's messages.
    fn render_messages(&self, results: &[ResultSet], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if results.is_empty() {
            return div().p_3().text_color(theme.muted_foreground).child("No messages yet.").into_any_element();
        }
        div()
            .id("messages")
            .size_full()
            .overflow_y_scroll()
            .p_3()
            .child(v_flex().gap_3().children(results.iter().enumerate().map(|(i, r)| {
                let sql: String = r.sql.trim().lines().next().unwrap_or("").chars().take(160).collect();
                let failed = match r.state() {
                    ResultState::Failed(msg) => Some(msg.to_string()),
                    _ => None,
                };
                v_flex()
                    .gap_1()
                    .text_sm()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("{} · {} ms", Self::result_label(i, r), r.elapsed().as_millis())))
                    .child(div().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(sql))
                    .children(failed.map(|m| div().text_color(theme.danger).child(m)))
                    .children(r.messages().into_iter().map(|m| div().child(m)))
            })))
            .into_any_element()
    }

    fn render_plan(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = |text: &'static str| div().p_3().text_color(theme.muted_foreground).child(text).into_any_element();
        if self.plan_loading {
            return muted("Running EXPLAIN…");
        }
        match &self.plan {
            None => muted("EXPLAIN (Ctrl+E) shows here the plan of the statement under the cursor."),
            Some(Err(e)) => div().p_3().text_color(theme.danger).child(e.clone()).into_any_element(),
            Some(Ok(text)) => {
                let lines: Vec<String> = text.lines().map(str::to_string).collect();
                let open = text.clone();
                v_flex()
                    .size_full()
                    .child(
                        h_flex().px_3().pt_2().justify_end().child(
                            Button::new("plan-open")
                                .ghost()
                                .xsmall()
                                .label("Open in a tab")
                                .on_click(cx.listener(move |_, _, _, cx| cx.emit(QueryTabEvent::Open { title: "Plan".into(), text: open.clone() }))),
                        ),
                    )
                    .child(
                        div()
                            .id("plan")
                            .flex_1()
                            .min_h_0()
                            .overflow_scroll()
                            .px_3()
                            .pb_3()
                            .font_family(theme.mono_font_family.clone())
                            .text_sm()
                            .children(lines.into_iter().map(|l| div().whitespace_nowrap().child(if l.is_empty() { " ".to_string() } else { l }))),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for QueryTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let results = self.render_results(window, cx);
        let minimap = crate::chrome::minimap(&self.editor, cx);
        v_flex()
            .key_context("QueryTab")
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(Self::run_statement))
            .on_action(cx.listener(Self::run_all))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::format))
            .on_action(cx.listener(Self::explain))
            .child(self.render_toolbar(cx))
            .child(
                v_resizable("query-split")
                    .child(
                        resizable_panel().size(px(360.)).child(
                            h_flex()
                                .size_full()
                                .child(div().flex_1().min_w_0().h_full().child(Editor::new(&self.editor).bordered(false).h_full()))
                                .child(minimap),
                        ),
                    )
                    .child(resizable_panel().child(results)),
            )
    }
}
