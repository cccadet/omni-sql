//! MCP inside the app: the `omni-mcp` server with this window as its host.
//! The local endpoint (for `omni-sql mcp`) starts with the app; HTTP starts
//! from the MCP panel. Requests that need the window (the active tab, an
//! approval, a proposed edit) arrive as [`UiRequest`]s on the UI thread.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::{mpsc, oneshot};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::{ConnectionConfig, McpAccess};
use omni_engine::Engine;
use omni_mcp::transport::{self, HttpServer, LocalServer};
use omni_mcp::{ActiveTab, ApprovalRequest, CallRecord, Host, OmniSqlMcp, Proposal, ToolError};
use parking_lot::Mutex;

const HISTORY: usize = 200;

pub enum UiRequest {
    Active(oneshot::Sender<ActiveTab>),
    Approve(ApprovalRequest, oneshot::Sender<Option<String>>),
    Propose(Proposal, oneshot::Sender<Result<bool, ToolError>>),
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
    /// window must answer, and a tick for each recorded call.
    pub fn start(engine: &Engine) -> (Self, mpsc::UnboundedReceiver<UiRequest>, mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = mpsc::unbounded();
        let (changed, changed_rx) = mpsc::unbounded();
        let history: Arc<Mutex<VecDeque<CallRecord>>> = Arc::default();
        let host = Arc::new(AppHost { tx, history: history.clone(), changed });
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
        if let Err(e) = &local {
            tracing::warn!("MCP local endpoint: {e}");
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

    /// What to paste into a client: this executable with `mcp`.
    pub fn client_config() -> String {
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "omni-sql".into());
        serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": { "omni-sql": { "command": exe, "args": ["mcp"] } } })).unwrap_or_default()
    }
}

fn mcp_connections(engine: &Engine) -> Vec<ConnectionConfig> {
    engine.connections().into_iter().filter(|c| c.mcp_access() != McpAccess::Off).collect()
}

fn connection_label(c: &ConnectionConfig) -> String {
    match c.environment() {
        Some(env) => format!("{} · {} · {env}", c.label, c.dialect.label()),
        None => format!("{} · {}", c.label, c.dialect.label()),
    }
}

fn code_block(id: &'static str, text: String, cx: &App) -> impl IntoElement {
    div()
        .id(id)
        .max_h(px(220.))
        .overflow_y_scroll()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .font_family("monospace")
        .text_sm()
        .whitespace_normal()
        .child(text)
}

// ───────── approval

/// SQL an MCP client wants to run; the user picks the connection.
struct ApprovalView {
    engine: Engine,
    sql: String,
    limit: u32,
    suggested: String,
    active: Option<String>,
    selected: String,
}

impl ApprovalView {
    fn selected_connection(&self) -> Option<ConnectionConfig> {
        self.engine.connection(&self.selected).filter(|c| c.mcp_access() != McpAccess::Off)
    }

    /// Why Run is disabled for the selected connection.
    fn blocked(&self) -> Option<String> {
        match self.selected_connection() {
            None => Some("This connection is not available to MCP.".into()),
            Some(c) => omni_mcp::access_refusal(&c, &self.sql),
        }
    }
}

impl Render for ApprovalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let selected = self.selected_connection();
        let mut warnings: Vec<String> = vec![];
        if let Some(c) = &selected {
            if Some(&c.id) != self.active.as_ref() {
                warnings.push("This is not the active tab's connection.".into());
            }
            if omni_mcp::is_production(c) {
                warnings.push("Production environment.".into());
            }
            for f in omni_sql::analyze_risk(&self.sql, c.dialect).findings {
                warnings.push(format!("Destructive statement: {:?}{}", f.kind, f.object.map(|o| format!(" on {o}")).unwrap_or_default()));
            }
        }
        if self.selected != self.suggested {
            warnings.push("You changed the connection the client suggested.".into());
        }
        let blocked = self.blocked();
        let current = self.selected.clone();
        v_flex()
            .gap_3()
            .child(div().text_sm().child(format!("An MCP client wants to run this SQL (returns up to {} rows):", self.limit)))
            .child(code_block("mcp-sql", self.sql.clone(), cx))
            .child(
                v_flex().gap_1().child(div().text_sm().child("Connection")).child(
                    Button::new("mcp-connection")
                        .outline()
                        .label(selected.as_ref().map(connection_label).unwrap_or_else(|| "Choose a connection".into()))
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |mut menu, _, cx| {
                            let Some(this) = view.upgrade() else { return menu };
                            for c in mcp_connections(&this.read(cx).engine) {
                                let view = view.clone();
                                let id = c.id.clone();
                                menu = menu.item(PopupMenuItem::new(connection_label(&c)).checked(c.id == current).on_click(move |_, _, cx| {
                                    view.update(cx, |this, cx| {
                                        this.selected = id.clone();
                                        cx.notify();
                                    })
                                    .ok();
                                }));
                            }
                            menu
                        }),
                ),
            )
            .children(warnings.into_iter().map(|w| div().text_sm().text_color(cx.theme().warning).child(w)))
            .children(blocked.map(|b| div().text_sm().text_color(cx.theme().danger).child(b)))
    }
}

type Reply<T> = Rc<RefCell<Option<oneshot::Sender<T>>>>;

fn send<T>(reply: &Reply<T>, value: T) {
    if let Some(tx) = reply.borrow_mut().take() {
        let _ = tx.send(value);
    }
}

pub fn open_approval(engine: Engine, request: ApprovalRequest, active: Option<String>, reply: oneshot::Sender<Option<String>>, window: &mut Window, cx: &mut App) {
    crate::notify::desktop("MCP approval", "An MCP client asks to run SQL. Approve or reject it in omni-sql.", window, cx);
    let view = cx.new(|_| ApprovalView {
        engine,
        sql: request.sql.clone(),
        limit: request.limit,
        suggested: request.connection_id.clone(),
        active,
        selected: request.connection_id.clone(),
    });
    let reply: Reply<Option<String>> = Rc::new(RefCell::new(Some(reply)));
    let (r1, r2, r3) = (reply.clone(), reply.clone(), reply.clone());
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let (run, reject, closed) = (r1.clone(), r2.clone(), r3.clone());
        let v = view.clone();
        let blocked = view.read(cx).blocked().is_some();
        dialog
            .title("Run SQL from an MCP client?")
            .w(px(640.))
            .child(view.clone())
            .on_close(move |_, _, _| send(&closed, None))
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("mcp-reject").outline().label("Reject").on_click(move |_, window, cx| {
                        send(&reject, None);
                        window.close_dialog(cx);
                    }))
                    .child(Button::new("mcp-run").danger().label("Run").disabled(blocked).on_click(move |_, window, cx| {
                        let chosen = v.read(cx).selected.clone();
                        send(&run, Some(chosen));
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

/// Shows the proposal against the active tab's SQL. `apply` replaces it and
/// returns false when the tab changed since (a stale proposal).
pub fn open_proposal(
    proposal: Proposal,
    before: String,
    reply: oneshot::Sender<Result<bool, ToolError>>,
    apply: impl Fn(&str, &str, &mut Window, &mut App) -> bool + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    crate::notify::desktop("MCP approval", "An MCP client proposes SQL for the active tab. Review it in omni-sql.", window, cx);
    let reply: Reply<Result<bool, ToolError>> = Rc::new(RefCell::new(Some(reply)));
    let (r1, r2, r3) = (reply.clone(), reply.clone(), reply.clone());
    let apply = Rc::new(apply);
    let (sql, rationale) = (proposal.sql.clone(), proposal.rationale.clone());
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let (accept, reject, closed) = (r1.clone(), r2.clone(), r3.clone());
        let (apply, before_sql, after_sql) = (apply.clone(), before.clone(), sql.clone());
        dialog
            .title("Apply SQL proposed by an MCP client?")
            .w(px(900.))
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_sm().child(rationale.clone()))
                    .child(
                        h_flex()
                            .gap_3()
                            .items_start()
                            .child(v_flex().flex_1().gap_1().child(div().text_xs().child("Current")).child(code_block("mcp-before", before.clone(), cx)))
                            .child(v_flex().flex_1().gap_1().child(div().text_xs().child("Proposed")).child(code_block("mcp-after", sql.clone(), cx))),
                    )
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Applying only changes the editor; nothing is executed.")),
            )
            .on_close(move |_, _, _| send(&closed, Ok(false)))
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("mcp-proposal-reject").outline().label("Reject").on_click(move |_, window, cx| {
                        send(&reject, Ok(false));
                        window.close_dialog(cx);
                    }))
                    .child(Button::new("mcp-proposal-apply").primary().label("Apply").on_click(move |_, window, cx| {
                        if apply(&before_sql, &after_sql, window, cx) {
                            send(&accept, Ok(true));
                        } else {
                            send(&accept, Err(ToolError::new("stale", "The SQL in the tab changed after the proposal was made")));
                            window.push_notification("The tab changed since the proposal was made; it was not applied.", cx);
                        }
                        window.close_dialog(cx);
                    })),
            )
    });
    watch_cancel(proposal.cancel, reply, id, window, cx);
}

// ───────── panel

/// Status, client configuration, HTTP and the call history.
pub struct McpPanel {
    service: Entity<McpService>,
    engine: Engine,
    port: Entity<InputState>,
    token: Entity<InputState>,
    error: Option<String>,
}

impl McpPanel {
    pub fn open(service: Entity<McpService>, engine: Engine, window: &mut Window, cx: &mut App) {
        let panel = cx.new(|cx| {
            let port = cx.new(|cx| InputState::new(window, cx).default_value(transport::DEFAULT_HTTP_PORT.to_string()));
            let token = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("At least 16 characters, not kept after closing"));
            cx.observe(&service, |_, _, cx| cx.notify()).detach();
            McpPanel { service, engine, port, token, error: None }
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.title("MCP").w(px(720.)).child(panel.clone()));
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
            Ok(port) => self.service.update(cx, |s, cx| {
                let r = s.start_http(port, &token);
                cx.notify();
                r
            }),
            Err(_) => Err(anyhow::anyhow!("Enter a port between 0 and 65535")),
        };
        self.error = result.err().map(|e| format!("{e:#}"));
        if self.error.is_none() {
            self.token.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }
}

impl Render for McpPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let service = self.service.read(cx);
        let local = match &service.local {
            Ok(l) => format!("Ready for local clients ({} connected).", l.connected_clients()),
            Err(e) => format!("The local endpoint could not start: {e}"),
        };
        let http = service.http.as_ref().map(|h| format!("{} · {} requests in progress · Authorization: Bearer <token>", h.endpoint(), h.active_requests()));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let history: Vec<String> = service
            .history
            .lock()
            .iter()
            .rev()
            .take(30)
            .map(|c| {
                let conn = c.connection_id.as_ref().and_then(|id| self.engine.connection(id)).map(|c| c.label).unwrap_or_default();
                format!(
                    "{:>5} s ago  {:<28} {:<16} {}{} · {} ms",
                    (now - c.at_ms) / 1000,
                    c.tool,
                    conn,
                    c.outcome,
                    if c.auto_approved { " (auto-approved)" } else { "" },
                    c.elapsed.as_millis()
                )
            })
            .collect();
        let config = McpService::client_config();
        let running = http.is_some();
        v_flex()
            .gap_3()
            .child(div().text_sm().child(local))
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child("Client configuration (STDIO): this executable with the argument mcp. It keeps working after omni-sql restarts."))
                    .child(code_block("mcp-config", config.clone(), cx))
                    .child(
                        h_flex().child(Button::new("mcp-copy").outline().small().label("Copy").on_click(move |_, window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(config.clone()));
                            window.push_notification("MCP configuration copied.", cx);
                        })),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child("Streamable HTTP (127.0.0.1 only)"))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(110.)).child(Input::new(&self.port).disabled(running)))
                            .child(div().flex_1().child(Input::new(&self.token).disabled(running)))
                            .child(
                                Button::new("mcp-http")
                                    .outline()
                                    .label(if running { "Stop HTTP" } else { "Start HTTP" })
                                    .on_click(cx.listener(|this, _, window, cx| this.toggle_http(window, cx))),
                            ),
                    )
                    .children(http.map(|h| div().text_sm().child(h)))
                    .children(self.error.clone().map(|e| div().text_sm().text_color(cx.theme().danger).child(e))),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child("Recent calls (never the rows returned)"))
                    .child(
                        div()
                            .id("mcp-history")
                            .max_h(px(200.))
                            .overflow_y_scroll()
                            .font_family("monospace")
                            .text_xs()
                            .when(history.is_empty(), |el| el.child("No calls yet."))
                            .children(history.into_iter().map(|h| div().child(h))),
                    ),
            )
    }
}
