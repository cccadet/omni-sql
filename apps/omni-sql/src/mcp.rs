//! MCP inside the app: the `omni-mcp` server with this window as its host.
//! The local endpoint (for `omni-sql mcp`) starts with the app; HTTP starts
//! from the MCP panel. Requests that need the window (the active tab, an
//! approval, a proposed edit) arrive as [`UiRequest`]s on the UI thread.

use crate::i18n::{t, tr};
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
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::{ConnectionConfig, Dialect, McpAccess, RunWarning};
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

fn connection_label(c: &ConnectionConfig, cx: &App) -> String {
    let environment = crate::environments::Environments::of(cx, c).map(|e| e.name());
    match environment.or_else(|| c.environment().map(str::to_string)) {
        Some(env) => format!("{} · {} · {env}", c.label, c.type_label()),
        None => format!("{} · {}", c.label, c.type_label()),
    }
}

fn code_block(id: &'static str, text: String, cx: &App) -> impl IntoElement {
    div()
        .max_h(px(220.))
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .font_family(cx.theme().mono_font_family.clone())
        .text_sm()
        .whitespace_normal()
        .child(text)
        // What is approved must not hide below the edge.
        .overflow_y_scrollbar()
        .id(id)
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
}

impl Render for ApprovalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let selected = self.selected_connection();
        let mut warnings: Vec<String> = vec![];
        if let Some(c) = &selected {
            if Some(&c.id) != self.active.as_ref() {
                warnings.push(t("This is not the active tab's connection.").into());
            }
            if omni_mcp::is_production(c) {
                warnings.push(t("Production environment.").into());
            }
            for f in omni_sql::analyze_risk(&self.sql, c.dialect).findings {
                let kind = crate::risk_dialog::describe(f.kind);
                warnings.push(match f.object { Some(o) => format!("{kind}: {o}"), None => kind.into() });
            }
        }
        if self.selected != self.suggested {
            warnings.push(t("You changed the connection the client suggested.").into());
        }
        let blocked = self.blocked();
        let current = self.selected.clone();
        v_flex()
            .gap_3()
            .child(div().text_sm().child(tr!("An MCP client wants to run this SQL (returns up to {limit} rows):", limit = self.limit)))
            .child(code_block("mcp-sql", self.sql.clone(), cx))
            .child(
                v_flex().gap_1().child(div().text_sm().child(t("Connection"))).child(
                    Button::new("mcp-connection")
                        .outline()
                        .label(selected.as_ref().map(|c| connection_label(c, cx)).unwrap_or_else(|| t("Choose a connection").into()))
                        .icon(IconName::ChevronDown)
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
            .children(warnings.into_iter().map(|w| div().text_sm().text_color(cx.theme().warning).child(w)))
            .children(self.found.iter().enumerate().map(|(i, w)| {
                let (title, text, detail, url) = crate::query_tab::run_warning_text(w);
                v_flex()
                    .gap_1()
                    .text_sm()
                    .child(div().text_color(cx.theme().warning).child(format!("{title}. {text}")))
                    .children(detail.map(|d| div().id(("mcp-warning-detail", i)).max_h(px(100.)).overflow_y_scroll().text_xs().text_color(cx.theme().muted_foreground).child(d)))
                    .children(url.map(|url| {
                        h_flex().child(Button::new(("mcp-warning-index", i)).outline().small().label(t("Create index…")).on_click(move |_, _, cx| cx.open_url(&url)))
                    }))
            }))
            .when(self.checking.is_some(), |el| el.child(div().text_sm().text_color(cx.theme().muted_foreground).child(t("Checking…"))))
            .children(blocked.map(|b| div().text_sm().text_color(cx.theme().danger).child(b)))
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
    let view = cx.new(|_| ApprovalView {
        engine,
        sql: request.sql.clone(),
        limit: request.limit,
        suggested: request.connection_id.clone(),
        active,
        selected: request.connection_id.clone(),
        found: request.warnings.clone(),
        checking: None,
    });
    let reply: Reply<Option<String>> = Rc::new(RefCell::new(Some(reply)));
    let (r1, r2, r3) = (reply.clone(), reply.clone(), reply.clone());
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let dialog = dialog.centered();
        let (run, reject, closed) = (r1.clone(), r2.clone(), r3.clone());
        let v = view.clone();
        let blocked = view.read(cx).blocked().is_some() || view.read(cx).checking.is_some();
        dialog
            .title(t("Run SQL from an MCP client?"))
            .w(px(640.))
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
                    .child(Button::new("mcp-run").danger().label(t("Run")).disabled(blocked).on_click(move |_, window, cx| {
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
    crate::notify::desktop(t("MCP approval"), t("An MCP client proposes SQL for the active tab. Review it in omni-sql."), window, cx);
    let reply: Reply<Result<bool, ToolError>> = Rc::new(RefCell::new(Some(reply)));
    let (r1, r2, r3) = (reply.clone(), reply.clone(), reply.clone());
    let apply = Rc::new(apply);
    let (sql, rationale) = (proposal.sql.clone(), proposal.rationale.clone());
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let dialog = dialog.centered();
        let (accept, reject, closed) = (r1.clone(), r2.clone(), r3.clone());
        let (apply, before_sql, after_sql) = (apply.clone(), before.clone(), sql.clone());
        dialog
            .title(t("Apply SQL proposed by an MCP client?"))
            .w(px(900.))
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_sm().child(rationale.clone()))
                    .child(
                        h_flex()
                            .gap_3()
                            .items_start()
                            .child(v_flex().flex_1().min_w_0().gap_1().child(div().text_xs().child(t("Current"))).child(code_block("mcp-before", before.clone(), cx)))
                            .child(v_flex().flex_1().min_w_0().gap_1().child(div().text_xs().child(t("Proposed"))).child(code_block("mcp-after", sql.clone(), cx))),
                    )
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(t("Applying only changes the editor; nothing is executed."))),
            )
            .on_close(move |_, _, _| send(&closed, Ok(false)))
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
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
