//! One query tab: the SQL editor bound to a connection, and the results of
//! its last run below it.

use crate::i18n::{t, tr};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};


use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, RopeExt as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::table::{DataTable, TableDelegate as _, TableEvent, TableState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::Selectable as _;
use omni_core::{Dialect, ResultSet, ResultState};
use omni_engine::{EditableResult, Engine, Run};
use omni_sql::RowEdit;
use parking_lot::Mutex;

use crate::completion::{ConnSlot, SqlCompletion};
use crate::results::ResultTable;
use crate::row_editor::RowEditor;
use crate::workspace::{Cancel, Explain, FormatSql, PreviewCte, RunAll, RunStatement};

/// One blank row above each line that starts a CTE, for its "Preview" lens.
struct CteSpacers(Rc<std::cell::RefCell<Vec<usize>>>);

impl gpui_kit::component::input::SpacerProvider for CteSpacers {
    fn spacers(&self, lines: std::ops::Range<usize>, _: &App) -> Vec<gpui_kit::component::input::Spacer> {
        self.0.borrow().iter().filter(|l| lines.contains(l)).map(|&l| gpui_kit::component::input::Spacer::above(l, 1)).collect()
    }
}

/// What was asked for while the grid had pending changes.
type AfterDiscard = Rc<dyn Fn(&mut Window, &mut App)>;

pub enum QueryTabEvent {
    /// Title, connection or text changed: persist the session.
    Changed,
    /// Open text (an execution plan, a definition) in a new tab.
    Open { title: String, text: String },
    /// A dataset was added to local analysis: reload the DuckDB and S3 tables.
    DatasetsChanged,
    /// Open a local dataset in a new tab.
    OpenDataset(String),
    /// Show the query history.
    OpenHistory,
    /// Keep the tab's SQL in an analysis.
    SaveToAnalysis,
    /// The column comment under the cursor changed (status bar).
    ColumnComment,
    /// Open a saved `.sql` file in a new tab.
    OpenFile { title: String, sql: String, path: String },
    /// A run failed on this connection: check whether it still answers.
    /// With the error, as it may be the password.
    RunFailed(String, String),
    /// A finished run changed the catalog of this connection (DDL).
    SchemaChanged(String),
    /// A run taught the cached catalog of this connection something new.
    CatalogLearned,
}

/// The LIMIT offered for a query that would read a lot.
const ADDED_LIMIT: u64 = 100;

/// A warning's title, text, server message and page that solves it.
pub fn run_warning_text(warning: &omni_core::RunWarning) -> (&'static str, String, Option<String>, Option<String>) {
    use omni_core::RunWarning;
    match warning {
        RunWarning::MissingIndex { message, create_url } => {
            (t("This query needs an index"), t("Firestore refuses it until a composite index exists. Creating one takes a few minutes and is done in Google's console.").to_string(), Some(message.clone()), create_url.clone())
        }
        RunWarning::ManyReads { at_least } => {
            (t("This query reads many documents"), tr!("It can read {count} documents or more, and Google charges for each one.", count = at_least), None, None)
        }
    }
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
    /// (line, color) of each diagnostic, for the minimap's right edge.
    marks: Vec<(usize, Hsla)>,
    view: ResultView,
    /// The last EXPLAIN, shown in the Plan view.
    plan: Option<Result<String, String>>,
    plan_loading: bool,
    run: Option<Run>,
    selected_result: usize,
    /// The failed statement was already brought to front for this run.
    shown_failure: bool,
    /// The run has no statement yet: its session is still being opened.
    connecting: bool,
    /// The query being checked before it runs: dropped to cancel it.
    checking: Option<Task<()>>,
    table: Option<(ResultSet, Entity<TableState<ResultTable>>)>,
    /// Whether the shown result can be edited, once it has finished.
    editable: Option<Result<EditableResult, String>>,
    /// MongoDB tab: run read-only SQL over the collections in DuckDB.
    mongo_sql: bool,
    /// The same, for the editor's `/catalog`.
    catalog_mongo_sql: Arc<AtomicBool>,
    /// The results are the preview of this CTE (name as written).
    cte_preview: Option<String>,
    /// CTE names that get a "Preview" lens, and the lines the editor keeps a
    /// blank row above for them.
    cte_names: Vec<std::ops::Range<usize>>,
    /// The MongoDB query the editor was filled with, while nobody changed it.
    starter: Option<String>,
    cte_lines: Rc<std::cell::RefCell<Vec<usize>>>,
    /// MongoDB results: show the documents as trees instead of the grid.
    doc_view: bool,
    /// Document nodes opened or closed against their default.
    doc_toggled: std::collections::HashSet<String>,
    /// The flattened rows of the shown documents, and which documents they are.
    doc_lines: Option<(usize, Vec<usize>, Rc<Vec<crate::documents::Line>>)>,
    /// Last values typed for `:name` variables.
    var_values: std::collections::HashMap<String, String>,
    /// Diagnostics shown in the editor, with their conversions.
    diags: crate::sql_diagnostics::Shared,
    /// Comment of the column under the cursor, for the status bar.
    pub column_comment: Option<String>,
    /// Rows kept per statement (Row limit).
    pub query_limit: u32,
    /// The `.sql` file this tab was saved to or opened from.
    pub file_path: Option<String>,
    /// The text last written to `file_path`.
    pub saved_sql: Option<String>,
    /// Cursor and text length the comment was computed for.
    comment_at: Option<(usize, usize)>,
    _table_sub: Option<Subscription>,
    _table_observe: Option<Subscription>,
    /// Pending changes are being written.
    applying: bool,
    /// Filter of the grid's rows.
    filter: Entity<InputState>,
    /// Column widths the user set, kept for the next result with the same columns.
    saved_widths: Option<crate::results::SavedWidths>,
    /// Search of the Columns list.
    column_search: Entity<InputState>,
    /// Quick edit (the pencil): one click on an editable cell edits it.
    quick_edit: bool,
    /// Bumped on each column focus; the highlight clears only for the latest.
    focus_generation: u64,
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
        let catalog_mongo_sql = Arc::new(AtomicBool::new(false));
        let provider = Rc::new(SqlCompletion { engine: engine.clone(), conn: slot.clone(), mongo_sql: catalog_mongo_sql.clone() });
        let diags: crate::sql_diagnostics::Shared = Default::default();
        let convert = {
            let (engine, slot) = (engine.clone(), slot.clone());
            Rc::new(crate::sql_diagnostics::ConvertAction {
                placed: diags.clone(),
                dialect: Rc::new(move |_| slot.lock().clone().and_then(|id| engine.connection(&id)).map_or(Dialect::Postgres, |c| c.dialect)),
            })
        };
        let cte_lines: Rc<std::cell::RefCell<Vec<usize>>> = Default::default();
        editor.update(cx, |state, cx| {
            state.lsp_mut().completion_provider = Some(provider);
            state.lsp_mut().code_action_providers.push(convert);
            state.set_spacer_provider(Some(Rc::new(CteSpacers(cte_lines.clone()))), cx);
            cx.notify();
        });
        let sub = cx.subscribe(&editor, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.update_cte_lenses(cx);
                this.comment_at = None;
                this.check_sql(vec![], cx);
                cx.emit(QueryTabEvent::Changed);
            }
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(t("Filter data")));
        let filter_sub = cx.subscribe(&filter, |this: &mut Self, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let Some((_, table)) = &this.table
            {
                let text = input.read(cx).value().to_string();
                table.update(cx, |t, cx| {
                    t.delegate_mut().set_filter(&text);
                    t.refresh(cx);
                    cx.notify();
                });
            }
        });
        // The Columns list is drawn with the tab: repaint it as the search changes.
        let column_search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search columns…")));
        let search_sub = cx.subscribe(&column_search, |_: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let mut this = Self {
            column_search,
            quick_edit: false,
            focus_generation: 0,
            id,
            title,
            engine,
            conn: slot,
            editor,
            marks: vec![],
            view: ResultView::Data,
            plan: None,
            plan_loading: false,
            run: None,
            selected_result: 0,
            shown_failure: false,
            connecting: false,
            checking: None,
            table: None,
            editable: None,
            mongo_sql: false,
            catalog_mongo_sql,
            starter: None,
            cte_preview: None,
            cte_names: vec![],
            cte_lines,
            doc_view: false,
            doc_toggled: Default::default(),
            doc_lines: None,
            var_values: Default::default(),
            diags,
            column_comment: None,
            query_limit: omni_engine::omni_store::DEFAULT_QUERY_LIMIT,
            file_path: None,
            saved_sql: None,
            comment_at: None,
            _table_sub: None,
            _table_observe: None,
            applying: false,
            filter,
            saved_widths: None,
            focus: cx.focus_handle(),
            _subs: vec![sub, filter_sub, search_sub],
        };
        // Also repaints the minimap and the cursor position on scroll and edits.
        let observe = cx.observe(&this.editor, |this: &mut Self, _, cx| {
            this.update_column_comment(cx);
            cx.notify();
        });
        this._subs.push(observe);
        if this.editor.read(cx).value().trim().is_empty()
            && let Some(initial) = this.initial_mongo_query()
        {
            this.starter = Some(initial.clone());
            this.editor.update(cx, |e, cx| e.replace_all(initial, window, cx));
        }
        this.update_cte_lenses(cx);
        this.check_sql(vec![], cx);
        this
    }

    /// Dialect diagnostics for the editor text, plus `extra` (after the
    /// database rejected a statement: where the error is, and a conversion).
    fn check_sql(&mut self, extra: Vec<crate::sql_diagnostics::Placed>, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let mut placed = if self.connection().is_some() && !self.mongo_sql { crate::sql_diagnostics::check(&text, self.dialect()) } else { vec![] };
        placed.extend(extra);
        *self.diags.borrow_mut() = placed.clone();
        let target = self.dialect();
        self.editor.update(cx, |e, cx| crate::sql_diagnostics::show(e, &placed, target, cx));
        let (danger, warning) = (cx.theme().danger, cx.theme().warning);
        let rope = self.editor.read(cx).text().clone();
        self.marks = placed
            .iter()
            .map(|p| {
                let color = if p.diagnostic.severity == omni_sql::Severity::Error { danger } else { warning };
                (rope.offset_to_position(p.range.start.min(rope.len())).line as usize, color)
            })
            .collect();
        cx.notify();
    }

    /// After `rs` failed: underline where the database says the error is, and
    /// offer a conversion when it rejected the syntax.
    fn check_failure(&mut self, rs: &ResultSet, msg: &str, cx: &mut Context<Self>) {
        let dialect = self.dialect();
        let conversion = omni_sql::syntax_error_diagnostic(&rs.sql, dialect, msg);
        let location = omni_sql::error_location(rs.sql.trim_end(), msg);
        if conversion.is_none() && location.is_none() {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        let stmt = rs.sql.trim();
        let Some(start) = text.find(stmt) else { return };
        let range = start..start + stmt.len();
        // The database counts from the text it received, blanks included.
        let blanks = rs.sql.len() - rs.sql.trim_start().len();
        let location = location.filter(|l| l.start >= blanks).map(|l| l.start - blanks..l.end - blanks);
        let mut extra: Vec<_> = location.map(|l| crate::sql_diagnostics::at_error(range.clone(), l, msg, dialect)).into_iter().collect();
        extra.extend(conversion.map(|diagnostic| crate::sql_diagnostics::Placed { range: range.clone(), statement: range, diagnostic }));
        self.check_sql(extra, cx);
    }

    /// The tab's connection; none once it was removed.
    pub fn connection(&self) -> Option<String> {
        self.conn.lock().clone().filter(|id| self.engine.connection(id).is_some())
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

    /// The tab as it is saved in the app database.
    pub fn record(&self, active: bool, cx: &App) -> omni_engine::omni_store::TabRecord {
        omni_engine::omni_store::TabRecord {
            id: self.id.clone(),
            title: self.title.clone(),
            connection_id: self.connection(),
            sql: self.sql(cx),
            active,
            query_limit: self.query_limit,
            file_path: self.file_path.clone(),
            saved_sql: self.saved_sql.clone(),
        }
    }

    /// Takes the Row limit and the saved file of a restored tab.
    pub fn restore(&mut self, record: &omni_engine::omni_store::TabRecord) {
        self.query_limit = record.query_limit;
        self.file_path = record.file_path.clone();
        self.saved_sql = record.saved_sql.clone();
    }

    /// Saved to a file and changed since (the dot on the tab).
    pub fn dirty(&self, cx: &App) -> bool {
        self.file_path.is_some() && self.saved_sql.as_deref() != Some(self.sql(cx).as_str())
    }

    fn set_query_limit(&mut self, limit: u32, cx: &mut Context<Self>) {
        self.query_limit = limit;
        cx.emit(QueryTabEvent::Changed);
        cx.notify();
    }

    /// Writes the SQL to the tab's file; asks for one the first time. The
    /// tab takes the file's name.
    pub fn save_file(&mut self, _: &crate::workspace::SaveTab, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self.sql(cx);
        let known = self.file_path.clone().map(std::path::PathBuf::from);
        let picked = match &known {
            Some(_) => None,
            None => {
                let dir = crate::dump_dialog::documents_dir();
                Some(cx.prompt_for_new_path(&dir, Some(&format!("{}.sql", self.title))))
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let path = match (known, picked) {
                (Some(path), _) => path,
                (None, Some(rx)) => match rx.await {
                    Ok(Ok(Some(path))) => path,
                    _ => return,
                },
                _ => return,
            };
            let written = std::fs::write(&path, sql.as_bytes());
            this.update_in(cx, |this, window, cx| match written {
                Ok(()) => {
                    this.title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| this.title.clone());
                    this.file_path = Some(path.display().to_string());
                    this.saved_sql = Some(sql);
                    cx.emit(QueryTabEvent::Changed);
                    cx.notify();
                }
                Err(e) => window.push_notification(tr!("Save failed: {error}", error = e), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Picks a `.sql` file and opens it in a new tab.
    fn open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Open").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let read = std::fs::read_to_string(&path);
            this.update_in(cx, |_, window, cx| match read {
                Ok(sql) => {
                    let title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "SQL".into());
                    cx.emit(QueryTabEvent::OpenFile { title, sql, path: path.display().to_string() });
                }
                Err(e) => window.push_notification(tr!("Open failed: {error}", error = e), cx),
            })
            .ok();
        })
        .detach();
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

    pub fn set_connection(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let old = self.conn.lock().clone();
        if old == id {
            return;
        }
        if let Some(old) = old {
            self.engine.close_session(&old, &self.id);
        }
        *self.conn.lock() = id;
        // An untouched starting query belongs to the connection left behind.
        let text = self.editor.read(cx).value().to_string();
        if text.trim().is_empty() || self.starter.as_ref() == Some(&text) {
            self.starter = self.initial_mongo_query();
            let start = self.starter.clone().unwrap_or_default();
            if start != text {
                self.editor.update(cx, |e, cx| e.replace_all(start, window, cx));
            }
        }
        self.update_cte_lenses(cx);
        self.check_sql(vec![], cx);
        cx.emit(QueryTabEvent::Changed);
        cx.notify();
    }

    /// Text at the editor's cursor (the explorer's "insert name").
    pub fn insert_at_cursor(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.insert(text, window, cx));
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.focus(window, cx));
    }

    /// A starting native query when the tab's connection is MongoDB.
    fn initial_mongo_query(&self) -> Option<String> {
        let id = self.connection()?;
        let c = self.engine.connection(&id).filter(|c| c.dialect == Dialect::MongoDb)?;
        (!self.mongo_sql).then(|| omni_sql::initial_mongo_query(&c.endpoint, &self.engine.catalog(&id)))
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
        self.cte_preview = None;
        // The cursor between statements of a script: ask which to run.
        let editor = self.editor.read(cx);
        if editor.selected_text().to_string().trim().is_empty() && (self.dialect() != Dialect::MongoDb || self.mongo_sql) {
            let text = editor.value().to_string();
            let count = statements_around(&text, editor.cursor().min(text.len()), self.dialect());
            if count > 1 {
                self.ask_run_choice(count, window, cx);
                return;
            }
        }
        let sql = self.current_sql(cx);
        self.confirm_and_run(sql, window, cx);
    }

    fn ask_run_choice(&mut self, count: usize, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let dialog = dialog.centered();
            let (current, all) = (this.clone(), this.clone());
            dialog.title(t("This tab contains multiple SQL statements")).w(px(460.)).on_ok(crate::chrome::enter_keeps_open).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("choice-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("choice-all").outline().label(tr!("Run all ({count})", count = count)).on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        all.update(cx, |tab, cx| {
                            let sql = tab.editor.read(cx).value().to_string();
                            tab.confirm_and_run(sql, window, cx);
                        })
                        .ok();
                    }))
                    .child(Button::new("choice-current").primary().label(t("Run current SQL statement")).on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        current.update(cx, |tab, cx| {
                            let sql = tab.current_sql(cx);
                            tab.confirm_and_run(sql, window, cx);
                        })
                        .ok();
                    })),
            )
        });
    }

    /// Runs `WITH <CTEs up to the one under the cursor> SELECT * FROM it`.
    pub fn preview_cte(&mut self, _: &PreviewCte, window: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.editor.read(cx).cursor();
        self.preview_cte_at(cursor, window, cx);
    }

    fn preview_cte_at(&mut self, cursor: usize, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.dialect();
        if dialect == Dialect::MongoDb {
            window.push_notification(t("CTE preview is not available for MongoDB."), cx);
            return;
        }
        if self.running() {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        let cursor = cursor.min(text.len());
        let Some(statement) = omni_sql::statement_at(&text, cursor, omni_sql::SqlDialect::get(dialect)) else { return };
        let offset = cursor.saturating_sub(statement.range.start);
        match omni_sql::cte_preview(&text[statement.range], offset, dialect) {
            Ok(preview) => {
                self.cte_preview = Some(preview.name);
                self.confirm_and_run(preview.sql, window, cx);
            }
            Err(e) => window.push_notification(cte_preview_error(&e), cx),
        }
    }

    pub fn run_all(&mut self, _: &RunAll, window: &mut Window, cx: &mut Context<Self>) {
        self.cte_preview = None;
        let editor = self.editor.read(cx);
        let selected = editor.selected_text().to_string();
        let sql = if selected.trim().is_empty() { editor.value().to_string() } else { selected };
        self.confirm_and_run(sql, window, cx);
    }

    pub fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        self.checking = None;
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
            window.push_notification(t("Choose a connection first."), cx);
            return;
        };
        let sql = self.current_sql(cx);
        if sql.trim().is_empty() {
            return;
        }
        let dialect = self.dialect();
        // The plan shows in the results' Plan view, not in a new tab.
        self.view = ResultView::Plan;
        let refused = if matches!(dialect, Dialect::Jdbc | Dialect::Odbc | Dialect::FlightSql | Dialect::S3 | Dialect::DuckDb | Dialect::Cassandra) {
            Some(t("Plans are not available for this kind of connection."))
        } else if omni_sql::split(&sql, omni_sql::SqlDialect::get(dialect)).len() > 1 {
            Some(t("Explain takes one statement: put the cursor on it, or select only it."))
        } else {
            None
        };
        if let Some(why) = refused {
            self.plan = Some(Err(why.into()));
            cx.notify();
            return;
        }
        self.plan_loading = true;
        cx.notify();
        let rx = if self.mongo_sql && dialect == Dialect::MongoDb { self.engine.explain_mongo_sql(&conn, &sql) } else { self.engine.explain(&conn, &self.id, &sql) };
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update(cx, |this, cx| {
                this.plan_loading = false;
                match result {
                    Ok(Ok(plan)) => this.plan = Some(Ok(crate::plan::text(plan))),
                    Ok(Err(e)) => this.plan = Some(Err(tr!("Explain failed: {error}", error = format!("{e:#}")))),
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
        crate::commands::CommandLibrary::open(crate::commands::catalog_dialect(self.dialect(), self.mongo_sql), insert, window, cx);
    }

    fn confirm_and_run(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        {
            let (tab, sql) = (cx.entity().downgrade(), sql.clone());
            let go = Rc::new(move |window: &mut Window, cx: &mut App| {
                tab.update(cx, |tab, cx| tab.confirm_and_run(sql.clone(), window, cx)).ok();
            });
            if self.ask_discard(go, window, cx) {
                return;
            }
        }
        // A confirmation is already waiting: shortcuts must not stack another.
        if sql.trim().is_empty() || window.has_active_dialog(cx) {
            return;
        }
        if self.connection().is_none() {
            window.push_notification(t("Choose a connection for this tab first."), cx);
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
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(tr!("Value for :{name}", name = name)).default_value(value));
                (name, input)
            })
            .collect();
        if let Some((_, first)) = inputs.first() {
            first.update(cx, |s, cx| s.focus(window, cx));
        }
        let this = cx.entity().downgrade();
        let dialect = self.dialect();
        window.open_dialog(cx, move |dialog, _, _| {
            let dialog = dialog.centered();
            let run = {
                let (this, inputs, sql) = (this.clone(), inputs.clone(), sql.clone());
                Rc::new(move |window: &mut Window, cx: &mut App| {
                    let values: std::collections::HashMap<String, String> = inputs.iter().map(|(n, i)| (n.clone(), i.read(cx).value().to_string())).collect();
                    if values.values().any(|v| v.trim().is_empty()) {
                        window.push_notification(t("Fill in every variable."), cx);
                        return;
                    }
                    window.close_dialog(cx);
                    let sql = omni_sql::substitute_variables(&sql, dialect, &values);
                    this.update(cx, |tab, cx| {
                        tab.var_values.extend(values);
                        tab.confirm_risk(sql, window, cx);
                    })
                    .ok();
                })
            };
            let entered = run.clone();
            let fields = inputs.iter().map(|(name, input)| {
                v_flex().gap_1().child(div().text_sm().child(format!(":{name}"))).child(Input::new(input))
            });
            dialog
                .title(t("Run"))
                .w(px(420.))
                .on_ok(move |_, window, cx| {
                    entered(window, cx);
                    false
                })
                .child(
                    v_flex()
                        .gap_3()
                        .children(fields)
                        .child(div().text_xs().child(t("Each value is sent as a quoted text literal; the database converts it to the column type."))),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("vars-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("vars-run").primary().label(t("Run")).on_click(move |_, window, cx| run(window, cx))),
                )
        });
    }

    fn confirm_risk(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.connection() else { return };
        let risk = omni_sql::analyze_risk(&sql, self.dialect());
        if !crate::risk_dialog::needs_confirmation(&self.engine, &conn, &risk) {
            self.check_and_start(conn, sql, window, cx);
            return;
        }
        let this = cx.entity().downgrade();
        let run = conn.clone();
        let on_confirm: crate::risk_dialog::OnConfirm = Rc::new(move |window, cx| {
            this.update(cx, |tab, cx| tab.start(run.clone(), sql.clone(), window, cx)).ok();
        });
        crate::risk_dialog::RiskDialog::open(self.engine.clone(), conn, risk, on_confirm, window, cx);
    }

    /// Firestore charges for each document read: what would fail for want of
    /// an index, or read a lot, asks first.
    fn check_and_start(&mut self, conn: String, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialect() != Dialect::Firestore {
            self.start(conn, sql, window, cx);
            return;
        }
        let rx = self.engine.preflight(&conn, &sql, self.query_limit as usize);
        self.checking = Some(cx.spawn_in(window, async move |this, cx| {
            let warning = rx.await.ok().and_then(Result::ok).and_then(|w| w.into_iter().next());
            this.update_in(cx, |this, window, cx| {
                // The tab may have moved to another connection meanwhile.
                if this.connection().as_ref() == Some(&conn) {
                    match warning {
                        Some(w) => this.ask_run_warning(w, conn, sql, window, cx),
                        None => this.start(conn, sql, window, cx),
                    }
                }
                cx.notify();
                this.checking.take()
            })
            .ok();
        }));
        cx.notify();
    }

    fn ask_run_warning(&mut self, warning: omni_core::RunWarning, conn: String, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        use omni_core::RunWarning;
        let limited = matches!(warning, RunWarning::ManyReads { .. }).then(|| omni_sql::firestore::with_limit(&sql, ADDED_LIMIT)).flatten();
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (title, text, detail, url) = run_warning_text(&warning);
            let run = |sql: String| {
                let (this, conn) = (this.clone(), conn.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    this.update(cx, |tab, cx| tab.start(conn.clone(), sql.clone(), window, cx)).ok();
                }
            };
            let limit = limited.clone().map(|limited| {
                let (go, this, sql) = (run(limited.clone()), this.clone(), sql.clone());
                Button::new("warning-limit").primary().label(tr!("Add LIMIT {count}", count = ADDED_LIMIT)).on_click(move |event, window, cx| {
                    this.update(cx, |tab, cx| tab.replace_statement(&sql, &limited, window, cx)).ok();
                    go(event, window, cx);
                })
            });
            dialog
                .centered()
                .title(title)
                .w(px(560.))
                .on_ok(crate::chrome::enter_keeps_open)
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_sm().child(text))
                        .children(detail.map(|d| div().id("warning-detail").max_h(px(140.)).overflow_y_scroll().text_xs().text_color(cx.theme().muted_foreground).child(d))),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("warning-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("warning-run").outline().label(t("Run anyway")).on_click(run(sql.clone())))
                        .children(limit)
                        .children(url.map(|url| {
                            Button::new("warning-index").primary().label(t("Create index…")).on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                cx.open_url(&url);
                            })
                        })),
                )
        });
    }

    /// Changes `old` to `new` in the editor, when it is there exactly once.
    fn replace_statement(&mut self, old: &str, new: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.sql(cx);
        let old = old.trim();
        if text.matches(old).count() == 1 {
            // The statement's own semicolon stays outside `new`.
            let new = if old.ends_with(';') { format!("{new};") } else { new.to_string() };
            self.editor.update(cx, |e, cx| e.replace_all(text.replacen(old, new.trim_start(), 1), window, cx));
        }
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
            self.engine.run_mongo_sql_limited(&conn, &self.id, &sql, self.query_limit as usize, notify)
        } else {
            self.engine.run_limited(&conn, &self.id, &sql, self.query_limit as usize, notify)
        };
        let results = Arc::downgrade(&run.results);
        self.run = Some(run);
        self.connecting = true;
        // The mark of the last run's error is out of date.
        self.check_sql(vec![], cx);
        self.view = ResultView::Data;
        self.selected_result = 0;
        self.shown_failure = false;
        self.table = None;
        self.editable = None;
        self.doc_toggled.clear();
        self.doc_lines = None;
        cx.notify();
        let started = std::time::Instant::now();
        let mut announced = false;
        // DDL makes the explorer's catalog stale: reload it once the run ends.
        let mut ddl = omni_sql::changes_schema(&sql, self.dialect());
        let mut catalog = self.engine.catalog(&conn);
        cx.spawn_in(window, async move |this, cx| {
            while rx.next().await.is_some() {
                // Coalesce bursts of progress into one repaint.
                while rx.try_recv().is_ok() {}
                let updated = this.update_in(cx, |this, window, cx| {
                    this.refresh_results(window, cx);
                    let results = this.results();
                    this.connecting &= results.is_empty();
                    let now = this.engine.catalog(&conn);
                    if this.dialect() == Dialect::Firestore && !Arc::ptr_eq(&catalog, &now) {
                        catalog = now;
                        cx.emit(QueryTabEvent::CatalogLearned);
                    }
                    if ddl && !results.is_empty() && !this.running() {
                        ddl = false;
                        if results.iter().any(|r| matches!(r.state(), ResultState::Done | ResultState::Truncated)) {
                            cx.emit(QueryTabEvent::SchemaChanged(conn.clone()));
                        }
                    }
                    // A long run that finished while the window was in the background.
                    if !announced && !results.is_empty() && !this.running() && started.elapsed() >= crate::notify::LONG_QUERY {
                        announced = true;
                        let failed = results.iter().any(|r| matches!(r.state(), ResultState::Failed(_)));
                        let secs = started.elapsed().as_secs();
                        let body = if failed { tr!("{tab} failed after {seconds} s.", tab = this.title, seconds = secs) } else { tr!("{tab} finished after {seconds} s.", tab = this.title, seconds = secs) };
                        crate::notify::desktop(t("Query finished"), &body, window, cx);
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
            // Ended without a statement to run, unless a newer run took over.
            this.update(cx, |this, cx| {
                if this.run.as_ref().is_some_and(|r| std::ptr::eq(Arc::as_ptr(&r.results), results.as_ptr())) {
                    this.connecting = false;
                    cx.notify();
                }
            })
            .ok();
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
                    if let Some(conn) = self.connection() {
                        cx.emit(QueryTabEvent::RunFailed(conn, msg.clone()));
                    }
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
                        t.delegate_mut().sync();
                        t.refresh(cx);
                        cx.notify();
                    });
                }
                _ => {
                    // No row-header gutter: the grid starts at its first column, as the old one.
                    let grid = ResultTable::new(rs.clone()).with_widths(self.saved_widths.clone());
                    let table = cx.new(|cx| TableState::new(grid, window, cx).cell_selectable(true).row_header(false));
                    let sub = cx.subscribe_in(&table, window, |this, table, event: &TableEvent, window, cx| {
                        if let TableEvent::ColumnWidthsChanged(widths) = event {
                            let saved = table.update(cx, |t, _| t.delegate_mut().record_widths(widths));
                            this.saved_widths = Some(saved);
                        }
                        let cell = match event {
                            TableEvent::DoubleClickedCell(row, col) => Some((*row, *col)),
                            TableEvent::SelectCell(row, col) if this.quick_edit => Some((*row, *col)),
                            _ => None,
                        };
                        if let Some((row, col)) = cell
                            && matches!(this.editable, Some(Ok(_)))
                            && let Some((_, table)) = &this.table
                        {
                            if let Some((row, col)) = table.read(cx).delegate().needs_row_editor(row, col) {
                                this.edit_row(row, Some(col), window, cx);
                                return;
                            }
                            table.update(cx, |t, cx| {
                                if t.delegate_mut().start_edit(row, col, window, cx) {
                                    cx.notify();
                                }
                            });
                        }
                    });
                    self._table_sub = Some(sub);
                    // Pending changes and the page footer follow the grid.
                    self._table_observe = Some(cx.observe(&table, |_, _, cx| cx.notify()));
                    self.filter.update(cx, |f, cx| f.set_value("", window, cx));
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
        // A preview is generated SQL, not what the user wrote.
        if self.cte_preview.is_some() {
            self.editable = Some(Err(t("CTE preview").into()));
            cx.notify();
            return;
        }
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
            // The catalog comment of each column of the source table (header tooltip).
            let comments: Vec<Option<String>> = target
                .columns
                .iter()
                .map(|c| {
                    c.as_ref()
                        .and_then(|name| target.table_columns.iter().find(|t| &t.name == name))
                        .and_then(|t| t.description.clone())
                        .filter(|d| !d.trim().is_empty())
                })
                .collect();
            table.update(cx, |t, cx| {
                t.delegate_mut().set_editable(columns);
                t.delegate_mut().set_comments(comments);
                cx.notify();
            });
        }
        self.editable = Some(editable.map_err(|e| not_editable_text(&e)));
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
                        tab.update(cx, |_, cx| cx.emit(QueryTabEvent::Open { title: t("Related").into(), text: sql })).ok();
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
        let row = self.table.as_ref().and_then(|(_, t)| {
            let t = t.read(cx);
            t.selected_cell().and_then(|(r, _)| t.delegate().source_row(r))
        });
        if row.is_none() {
            window.push_notification(t("Select a cell of the row first."), cx);
        }
        row
    }

    fn edit_target(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<(String, EditableResult, ResultSet)> {
        let (rs, _) = self.table.as_ref()?;
        match &self.editable {
            Some(Ok(t)) => Some((self.connection()?, t.clone(), rs.clone())),
            Some(Err(reason)) => {
                window.push_notification(tr!("This result cannot be edited: {reason}", reason = reason), cx);
                None
            }
            None => None,
        }
    }

    fn edit_row(&mut self, row: usize, col: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        {
            let tab = cx.entity().downgrade();
            let go = Rc::new(move |window: &mut Window, cx: &mut App| {
                tab.update(cx, |tab, cx| tab.edit_row(row, col, window, cx)).ok();
            });
            if self.ask_discard(go, window, cx) {
                return;
            }
        }
        let Some((conn, target, rs)) = self.edit_target(window, cx) else { return };
        let focus = col.and_then(|c| target.columns.get(c).cloned().flatten());
        let this = cx.entity().downgrade();
        RowEditor::open(self.engine.clone(), conn, target, Some((rs, row)), focus, window, cx, move |window, cx| {
            this.update(cx, |tab, cx| tab.rerun_shown(window, cx)).ok();
        });
    }

    fn insert_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        {
            let tab = cx.entity().downgrade();
            let go = Rc::new(move |window: &mut Window, cx: &mut App| {
                tab.update(cx, |tab, cx| tab.insert_row(window, cx)).ok();
            });
            if self.ask_discard(go, window, cx) {
                return;
            }
        }
        let Some((conn, target, _)) = self.edit_target(window, cx) else { return };
        let this = cx.entity().downgrade();
        RowEditor::open(self.engine.clone(), conn, target, None, None, window, cx, move |window, cx| {
            this.update(cx, |tab, cx| tab.rerun_shown(window, cx)).ok();
        });
    }

    fn delete_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        {
            let tab = cx.entity().downgrade();
            let go = Rc::new(move |window: &mut Window, cx: &mut App| {
                tab.update(cx, |tab, cx| tab.delete_row(row, window, cx)).ok();
            });
            if self.ask_discard(go, window, cx) {
                return;
            }
        }
        let Some((conn, target, rs)) = self.edit_target(window, cx) else { return };
        let key = target.row_key(&rs, row);
        let described = key.iter().map(|(k, v)| format!("{k} = {}", v.to_display())).collect::<Vec<_>>().join(", ");
        let description = tr!("Delete the row of {table} where {key}?", table = target.table, key = described);
        let (this, engine) = (cx.entity().downgrade(), self.engine.clone());
        window.open_alert_dialog(cx, move |alert, _, _| {
            let alert = alert.centered();
            let (this, engine, conn, target, key) = (this.clone(), engine.clone(), conn.clone(), target.clone(), key.clone());
            alert.title(t("Delete row?")).description(description.clone()).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("delete-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("delete-run").danger().label(t("Delete")).on_click(move |_, window, cx| {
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
                                    Ok(Err(e)) => window.push_notification(tr!("Delete failed: {error}", error = crate::row_editor::edit_error(&e)), cx),
                                    Err(_) => {}
                                })
                                .ok();
                            })
                            .detach();
                    })),
            )
        });
    }

    /// Writes the grid's pending changes in one transaction: one UPDATE per
    /// changed row. On success the statement runs again; on failure nothing
    /// was changed and the changes stay pending.
    fn apply_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((conn, target, rs)) = self.edit_target(window, cx) else { return };
        let Some((_, table)) = &self.table else { return };
        let mut rows: std::collections::BTreeMap<usize, Vec<(String, omni_core::CellValue)>> = Default::default();
        for ((row, col), value) in table.read(cx).delegate().pending() {
            let Some(column) = target.columns.get(*col).cloned().flatten() else { continue };
            let value = match value {
                Some(text) => omni_core::CellValue::Text(text.clone()),
                None => omni_core::CellValue::Null,
            };
            rows.entry(*row).or_default().push((column, value));
        }
        let edits: Vec<RowEdit> = rows.into_iter().map(|(row, set)| RowEdit::Update { key: target.row_key(&rs, row), set }).collect();
        if edits.is_empty() {
            return;
        }
        self.applying = true;
        cx.notify();
        let rx = self.engine.apply_edits(&conn, &target, edits);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.applying = false;
                match result {
                    Ok(Ok(_)) => this.rerun_shown(window, cx),
                    Ok(Err(e)) => window.push_notification(tr!("Apply failed, nothing was changed: {error}", error = crate::row_editor::edit_error(&e)), cx),
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Asks before losing the grid's pending changes: false when there are
    /// none (the caller goes on); otherwise `go` runs after they are discarded.
    pub fn ask_discard(&mut self, go: AfterDiscard, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let count = self.pending_changes(cx);
        if count == 0 {
            return false;
        }
        if window.has_active_dialog(cx) {
            return true;
        }
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let alert = alert.centered();
            let (this, go) = (this.clone(), go.clone());
            alert.title(t("Discard pending changes?")).description(tr!("Changes in the grid not applied yet: {count}. They will be lost.", count = count)).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("pending-keep").outline().label(t("Keep editing")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("pending-discard").danger().label(t("Discard")).on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        this.update(cx, |tab, cx| tab.discard_pending(cx)).ok();
                        go(window, cx);
                    })),
            )
        });
        true
    }

    /// Changes in the grid not applied yet.
    pub fn pending_changes(&self, cx: &App) -> usize {
        self.table.as_ref().map_or(0, |(_, t)| t.read(cx).delegate().pending().len())
    }

    fn discard_pending(&mut self, cx: &mut Context<Self>) {
        if let Some((_, table)) = &self.table {
            table.update(cx, |t, cx| {
                t.delegate_mut().discard_pending();
                cx.notify();
            });
        }
    }

    fn set_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if let Some((_, table)) = &self.table {
            table.update(cx, |t, cx| {
                t.delegate_mut().set_page(page);
                t.clear_selection(cx);
                t.refresh(cx);
                t.scroll_to_row(0, cx);
                cx.notify();
            });
        }
    }

    fn toggle_column(&mut self, col: usize, cx: &mut Context<Self>) {
        if let Some((_, table)) = &self.table {
            table.update(cx, |t, cx| {
                t.delegate_mut().toggle_column(col);
                t.clear_selection(cx);
                t.refresh(cx);
                cx.notify();
            });
        }
    }

    /// Brings the column into view and highlights it for a moment, as the
    /// old Columns list did (useful in results with many columns).
    fn focus_column(&mut self, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, table)) = &self.table else { return };
        let table = table.clone();
        let shown = table.update(cx, |t, cx| {
            let Some(display) = t.delegate().display_col(col) else { return false };
            t.delegate_mut().set_focused(Some(col));
            t.scroll_to_col(display, cx);
            cx.notify();
            true
        });
        if !shown {
            return;
        }
        self.focus_generation += 1;
        let generation = self.focus_generation;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(2500)).await;
            this.update(cx, |this, cx| {
                if this.focus_generation == generation {
                    table.update(cx, |t, cx| {
                        t.delegate_mut().set_focused(None);
                        cx.notify();
                    });
                }
            })
            .ok();
        })
        .detach();
    }

    /// The Columns list: a checkbox shows or hides each column; its name
    /// brings it into view and highlights it.
    fn render_columns_list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let search = self.column_search.read(cx).value().to_lowercase();
        let columns: Vec<(usize, String, bool)> = self
            .table
            .as_ref()
            .map(|(_, t)| {
                let grid = t.read(cx).delegate();
                grid.columns().iter().enumerate().map(|(i, c)| (i, c.name.clone(), !grid.is_hidden(i))).collect()
            })
            .unwrap_or_default();
        let rows = columns.into_iter().filter(|(_, name, _)| search.is_empty() || name.to_lowercase().contains(&search)).map(|(i, name, visible)| {
            h_flex()
                .gap_2()
                .px_1()
                .py_0p5()
                .rounded_sm()
                .hover(|s| s.bg(theme.list_hover))
                .child(gpui_kit::component::checkbox::Checkbox::new(("col-visible", i)).checked(visible).on_click(cx.listener(move |this, _, _, cx| this.toggle_column(i, cx))))
                .child(
                    div()
                        .id(("col-focus", i))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .when(visible, |el| el.cursor_pointer())
                        .when(!visible, |el| el.text_color(theme.muted_foreground))
                        .child(name)
                        .on_click(cx.listener(move |this, _, window, cx| this.focus_column(i, window, cx))),
                )
        });
        v_flex()
            .w(px(280.))
            .gap_2()
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("Columns")))
            .child(Input::new(&self.column_search).small().cleanable(true))
            .child(div().id("columns-list").max_h(px(280.)).overflow_y_scroll().child(v_flex().children(rows)))
            .child(div().text_xs().text_color(theme.muted_foreground).child(t("Click a column name to focus it")))
    }

    /// Runs the shown statement again to show the table after an edit.
    fn rerun_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(conn), Some((rs, _))) = (self.connection(), &self.table) else { return };
        let sql = rs.sql.to_string();
        self.start(conn, sql, window, cx);
    }

    fn select_result(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        {
            let tab = cx.entity().downgrade();
            let go = Rc::new(move |window: &mut Window, cx: &mut App| {
                tab.update(cx, |tab, cx| tab.select_result(ix, window, cx)).ok();
            });
            if self.ask_discard(go, window, cx) {
                return;
            }
        }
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
        let path = cx.prompt_for_new_path(&crate::dump_dialog::documents_dir(), Some("result.csv"));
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
                Ok(n) => crate::notify::file_written(tr!("Exported {count} rows to {path}", count = n, path = path.display()), path.clone(), window, cx),
                Err(e) => window.push_notification(tr!("Export failed: {error}", error = format!("{e:#}")), cx),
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
            Destination::Local => (t("Copy into DuckDB"), t("Every row of this result becomes a table of the DuckDB connection. A result cut short by the memory limit is read again from its connection, in full.")),
            Destination::JoinCopy => (t("Copy for S3 joins"), t("The statement runs again on its connection and its rows are copied, for this session, as local.<name> in S3 queries.")),
            Destination::JoinLink => (t("Link for S3 joins"), t("Only its columns are read now. Each S3 query that uses local.<name> reads the rows it needs from the connection, with its filters and join keys.")),
        };
        let engine = self.engine.clone();
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let dialog = dialog.centered();
            let (name, engine, this, rs, conn) = (name.clone(), engine.clone(), this.clone(), rs.clone(), conn.clone());
            let input = name.clone();
            let send = Rc::new(move |window: &mut Window, cx: &mut App| {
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
                                            let what = if d.linked { t("linked").to_string() } else { tr!("{count} rows", count = d.row_count) };
                                            let ready = tr!("{name} ready: {what}", name = d.relation_name, what = what);
                                            if to == Destination::Local {
                                                let (tab, relation) = (cx.entity().downgrade(), d.relation_name.clone());
                                                crate::notify::with_open(ready, move |_, cx| {
                                                    tab.update(cx, |_, cx| cx.emit(QueryTabEvent::OpenDataset(relation.clone()))).ok();
                                                }, window, cx);
                                            } else {
                                                window.push_notification(ready, cx);
                                            }
                                            cx.emit(QueryTabEvent::DatasetsChanged);
                                        }
                                        Ok(Err(e)) => window.push_notification(tr!("{action} failed: {error}", action = title, error = format!("{e:#}")), cx),
                                        Err(_) => {}
                                    })
                                    .ok();
                                })
                                .detach();
            });
            let entered = send.clone();
            dialog
                .title(title)
                .w(px(460.))
                .on_ok(move |_, window, cx| {
                    entered(window, cx);
                    false
                })
                .child(v_flex().gap_2().child(div().text_sm().child(note)).child(Input::new(&input)))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("to-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("to-ok").primary().label(title).on_click(move |_, window, cx| send(window, cx))),
                )
        });
    }

    fn save_to_analysis(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sql(cx).trim().is_empty() {
            window.push_notification(t("Write a query first."), cx);
            return;
        }
        cx.emit(QueryTabEvent::SaveToAnalysis);
    }

    fn open_history(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(QueryTabEvent::OpenHistory);
    }

    fn run_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_all(&RunAll, window, cx);
    }

    fn new_tab_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(Box::new(crate::workspace::NewTab), cx);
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
        let running = self.running() || self.checking.is_some();
        let has_conn = self.connection().is_some();
        let run: AnyElement = if running {
            Button::new("cancel")
                .danger()
                .small()
                .icon(IconName::Square)
                .label(t("Cancel"))
                .tooltip(t("Cancel (Ctrl+Shift+C)"))
                .on_click(cx.listener(|this, _, window, cx| this.cancel(&Cancel, window, cx)))
                .into_any_element()
        } else {
            div()
                .id("run")
                // Drawn by hand, so it names itself to screen readers; the click is their "invoke".
                .role(Role::Button)
                .aria_label(t("Run statement or selection (Ctrl+Enter)"))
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
                .child(t("Run"))
                .child(div().text_xs().font_weight(FontWeight::NORMAL).opacity(0.7).child(t("Ctrl+↵")))
                .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new(t("Run statement or selection (Ctrl+Enter)")).build(window, cx))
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
                    .tooltip(t("Show the plan of the statement (Ctrl+E)"))
                    .disabled(!has_conn || running)
                    .on_click(cx.listener(|this, _, window, cx| this.explain(&Explain, window, cx))),
            )
            .when(self.dialect() == Dialect::MongoDb, |el| {
                el.child(
                    Button::new("mongo-sql")
                        .ghost()
                        .small()
                        .label(t("SQL mode"))
                        .selected(self.mongo_sql)
                        .tooltip(t("Run read-only SQL over the collections (DuckDB). Off: SQL is converted to a MongoDB query."))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mongo_sql = !this.mongo_sql;
                            this.catalog_mongo_sql.store(this.mongo_sql, Ordering::Relaxed);
                            cx.notify();
                        })),
                )
            })
            .child({
                let view = cx.entity().downgrade();
                let current = self.query_limit;
                h_flex()
                    .gap_1()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t("Row limit"))
                    .child(
                        Button::new("row-limit")
                            .outline()
                            .xsmall()
                            .label(tr!("{count} rows", count = current))
                            .dropdown_caret(true)
                            .tooltip(t("Rows kept per statement"))
                            .dropdown_menu(move |mut menu, _, _| {
                                for limit in omni_engine::omni_store::QUERY_LIMITS {
                                    let view = view.clone();
                                    menu = menu.item(PopupMenuItem::new(tr!("{count} rows", count = limit)).checked(limit == current).on_click(move |_, _, cx| {
                                        view.update(cx, |this, cx| this.set_query_limit(limit, cx)).ok();
                                    }));
                                }
                                menu
                            }),
                    )
            })
            .child(div().flex_1())
            .when(!local, |el| {
                let view = cx.entity().downgrade();
                // Mongo SQL mode's statement runs in DuckDB, not on the connection;
                // Firestore charges for reading again.
                let rerunnable = !(self.mongo_sql && self.dialect() == Dialect::MongoDb) && self.dialect() != Dialect::Firestore;
                let linked = crate::settings::Settings::get(cx).linked_tables;
                el.child(
                    Button::new("analyze")
                        .outline()
                        .small()
                        .icon(crate::chrome::dialect_icon(Dialect::DuckDb))
                        .label(t("Analyze locally"))
                        .tooltip(if ready { t("Send this result to local analysis (DuckDB)") } else { t("Run a query first") })
                        .disabled(!ready || running)
                        .dropdown_menu(move |menu, _, _| {
                            let item = |label: &'static str, to: Destination| {
                                let view = view.clone();
                                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| this.send_to_analysis(to, window, cx)).ok();
                                })
                            };
                            menu.item(item(t("Copy into DuckDB…"), Destination::Local)).when(rerunnable, |menu| {
                                menu.separator()
                                    .item(item(t("Copy for S3 joins…"), Destination::JoinCopy))
                                    .when(linked, |menu| menu.item(item(t("Link for S3 joins…"), Destination::JoinLink)))
                            })
                        }),
                )
            })
            .child(
                Button::new("save")
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::Save))
                    .tooltip(match &self.file_path {
                        Some(path) => tr!("Save to {path} (Ctrl+S)", path = path),
                        None => t("Save tab as a .sql file (Ctrl+S)").to_string(),
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.save_file(&crate::workspace::SaveTab, window, cx))),
            )
            .child({
                let view = cx.entity().downgrade();
                Button::new("more")
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::EllipsisVertical))
                    .tooltip(t("More actions"))
                    .dropdown_menu(move |menu, _, cx| {
                        let format_label = tr!("Format SQL ({shortcut})", shortcut = crate::settings::Settings::get(cx).format_shortcut);
                        let item = |label: SharedString, f: fn(&mut QueryTab, &mut Window, &mut Context<QueryTab>)| {
                            let view = view.clone();
                            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                view.update(cx, |this, cx| f(this, window, cx)).ok();
                            })
                        };
                        menu.item(item(t("New SQL tab (Ctrl+T)").into(), Self::new_tab_menu))
                            .item(item(t("Open saved tab…").into(), Self::open_file))
                            .item(item(t("Save to an analysis…").into(), Self::save_to_analysis))
                            .separator()
                            .item(item(t("Run script (F5)").into(), Self::run_script))
                            .item(item(format_label.into(), Self::format_menu))
                            .separator()
                            .item(item(t("Command library…").into(), Self::open_commands))
                            .item(item(t("History…").into(), Self::open_history))
                    })
            })
    }

    fn result_label(i: usize, r: &ResultSet) -> String {
        match r.state() {
            ResultState::Failed(_) => tr!("Statement {number} · failed", number = i + 1),
            ResultState::Running => tr!("Statement {number} · running", number = i + 1),
            ResultState::Cancelled => tr!("Statement {number} · cancelled", number = i + 1),
            _ if r.has_columns() => tr!("Statement {number} · {count} rows", number = i + 1, count = r.row_count()),
            _ => tr!("Statement {number} · {count} affected", number = i + 1, count = r.rows_affected().unwrap_or(0)),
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
                .role(Role::Tab)
                .aria_label(label)
                .aria_selected(active)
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
            Some(ResultState::Running) => (None, theme.muted_foreground, tr!("Running… {count} rows", count = rs.as_ref().map_or(0, |r| r.row_count()))),
            Some(ResultState::Failed(_)) => (Some(Lucide::CircleX), theme.danger, t("Failed").into()),
            Some(ResultState::Cancelled) => (Some(Lucide::CircleX), theme.muted_foreground, tr!("Cancelled after {count} rows", count = rs.as_ref().map_or(0, |r| r.row_count()))),
            Some(state) => {
                let r = rs.as_ref().expect("result");
                let ms = r.elapsed().as_millis();
                let count = if r.has_columns() { tr!("{count} rows", count = r.row_count()) } else { tr!("{count} rows affected", count = r.rows_affected().unwrap_or(0)) };
                let note = match state {
                    ResultState::Truncated if r.row_count() >= self.query_limit as usize => t(" (row limit reached)"),
                    ResultState::Truncated => t(" (memory limit reached; more rows on the server)"),
                    _ => "",
                };
                (Some(Lucide::CircleCheck), theme.success, format!("{}{note}", tr!("Completed · {ms} ms · {count}", ms = ms, count = count)))
            }
        };
        let statements = (results.len() > 1).then(|| {
            let view = cx.entity().downgrade();
            let labels: Vec<String> = results.iter().enumerate().map(|(i, r)| Self::result_label(i, r)).collect();
            Button::new("statement")
                .ghost()
                .xsmall()
                .label(tr!("Statement {number} of {total}", number = selected + 1, total = results.len()))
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
                        .label(t("Add row"))
                        .tooltip(tr!("Insert a row into {table}", table = table))
                        .on_click(cx.listener(|this, _, window, cx| this.insert_row(window, cx))),
                )
                .child(
                    Button::new("edit-row")
                        .ghost()
                        .small()
                        .icon(Icon::new(Lucide::Pencil))
                        .tooltip(t("Edit the selected row (or double-click a cell)"))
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
                        .tooltip(t("Delete the selected row"))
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
                    .tooltip(t("Export CSV"))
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
            .child(
                h_flex()
                    .id("result-views")
                    .role(Role::TabList)
                    .aria_label(t("Results"))
                    .h_full()
                    .gap_3()
                    .child(view_tab("view-data", ResultView::Data, t("Data"), Lucide::Table, cx))
                    .child(view_tab("view-messages", ResultView::Messages, t("Messages"), Lucide::MessageSquare, cx))
                    .child(view_tab("view-plan", ResultView::Plan, t("Plan"), Lucide::Network, cx)),
            )
            .children(statements)
            .child(
                h_flex()
                    .gap_1p5()
                    .min_w_0()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .when(rs.as_ref().is_some_and(|r| r.state() == ResultState::Running), |el| el.child(crate::loading::loading_disc("running", px(16.))))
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

    /// The flattened rows of the documents at `rows` (the grid's current
    /// page, filtered and sorted), rebuilt when the documents, the rows or
    /// the open nodes change.
    fn doc_lines(&mut self, docs: &Arc<Vec<omni_core::DocValue>>, rows: Vec<usize>) -> Rc<Vec<crate::documents::Line>> {
        let key = Arc::as_ptr(docs) as usize;
        match &self.doc_lines {
            Some((k, r, lines)) if *k == key && *r == rows => lines.clone(),
            _ => {
                let lines = Rc::new(crate::documents::flatten(docs, &rows, &self.doc_toggled));
                self.doc_lines = Some((key, rows, lines.clone()));
                lines
            }
        }
    }

    fn toggle_doc(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.doc_toggled.remove(&path) {
            self.doc_toggled.insert(path);
        }
        self.doc_lines = None;
        cx.notify();
    }

    /// Table / Documents, for results that carry MongoDB documents.
    fn render_view_switch(&self, cx: &mut Context<Self>) -> AnyElement {
        let item = |id: &'static str, label: &'static str, icon: Lucide, documents: bool, cx: &mut Context<Self>| {
            Button::new(id)
                .xsmall()
                .ghost()
                .icon(Icon::new(icon))
                .label(label)
                .selected(self.doc_view == documents)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.doc_view = documents;
                    cx.notify();
                }))
        };
        h_flex()
            .gap_0p5()
            .flex_shrink_0()
            .child(item("view-table", t("Table"), Lucide::Table, false, cx))
            .child(item("view-documents", t("Documents"), Lucide::FileText, true, cx))
            .into_any_element()
    }

    fn render_data(&mut self, rs: Option<&ResultSet>, cx: &mut Context<Self>) -> AnyElement {
        let documents = rs.and_then(|r| r.documents()).filter(|_| self.doc_view);
        // The documents follow the grid's filter, sort and page.
        let doc_rows = self.table.as_ref().map(|(_, t)| t.read(cx).delegate().page_rows());
        let doc_lines = documents.as_ref().zip(doc_rows).map(|(d, rows)| self.doc_lines(d, rows));
        let has_documents = rs.is_some_and(|r| r.documents().is_some());
        let switch = has_documents.then(|| self.render_view_switch(cx));
        let theme = cx.theme();
        let Some(rs) = rs else {
            if self.connecting {
                return crate::loading::loading_panel("connecting", t("Connecting…"), theme.muted_foreground).into_any_element();
            }
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child(t("Run a query with Ctrl+Enter"))
                .into_any_element();
        };
        // Nothing to show yet; the first rows replace it.
        if rs.state() == ResultState::Running && rs.row_count() == 0 {
            return crate::loading::loading_panel("loading-results", t("Fetching results…"), theme.muted_foreground).into_any_element();
        }
        match (rs.state(), &self.table) {
            (ResultState::Failed(msg), _) => div().p_3().text_color(theme.danger).child(failure_text(&msg)).into_any_element(),
            (_, Some((_, table))) if rs.has_columns() => {
                let theme = theme.clone();
                let shortcuts = t("Arrow keys, Home/End and Page Up/Down move between cells. Double-click an editable cell to change it (Enter keeps the value, Escape drops it); changes wait until Apply. The pencil edits the whole row. Escape clears the selection.");
                let columns_list = self.render_columns_list(cx);
                let grid = table.read(cx).delegate();
                let pending = grid.pending().len();
                let sort_label = grid.sort_label();
                let (page, pages, shown, total) = (grid.page(), grid.page_count(), grid.shown_rows(), rs.row_count());
                let hidden = (0..grid.columns().len()).filter(|&i| grid.is_hidden(i)).count();
                let columns = gpui_kit::component::popover::Popover::new("columns-popover")
                    .anchor(Anchor::TopRight)
                    .trigger(
                        Button::new("columns")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(Lucide::Columns3))
                            .label(if hidden > 0 { tr!("Columns ({count} hidden)", count = hidden) } else { t("Columns").to_string() }),
                    )
                    .child(columns_list);
                let editable_grid = matches!(self.editable, Some(Ok(_)));
                let quick_edit = editable_grid.then(|| {
                    Button::new("quick-edit")
                        .xsmall()
                        .icon(Icon::new(Lucide::Pencil))
                        .label(t("Quick edit"))
                        .map(|b| if self.quick_edit { b.primary() } else { b.ghost() })
                        .tooltip(t("Quick edit: one click on an editable cell edits it (otherwise double-click)"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.quick_edit = !this.quick_edit;
                            cx.notify();
                        }))
                });
                // As in the old app: Discard and an amber Apply, full size, at the bar's right end.
                let applying = self.applying;
                let pending_bar = (pending > 0 || applying).then(|| {
                    h_flex()
                        .flex_shrink_0()
                        .gap_2()
                        .pl_2()
                        .border_l_1()
                        .border_color(theme.border)
                        .child(div().text_color(crate::chrome::amber()).font_weight(FontWeight::SEMIBOLD).child(tr!("Pending changes: {count}", count = pending)))
                        .child(
                            Button::new("discard")
                                .outline()
                                .small()
                                .icon(Icon::new(Lucide::Undo2))
                                .label(t("Discard"))
                                .disabled(applying)
                                .on_click(cx.listener(|this, _, _, cx| this.discard_pending(cx))),
                        )
                        .child(
                            h_flex()
                                .id("apply")
                                .h(px(24.))
                                .px_2p5()
                                .gap_1p5()
                                .rounded_md()
                                .bg(crate::chrome::amber())
                                .when(!applying, |el| el.cursor_pointer().hover(|s| s.bg(rgb(0xffc94d))))
                                .when(applying, |el| el.opacity(0.6))
                                .text_color(black())
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(Icon::new(Lucide::Save).xsmall())
                                .child(if applying { t("Applying…").to_string() } else { tr!("Apply {count}", count = pending) })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if !this.applying {
                                        this.apply_pending(window, cx);
                                    }
                                })),
                        )
                });
                let footer = h_flex()
                    .h(px(30.))
                    .flex_shrink_0()
                    .px_3()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(div().flex_1().child(if doc_lines.is_some() { tr!("{shown} of {total} documents", shown = shown, total = total) } else { tr!("{shown} of {total} rows", shown = shown, total = total) }))
                    .child(
                        Button::new("page-prev")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(Lucide::ChevronLeft))
                            .tooltip(t("Previous page"))
                            .disabled(page == 0)
                            .on_click(cx.listener(move |this, _, _, cx| this.set_page(page.saturating_sub(1), cx))),
                    )
                    .child(format!("{} / {pages}", page + 1))
                    .child(
                        Button::new("page-next")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(Lucide::ChevronRight))
                            .tooltip(t("Next page"))
                            .disabled(page + 1 >= pages)
                            .on_click(cx.listener(move |this, _, _, cx| this.set_page(page + 1, cx))),
                    );
                let editable: Option<AnyElement> = match &self.editable {
                    Some(Ok(t)) => Some(div().child(tr!("Editable: {table}", table = format!("{}.{}", t.schema, t.table))).into_any_element()),
                    Some(Err(reason)) => Some(
                        div()
                            .id("read-only")
                            .max_w(px(520.))
                            .truncate()
                            .child(tr!("Read-only: {reason}", reason = reason))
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
                            .h(px(32.))
                            .flex_shrink_0()
                            .px_3()
                            .gap_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .border_b_1()
                            .border_color(theme.border)
                            .children(switch)
                            .when_some(self.cte_preview.clone(), |el, name| {
                                el.child(div().flex_shrink_0().text_color(theme.foreground).child(tr!("Preview of CTE {name}", name = name)))
                            })
                            .child(div().flex_1().min_w_0().children(editable))
                            // The documents use the grid's sort, set from its headers.
                            .when_some(sort_label.filter(|_| doc_lines.is_some()), |el, label| {
                                el.child(div().flex_shrink_0().child(tr!("Sorted by {column}", column = label)))
                            })
                            .child(
                                div().w(px(200.)).child(
                                    Input::new(&self.filter).xsmall().prefix(Icon::new(Lucide::Funnel).xsmall().text_color(theme.muted_foreground)).cleanable(true),
                                ),
                            )
                            .when(doc_lines.is_none(), |el| {
                                el.child(columns)
                                .children(quick_edit)
                                .child(
                                    h_flex()
                                        .id("shortcuts")
                                        .gap_1()
                                        .cursor_default()
                                        .child(Icon::new(Lucide::Info).xsmall())
                                        .child(t("Shortcuts"))
                                        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(shortcuts).build(window, cx)),
                                )
                            })
                            .children(pending_bar),
                    )
                    .child(match doc_lines {
                        Some(lines) => {
                            let view = cx.entity().downgrade();
                            let on_toggle: crate::documents::OnToggle = Rc::new(move |path, cx| {
                                view.update(cx, |this, cx| this.toggle_doc(path, cx)).ok();
                            });
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .child(div().flex_1().min_h_0().child(crate::documents::view(lines, on_toggle, cx)))
                                .child(footer)
                                .into_any_element()
                        }
                        None => v_flex()
                            .flex_1()
                            .min_h_0()
                            .child(
                                div().flex_1().min_h_0().child(
                                    DataTable::new(table)
                                        // The grid's own row count covers one page; the name carries the total.
                                        .accessibility_label({
                                            let d = table.read(cx).delegate();
                                            tr!("Query results, {rows} rows, {columns} columns", rows = d.shown_rows(), columns = d.columns_count(cx))
                                        })
                                        .stripe(true)
                                        .with_size(if crate::settings::Settings::get(cx).compact { gpui_kit::component::Size::XSmall } else { gpui_kit::component::Size::Small }),
                                ),
                            )
                            .child(footer)
                            .into_any_element(),
                    })
                    .into_any_element()
            }
            _ => div().p_3().text_color(theme.muted_foreground).child(rs.messages().join("\n")).into_any_element(),
        }
    }

    /// Every statement of the run with its outcome and the database's messages.
    fn render_messages(&self, results: &[ResultSet], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if results.is_empty() {
            return div().p_3().text_color(theme.muted_foreground).child(t("No messages yet.")).into_any_element();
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
            return muted(t("Running EXPLAIN…"));
        }
        match &self.plan {
            None => muted(t("EXPLAIN (Ctrl+E) shows here the plan of the statement under the cursor.")),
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
                                .label(t("Open in a tab"))
                                .on_click(cx.listener(move |_, _, _, cx| cx.emit(QueryTabEvent::Open { title: t("Plan").into(), text: open.clone() }))),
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

/// The tab is drawn in two dock panels (`crate::dock`): its toolbar and
/// editor in one, its results in the other. Both take the tab's actions.
impl QueryTab {
    fn with_actions(&self, el: Div, cx: &mut Context<Self>) -> Div {
        el.key_context("QueryTab")
            .on_action(cx.listener(Self::run_statement))
            .on_action(cx.listener(Self::run_all))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::format))
            .on_action(cx.listener(Self::explain))
            .on_action(cx.listener(Self::preview_cte))
            .on_action(cx.listener(Self::save_file))
    }

    /// "▶ Preview name" on the blank row above each CTE, as the old app's
    /// CodeLens. Placed from the editor's last layout; rows out of view get none.
    fn render_cte_lenses(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let editor = self.editor.read(cx);
        let origin = editor.input_bounds().origin;
        let Some(line_height) = editor.line_height() else { return vec![] };
        let text = editor.text().clone();
        let value = editor.value().to_string();
        self.cte_names
            .iter()
            .filter_map(|range| {
                let row = text.offset_to_position(range.start.min(text.len())).line as usize;
                let row_top = editor.row_bounds(row)?.origin.y;
                let left = editor.range_to_bounds(&(range.start..range.start))?.origin.x;
                // Window coordinates, as the editor reports them.
                let top = row_top - line_height;
                if top < origin.y {
                    return None;
                }
                let name = value.get(range.clone())?.to_string();
                let at = range.start;
                let lens = div()
                        .id(SharedString::from(format!("cte-lens-{at}")))
                        .h(line_height)
                        .flex()
                        .items_center()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .cursor_pointer()
                        .hover(|s| s.text_color(cx.theme().link).underline())
                        .child(tr!("▶ Preview {name}", name = name))
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.preview_cte_at(at, window, cx);
                        }));
                Some(anchored().position(point(left, top)).child(lens).into_any_element())
            })
            .collect()
    }

    /// Finds the CTEs of the text and asks the editor for a blank row above each.
    fn update_cte_lenses(&mut self, cx: &mut Context<Self>) {
        let names = match self.connection() {
            Some(_) if self.dialect() != Dialect::MongoDb => omni_sql::cte_names(&self.editor.read(cx).value(), self.dialect()),
            _ => vec![],
        };
        let text = self.editor.read(cx).text().clone();
        let mut lines: Vec<usize> = names.iter().map(|r| text.offset_to_position(r.start.min(text.len())).line as usize).collect();
        lines.dedup();
        // Two CTEs on one line share one lens row: keep the first.
        let mut seen = std::collections::HashSet::new();
        self.cte_names = names.into_iter().filter(|r| seen.insert(text.offset_to_position(r.start.min(text.len())).line)).collect();
        if *self.cte_lines.borrow() != lines {
            *self.cte_lines.borrow_mut() = lines;
            self.editor.update(cx, |e, cx| e.refresh_spacers(cx));
        }
    }

    pub fn render_editor_pane(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let minimap = crate::chrome::minimap(&self.editor, self.marks.clone(), cx);
        let toolbar = self.render_toolbar(cx).into_any_element();
        self.with_actions(v_flex(), cx)
            .track_focus(&self.focus)
            .size_full()
            .child(toolbar)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(Editor::new(&self.editor).aria_label(tr!("SQL editor, {tab}", tab = self.title)).bordered(false).h_full())
                            .children(self.render_cte_lenses(cx)),
                    )
                    .child(minimap),
            )
            .into_any_element()
    }

    pub fn render_results_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let results = self.render_results(window, cx);
        self.with_actions(div(), cx).size_full().child(results).into_any_element()
    }
}

/// The number of statements in `text` when the cursor is on none of them
/// (on a line of its own between two), else 0: Run then asks which to run.
/// The rest of a statement's first or last line counts as on it.
fn statements_around(text: &str, cursor: usize, dialect: Dialect) -> usize {
    let all = omni_sql::split(text, omni_sql::SqlDialect::get(dialect));
    let on_one = all.iter().any(|s| {
        (s.range.start <= cursor && cursor <= s.range.end)
            || (cursor > s.range.end && !text[s.range.end..cursor].contains('\n'))
            || (cursor < s.range.start && !text[cursor..s.range.start].contains('\n'))
    });
    if on_one { 0 } else { all.len() }
}

/// Why the grid is read-only, in the app's language.
fn cte_preview_error(e: &omni_sql::CtePreviewError) -> String {
    use omni_sql::CtePreviewError as E;
    match e {
        E::NoCte => t("Place the cursor on a CTE of a WITH clause to preview it.").into(),
        E::Incomplete => t("The CTE under the cursor is not complete yet.").into(),
        E::Unsupported => t("CTEs with SEARCH or CYCLE cannot be previewed.").into(),
        E::DataModifying(name) => tr!("{name} changes data, so it is not run as a preview.", name = name),
    }
}

/// The app's own refusals in the user's language; what a database says stays as is.
fn failure_text(message: &str) -> String {
    if message.ends_with("only SELECT or WITH analytical statements are allowed") {
        return t("Only SELECT or WITH statements run here: this mode is read-only.").into();
    }
    message.to_string()
}

fn not_editable_text(reason: &omni_engine::NotEditable) -> String {
    use omni_engine::NotEditable as N;
    use omni_sql::NotEditableReason as Q;
    match reason {
        N::Connection(error) => error.clone(),
        N::Dialect(d) => tr!("Editing rows is not available for {kind} connections.", kind = d.label()),
        N::Query(q) => match q {
            Q::Unparsed => t("The query could not be parsed."),
            Q::SetOperation => t("Queries with UNION, INTERSECT or EXCEPT cannot be edited."),
            Q::NotSelect => t("Only a plain SELECT can be edited."),
            Q::Distinct => t("SELECT DISTINCT cannot be edited."),
            Q::Grouped => t("Queries with GROUP BY or HAVING cannot be edited."),
            Q::Window => t("Window functions (OVER) cannot be edited."),
            Q::Join => t("Queries with JOIN cannot be edited."),
            Q::NoTable => t("The query reads no table."),
            Q::ManyTables => t("Queries over more than one table cannot be edited."),
            Q::Subquery => t("Subqueries in FROM cannot be edited."),
            Q::NotSingleTable => t("The query does not read from a single table."),
            Q::StarMixed => t("SELECT * mixed with other columns cannot be mapped safely."),
        }
        .to_string(),
        N::NotCached(table) => tr!("Table {table} is not in the cached metadata; refresh the connection's metadata.", table = table),
        N::Unresolved(table) => tr!("Could not confirm which table {table} the query read, so its rows cannot be edited safely.", table = table),
        N::View(view) => tr!("{view} is a view; only tables can be edited.", view = view),
        N::ColumnsMismatch => t("The result columns do not match the query.").to_string(),
        N::NoPrimaryKey(table) => tr!("{table} has no known primary key, so rows cannot be identified safely.", table = table),
        N::KeyNotInResult(column) => tr!("The primary key column {column} is not in the result.", column = column),
    }
}

#[cfg(test)]
mod tests {
    use omni_core::Dialect;

    use super::statements_around;

    #[test]
    fn asks_only_when_the_cursor_is_between_statements() {
        let text = "select 1;\n\nselect 2;";
        assert_eq!(statements_around(text, text.find("\n\n").unwrap() + 1, Dialect::Postgres), 2);
        assert_eq!(statements_around(text, 3, Dialect::Postgres), 0);
        assert_eq!(statements_around(text, text.len() - 2, Dialect::Postgres), 0);
        // Right after the last `;`.
        assert_eq!(statements_around(text, text.len(), Dialect::Postgres), 0);
        // One statement runs as it is, wherever the cursor is.
        assert_eq!(statements_around("select 1;\n\n", 11, Dialect::Postgres), 1);
    }
}
