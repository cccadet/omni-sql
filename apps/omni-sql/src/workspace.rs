//! The main window, laid out as the old app (docs/LAYOUT_0.md): title bar
//! with the connection pill, explorer on the left, query tabs on the right,
//! status bar below. Tabs and their SQL are restored from the app database.

use crate::i18n::{t, tr};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::TitleBar;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, Theme, ThemeMode, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use futures::StreamExt as _;
use gpui_kit::*;

use omni_core::Dialect;
use omni_engine::Engine;

use std::collections::HashMap;
use std::rc::Rc;




use crate::analyses::{AnalysisEvent, AnalysisView, Item};
use crate::connection_dialog::{ConnectionDialog, Mode};
use crate::connections::{ConnectionAction, ManageConnections, OnAction};
use crate::explorer::{Explorer, ExplorerEvent};
use crate::mcp::{McpPanel, McpService, UiRequest};
use crate::query_tab::{QueryTab, QueryTabEvent};

actions!(omni, [RunStatement, RunAll, Cancel, Explain, PreviewCte, FormatSql, NewTab, CloseTab, ReopenTab, ToggleTheme, NextTab, FocusSearch, SaveTab, SwitchConnection]);

/// The keys with the platform's main modifier: Cmd on macOS, Ctrl elsewhere.
/// Ctrl+Space and Ctrl+Tab are the same on both.
#[cfg(target_os = "macos")]
macro_rules! primary {
    ($keys:literal) => {
        concat!("cmd-", $keys)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! primary {
    ($keys:literal) => {
        concat!("ctrl-", $keys)
    };
}
pub(crate) use primary;

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(primary!("enter"), RunStatement, Some("QueryTab")),
        KeyBinding::new("f5", RunAll, Some("QueryTab")),
        KeyBinding::new(primary!("shift-enter"), RunAll, Some("QueryTab")),
        KeyBinding::new(primary!("shift-c"), Cancel, Some("QueryTab")),
        KeyBinding::new(primary!("e"), Explain, Some("QueryTab")),
        KeyBinding::new(primary!("alt-enter"), PreviewCte, Some("QueryTab")),
        KeyBinding::new(primary!("s"), SaveTab, Some("QueryTab")),
        KeyBinding::new("ctrl-space", gpui_kit::component::input::ShowCompletions, Some("Input && mode == editor")),
        KeyBinding::new(primary!("t"), NewTab, Some("Workspace")),
        KeyBinding::new(primary!("w"), CloseTab, Some("Workspace")),
        KeyBinding::new(primary!("shift-t"), ReopenTab, Some("Workspace")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Workspace")),
        KeyBinding::new(primary!("p"), FocusSearch, Some("Workspace")),
        KeyBinding::new(primary!("alt-o"), SwitchConnection, Some("Workspace")),
    ]);
}

pub struct Workspace {
    engine: Engine,
    explorer: Entity<Explorer>,
    dock: crate::dock::Dock,
    tabs: Vec<Entity<QueryTab>>,
    active: usize,
    tab_scroll: ScrollHandle,
    /// The active tab and the number of tabs last brought into view.
    revealed: std::cell::Cell<Option<(usize, usize)>>,
    focus: FocusHandle,
    window: AnyWindowHandle,
    save_pending: bool,
    mcp: Entity<McpService>,
    /// The last answer of the active connection's check.
    health: HashMap<String, Health>,
    /// The connection the explorer last followed, to check it once per switch.
    followed: Option<String>,
    /// The tab being renamed (double-click on its title) and its input.
    renaming: Option<(usize, Entity<gpui_kit::component::input::InputState>, Subscription)>,
    /// The connection button's panel and whether it is open.
    switcher: Entity<crate::connection_switcher::ConnectionSwitcher>,
    switcher_open: bool,
    /// The update the status bar offers, and its download.
    update: UpdateState,
    /// The tabs as last read from or written to the store.
    stored_tabs: Vec<omni_engine::omni_store::TabRecord>,
    /// Tabs closed in this run and where they were, the last one at the end.
    closed_tabs: Vec<(usize, omni_engine::omni_store::TabRecord)>,
    /// The question before closing with work in progress is open.
    asking_to_close: bool,
    /// Open analyses, after the query tabs, and the one shown instead of
    /// the active query tab.
    analyses: Vec<Entity<AnalysisView>>,
    analysis: Option<usize>,
    /// The mouse button went down on the window's close button.
    close_pressed: bool,
    _subs: Vec<Subscription>,
}

#[derive(Debug, Clone, PartialEq)]
enum UpdateState {
    None,
    Available(crate::update::Update),
    Downloading(u8),
    /// The message, and the update to retry.
    Failed(String, crate::update::Update),
}

/// Whether the active connection answers, as the title bar shows it.
#[derive(Debug, Clone, PartialEq)]
enum Health {
    Checking,
    Online,
    Offline(String),
}

/// Setting with the analyses open in tabs.
const OPEN_ANALYSES: &str = "analyses.open";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct OpenAnalyses {
    ids: Vec<i64>,
    shown: Option<i64>,
}

/// Closed tabs kept to be reopened.
const CLOSED_TABS: usize = 20;

/// The connection of a new first tab: a database, not local analysis, so
/// without one the window still offers to connect.
fn default_connection(engine: &Engine) -> Option<String> {
    engine.connections().into_iter().find(|c| c.dialect != omni_core::Dialect::DuckDb).map(|c| c.id)
}

/// Whether `at` is over the title bar's close button, its last one.
fn on_close_button(at: Point<Pixels>, window: &Window) -> bool {
    use gpui_kit::component::TITLE_BAR_HEIGHT;
    at.y < TITLE_BAR_HEIGHT && at.x >= window.viewport_size().width - TITLE_BAR_HEIGHT
}

/// The window to ask before quitting.
struct MainWindow(WeakEntity<Workspace>, AnyWindowHandle);

impl Global for MainWindow {}

/// Quits, asking first when something would be lost (Ctrl+Q, the menu).
pub fn quit(cx: &mut App) {
    // The window may be in the middle of an update (the shortcut's own).
    cx.defer(|cx| {
        let Some((workspace, window)) = cx.try_global::<MainWindow>().map(|m| (m.0.clone(), m.1)) else { return cx.quit() };
        let close = window.update(cx, |_, window, cx| workspace.update(cx, |this, cx| this.may_close(window, cx)).unwrap_or(true));
        if close.unwrap_or(true) {
            cx.quit();
        }
    });
}

/// Closes the app and opens it again, to finish an import. When closing has
/// to ask first (unsaved changes, running queries), the import waits for the
/// next start.
pub fn reopen(cx: &mut App) {
    let Some((workspace, window)) = cx.try_global::<MainWindow>().map(|m| (m.0.clone(), m.1)) else { return };
    let close = window.update(cx, |_, window, cx| workspace.update(cx, |this, cx| this.may_close(window, cx)).unwrap_or(true));
    if close.unwrap_or(false) {
        if let Err(e) = start_again() {
            tracing::warn!("opening omni-sql again: {e}");
        }
        cx.quit();
    }
}

fn start_again() -> std::io::Result<()> {
    let mut command = match omni_core::paths::package_family() {
        // As the Start menu opens it.
        Some(family) => {
            let mut c = std::process::Command::new("explorer.exe");
            c.arg(format!("shell:AppsFolder\\{family}!App"));
            c
        }
        None => std::process::Command::new(std::env::current_exe()?),
    };
    command.spawn().map(drop)
}

impl Workspace {
    /// Whether the app can close now. With changes not applied in a grid, or
    /// something running, asks and answers no; the dialog then quits.
    fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let pending: usize = self.tabs.iter().map(|t| t.read(cx).pending_changes(cx)).sum();
        let running = self.engine.running();
        if pending == 0 && running == 0 {
            self.finish(cx);
            return true;
        }
        if self.asking_to_close {
            return false;
        }
        self.asking_to_close = true;
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let (closing, closed, stay) = (this.clone(), this.clone(), this.clone());
            alert
                .centered()
                .title(t("Close omni-sql?"))
                .child(
                    v_flex()
                        .gap_1()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .when(pending > 0, |el| el.child(tr!("Changes in the grid not applied yet: {count}. They will be lost.", count = pending)))
                        .when(running > 0, |el| el.child(tr!("Queries or dumps still running: {count}. They will be cancelled.", count = running))),
                )
                .on_close(move |_, _, cx| {
                    closed.update(cx, |this, _| this.asking_to_close = false).ok();
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("close-stay").outline().label(t("Keep open")).on_click(move |_, window, cx| {
                            // Closing from here does not call `on_close`.
                            stay.update(cx, |this, _| this.asking_to_close = false).ok();
                            window.close_dialog(cx);
                        }))
                        .child(Button::new("close-app").danger().label(t("Close anyway")).on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            closing.update(cx, |this, cx| this.finish(cx)).ok();
                            cx.quit();
                        })),
                )
        });
        false
    }

    /// The last things before the app closes: the tabs, what still runs and
    /// the MCP endpoint.
    fn finish(&mut self, cx: &mut Context<Self>) {
        self.save_tabs(cx);
        self.engine.shutdown();
        self.mcp.update(cx, |s, _| s.shutdown());
    }

    pub fn new(engine: Engine, window: &mut Window, cx: &mut Context<Self>) -> Self {
        if let Some(mode) = engine.store().setting::<String>("theme") {
            Theme::change(if mode == "dark" { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx);
        }
        crate::chrome::apply_editor_theme(cx);
        crate::chrome::apply_brand_colors(cx);
        let explorer = cx.new(|cx| Explorer::new(engine.clone(), window, cx));
        let sub = cx.subscribe_in(&explorer, window, Self::on_explorer);
        let dock = crate::dock::Dock::new(&engine, explorer.clone(), window, cx);
        let bounds = crate::dock::keep_window_bounds(engine.clone(), window, cx);
        let switcher = cx.new(|cx| crate::connection_switcher::ConnectionSwitcher::new(engine.clone(), window, cx));
        let switcher_sub = cx.subscribe_in(&switcher, window, Self::on_switcher);
        // What had the focus is gone (a menu, a dialog opened from one): without
        // a focused element no shortcut would work.
        let focus_lost = cx.on_focus_lost(window, |this, window, cx| {
            if !window.has_active_dialog(cx) {
                this.focus_active(window, cx);
            }
        });
        let mut this = Self {
            engine: engine.clone(),
            explorer,
            dock,
            tabs: vec![],
            active: 0,
            tab_scroll: ScrollHandle::new(),
            revealed: Default::default(),
            focus: cx.focus_handle(),
            window: window.window_handle(),
            save_pending: false,
            mcp: Self::start_mcp(&engine, window, cx),
            health: HashMap::new(),
            followed: None,
            renaming: None,
            switcher,
            switcher_open: false,
            update: UpdateState::None,
            stored_tabs: vec![],
            closed_tabs: vec![],
            asking_to_close: false,
            analyses: vec![],
            analysis: None,
            close_pressed: false,
            _subs: vec![sub, bounds, switcher_sub, focus_lost],
        };
        cx.set_global(MainWindow(cx.entity().downgrade(), window.window_handle()));
        let workspace = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| workspace.update(cx, |this, cx| this.may_close(window, cx)).unwrap_or(true));
        this.start_update_checks(cx);
        cx.defer_in(window, |this, window, cx| {
            // Typing and shortcuts work right after opening.
            this.focus_active(window, cx);
            this.mcp_reconfigure_notice(window, cx);
            crate::installed_import::InstalledImport::offer(&this.engine, window, cx);
        });
        cx.defer_in(window, |this, _, cx| {
            let workspace = cx.entity();
            this.dock.follow(&workspace, cx);
        });
        let saved = engine.store().tabs().unwrap_or_default();
        // Local analysis is ready from the first start.
        if let Err(e) = engine.local_analysis_connection(t("Local analysis")) {
            tracing::warn!("creating the local analysis connection: {e:#}");
        }
        let default_conn = default_connection(&engine);
        if saved.is_empty() {
            this.add_tab(tr!("Query {number}", number = 1), default_conn, String::new(), window, cx);
        } else {
            for t in &saved {
                let conn = t.connection_id.clone().filter(|c| engine.connection(c).is_some());
                this.add_tab_with_id(t.id.clone(), t.title.clone(), conn, t.sql.clone(), window, cx);
                if let Some(tab) = this.tabs.last() {
                    tab.update(cx, |tab, _| tab.restore(t));
                }
            }
            this.active = saved.iter().position(|t| t.active).unwrap_or(0);
            this.sync_explorer(cx);
        }
        this.stored_tabs = saved;
        let open: OpenAnalyses = engine.store().setting(OPEN_ANALYSES).unwrap_or_default();
        for id in open.ids {
            this.add_analysis(id, window, cx);
        }
        this.analysis = open.shown.and_then(|id| this.analyses.iter().position(|a| a.read(cx).id == id));
        this
    }

    /// Checks for updates a moment after starting, then every few hours.
    fn start_update_checks(&mut self, cx: &mut Context<Self>) {
        if !crate::update::enabled() {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(crate::update::FIRST_CHECK).await;
            while this.update(cx, |this, cx| this.check_update(cx)).is_ok() {
                cx.background_executor().timer(crate::update::CHECK_EVERY).await;
            }
        })
        .detach();
    }

    /// Asks the manifests on the engine's runtime. A failed background check
    /// is only logged: the status bar shows an update, never "offline".
    fn check_update(&mut self, cx: &mut Context<Self>) {
        if !crate::update::enabled() || matches!(self.update, UpdateState::Downloading(_)) {
            return;
        }
        let beta = crate::settings::Settings::get(cx).beta_updates;
        let (tx, rx) = futures::channel::oneshot::channel();
        self.engine.runtime().spawn(async move {
            let _ = tx.send(crate::update::check(beta).await);
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else { return };
            this.update(cx, |this, cx| {
                match result {
                    Ok(Some(update)) => this.update = UpdateState::Available(update),
                    Ok(None) => {
                        if matches!(this.update, UpdateState::Available(_)) {
                            this.update = UpdateState::None;
                        }
                    }
                    Err(e) => tracing::warn!("update check: {e:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The menu's "Check for updates": as the background check, but it says
    /// what it found, "up to date" and failures included.
    fn check_update_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.update, UpdateState::Downloading(_)) {
            return;
        }
        let beta = crate::settings::Settings::get(cx).beta_updates;
        let (tx, rx) = futures::channel::oneshot::channel();
        self.engine.runtime().spawn(async move {
            let _ = tx.send(crate::update::check(beta).await);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else { return };
            this.update_in(cx, |this, window, cx| {
                let message = match result {
                    Ok(Some(update)) => {
                        let message = tr!("Version {version} is available.", version = update.version);
                        this.update = UpdateState::Available(update);
                        message
                    }
                    Ok(None) => {
                        if matches!(this.update, UpdateState::Available(_)) {
                            this.update = UpdateState::None;
                        }
                        t("You have the latest version.").to_string()
                    }
                    Err(e) => tr!("Could not check for updates: {error}", error = format!("{e:#}")),
                };
                window.push_notification(message, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Downloads and verifies the installer, starts it and quits; the
    /// installer starts the app again. A portable copy, macOS and Linux open the release page.
    fn install_update(&mut self, update: crate::update::Update, window: &mut Window, cx: &mut Context<Self>) {
        if crate::update::by_hand() {
            cx.open_url(&crate::update::release_page(&update.version));
            return;
        }
        // The installer closes the app.
        if self.engine.running() > 0 || self.tabs.iter().any(|t| t.read(cx).pending_changes(cx) > 0) {
            window.push_notification(t("Apply or discard the grid's changes and wait for what is running before updating."), cx);
            return;
        }
        self.update = UpdateState::Downloading(0);
        cx.notify();
        let (progress_tx, mut progress) = futures::channel::mpsc::unbounded::<u8>();
        let (tx, rx) = futures::channel::oneshot::channel();
        let job = update.clone();
        self.engine.runtime().spawn(async move {
            let dir = crate::update::download_dir();
            let _ = std::fs::remove_dir_all(&dir);
            let result = crate::update::download(&job, &dir, move |pct| {
                let _ = progress_tx.unbounded_send(pct);
            })
            .await;
            let _ = tx.send(result);
        });
        cx.spawn(async move |this, cx| {
            while let Some(pct) = progress.next().await {
                let alive = this.update(cx, |this, cx| {
                    if matches!(this.update, UpdateState::Downloading(_)) {
                        this.update = UpdateState::Downloading(pct);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err(anyhow::anyhow!("the download stopped")));
            this.update(cx, |this, cx| match result.and_then(|installer| crate::update::launch(&installer)) {
                Ok(()) => {
                    this.finish(cx);
                    cx.quit();
                }
                Err(e) => {
                    tracing::warn!("update: {e:#}");
                    this.update = UpdateState::Failed(format!("{e:#}"), update);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Once, for users of the previous app: MCP clients configured with its
    /// Node server must point to `omni-sql mcp` now.
    fn mcp_reconfigure_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        const SEEN: &str = "notice.mcpReconfigure";
        let store = self.engine.store();
        if !store.setting::<bool>("legacy_imported").unwrap_or(false) || store.setting::<bool>(SEEN).unwrap_or(false) {
            return;
        }
        if let Err(e) = store.set_setting(SEEN, &true) {
            tracing::warn!("saving {SEEN}: {e:#}");
        }
        let (mcp, engine) = (self.mcp.clone(), self.engine.clone());
        let config = McpService::client_config("mcpServers");
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let alert = alert.centered();
            let (mcp, engine) = (mcp.clone(), engine.clone());
            alert
                .title(t("Reconfigure your MCP clients"))
                .w(px(620.))
                .child(
                    v_flex()
                        .gap_2()
                        .text_sm()
                        .child(t("omni-sql is now a native app. If an MCP client (Claude Desktop, Claude Code, Cursor, VS Code…) used omni-sql, its old entry pointed to the previous app's Node server, which no longer exists. Point it to this executable with the argument mcp:"))
                        .child(
                            div()
                                .p_2()
                                .rounded_md()
                                .bg(cx.theme().muted)
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .child(config.clone()),
                        )
                        .child(t("The MCP server panel has the entry for each client and copies it.")),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("mcp-notice-later").outline().label(t("Got it")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("mcp-notice-open").primary().label(t("Open MCP server panel")).on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            McpPanel::open(mcp.clone(), engine.clone(), window, cx);
                        })),
                )
        });
    }

    /// Starts the MCP server; its requests for the window are answered here.
    fn start_mcp(engine: &Engine, window: &mut Window, cx: &mut Context<Self>) -> Entity<McpService> {
        let (service, mut requests, mut calls) = McpService::start(engine);
        let service = cx.new(|cx| {
            // Removes the endpoint file, so `omni-sql mcp` says the app is closed.
            cx.on_app_quit(|s: &mut McpService, _| {
                s.shutdown();
                async {}
            })
            .detach();
            service
        });
        cx.spawn_in(window, async move |this, cx| {
            while let Some(request) = requests.next().await {
                if this.update_in(cx, |this, window, cx| this.answer_mcp(request, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // The status bar shows whether a client is connected.
        cx.observe(&service, |_, _, cx| cx.notify()).detach();
        let watched = service.downgrade();
        cx.spawn(async move |_, cx| {
            while calls.next().await.is_some() {
                while calls.try_recv().is_ok() {}
                if watched.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        service
    }

    fn answer_mcp(&mut self, request: UiRequest, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tabs.get(self.active).cloned();
        match request {
            UiRequest::Active(reply) => {
                let active = tab
                    .map(|t| {
                        let t = t.read(cx);
                        omni_mcp::ActiveTab {
                            sql: t.sql(cx),
                            connection_id: t.connection(),
                            error: t.last_error().map(|message| omni_mcp::ExecutionError { message, code: None, position: None }),
                        }
                    })
                    .unwrap_or_default();
                let _ = reply.send(active);
            }
            UiRequest::Approve(request, reply) => {
                let active = tab.and_then(|t| t.read(cx).connection());
                crate::mcp::open_approval(self.engine.clone(), request, active, reply, window, cx);
            }
            UiRequest::ApproveImport(request, reply) => crate::mcp::open_import(self.engine.clone(), request, reply, window, cx),
            UiRequest::DatasetsChanged => self.explorer.update(cx, |e, cx| e.refresh_analysis(window, cx)),
            UiRequest::AnalysesChanged => self.explorer.update(cx, |e, cx| e.load_datasets(cx)),
            UiRequest::Propose(proposal, reply) => {
                let Some(tab) = tab else {
                    let _ = reply.send(Err(omni_mcp::ToolError::unavailable("There is no query tab")));
                    return;
                };
                let shown = {
                    let t = tab.read(cx);
                    crate::mcp::ProposalTarget { title: t.title.clone(), connection: t.connection().and_then(|id| self.engine.connection(&id)), sql: t.sql(cx) }
                };
                let target = tab.downgrade();
                let apply = move |before: &str, after: &str, window: &mut Window, cx: &mut App| {
                    target
                        .update(cx, |t, cx| {
                            // A proposal made against older text is stale.
                            if t.sql(cx) != before {
                                return false;
                            }
                            t.replace_sql(after, window, cx);
                            true
                        })
                        .unwrap_or(false)
                };
                crate::mcp::open_proposal(proposal, shown, reply, apply, window, cx);
            }
        }
    }

    fn add_tab(&mut self, title: String, conn: Option<String>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let id = format!("tab-{}", uuid::Uuid::new_v4());
        self.add_tab_with_id(id, title, conn, sql, window, cx);
        self.active = self.tabs.len() - 1;
        self.show_analysis(None, cx);
        self.sync_explorer(cx);
        self.schedule_save(cx);
    }

    fn add_tab_with_id(&mut self, id: String, title: String, conn: Option<String>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        let tab = cx.new(|cx| QueryTab::new(engine, id, title, conn, sql, window, cx));
        let sub = cx.subscribe_in(&tab, window, |this, tab, event: &QueryTabEvent, window, cx| match event {
            QueryTabEvent::Changed => {
                this.schedule_save(cx);
                this.sync_explorer(cx);
            }
            QueryTabEvent::Open { title, text } => {
                let conn = tab.read(cx).connection();
                this.add_tab(title.clone(), conn, text.clone(), window, cx);
                cx.notify();
            }
            QueryTabEvent::DatasetsChanged => this.explorer.update(cx, |e, cx| e.refresh_analysis(window, cx)),
            QueryTabEvent::OpenDataset(relation) => this.explorer.update(cx, |e, cx| e.open_dataset(relation.clone(), window, cx)),
            QueryTabEvent::RunFailed(conn, why) => {
                // Another session may still be open with the old password.
                if omni_engine::is_auth_error(why) {
                    this.health.insert(conn.clone(), Health::Offline(why.clone()));
                    this.ask_password(conn.clone(), why.clone(), window, cx);
                } else {
                    this.check_health(conn.clone(), window.window_handle(), true, cx);
                }
            }
            QueryTabEvent::SchemaChanged(conn) => this.explorer.update(cx, |e, cx| e.refresh(conn.clone(), window, cx)),
            QueryTabEvent::CatalogLearned => this.explorer.update(cx, |e, cx| e.rebuild(cx)),
            QueryTabEvent::OpenHistory => this.open_history(window, cx),
            QueryTabEvent::SaveToAnalysis => {
                let item = {
                    let t = tab.read(cx);
                    Item::Query { title: t.title.clone(), sql: t.sql(cx), conn: t.connection() }
                };
                let preferred = this.analyses.last().map(|a| a.read(cx).id);
                let saved = this.analysis_saved();
                crate::analyses::add_to(this.engine.clone(), item, preferred, saved, window, cx);
            }
            QueryTabEvent::ColumnComment => cx.notify(),
            QueryTabEvent::OpenFile { title, sql, path } => {
                let conn = tab.read(cx).connection();
                this.add_tab(title.clone(), conn, sql.clone(), window, cx);
                if let Some(new) = this.tabs.last() {
                    new.update(cx, |t, _| {
                        t.file_path = Some(path.clone());
                        t.saved_sql = Some(sql.clone());
                    });
                }
                this.schedule_save(cx);
                cx.notify();
            }
        });
        self._subs.push(sub);
        // The status bar shows the cursor position of the active tab.
        self._subs.push(cx.observe(&tab, |_, _, cx| cx.notify()));
        self.tabs.push(tab);
    }

    /// After a dialog changed an analysis: the sidebar and the tabs follow.
    fn analysis_saved(&self) -> crate::analyses::OnSaved {
        let explorer = self.explorer.downgrade();
        Rc::new(move |_, _, cx| {
            explorer.update(cx, |e, cx| e.load_datasets(cx)).ok();
        })
    }

    /// Opens an analysis in a tab, or shows the one already open.
    fn open_analysis(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let ix = match self.analyses.iter().position(|a| a.read(cx).id == id) {
            Some(ix) => ix,
            None => {
                self.add_analysis(id, window, cx);
                self.analyses.len() - 1
            }
        };
        self.show_analysis(Some(ix), cx);
        self.focus_active(window, cx);
    }

    fn add_analysis(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|_| AnalysisView::new(self.engine.clone(), id));
        self._subs.push(cx.subscribe_in(&view, window, |this, view, event: &AnalysisEvent, window, cx| match event {
            AnalysisEvent::Changed => this.explorer.update(cx, |e, cx| e.load_datasets(cx)),
            AnalysisEvent::DatasetsChanged => this.explorer.update(cx, |e, cx| e.refresh_analysis(window, cx)),
            AnalysisEvent::OpenQuery { title, sql, conn } => {
                let conn = conn.clone().filter(|c| this.engine.connection(c).is_some());
                this.add_tab(title.clone(), conn, sql.clone(), window, cx);
                this.focus_active(window, cx);
            }
            AnalysisEvent::NewQuery => {
                let conn = this.engine.local_analysis_connection(t("Local analysis")).ok().map(|c| c.id);
                let title = this.next_title(cx);
                this.add_tab(title, conn, String::new(), window, cx);
                this.focus_active(window, cx);
            }
            AnalysisEvent::OpenDataset(relation) => this.explorer.update(cx, |e, cx| e.open_dataset(relation.clone(), window, cx)),
            AnalysisEvent::AddFile => {
                let id = view.read(cx).id;
                this.explorer.update(cx, |e, cx| e.import_file(Some(id), window, cx));
            }
        }));
        self._subs.push(cx.observe(&view, |_, _, cx| cx.notify()));
        self.analyses.push(view);
    }

    fn show_analysis(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.analysis = ix;
        let open = OpenAnalyses {
            ids: self.analyses.iter().map(|a| a.read(cx).id).collect(),
            shown: ix.and_then(|ix| self.analyses.get(ix)).map(|a| a.read(cx).id),
        };
        if let Err(e) = self.engine.store().set_setting(OPEN_ANALYSES, &open) {
            tracing::warn!("saving the open analyses: {e:#}");
        }
        cx.notify();
    }

    fn close_analysis(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.analyses.len() {
            return;
        }
        self.analyses.remove(ix);
        let shown = self.analysis.filter(|shown| *shown != ix).map(|shown| if shown > ix { shown - 1 } else { shown });
        self.show_analysis(shown, cx);
        self.focus_active(window, cx);
    }

    /// The sidebar read the analyses again: the tabs follow, and those of
    /// deleted ones close.
    fn reload_analyses(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for ix in (0..self.analyses.len()).rev() {
            if !self.analyses[ix].clone().update(cx, |a, cx| a.reload(cx)) {
                self.close_analysis(ix, window, cx);
            }
        }
        cx.notify();
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = cx.entity().downgrade();
        let engine = self.engine.clone();
        let open: crate::history::OpenInTab = std::rc::Rc::new(move |sql, conn, window, cx| {
            workspace
                .update(cx, |this, cx| {
                    let conn = conn.filter(|c| this.engine.connection(c).is_some());
                    let title = this.next_title(cx);
                    this.add_tab(title, conn, sql, window, cx);
                    this.focus_active(window, cx);
                    cx.notify();
                })
                .ok();
        });
        crate::history::HistoryPanel::open(engine, open, window, cx);
    }

    fn next_title(&self, cx: &App) -> String {
        let mut n = self.tabs.len() + 1;
        while self.tabs.iter().any(|t| t.read(cx).title == tr!("Query {number}", number = n)) {
            n += 1;
        }
        tr!("Query {number}", number = n)
    }

    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        let conn = self.tabs.get(self.active).and_then(|t| t.read(cx).connection());
        let title = self.next_title(cx);
        self.add_tab(title, conn, String::new(), window, cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    fn close_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = None;
        if ix >= self.tabs.len() {
            return;
        }
        let asked = {
            let (this, tab) = (cx.entity().downgrade(), self.tabs[ix].clone());
            let closing = tab.entity_id();
            let go = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
                this.update(cx, |this, cx| {
                    if let Some(ix) = this.tabs.iter().position(|t| t.entity_id() == closing) {
                        this.close_tab_at(ix, window, cx);
                    }
                })
                .ok();
            });
            tab.update(cx, |t, cx| t.ask_discard(go, window, cx))
        };
        if asked {
            return;
        }
        let tab = self.tabs.remove(ix);
        let record = tab.read(cx).record(false, cx);
        if !record.sql.trim().is_empty() {
            self.closed_tabs.push((ix, record));
            if self.closed_tabs.len() > CLOSED_TABS {
                self.closed_tabs.remove(0);
            }
        }
        let (id, conn) = {
            let t = tab.read(cx);
            (t.id.clone(), t.connection())
        };
        if let Some(conn) = conn {
            self.engine.close_session(&conn, &id);
        }
        if self.tabs.is_empty() {
            let conn = default_connection(&self.engine);
            self.add_tab(tr!("Query {number}", number = 1), conn, String::new(), window, cx);
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.sync_explorer(cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Brings back the last closed tab, with its text and connection.
    fn reopen_tab(&mut self, _: &ReopenTab, window: &mut Window, cx: &mut Context<Self>) {
        let Some((ix, record)) = self.closed_tabs.pop() else { return };
        let conn = record.connection_id.clone().filter(|c| self.engine.connection(c).is_some());
        self.add_tab_with_id(record.id.clone(), record.title.clone(), conn, record.sql.clone(), window, cx);
        let Some(tab) = self.tabs.pop() else { return };
        tab.update(cx, |tab, _| tab.restore(&record));
        let ix = ix.min(self.tabs.len());
        self.tabs.insert(ix, tab);
        self.active = ix;
        self.show_analysis(None, cx);
        self.sync_explorer(cx);
        self.schedule_save(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Double-click on a tab: its title becomes an input. Enter or leaving
    /// it keeps the new title; Escape keeps the old one.
    fn start_rename(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::input::{InputEvent, InputState};
        let Some(tab) = self.tabs.get(ix) else { return };
        let title = tab.read(cx).title.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.finish_rename(true, window, cx);
            }
        });
        self.renaming = Some((ix, input, sub));
        cx.notify();
    }

    fn finish_rename(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((ix, input, _)) = self.renaming.take() else { return };
        let title = input.read(cx).value().trim().to_string();
        if keep
            && !title.is_empty()
            && let Some(tab) = self.tabs.get(ix)
        {
            tab.update(cx, |t, cx| {
                t.title = title;
                cx.notify();
            });
            self.schedule_save(cx);
        }
        self.focus_active(window, cx);
        cx.notify();
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.analysis {
            Some(ix) => self.close_analysis(ix, window, cx),
            None => self.close_tab_at(self.active, window, cx),
        }
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        // The query tabs, then the analyses.
        match self.analysis {
            Some(ix) if ix + 1 < self.analyses.len() => self.show_analysis(Some(ix + 1), cx),
            Some(_) => {
                self.active = 0;
                self.show_analysis(None, cx);
            }
            None if self.active + 1 >= self.tabs.len() && !self.analyses.is_empty() => self.show_analysis(Some(0), cx),
            None => self.active = (self.active + 1) % self.tabs.len().max(1),
        }
        self.sync_explorer(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.analysis.is_some() {
            self.focus.focus(window, cx);
            return;
        }
        if let Some(t) = self.tabs.get(self.active) {
            t.update(cx, |t, cx| t.focus_editor(window, cx));
        }
    }

    fn toggle_theme(&mut self, _: &ToggleTheme, window: &mut Window, cx: &mut Context<Self>) {
        let dark = !cx.theme().mode.is_dark();
        Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx);
        crate::chrome::apply_editor_theme(cx);
        crate::chrome::apply_brand_colors(cx);
        let _ = self.engine.store().set_setting("theme", &if dark { "dark" } else { "light" });
        cx.notify();
    }

    /// Saves tabs a moment after the last change.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        if self.save_pending {
            return;
        }
        self.save_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(800)).await;
            this.update(cx, |this, cx| {
                this.save_pending = false;
                this.save_tabs(cx);
            })
            .ok();
        })
        .detach();
    }

    fn save_tabs(&mut self, cx: &App) {
        let records: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                t.read(cx).record(i == self.active, cx)
            })
            .collect();
        match self.engine.store().update_tabs(&self.stored_tabs, &records) {
            Ok(()) => self.stored_tabs = records,
            Err(e) => tracing::warn!("saving tabs: {e:#}"),
        }
    }

    /// The explorer follows the active tab's connection.
    fn sync_explorer(&mut self, cx: &mut Context<Self>) {
        let conn = self.tabs.get(self.active).and_then(|t| t.read(cx).connection());
        if conn != self.followed {
            self.followed = conn.clone();
            if let Some(id) = &conn {
                self.check_health(id.clone(), self.window, false, cx);
            }
        }
        self.explorer.update(cx, |e, cx| e.set_active(conn, cx));
    }

    /// Asks the database whether it answers, for the title bar's state; asks
    /// the user for the password when that may be what is wrong. `quiet` keeps
    /// the shown state meanwhile.
    fn check_health(&mut self, id: String, window: AnyWindowHandle, quiet: bool, cx: &mut Context<Self>) {
        if !quiet {
            self.health.insert(id.clone(), Health::Checking);
            cx.notify();
        }
        let rx = self.engine.check(&id);
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let ask = this
                .update(cx, |this, cx| {
                    let (health, ask) = match result {
                        Ok(Ok(())) => (Health::Online, None),
                        Ok(Err(e)) => {
                            let why = format!("{e:#}");
                            (Health::Offline(why.clone()), this.engine.password_may_help(&id, &why).then_some(why))
                        }
                        Err(_) => return None,
                    };
                    this.health.insert(id.clone(), health);
                    cx.notify();
                    ask.filter(|_| this.active_connection(cx).is_some_and(|c| c.id == id))
                })
                .ok()
                .flatten();
            if let Some(why) = ask {
                window.update(cx, |_, window, cx| this.update(cx, |this, cx| this.ask_password(id, why, window, cx)).ok()).ok();
            }
        })
        .detach();
    }

    /// Asks for the password a connection has none of (an imported one), or
    /// that the database refuses,
    /// stores it and checks the connection again.
    fn ask_password(&mut self, id: String, why: String, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::input::{Input, InputState};
        let Some(config) = self.engine.connection(&id) else { return };
        if window.has_active_dialog(cx) {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(t("password")));
        let title = tr!("Password for {name}", name = config.label);
        let user = tr!("User: {user}", user = config.user);
        let (this, field) = (cx.entity().downgrade(), input.clone());
        let save = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
            let password = field.read(cx).value().to_string();
            if password.is_empty() {
                return;
            }
            window.close_dialog(cx);
            let (id, config) = (id.clone(), config.clone());
            this.update(cx, |this, cx| {
                if let Err(e) = this.engine.save_connection(config, Some(password)) {
                    window.push_notification(format!("{e:#}"), cx);
                    return;
                }
                this.check_health(id, window.window_handle(), false, cx);
            })
            .ok();
        });
        let shown = input.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (entered, clicked) = (save.clone(), save.clone());
            dialog
                .centered()
                .title(title.clone())
                .w(px(420.))
                .on_ok(move |_, window, cx| {
                    entered(window, cx);
                    false
                })
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_sm().child(user.clone()))
                        .child(Input::new(&shown).mask_toggle())
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(why.clone())),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("password-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("password-save").primary().label(t("Save")).on_click(move |_, window, cx| clicked(window, cx))),
                )
        });
        // After the dialog has taken focus for itself.
        window.defer(cx, move |window, cx| input.update(cx, |s, cx| s.focus(window, cx)));
    }

    fn on_connection_action(&mut self, action: ConnectionAction, window: &mut Window, cx: &mut Context<Self>) {
        // Actions from Manage connections.
        match action {
            ConnectionAction::Edit(id) => self.open_connection_dialog(Some(id), Mode::Edit, window, cx),
            ConnectionAction::New => self.open_connection_dialog(None, Mode::New, window, cx),
            ConnectionAction::Manage => {
                let workspace = cx.entity().downgrade();
                let on_action: OnAction = Rc::new(move |action, window, cx| {
                    workspace.update(cx, |this, cx| this.on_connection_action(action, window, cx)).ok();
                });
                ManageConnections::open(self.engine.clone(), on_action, window, cx);
            }
            ConnectionAction::Import => {
                let x = self.explorer.downgrade();
                let done: crate::connection_import::OnImported = Rc::new(move |_, cx| {
                    x.update(cx, |e, cx| e.rebuild(cx)).ok();
                });
                crate::connection_import::ConnectionImport::open(self.engine.clone(), done, window, cx);
            }
            ConnectionAction::Export(only) => crate::connection_import::export(&self.engine, only, window, cx),
            ConnectionAction::Changed => {
                self.explorer.update(cx, |e, cx| e.rebuild(cx));
                window.refresh();
            }
        }
        cx.notify();
    }

    fn active_connection(&self, cx: &App) -> Option<omni_core::ConnectionConfig> {
        self.tabs.get(self.active).and_then(|t| t.read(cx).connection()).and_then(|id| self.engine.connection(&id))
    }

    fn set_tab_connection(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        crate::connections::record_use(&self.engine, &conn);
        if let Some(tab) = self.tabs.get(self.active) {
            tab.update(cx, |t, cx| t.set_connection(Some(conn), window, cx));
        }
        self.sync_explorer(cx);
        cx.notify();
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.explorer.update(cx, |e, cx| e.focus_search(window, cx));
    }

    fn on_explorer(&mut self, _: &Entity<Explorer>, event: &ExplorerEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ExplorerEvent::NewQuery { conn, title, sql } => {
                self.add_tab(title.clone(), Some(conn.clone()), sql.clone(), window, cx);
                self.sync_explorer(cx);
                self.focus_active(window, cx);
            }
            ExplorerEvent::ShowRows { conn, title, sql } => {
                self.add_tab(title.clone(), Some(conn.clone()), sql.clone(), window, cx);
                self.focus_active(window, cx);
                if let Some(tab) = self.tabs.get(self.active) {
                    tab.update(cx, |t, cx| t.run_all(&RunAll, window, cx));
                }
            }
            ExplorerEvent::NewConnection => self.open_connection_dialog(None, Mode::New, window, cx),
            ExplorerEvent::OpenAnalysis(id) => self.open_analysis(*id, window, cx),
            ExplorerEvent::OpenSavedQuery { title, sql, conn } => {
                let conn = conn.clone().filter(|c| self.engine.connection(c).is_some());
                self.add_tab(title.clone(), conn, sql.clone(), window, cx);
                self.focus_active(window, cx);
            }
            ExplorerEvent::AnalysesLoaded => self.reload_analyses(window, cx),
            ExplorerEvent::InsertText(text) => {
                if let Some(tab) = self.tabs.get(self.active) {
                    tab.update(cx, |t, cx| t.insert_at_cursor(text.clone(), window, cx));
                }
                self.focus_active(window, cx);
            }
            ExplorerEvent::ConfigureDuckLake { conn, roots } => {
                let existing = self.engine.connection(conn);
                let workspace = cx.entity().downgrade();
                let form = ConnectionDialog::open(self.engine.clone(), existing, Mode::Edit, window, cx, move |saved, window, cx| {
                    workspace.update(cx, |this, cx| this.connection_saved(saved, window, cx)).ok();
                });
                form.update(cx, |f, cx| f.suggest_ducklake(roots, window, cx));
            }
        }
        cx.notify();
    }

    fn open_connection_dialog(&mut self, id: Option<String>, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let existing = id.and_then(|id| self.engine.connection(&id));
        let workspace = cx.entity().downgrade();
        ConnectionDialog::open(self.engine.clone(), existing, mode, window, cx, move |saved, window, cx| {
            workspace.update(cx, |this, cx| this.connection_saved(saved, window, cx)).ok();
        });
    }

    fn connection_saved(&mut self, saved: String, window: &mut Window, cx: &mut Context<Self>) {
        // A new connection becomes the active tab's when it has none.
        if let Some(tab) = self.tabs.get(self.active)
            && tab.read(cx).connection().is_none() {
                tab.update(cx, |t, cx| t.set_connection(Some(saved.clone()), window, cx));
            }
        // Edited settings: ask again whether it answers.
        if self.followed.as_deref() == Some(saved.as_str()) {
            self.check_health(saved.clone(), self.window, false, cx);
        }
        self.sync_explorer(cx);
        self.explorer.update(cx, |e, cx| {
            e.rebuild(cx);
            e.refresh(saved.clone(), window, cx);
        });
        cx.notify();
    }

    /// `☰`: what is not about one tab or one connection.
    fn render_app_menu(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let workspace = cx.entity().downgrade();
        let (engine, mcp) = (self.engine.clone(), self.mcp.clone());
        let can_reopen = !self.closed_tabs.is_empty();
        let dialect = self.active_connection(cx).map_or(Dialect::Postgres, |c| c.dialect);
        Button::new("app-menu").ghost().small().icon(Icon::new(Lucide::Menu)).tooltip(t("Menu")).dropdown_menu(move |menu, _, _| {
            let (w1, w2, w3, w4) = (workspace.clone(), workspace.clone(), workspace.clone(), workspace.clone());
            let (w5, w6, w7) = (workspace.clone(), workspace.clone(), workspace.clone());
            let (e1, e2, e3, e4) = (engine.clone(), engine.clone(), engine.clone(), engine.clone());
            let mcp = mcp.clone();
            menu.item(PopupMenuItem::new(t("New tab (Ctrl+T)")).icon(IconName::Plus).on_click(move |_, window, cx| {
                w1.update(cx, |this, cx| this.new_tab(&NewTab, window, cx)).ok();
            }))
            .item(PopupMenuItem::new(t("Reopen closed tab (Ctrl+Shift+T)")).icon(Lucide::Undo).disabled(!can_reopen).on_click(move |_, window, cx| {
                w7.update(cx, |this, cx| this.reopen_tab(&ReopenTab, window, cx)).ok();
            }))
            .item(PopupMenuItem::new(t("History…")).icon(Lucide::Clock).on_click(move |_, window, cx| {
                w2.update(cx, |this, cx| this.open_history(window, cx)).ok();
            }))
            .separator()
            .item(PopupMenuItem::new(t("MCP server…")).icon(Lucide::Server).on_click(move |_, window, cx| {
                McpPanel::open(mcp.clone(), e1.clone(), window, cx);
            }))
            .item(PopupMenuItem::new(t("Background processes…")).icon(Lucide::Activity).on_click(move |_, window, cx| {
                crate::info_dialogs::Processes::open(e2.clone(), window, cx);
            }))
            .separator()
            .item(PopupMenuItem::new(t("Toggle sidebar")).icon(IconName::PanelLeft).on_click(move |_, window, cx| {
                w5.update(cx, |this, cx| this.dock.toggle_explorer(window, cx)).ok();
            }))
            .item(PopupMenuItem::new(t("Reset layout")).icon(IconName::LayoutDashboard).on_click(move |_, window, cx| {
                w3.update(cx, |this, cx| this.dock.reset(window, cx)).ok();
            }))
            .when(crate::update::enabled(), |menu| {
                menu.item(PopupMenuItem::new(t("Check for updates")).icon(IconName::RefreshCw).on_click(move |_, window, cx| {
                    w6.update(cx, |this, cx| this.check_update_now(window, cx)).ok();
                }))
            })
            .when(crate::installed_import::available(), |menu| {
                menu.item(PopupMenuItem::new(t("Import from the installed omni-sql…")).icon(Lucide::Import).on_click(move |_, window, cx| {
                    crate::installed_import::InstalledImport::open(e4.clone(), window, cx);
                }))
            })
            .when_some(crate::logs::path(), |menu, log| {
                menu.item(PopupMenuItem::new(t("Show log file")).icon(IconName::FolderOpen).on_click(move |_, _, cx| cx.reveal_path(log)))
            })
            .item(PopupMenuItem::new(t("Settings…")).icon(IconName::Settings).on_click(move |_, window, cx| {
                // A change of the update channel is checked right away.
                let w4 = w4.clone();
                let saved: crate::settings::OnSaved = std::rc::Rc::new(move |window, cx| {
                    window.refresh();
                    w4.update(cx, |this, cx| this.check_update(cx)).ok();
                });
                crate::settings::SettingsDialog::open(e3.clone(), dialect, saved, window, cx);
            }))
            .separator()
            .item(PopupMenuItem::new(t("Quit")).icon(Lucide::LogOut).on_click(|_, _, cx| quit(cx)))
            .separator()
            .item(PopupMenuItem::label(format!("omni-sql {}", env!("CARGO_PKG_VERSION"))))
        })
    }

    /// The connection pill: `name | engine | database | environment | ● state ⌄`;
    /// it opens the connection switcher. The state is the last check of the
    /// connection (on switching to it), or a session already open.
    fn render_connection_pill(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let conn = self.active_connection(cx);
        let env = conn.as_ref().and_then(|c| crate::environments::Environments::of(cx, c)).cloned();
        let sep = || div().w(px(1.)).h(px(16.)).bg(theme.border);
        let content = match &conn {
            Some(c) => {
                let (color, label, why) = match self.health.get(&c.id) {
                    Some(Health::Checking) => (crate::chrome::amber(), t("Checking…"), None),
                    Some(Health::Offline(e)) if !self.engine.is_connected(&c.id) => (theme.danger, t("Offline"), Some(e.clone())),
                    _ if self.engine.is_connected(&c.id) || self.health.get(&c.id) == Some(&Health::Online) => (theme.success, t("Online"), None),
                    _ => (theme.muted_foreground, t("Not connected"), None),
                };
                let db = crate::chrome::database_name(c);
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(crate::chrome::connection_logo(c, px(16.)))
                    .child(div().font_weight(FontWeight::SEMIBOLD).max_w(px(220.)).truncate().child(c.label.clone()))
                    .child(sep())
                    .child(div().text_color(theme.muted_foreground).child(c.type_label()))
                    .when(!db.is_empty(), |el| el.child(sep()).child(div().text_color(theme.muted_foreground).max_w(px(160.)).truncate().child(db)))
                    .when_some(env, |el, e| el.child(sep()).child(crate::environments::badge(&e)))
                    .child(sep())
                    .child(
                        h_flex()
                            .id("connection-health")
                            .gap_1()
                            .text_color(color)
                            .child(div().size(px(7.)).rounded_full().bg(color))
                            .child(label)
                            .when_some(why, |el, why| el.tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(why.clone()).build(window, cx))),
                    )
                    .into_any_element()
            }
            None => div().text_sm().text_color(theme.muted_foreground).child(t("Choose a connection")).into_any_element(),
        };
        let view = cx.entity().downgrade();
        gpui_kit::component::popover::Popover::new("connection-switcher")
            .anchor(Anchor::TopLeft)
            .open(self.switcher_open)
            .track_focus(&self.switcher.read(cx).search_focus(cx))
            .on_open_change(move |open, window, cx| {
                let open = *open;
                view.update(cx, |this, cx| this.set_switcher_open(open, window, cx)).ok();
            })
            .trigger(Button::new("connection-pill").outline().small().child(content).dropdown_caret(true).tooltip(t("Switch connection (Ctrl+Alt+O)")))
            .child(self.switcher.clone())
    }

    fn set_switcher_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open == self.switcher_open {
            return;
        }
        self.switcher_open = open;
        if open {
            let active = self.active_connection(cx).map(|c| c.id);
            self.switcher.update(cx, |s, cx| s.reset(active, window, cx));
        } else {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn switch_connection(&mut self, _: &SwitchConnection, window: &mut Window, cx: &mut Context<Self>) {
        self.set_switcher_open(!self.switcher_open, window, cx);
    }

    fn on_switcher(
        &mut self,
        _: &Entity<crate::connection_switcher::ConnectionSwitcher>,
        event: &crate::connection_switcher::SwitcherEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::connection_switcher::SwitcherEvent as E;
        if !matches!(event, E::Changed) {
            self.set_switcher_open(false, window, cx);
        }
        match event {
            E::Choose(id) => self.set_tab_connection(id.clone(), window, cx),
            E::New => self.open_connection_dialog(None, Mode::New, window, cx),
            E::Manage => self.on_connection_action(ConnectionAction::Manage, window, cx),
            E::Edit(id) => self.open_connection_dialog(Some(id.clone()), Mode::Edit, window, cx),
            E::Delete(id) => self.explorer.update(cx, |e, cx| e.delete_connection(id.clone(), window, cx)),
            E::Import => {
                let x = self.explorer.downgrade();
                let done: crate::connection_import::OnImported = std::rc::Rc::new(move |_, cx| {
                    x.update(cx, |e, cx| e.rebuild(cx)).ok();
                });
                crate::connection_import::ConnectionImport::open(self.engine.clone(), done, window, cx);
            }
            E::Export => crate::connection_import::export(&self.engine, None, window, cx),
            E::Changed => self.explorer.update(cx, |e, cx| e.rebuild(cx)),
            E::Close => {}
        }
        cx.notify();
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        TitleBar::new()
            .child(
                h_flex()
                    .gap_3()
                    .child(self.render_app_menu(cx))
                    .child(h_flex().gap_2().child(crate::chrome::logo(px(24.))).child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("omni-sql")))
                    .child(self.render_connection_pill(cx)),
            )
            .child(
                // On Windows the title bar's move loop swallows the release, so
                // this acts on the press (menus there open on the press too).
                h_flex().pr_2().child(
                    Button::new("theme")
                        .ghost()
                        .small()
                        .icon(if cx.theme().mode.is_dark() { IconName::Sun } else { IconName::Moon })
                        .tooltip(t("Toggle theme"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                                this.toggle_theme(&ToggleTheme, window, cx);
                            }),
                        ),
                ),
            )
    }

    /// Query tabs in two lines (title; `connection · database`), the
    /// database icon, the active one underlined in amber.
    fn render_tabs(&self, active: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let amber = crate::chrome::amber();
        let position = self.analysis.map_or(active, |ix| self.tabs.len() + ix);
        let shown = Some((position, self.tabs.len() + self.analyses.len()));
        if self.revealed.replace(shown) != shown {
            self.tab_scroll.scroll_to_item(position);
        }
        let renaming = self.renaming.as_ref().map(|(i, input, _)| (*i, input.clone()));
        let count = self.tabs.len() + self.analyses.len();
        let tabs = self.tabs.iter().enumerate().map(|(i, t)| {
            let t = t.read(cx);
            let conn = t.connection().and_then(|id| self.engine.connection(&id));
            let selected = i == active && self.analysis.is_none();
            let subtitle = crate::chrome::tab_subtitle(conn.as_ref());
            // What a screen reader says; the unsaved mark is only a dot on screen.
            let spoken = if t.dirty(cx) { tr!("{tab}, {connection}, not saved", tab = t.title, connection = subtitle) } else { format!("{}, {subtitle}", t.title) };
            let title: AnyElement = match &renaming {
                Some((r, input)) if *r == i => div()
                    .w(px(160.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                        if ev.keystroke.key == "escape" {
                            cx.stop_propagation();
                            this.finish_rename(false, window, cx);
                        }
                    }))
                    .child(gpui_kit::component::input::Input::new(input).xsmall())
                    .into_any_element(),
                _ => div().text_sm().truncate().when(selected, |el| el.font_weight(FontWeight::SEMIBOLD)).child(t.title.clone()).into_any_element(),
            };
            h_flex()
                .id(("query-tab", i))
                .role(Role::Tab)
                .aria_label(spoken)
                .aria_selected(selected)
                .aria_position_in_set(i + 1)
                .aria_size_of_set(count)
                .h_full()
                .flex_shrink_0()
                .pl_3()
                .pr_1()
                .gap_2()
                .border_b_2()
                .border_color(if selected { amber } else { transparent_black() })
                .when(selected, |el| el.bg(theme.background))
                .cursor_pointer()
                .hover(|s| s.bg(theme.list_hover))
                .children(conn.as_ref().map(|c| crate::chrome::connection_logo(c, px(16.))))
                .child(
                    v_flex()
                        .max_w(px(200.))
                        .child(title)
                        .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(subtitle)),
                )
                .when(t.dirty(cx), |el| el.child(div().text_xs().text_color(amber).child("●")))
                .child(
                    Button::new(("close-tab", i))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip(crate::i18n::t("Close (Ctrl+W)"))
                        .accessibility_label(tr!("Close {tab}", tab = t.title))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab_at(i, window, cx);
                        })),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.active = i;
                    this.show_analysis(None, cx);
                    this.sync_explorer(cx);
                    if event.click_count() >= 2 {
                        this.start_rename(i, window, cx);
                    } else {
                        this.focus_active(window, cx);
                    }
                    this.schedule_save(cx);
                    cx.notify();
                }))
        });
        let queries = self.tabs.len();
        let analyses = self.analyses.iter().enumerate().map(|(i, a)| {
            let title = a.read(cx).title();
            let selected = self.analysis == Some(i);
            h_flex()
                .id(("analysis-tab", i))
                .role(Role::Tab)
                .aria_label(tr!("{analysis}, analysis", analysis = title))
                .aria_selected(selected)
                .aria_position_in_set(queries + i + 1)
                .aria_size_of_set(count)
                .h_full()
                .flex_shrink_0()
                .pl_3()
                .pr_1()
                .gap_2()
                .border_b_2()
                .border_color(if selected { amber } else { transparent_black() })
                .when(selected, |el| el.bg(theme.background))
                .cursor_pointer()
                .hover(|s| s.bg(theme.list_hover))
                .child(Icon::new(Lucide::ChartPie).small().text_color(amber))
                .child(
                    v_flex()
                        .max_w(px(200.))
                        .child(div().text_sm().truncate().when(selected, |el| el.font_weight(FontWeight::SEMIBOLD)).child(title.clone()))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(t("Analysis"))),
                )
                .child(
                    Button::new(("close-analysis", i))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip(crate::i18n::t("Close (Ctrl+W)"))
                        .accessibility_label(tr!("Close {tab}", tab = title))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_analysis(i, window, cx);
                        })),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_analysis(Some(i), cx);
                    this.focus_active(window, cx);
                }))
        }).collect::<Vec<_>>();
        h_flex()
            .h(px(46.))
            .flex_shrink_0()
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.border)
            .child(h_flex().id("query-tabs").role(Role::TabList).aria_label(t("Open queries")).h_full().min_w_0().overflow_x_scroll().track_scroll(&self.tab_scroll).children(tabs).children(analyses))
            .child(
                div().px_1().child(
                    Button::new("new-tab")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .tooltip(t("New tab (Ctrl+T)"))
                        // When the pointer jumps here from the title bar (touch,
                        // remote desktop), Windows takes the press for the title
                        // bar's and its move loop swallows the release: act on the
                        // press. The click is left for the keyboard.
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                                this.new_tab(&NewTab, window, cx);
                            }),
                        )
                        .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                            if matches!(event, ClickEvent::Keyboard(_)) {
                                this.new_tab(&NewTab, window, cx);
                            }
                        })),
                ),
            )
            .child(div().flex_1())
    }

    /// Engine, MCP state, the column under the cursor, DuckDB memory and the
    /// cursor position. Row counts are in the results bar only.
    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let conn = self.active_connection(cx);
        let comment = self.tabs.get(self.active).and_then(|t| t.read(cx).column_comment.clone());
        let line_col = self.tabs.get(self.active).filter(|_| self.analysis.is_none()).map(|t| t.read(cx).line_col(cx));
        // Connections that run on the local DuckDB engine show its memory limit.
        let analysis = conn.as_ref().is_some_and(|c| matches!(c.dialect, Dialect::DuckDb | Dialect::S3 | Dialect::MongoDb));
        let memory = analysis.then(|| {
            let engine = self.engine.clone();
            let view = cx.entity().downgrade();
            Button::new("memory-limit")
                .ghost()
                .xsmall()
                .label(tr!("DuckDB memory {size}", size = crate::info_dialogs::format_mb(self.engine.memory_limit_mb())))
                .tooltip(t("Change the DuckDB memory limit"))
                .on_click(move |_, window, cx| {
                    let view = view.clone();
                    let saved: std::rc::Rc<dyn Fn(&mut App)> = std::rc::Rc::new(move |cx| {
                        view.update(cx, |_, cx| cx.notify()).ok();
                    });
                    crate::info_dialogs::MemoryLimit::open(engine.clone(), saved, window, cx);
                })
        });
        let update = self.render_update(cx);
        let (mcp_ok, mcp_clients, mcp_error) = match &self.mcp.read(cx).local {
            Ok(l) => (true, l.connected_clients(), None),
            Err(e) => (false, 0, Some(e.clone())),
        };
        h_flex()
            .h(px(26.))
            .px_3()
            .gap_4()
            .text_xs()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .text_color(theme.muted_foreground)
            .child(match &conn {
                Some(c) => h_flex().gap_1p5().child(crate::chrome::connection_logo(c, px(12.))).child(c.type_label()).into_any_element(),
                None => div().child(t("No connection")).into_any_element(),
            })
            .child(
                h_flex()
                    .id("mcp-status")
                    .gap_1p5()
                    .cursor_pointer()
                    .text_color(if mcp_ok { theme.foreground } else { theme.danger })
                    .child(div().size(px(7.)).rounded_full().bg(if mcp_ok { theme.success } else { theme.danger }))
                    .child(match (mcp_ok, mcp_clients) {
                        (false, _) => t("MCP unavailable"),
                        (true, 0) => t("MCP ready · listening"),
                        (true, _) => t("MCP connected"),
                    })
                    .tooltip(move |window, cx| {
                        let tip = mcp_error.clone().unwrap_or_else(|| t("MCP server: click for clients, access and history").into());
                        gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| McpPanel::open(this.mcp.clone(), this.engine.clone(), window, cx))),
            )
            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().children(comment))
            .children(memory)
            .children(update)
            .children(line_col.map(|(l, c)| div().flex_shrink_0().child(tr!("Ln {line}, Col {column}", line = l, column = c))))
    }
}

impl Workspace {
    /// The status bar's update button: offered, downloading or failed.
    fn render_update(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let by_hand = crate::update::by_hand();
        Some(match &self.update {
            UpdateState::None => return None,
            UpdateState::Available(u) => {
                let u = u.clone();
                let channel = if u.version.is_beta() { t(" (beta)") } else { "" };
                Button::new("update")
                    .primary()
                    .xsmall()
                    .label(format!("{}{channel}", tr!("Update to {version}", version = u.version)))
                    .tooltip(if by_hand {
                        t("Open the release page to download the new version")
                    } else {
                        t("Download, verify and install the new version; omni-sql closes and opens again")
                    })
                    .on_click(cx.listener(move |this, _, window, cx| this.install_update(u.clone(), window, cx)))
                    .into_any_element()
            }
            UpdateState::Downloading(pct) => div().flex_shrink_0().child(tr!("Downloading update… {percent}%", percent = pct)).into_any_element(),
            UpdateState::Failed(message, u) => {
                let (u, message) = (u.clone(), message.clone());
                Button::new("update-failed")
                    .danger()
                    .xsmall()
                    .label(t("Update failed · retry"))
                    .tooltip(message)
                    .on_click(cx.listener(move |this, _, window, cx| this.install_update(u.clone(), window, cx)))
                    .into_any_element()
            }
        })
    }

    /// The editor panel: the tabs' strip and the active tab's toolbar and
    /// editor.
    pub fn render_editor_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let active = self.active.min(self.tabs.len().saturating_sub(1));
        let editor = match self.analysis.and_then(|ix| self.analyses.get(ix).cloned()) {
            Some(a) => Some(a.update(cx, |a, cx| a.render_main(cx))),
            None => self.tabs.get(active).cloned().map(|t| t.update(cx, |t, cx| t.render_editor_pane(window, cx))),
        };
        v_flex()
            .size_full()
            .child(self.render_tabs(active, cx))
            .child(div().flex_1().min_h_0().children(editor))
            .into_any_element()
    }

    /// The results panel: the active tab's results, or the analysis's data.
    pub fn render_results_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let active = self.active.min(self.tabs.len().saturating_sub(1));
        let results = match self.analysis.and_then(|ix| self.analyses.get(ix).cloned()) {
            Some(a) => Some(a.update(cx, |a, cx| a.render_data(cx))),
            None => self.tabs.get(active).cloned().map(|t| t.update(cx, |t, cx| t.render_results_pane(window, cx))),
        };
        div().size_full().children(results).into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::switch_connection))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::reopen_tab))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::toggle_theme))
            .on_action(cx.listener(Self::focus_search))
            // Windows closes on the release, but a press that moves the focus
            // redraws the window and the library loses the button until the
            // next move: the first click did nothing. Closing twice is harmless.
            // Behind an open dialog the title bar does nothing, as any modal.
            .when(cfg!(windows), |el| {
                el.capture_any_mouse_down(cx.listener(|this, e: &MouseDownEvent, window, _| {
                    this.close_pressed = e.button == MouseButton::Left && on_close_button(e.position, window);
                }))
                .capture_any_mouse_up(cx.listener(|this, e: &MouseUpEvent, window, cx| {
                    if std::mem::take(&mut this.close_pressed) && on_close_button(e.position, window) {
                        quit(cx);
                    }
                }))
            })
            .child(self.render_title_bar(cx))
            .child(div().flex_1().min_h_0().child(self.dock.area.clone()))
            .child(self.render_status(cx))
    }
}
