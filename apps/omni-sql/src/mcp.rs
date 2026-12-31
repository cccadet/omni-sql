//! MCP inside the app: the `omni-mcp` server with this window as its host.
//! The local endpoint (for `omni-sql mcp`) starts with the app; HTTP starts
//! from the MCP panel. Requests that need the window (the active tab, an
//! approval, a proposed edit) arrive as [`UiRequest`]s on the UI thread.

use crate::i18n::{t, tr};
use crate::sql_diff::{self, SqlDiff};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::{mpsc, oneshot};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{Diff, DiffFile, DiffHunkSeparator, DiffMode, DiffState};
use gpui_kit::component::highlighter::SyntaxHighlighter;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::{ConnectionConfig, Dialect, McpAccess, RunWarning};
use omni_engine::Engine;
use omni_mcp::transport::{self, HttpServer, LocalServer};
use omni_sql::{RiskAnalysis, RiskLevel};
use omni_mcp::{ActiveTab, ApprovalRequest, CallRecord, Host, ImportRequest, ImportSource, OmniSqlMcp, Proposal, ToolError};
use parking_lot::Mutex;

const HISTORY: usize = 200;

pub enum UiRequest {
    Active(oneshot::Sender<ActiveTab>),
    Approve(ApprovalRequest, oneshot::Sender<Option<String>>),
    Propose(Proposal, oneshot::Sender<Result<bool, ToolError>>),
    ApproveImport(ImportRequest, oneshot::Sender<bool>),
    DatasetsChanged,
    AnalysesChanged,
}

struct AppHost {
    tx: mpsc::UnboundedSender<UiRequest>,
    history: Arc<Mutex<VecDeque<CallRecord>>>,
    changed: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl Host for AppHost {
    async fn active_tab(&self) -> Result<ActiveTab, ToolError> {
        let (tx, rx) = oneshot::channel();
        self.tx.unbounded_send(UiRequest::Active(tx)).map_err(|_| ToolError::unavailable("The omni-sql window is closed"))?;
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(tab)) => Ok(tab),
            _ => Err(ToolError::unavailable("The omni-sql window did not answer")),
        }
    }

    async fn approve(&self, request: ApprovalRequest) -> Result<Option<String>, ToolError> {
        let (tx, rx) = oneshot::channel();
        self.tx.unbounded_send(UiRequest::Approve(request, tx)).map_err(|_| ToolError::unavailable("The omni-sql window is closed"))?;
        // A dialog closed without an answer is a rejection.
        Ok(rx.await.unwrap_or(None))
    }

    async fn propose(&self, proposal: Proposal) -> Result<bool, ToolError> {
        let (tx, rx) = oneshot::channel();
        self.tx.unbounded_send(UiRequest::Propose(proposal, tx)).map_err(|_| ToolError::unavailable("The omni-sql window is closed"))?;
        rx.await.unwrap_or(Ok(false))
    }

    async fn approve_import(&self, request: ImportRequest) -> Result<bool, ToolError> {
        let (tx, rx) = oneshot::channel();
        self.tx.unbounded_send(UiRequest::ApproveImport(request, tx)).map_err(|_| ToolError::unavailable("The omni-sql window is closed"))?;
        Ok(rx.await.unwrap_or(false))
    }

    fn datasets_changed(&self) {
        let _ = self.tx.unbounded_send(UiRequest::DatasetsChanged);
    }

    fn analyses_changed(&self) {
        let _ = self.tx.unbounded_send(UiRequest::AnalysesChanged);
    }

    fn record(&self, call: CallRecord) {
        let mut h = self.history.lock();
        if h.len() >= HISTORY {
            h.pop_front();
        }
        h.push_back(call);
        drop(h);
        let _ = self.changed.unbounded_send(());
    }
}

/// The MCP server and its listeners.
pub struct McpService {
    engine: Engine,
    server: OmniSqlMcp,
    pub history: Arc<Mutex<VecDeque<CallRecord>>>,
    pub local: Result<LocalServer, String>,
    pub http: Option<HttpServer>,
}

impl McpService {
    /// Starts the server and the local endpoint. Returns the requests the
    /// window must answer, and a tick for each recorded call and each client
    /// that connects or leaves.
    pub fn start(engine: &Engine) -> (Self, mpsc::UnboundedReceiver<UiRequest>, mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = mpsc::unbounded();
        let (changed, changed_rx) = mpsc::unbounded();
        let history: Arc<Mutex<VecDeque<CallRecord>>> = Arc::default();
        let host = Arc::new(AppHost { tx, history: history.clone(), changed: changed.clone() });
        let skills = match omni_mcp::install_skills(&omni_mcp::default_skills_dir()) {
            Ok(s) => Some(Arc::new(s)),
            Err(e) => {
                tracing::warn!("MCP skills unavailable: {e:#}");
                None
            }
        };
        let server = OmniSqlMcp::new(engine.clone(), host, skills, env!("CARGO_PKG_VERSION"));
        let local = engine
            .runtime()
            .block_on(transport::start_local(server.clone(), &transport::default_endpoint_file()))
            .map_err(|e| format!("{e:#}"));
        match &local {
            Ok(l) => {
                let mut clients = l.client_changes();
                engine.runtime().spawn(async move {
                    while clients.changed().await.is_ok() && changed.unbounded_send(()).is_ok() {}
                });
            }
            Err(e) => tracing::warn!("MCP local endpoint: {e}"),
        }
        (Self { engine: engine.clone(), server, history, local, http: None }, rx, changed_rx)
    }

    pub fn start_http(&mut self, port: u16, token: &str) -> anyhow::Result<()> {
        self.stop_http();
        let server = self.engine.runtime().block_on(transport::start_http(self.server.clone(), port, token, vec![]))?;
        self.http = Some(server);
        Ok(())
    }

    pub fn stop_http(&mut self) {
        if let Some(h) = self.http.take() {
            h.stop();
        }
    }

    pub fn shutdown(&mut self) {
        self.stop_http();
        if let Ok(l) = &self.local {
            l.stop();
        }
    }

    /// The command a STDIO client starts: this executable, or the alias that
    /// Windows keeps for the Store version, whose own folder has the version
    /// in its name and changes with each update.
    pub fn command() -> String {
        if crate::update::from_store()
            && let Some(local) = dirs::data_local_dir()
        {
            return local.join("Microsoft").join("WindowsApps").join("omni-sql.exe").display().to_string();
        }
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "omni-sql".into())
    }

    /// What to paste into a client: this executable with `mcp`, under the
    /// key the client expects (`mcpServers` for Claude and most clients,
    /// `servers` for VS Code / Copilot).
    pub fn client_config(key: &str) -> String {
        serde_json::to_string_pretty(&serde_json::json!({ key: { "omni-sql": { "command": Self::command(), "args": ["mcp"] } } })).unwrap_or_default()
    }
}

fn mcp_connections(engine: &Engine) -> Vec<ConnectionConfig> {
    engine.connections().into_iter().filter(|c| c.mcp_access() != McpAccess::Off).collect()
}

/// "Shop (SQLite)".
fn connection_name(c: &ConnectionConfig) -> String {
    format!("{} ({})", c.label, c.type_label())
}

fn connection_label(c: &ConnectionConfig, cx: &App) -> String {
    let environment = crate::environments::Environments::of(cx, c).map(|e| e.name());
    let mut parts = vec![connection_name(c)];
    parts.extend(environment.or_else(|| c.environment().map(str::to_string)));
    if c.mcp_access() == McpAccess::Read {
        parts.push(t("Read-only").into());
    }
    parts.join(" · ")
}

/// The dialogs' title, marked as coming from outside the app.
fn client_title(text: &'static str, cx: &App) -> impl IntoElement + use<> {
    let color = cx.theme().warning;
    h_flex()
        .gap_2()
        .child(div().px_2().py_0p5().rounded_full().bg(color.opacity(0.18)).text_color(color).text_xs().font_weight(FontWeight::SEMIBOLD).child(t("From AI client")))
        .child(text)
}

fn sql_heading(text: &str, accent: bool, cx: &App) -> Div {
    let color = if accent { cx.theme().primary } else { cx.theme().muted_foreground };
    div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(color).child(text.to_uppercase())
}

/// SQL in the editor's colors, to read before approving it.
struct SqlBlock {
    id: &'static str,
    text: SharedString,
    highlighter: SyntaxHighlighter,
    scroll: ScrollHandle,
}

impl SqlBlock {
    fn new(id: &'static str, sql: &str) -> Self {
        let mut highlighter = SyntaxHighlighter::new("sql");
        highlighter.update(None, &ropey::Rope::from_str(sql), None);
        Self { id, text: sql.to_string().into(), highlighter, scroll: ScrollHandle::new() }
    }

    fn render(&self, accent: bool, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let styles = self.highlighter.styles(&(0..self.text.len()), &*theme.highlight_theme);
        div()
            .relative()
            .rounded_md()
            .border_1()
            .border_color(if accent { theme.primary } else { theme.border })
            .bg(theme.secondary)
            .child(
                div()
                    .id(self.id)
                    .min_h(px(120.))
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .p_3()
                    .font_family(theme.mono_font_family.clone())
                    .text_sm()
                    .whitespace_normal()
                    .child(StyledText::new(self.text.clone()).with_highlights(styles)),
            )
            // What is approved must not hide below the edge: the bar stays visible.
            .child(div().absolute().inset_0().child(Scrollbar::vertical(&self.scroll).mode(ScrollbarMode::Always).viewport_from_layout()))
    }
}

// ───────── approval

/// SQL an MCP client wants to run; the user picks the connection.
struct ApprovalView {
    engine: Engine,
    sql: String,
    block: SqlBlock,
    limit: u32,
    requested: String,
    /// The client named the connection, rather than taking the active one.
    suggested: bool,
    active: Option<String>,
    selected: String,
    /// What the SQL does on the selected connection's dialect.
    risk: RiskAnalysis,
    /// What the check before running found on the selected connection.
    found: Vec<RunWarning>,
    /// The check of a connection just picked; Run waits for it.
    checking: Option<Task<()>>,
}

impl ApprovalView {
    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected == id {
            return;
        }
        self.selected = id;
        self.found.clear();
        self.checking = None;
        self.analyze();
        if self.blocked().is_none() && self.selected_connection().is_some_and(|c| c.dialect == Dialect::Firestore) {
            let rx = self.engine.preflight(&self.selected, &self.sql, self.limit as usize);
            self.checking = Some(cx.spawn(async move |this, cx| {
                let found = rx.await.ok().and_then(Result::ok).unwrap_or_default();
                this.update(cx, |this, cx| {
                    this.found = found;
                    cx.notify();
                    this.checking.take()
                })
                .ok();
            }));
        }
        cx.notify();
    }

    fn analyze(&mut self) {
        self.risk = self.selected_connection().map(|c| omni_sql::analyze_risk(&self.sql, c.dialect)).unwrap_or_default();
    }

    fn selected_connection(&self) -> Option<ConnectionConfig> {
        self.engine.connection(&self.selected).filter(|c| c.mcp_access() != McpAccess::Off)
    }

    /// Why Run is disabled for the selected connection.
    fn blocked(&self) -> Option<String> {
        match self.selected_connection() {
            None => Some(t("This connection is not available to MCP.").into()),
            Some(c) => omni_mcp::access_refusal(&c, &self.sql),
        }
    }

    /// Run is red only where a mistake costs more.
    fn dangerous(&self) -> bool {
        self.risk.level() != RiskLevel::None || self.selected_connection().is_some_and(|c| omni_mcp::is_production(&c))
    }
}

impl Render for ApprovalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let selected = self.selected_connection();
        let mut alerts: Vec<Alert> = vec![];
        if let Some(c) = &selected {
            if Some(&c.id) != self.active.as_ref() {
                alerts.push(Alert::warning("mcp-not-active", t("This is not the active tab's connection.")));
            }
            if omni_mcp::is_production(c) {
                alerts.push(Alert::error("mcp-production", t("Production environment: review the SQL carefully before running it.")));
            }
            for (i, f) in self.risk.findings.iter().enumerate() {
                let kind = crate::risk_dialog::describe(f.kind);
                let text = match &f.object { Some(o) => format!("{kind}: {o}"), None => kind.into() };
                alerts.push(if f.level == RiskLevel::Critical { Alert::error(("mcp-risk", i), text) } else { Alert::warning(("mcp-risk", i), text) });
            }
        }
        let changed = self.selected != self.requested;
        if changed {
            alerts.push(Alert::warning("mcp-changed", t("You changed the connection the client suggested.")));
        }
        alerts.extend(self.blocked().map(|b| Alert::error("mcp-blocked", b)));
        let read_only = selected.as_ref().is_some_and(|c| omni_sql::check_read_only(&self.sql, c.dialect).is_ok());
        let environment = selected.as_ref().and_then(|c| crate::environments::Environments::of(cx, c)).map(crate::environments::badge);
        let current = self.selected.clone();
        v_flex()
            .gap_3()
            .child(div().text_sm().child(if read_only {
                t("This read-only query will run on the connection below. Results will be shared with the MCP client.")
            } else {
                t("This SQL will run on the connection below and may modify data or schema. Results will be shared with the MCP client.")
            }))
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child(t("Run on connection")))
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Button::new("mcp-connection")
                                        .outline()
                                        .w_full()
                                        .justify_between()
                                        .label(selected.as_ref().map(|c| connection_label(c, cx)).unwrap_or_else(|| t("Choose a connection").into()))
                                        .dropdown_caret(true)
                                        .dropdown_menu(move |mut menu, _, cx| {
                                            let Some(this) = view.upgrade() else { return menu };
                                            for c in mcp_connections(&this.read(cx).engine) {
                                                let view = view.clone();
                                                let id = c.id.clone();
                                                menu = menu.item(PopupMenuItem::new(connection_label(&c, cx)).checked(c.id == current).on_click(move |_, _, cx| {
                                                    view.update(cx, |this, cx| this.select(id.clone(), cx)).ok();
                                                }));
                                            }
                                            menu
                                        }),
                                ),
                            )
                            .children(environment)
                            .child(div().text_sm().child(tr!("Row limit: {limit}", limit = self.limit))),
                    )
                    .when(self.suggested && !changed, |el| {
                        el.child(div().text_xs().text_color(cx.theme().muted_foreground).child(t("Connection suggested by the MCP client.")))
                    }),
            )
            .when(!alerts.is_empty(), |el| el.child(v_flex().gap_2().children(alerts.into_iter().map(|a| a.small()))))
            .children(self.found.iter().enumerate().map(|(i, w)| {
                let (title, text, detail, url) = crate::query_tab::run_warning_text(w);
                v_flex()
                    .gap_1()
                    .text_sm()
                    .child(Alert::warning(("mcp-warning", i), format!("{title}. {text}")).small())
                    .children(detail.map(|d| div().id(("mcp-warning-detail", i)).max_h(px(100.)).overflow_y_scroll().text_xs().text_color(cx.theme().muted_foreground).child(d)))
                    .children(url.map(|url| {
                        h_flex().child(Button::new(("mcp-warning-index", i)).outline().small().label(t("Create index…")).on_click(move |_, _, cx| cx.open_url(&url)))
                    }))
            }))
            .when(self.checking.is_some(), |el| el.child(div().text_sm().text_color(cx.theme().muted_foreground).child(t("Checking…"))))
            .child(v_flex().gap_1().child(sql_heading(t("Proposed SQL"), true, cx)).child(self.block.render(true, cx)))
    }
}

/// A failed call's code (see `omni_mcp::ToolError`) in words.
fn outcome_label(code: &str) -> String {
    match code {
        "rejected" => t("Rejected").into(),
        "read_only" => t("Read-only").into(),
        "invalid" => t("Invalid request").into(),
        "unavailable" => t("Unavailable").into(),
        "timeout" => t("No answer in time").into(),
        "stale" => t("Outdated").into(),
        "backend_error" => t("Database error").into(),
        other => other.into(),
    }
}

type Reply<T> = Rc<RefCell<Option<oneshot::Sender<T>>>>;

fn send<T>(reply: &Reply<T>, value: T) {
    if let Some(tx) = reply.borrow_mut().take() {
        let _ = tx.send(value);
    }
}

pub fn open_approval(engine: Engine, request: ApprovalRequest, active: Option<String>, reply: oneshot::Sender<Option<String>>, window: &mut Window, cx: &mut App) {
    crate::notify::desktop(t("MCP approval"), t("An MCP client asks to run SQL. Approve or reject it in omni-sql."), window, cx);
    let view = cx.new(|_| {
        let mut view = ApprovalView {
            engine,
            sql: request.sql.clone(),
            block: SqlBlock::new("mcp-sql", &request.sql),
            limit: request.limit,
            requested: request.connection_id.clone(),
            suggested: request.suggested,
            active,
            selected: request.connection_id.clone(),
            risk: RiskAnalysis::default(),
            found: request.warnings.clone(),
            checking: None,
        };
        view.analyze();
        view
    });
    let reply: Reply<Option<String>> = Rc::new(RefCell::new(Some(reply)));
    let (r1, r2, r3) = (reply.clone(), reply.clone(), reply.clone());
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let dialog = dialog.centered();
        let (run, reject, closed) = (r1.clone(), r2.clone(), r3.clone());
        let v = view.clone();
        let blocked = view.read(cx).blocked().is_some() || view.read(cx).checking.is_some();
        let dangerous = view.read(cx).dangerous();
        dialog
            .title(client_title(t("Approve SQL execution"), cx))
            .w(px(900.))
            .child(view.clone())
            .on_close(move |_, _, _| send(&closed, None))
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("mcp-reject").outline().label(t("Reject")).on_click(move |_, window, cx| {
                        send(&reject, None);
                        window.close_dialog(cx);
                    }))
                    .child(Button::new("mcp-run").map(|b| if dangerous { b.danger() } else { b.primary() }).label(t("Run")).disabled(blocked).on_click(move |_, window, cx| {
                        let chosen = v.read(cx).selected.clone();
                        send(&run, Some(chosen));
                        window.close_dialog(cx);
                    })),
            )
    });
    watch_cancel(request.cancel, reply, id, window, cx);
}

// ───────── import

/// A file or a query result an MCP client wants to copy into DuckDB.
struct ImportView {
    engine: Engine,
    source: ImportSource,
    name: String,
    analysis: Option<String>,
    block: Option<SqlBlock>,
}

fn file_size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.),
        1_048_576..1_073_741_824 => format!("{:.1} MB", bytes as f64 / 1_048_576.),
        _ => format!("{:.1} GB", bytes as f64 / 1_073_741_824.),
    }
}

impl Render for ImportView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let field = |label: &str, value: String| {
            h_flex()
                .gap_3()
                .items_start()
                .text_sm()
                .child(div().w(px(130.)).flex_shrink_0().text_color(theme.muted_foreground).child(label.to_string()))
                .child(div().flex_1().min_w_0().whitespace_normal().child(value))
        };
        let body = match &self.source {
            ImportSource::File { path, bytes, options } => {
                let excel = &options.excel;
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.primary)
                            .bg(theme.secondary)
                            .font_family(theme.mono_font_family.clone())
                            .text_sm()
                            .whitespace_normal()
                            .child(path.display().to_string()),
                    )
                    .child(field(t("Size"), file_size(*bytes)))
                    .children(options.delimiter.as_ref().map(|d| field(t("Delimiter"), if d == "\t" { t("Tab").into() } else { d.clone() })))
                    .children(excel.sheet.as_ref().map(|s| field(t("Sheet"), s.clone())))
                    .children(excel.range.as_ref().map(|r| field(t("Cells"), r.clone())))
            }
            ImportSource::Query { connection_id, warnings, .. } => {
                let c = self.engine.connection(connection_id);
                let mut alerts: Vec<Alert> = vec![];
                if c.as_ref().is_some_and(omni_mcp::is_production) {
                    alerts.push(Alert::error("mcp-import-production", t("Production environment: every row of this query will be read.")));
                }
                for (i, w) in warnings.iter().enumerate() {
                    let (title, text, ..) = crate::query_tab::run_warning_text(w);
                    alerts.push(Alert::warning(("mcp-import-warning", i), format!("{title}. {text}")));
                }
                v_flex()
                    .gap_2()
                    .child(field(t("Read from"), c.as_ref().map(|c| connection_label(c, cx)).unwrap_or_default()))
                    .children(alerts.into_iter().map(|a| a.small()))
                    .children(self.block.as_ref().map(|b| b.render(true, cx)))
            }
        };
        v_flex()
            .gap_3()
            .child(div().text_sm().child(match &self.source {
                ImportSource::File { .. } => t("This file will be copied into Local analysis (DuckDB) on this computer."),
                ImportSource::Query { .. } => t("The rows of this read-only query will be copied into Local analysis (DuckDB) on this computer."),
            }))
            .child(body)
            .child(field(t("Dataset"), self.name.clone()))
            .children(self.analysis.clone().map(|a| field(t("Analysis"), a)))
            .child(div().text_xs().text_color(theme.muted_foreground).child(t("The MCP client receives the columns, the row count and the first rows. It can query the rest under the approval settings of Local analysis.")))
    }
}

pub fn open_import(engine: Engine, request: ImportRequest, reply: oneshot::Sender<bool>, window: &mut Window, cx: &mut App) {
    crate::notify::desktop(t("MCP approval"), t("An MCP client asks to import data into Local analysis. Approve or reject it in omni-sql."), window, cx);
    let block = match &request.source {
        ImportSource::Query { sql, .. } => Some(SqlBlock::new("mcp-import-sql", sql)),
        ImportSource::File { .. } => None,
    };
    let view = cx.new(|_| ImportView { engine, source: request.source, name: request.name, analysis: request.analysis, block });
    let reply: Reply<bool> = Rc::new(RefCell::new(Some(reply)));
    let (r1, r2, r3) = (reply.clone(), reply.clone(), reply.clone());
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let (accept, reject, closed) = (r1.clone(), r2.clone(), r3.clone());
        dialog
            .centered()
            .title(client_title(t("Approve import"), cx))
            .w(px(720.))
            .child(view.clone())
            .on_close(move |_, _, _| send(&closed, false))
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("mcp-import-reject").outline().label(t("Reject")).on_click(move |_, window, cx| {
                        send(&reject, false);
                        window.close_dialog(cx);
                    }))
                    .child(Button::new("mcp-import-accept").primary().label(t("Import")).on_click(move |_, window, cx| {
                        send(&accept, true);
                        window.close_dialog(cx);
                    })),
            )
    });
    watch_cancel(request.cancel, reply, id, window, cx);
}

/// Closes the dialog when the client gives up.
fn watch_cancel<T: 'static>(cancel: tokio_util::sync::CancellationToken, reply: Reply<T>, id: gpui_kit::component::dialog::DialogId, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        cancel.cancelled().await;
        if reply.borrow_mut().take().is_some() {
            handle.update(cx, |_, window, cx| window.close_dialog_by_id(id, cx)).ok();
        }
    })
    .detach();
}

// ───────── proposed edit

/// The tab a proposal would change.
pub struct ProposalTarget {
    pub title: String,
    pub connection: Option<ConnectionConfig>,
    pub sql: String,
}

/// What the client wants to change in the active tab.
struct ProposalView {
    rationale: String,
    tab: String,
    connection: Option<String>,
    /// The comparison and its viewer; both texts in full when there is none
    /// (only line endings differ).
    diff: Result<(SqlDiff, Entity<DiffState>), [SqlBlock; 2]>,
}

/// Height of a line in the viewer.
const DIFF_ROW: f32 = 21.;

impl ProposalView {
    fn new(proposal: &Proposal, target: &ProposalTarget, cx: &mut Context<Self>) -> Self {
        let diff = sql_diff::compare(&target.sql, &proposal.sql).and_then(|d| match DiffFile::parse(&d.patch) {
            Ok(files) => {
                let state = cx.new(|cx| DiffState::new(files.into_iter().map(|f| f.with_language("sql")), cx).with_mode(DiffMode::Split).with_min_collapsed_lines(8));
                Some((d, state))
            }
            Err(e) => {
                tracing::warn!("MCP proposal diff: {e}");
                None
            }
        });
        Self {
            rationale: proposal.rationale.clone(),
            tab: target.title.clone(),
            connection: target.connection.as_ref().map(connection_name),
            diff: diff.ok_or_else(|| [SqlBlock::new("mcp-before", &target.sql), SqlBlock::new("mcp-after", &proposal.sql)]),
        }
    }

    fn hint(&self) -> String {
        let rules = format!("{} {}", t("Nothing runs until you click Apply."), t("Undo with Ctrl+Z after applying."));
        match &self.diff {
            Ok((d, _)) => format!("{} · {rules}", tr!("Lines removed: {removed} · added: {added}", removed = d.removed, added = d.added)),
            Err(_) => rules,
        }
    }
}

impl Render for ProposalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let half = || div().flex_1().min_w_0();
        let (before, after) = (sql_heading(t("Original SQL"), false, cx), sql_heading(t("Proposed SQL"), true, cx));
        let body = match &self.diff {
            Ok((d, state)) => {
                let most = (f32::from(window.viewport_size().height) * 0.5).max(200.);
                let wanted = d.rows as f32 * DIFF_ROW + 8.;
                let move_to = |id: &'static str, icon: IconName, label: &'static str, step: fn(&mut DiffState, &mut Context<DiffState>)| {
                    let state = state.clone();
                    Button::new(id).ghost().xsmall().icon(icon).tooltip(label).on_click(move |_, _, cx| state.update(cx, step))
                };
                v_flex()
                    .gap_1()
                    .child(
                        h_flex().gap_3().child(half().child(before)).child(
                            half().child(h_flex().justify_between().child(after).when(wanted > most, |el| {
                                el.child(
                                    h_flex()
                                        .child(move_to("mcp-previous-change", IconName::ChevronUp, t("Previous change"), DiffState::previous_change))
                                        .child(move_to("mcp-next-change", IconName::ChevronDown, t("Next change"), DiffState::next_change)),
                                )
                            })),
                        ),
                    )
                    .child(
                        div().h(px(wanted.clamp(200., most))).rounded_md().border_1().border_color(cx.theme().primary).overflow_hidden().child(
                            Diff::new(state).header_visible(false).hunk_separator(DiffHunkSeparator::Simple).soft_wrap(true).size_full(),
                        ),
                    )
            }
            Err([a, b]) => v_flex().child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(half().child(v_flex().gap_1().child(before).child(a.render(false, cx))))
                    .child(half().child(v_flex().gap_1().child(after).child(b.render(true, cx)))),
            ),
        };
        v_flex()
            .gap_3()
            .child(div().text_sm().child(tr!("Rationale: {rationale}", rationale = self.rationale)))
            .child(
                h_flex()
                    .gap_4()
                    .text_xs()
                    .text_color(muted)
                    .child(tr!("Tab: {title}", title = self.tab))
                    .children(self.connection.as_ref().map(|c| tr!("Active connection: {connection}", connection = c))),
            )
            .child(body)
    }
}

/// Shows the proposal against the active tab's SQL. `apply` replaces it and
/// returns false when the tab changed since (a stale proposal).
pub fn open_proposal(
    proposal: Proposal,
    target: ProposalTarget,
    reply: oneshot::Sender<Result<bool, ToolError>>,
    apply: impl Fn(&str, &str, &mut Window, &mut App) -> bool + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    crate::notify::desktop(t("MCP approval"), t("An MCP client proposes SQL for the active tab. Review it in omni-sql."), window, cx);
    let reply: Reply<Result<bool, ToolError>> = Rc::new(RefCell::new(Some(reply)));
    let (r1, r2, r3) = (reply.clone(), reply.clone(), reply.clone());
    let apply = Rc::new(apply);
    let view = cx.new(|cx| ProposalView::new(&proposal, &target, cx));
    let (before, sql) = (target.sql, proposal.sql.clone());
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let dialog = dialog.centered();
        let (accept, reject, closed) = (r1.clone(), r2.clone(), r3.clone());
        let (apply, before_sql, after_sql) = (apply.clone(), before.clone(), sql.clone());
        dialog
            .title(client_title(t("Review SQL edit"), cx))
            .w(px(900.))
            .child(view.clone())
            .on_close(move |_, _, _| send(&closed, Ok(false)))
            .footer(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().min_w_0().text_xs().text_color(cx.theme().muted_foreground).child(view.read(cx).hint()))
                    .child(Button::new("mcp-proposal-reject").outline().label(t("Reject")).on_click(move |_, window, cx| {
                        send(&reject, Ok(false));
                        window.close_dialog(cx);
                    }))
                    .child(Button::new("mcp-proposal-apply").primary().label(t("Apply")).on_click(move |_, window, cx| {
                        if apply(&before_sql, &after_sql, window, cx) {
                            send(&accept, Ok(true));
                        } else {
                            send(&accept, Err(ToolError::new("stale", "The SQL in the tab changed after the proposal was made")));
                            window.push_notification(t("The tab changed since the proposal was made; it was not applied."), cx);
                        }
                        window.close_dialog(cx);
                    })),
            )
    });
    watch_cancel(proposal.cancel, reply, id, window, cx);
}


// ───────── panel

#[derive(Clone, Copy, PartialEq)]
enum Section {
    Configuration,
    Activity,
}

/// The client whose configuration the panel shows.
#[derive(Clone, Copy, PartialEq)]
enum Client {
    Copilot,
    Claude,
    Http,
    Stdio,
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Errors,
}

/// Status, client configuration (Copilot / Claude / HTTP / STDIO, each with
/// a Copy button) and the call history, as the old app's MCP dialog.
pub struct McpPanel {
    service: Entity<McpService>,
    engine: Engine,
    port: Entity<InputState>,
    token: Entity<InputState>,
    error: Option<String>,
    section: Section,
    client: Client,
    filter: Filter,
}

/// A value to paste somewhere, with its Copy button.
fn copy_card(id: &'static str, label: &str, help: Option<&str>, value: String, multiline: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let copied = value.clone();
    let what = label.to_string();
    v_flex()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .gap_3()
                .items_start()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(label.to_string()))
                        .children(help.map(|h| div().text_xs().text_color(theme.muted_foreground).child(h.to_string()))),
                )
                .child(Button::new(id).outline().small().icon(Icon::new(Lucide::Copy)).label(t("Copy")).on_click(move |_, window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                    window.push_notification(tr!("{what} copied.", what = what), cx);
                })),
        )
        .child(
            div()
                .p_2()
                .rounded_md()
                .bg(theme.secondary)
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .when(!multiline, |el| el.truncate())
                .child(value),
        )
}

impl McpPanel {
    pub fn open(service: Entity<McpService>, engine: Engine, window: &mut Window, cx: &mut App) {
        let panel = cx.new(|cx| {
            let port = cx.new(|cx| InputState::new(window, cx).default_value(transport::DEFAULT_HTTP_PORT.to_string()));
            let token = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(t("At least 16 characters, not kept after closing")));
            cx.observe(&service, |_, _, cx| cx.notify()).detach();
            McpPanel { service, engine, port, token, error: None, section: Section::Configuration, client: Client::Copilot, filter: Filter::All }
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let dialog = dialog.centered();
            dialog
                .title(t("MCP client"))
                .w(px(720.))
                .child(panel.clone())
                .footer(h_flex().justify_end().child(Button::new("mcp-close").outline().label(t("Close")).on_click(|_, window, cx| window.close_dialog(cx))))
        });
    }

    fn toggle_http(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let running = self.service.read(cx).http.is_some();
        if running {
            self.service.update(cx, |s, cx| {
                s.stop_http();
                cx.notify();
            });
            self.error = None;
            return;
        }
        let port = self.port.read(cx).value().trim().parse::<u16>();
        let token = self.token.read(cx).value().to_string();
        let result = match port {
            Ok(_) if token.len() < 16 || token.chars().any(char::is_whitespace) => Err(anyhow::anyhow!(t("Use an HTTP token with at least 16 characters and no spaces."))),
            Ok(port) => self.service.update(cx, |s, cx| {
                let r = s.start_http(port, &token);
                cx.notify();
                r
            }),
            Err(_) => Err(anyhow::anyhow!(t("Enter a port between 1 and 65535."))),
        };
        self.error = result.err().map(|e| format!("{e:#}"));
        if self.error.is_none() {
            self.token.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    fn render_configuration(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let client = self.client;
        let choice = |id: &'static str, label: &'static str, value: Client, cx: &mut Context<Self>| {
            Button::new(id).small().label(label).map(|b| if client == value { b.primary() } else { b.ghost() }).on_click(cx.listener(move |this, _, _, cx| {
                this.client = value;
                cx.notify();
            }))
        };
        let body: AnyElement = match client {
            Client::Copilot => copy_card(
                "mcp-copy-copilot",
                "mcp.json",
                Some(t("VS Code / GitHub Copilot: paste into .vscode/mcp.json (or the user mcp.json).")),
                McpService::client_config("servers"),
                true,
                cx,
            )
            .into_any_element(),
            Client::Claude => copy_card(
                "mcp-copy-claude",
                "mcpServers",
                Some(t("Claude Desktop, Claude Code (.mcp.json), Cursor and most clients.")),
                McpService::client_config("mcpServers"),
                true,
                cx,
            )
            .into_any_element(),
            Client::Stdio => v_flex()
                .gap_2()
                .child(copy_card("mcp-copy-command", t("Command"), None, McpService::command(), false, cx))
                .child(copy_card("mcp-copy-arg", t("Argument 1"), None, "mcp".into(), false, cx))
                .into_any_element(),
            Client::Http => {
                let http = self.service.read(cx).http.as_ref().map(|h| (h.endpoint(), h.active_requests()));
                let running = http.is_some();
                v_flex()
                    .gap_2()
                    .child(div().text_sm().text_color(theme.muted_foreground).child(
                        t("Streamable HTTP on 127.0.0.1 only. Clients send Authorization: Bearer <token>; the token is not kept after you close omni-sql."),
                    ))
                    .when_some(http.clone(), |el, (endpoint, _)| el.child(copy_card("mcp-copy-endpoint", t("Endpoint"), None, endpoint.to_string(), false, cx)))
                    .when(!running, |el| {
                        el.child(v_flex().gap_1().child(div().text_sm().child(t("Token"))).child(Input::new(&self.token)))
                            .child(v_flex().gap_1().child(div().text_sm().child(t("Port"))).child(div().w(px(140.)).child(Input::new(&self.port))))
                    })
                    .children(self.error.clone().map(|e| div().text_sm().text_color(theme.danger).child(e)))
                    .child(
                        h_flex().child(
                            Button::new("mcp-http")
                                .outline()
                                .label(if running { t("Stop HTTP") } else { t("Start HTTP") })
                                .on_click(cx.listener(|this, _, window, cx| this.toggle_http(window, cx))),
                        ),
                    )
                    .into_any_element()
            }
        };
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("Configure client")))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(t("The client starts this executable with mcp; it keeps working after omni-sql restarts. Never share the endpoint file or a token."))),
            )
            .child(
                h_flex()
                    .gap_1()
                    .p_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .child(choice("mcp-client-copilot", t("Copilot / VS Code"), Client::Copilot, cx))
                    .child(choice("mcp-client-claude", t("Claude / others"), Client::Claude, cx))
                    .child(choice("mcp-client-http", "HTTP", Client::Http, cx))
                    .child(choice("mcp-client-stdio", "STDIO", Client::Stdio, cx)),
            )
            .child(body)
            .into_any_element()
    }

    fn render_activity(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let now = omni_engine::omni_store::now_ms();
        let filter = self.filter;
        let calls: Vec<CallRecord> = self.service.read(cx).history.lock().iter().rev().cloned().collect();
        let total = calls.len();
        let shown: Vec<CallRecord> = calls.into_iter().filter(|c| filter == Filter::All || c.outcome != "ok").collect();
        let choice = |id: &'static str, label: &'static str, value: Filter, cx: &mut Context<Self>| {
            Button::new(id).xsmall().label(label).map(|b| if filter == value { b.primary() } else { b.ghost() }).on_click(cx.listener(move |this, _, _, cx| {
                this.filter = value;
                cx.notify();
            }))
        };
        let empty = if total == 0 { Some(t("No calls yet.")) } else if shown.is_empty() { Some(t("No calls match this filter.")) } else { None };
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("Recent requests")))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(t("Tool calls of this session, newest first. The rows returned are never kept."))),
                    )
                    .child(h_flex().flex_shrink_0().gap_1().child(choice("mcp-filter-all", t("All"), Filter::All, cx)).child(choice("mcp-filter-errors", t("Errors"), Filter::Errors, cx))),
            )
            .children(empty.map(|e| div().py_4().text_sm().text_color(theme.muted_foreground).child(e)))
            .child(
                div().id("mcp-history").max_h(px(300.)).overflow_y_scroll().child(v_flex().gap_1().children(shown.into_iter().map(|c| {
                    let ok = c.outcome == "ok";
                    let conn = c.connection_id.as_ref().and_then(|id| self.engine.connection(id)).map(|c| c.label).unwrap_or_default();
                    let secs = ((now - c.at_ms) / 1000).max(0);
                    let ago = if secs < 60 { tr!("{seconds} s ago", seconds = secs) } else { crate::chrome::age(c.at_ms) };
                    h_flex()
                        .gap_2()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .text_sm()
                        .child(
                            div()
                                .px_1p5()
                                .rounded_sm()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if ok { theme.success } else { theme.danger })
                                .bg(if ok { theme.success.opacity(0.12) } else { theme.danger.opacity(0.12) })
                                .child(if ok { t("Success").to_string() } else { outcome_label(&c.outcome) }),
                        )
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(c.tool))
                        .when(!conn.is_empty(), |el| el.child(div().text_color(theme.muted_foreground).truncate().child(conn)))
                        .when(c.auto_approved, |el| el.child(div().text_xs().text_color(theme.muted_foreground).child(t("auto-approved"))))
                        .child(div().flex_1())
                        .child(div().text_xs().text_color(theme.muted_foreground).child(format!("{} ms · {ago}", c.elapsed.as_millis())))
                }))),
            )
            .into_any_element()
    }
}

impl Render for McpPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let amber = crate::chrome::amber();
        let service = self.service.read(cx);
        let (ok, clients, local_error) = match &service.local {
            Ok(l) => (true, l.connected_clients(), None),
            Err(e) => (false, 0, Some(e.clone())),
        };
        let http_requests = service.http.as_ref().map_or(0, |h| h.active_requests());
        let calls = service.history.lock().len();
        let (title, subtitle, color) = match (ok, clients) {
            (false, _) => (t("MCP unavailable").to_string(), t("The local endpoint could not start.").to_string(), theme.danger),
            (true, 0) => (t("MCP ready · listening").to_string(), t("No MCP client is connected.").to_string(), amber),
            (true, n) => (t("MCP connected").to_string(), if n == 1 { t("1 client connected.").to_string() } else { tr!("{count} clients connected.", count = n) }, theme.success),
        };
        let stat = |label: &'static str, value: String, good: bool| {
            v_flex()
                .flex_1()
                .gap_1()
                .p_2()
                .rounded_md()
                .bg(theme.secondary)
                .child(div().text_xs().text_color(theme.muted_foreground).child(label))
                .child(div().text_sm().font_weight(FontWeight::BOLD).when(good, |el| el.text_color(theme.success)).child(value))
        };
        let section = self.section;
        let tab = |id: &'static str, label: String, value: Section, cx: &mut Context<Self>| {
            let active = section == value;
            div()
                .id(id)
                .px_2()
                .py_1p5()
                .text_sm()
                .cursor_pointer()
                .border_b_2()
                .border_color(if active { amber } else { transparent_black() })
                .text_color(if active { theme.foreground } else { theme.muted_foreground })
                .when(active, |el| el.font_weight(FontWeight::SEMIBOLD))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.section = value;
                    cx.notify();
                }))
        };
        let body = match section {
            Section::Configuration => self.render_configuration(cx),
            Section::Activity => self.render_activity(cx),
        };
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_3()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(color.opacity(0.6))
                    .bg(color.opacity(0.08))
                    .child(div().size(px(8.)).rounded_full().bg(color))
                    .child(Icon::new(Lucide::Plug).text_color(color))
                    .child(
                        v_flex()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(subtitle)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(stat(t("Desktop UI"), t("Ready").into(), true))
                    .child(stat(t("Local clients"), clients.to_string(), false))
                    .child(stat(t("Active HTTP requests"), http_requests.to_string(), false))
                    .child(stat(t("Calls this session"), calls.to_string(), false)),
            )
            .children(local_error.map(|e| div().p_2().rounded_md().border_1().border_color(theme.danger).text_sm().text_color(theme.danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(tab("mcp-tab-config", t("Configuration").into(), Section::Configuration, cx))
                    .child(tab("mcp-tab-activity", if calls > 0 { tr!("Activity ({count})", count = calls) } else { t("Activity").into() }, Section::Activity, cx)),
            )
            .child(body)
    }
}
