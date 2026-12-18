//! The main window, laid out as the old app (docs/LAYOUT_0.md): title bar
//! with the connection pill, explorer on the left, query tabs on the right,
//! status bar below. Tabs and their SQL are restored from the app database.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::TitleBar;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, Theme, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use futures::StreamExt as _;
use gpui_kit::*;

use omni_core::Dialect;
use omni_engine::Engine;

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::popover::Popover;

use crate::connection_dialog::{ConnectionDialog, Mode};
use crate::connections::{ConnectionAction, ConnectionSwitcher, ManageConnections, OnAction};
use crate::explorer::{Explorer, ExplorerEvent};
use crate::mcp::{McpPanel, McpService, UiRequest};
use crate::query_tab::{QueryTab, QueryTabEvent};

actions!(omni, [RunStatement, RunAll, Cancel, Explain, PreviewCte, FormatSql, NewTab, CloseTab, ToggleTheme, NextTab, FocusSearch, SaveTab]);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-enter", RunStatement, Some("QueryTab")),
        KeyBinding::new("f5", RunAll, Some("QueryTab")),
        KeyBinding::new("ctrl-shift-enter", RunAll, Some("QueryTab")),
        KeyBinding::new("ctrl-shift-c", Cancel, Some("QueryTab")),
        KeyBinding::new("ctrl-e", Explain, Some("QueryTab")),
        KeyBinding::new("ctrl-alt-enter", PreviewCte, Some("QueryTab")),
        KeyBinding::new("ctrl-s", SaveTab, Some("QueryTab")),
        KeyBinding::new("ctrl-space", gpui_kit::component::input::ShowCompletions, Some("Input && mode == editor")),
        KeyBinding::new("ctrl-t", NewTab, Some("Workspace")),
        KeyBinding::new("ctrl-w", CloseTab, Some("Workspace")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Workspace")),
        KeyBinding::new("ctrl-p", FocusSearch, Some("Workspace")),
    ]);
}

pub struct Workspace {
    engine: Engine,
    explorer: Entity<Explorer>,
    dock: crate::dock::Dock,
    tabs: Vec<Entity<QueryTab>>,
    active: usize,
    focus: FocusHandle,
    save_pending: bool,
    mcp: Entity<McpService>,
    switcher: Entity<ConnectionSwitcher>,
    switcher_open: bool,
    /// The last answer of the active connection's check.
    health: HashMap<String, Health>,
    /// The connection the explorer last followed, to check it once per switch.
    followed: Option<String>,
    /// The tab whose title is being edited, and its input.
    renaming: Option<(usize, Entity<InputState>)>,
    _rename_sub: Option<Subscription>,
    _subs: Vec<Subscription>,
}

/// Whether the active connection answers, as the title bar shows it.
#[derive(Debug, Clone, PartialEq)]
enum Health {
    Checking,
    Online,
    Offline(String),
}

impl Workspace {
    pub fn new(engine: Engine, window: &mut Window, cx: &mut Context<Self>) -> Self {
        if let Some(mode) = engine.store().setting::<String>("theme") {
            Theme::change(if mode == "dark" { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx);
        }
        let explorer = cx.new(|cx| Explorer::new(engine.clone(), window, cx));
        let sub = cx.subscribe_in(&explorer, window, Self::on_explorer);
        let dock = crate::dock::Dock::new(&engine, explorer.clone(), window, cx);
        let bounds = crate::dock::keep_window_bounds(engine.clone(), window, cx);
        let workspace = cx.entity().downgrade();
        let on_action: OnAction = Rc::new(move |action, window, cx| {
            workspace.update(cx, |this, cx| this.on_connection_action(action, window, cx)).ok();
        });
        let switcher = cx.new(|cx| ConnectionSwitcher::new(engine.clone(), on_action, window, cx));
        let mut this = Self {
            engine: engine.clone(),
            explorer,
            dock,
            tabs: vec![],
            active: 0,
            focus: cx.focus_handle(),
            save_pending: false,
            mcp: Self::start_mcp(&engine, window, cx),
            switcher,
            switcher_open: false,
            health: HashMap::new(),
            followed: None,
            renaming: None,
            _rename_sub: None,
            _subs: vec![sub, bounds],
        };
        cx.defer_in(window, |this, _, cx| {
            let workspace = cx.entity();
            this.dock.follow(&workspace, cx);
        });
        let saved = engine.store().tabs().unwrap_or_default();
        let default_conn = engine.connections().first().map(|c| c.id.clone());
        if saved.is_empty() {
            this.add_tab("Query 1".into(), default_conn, String::new(), window, cx);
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
        this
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
            UiRequest::Propose(proposal, reply) => {
                let Some(tab) = tab else {
                    let _ = reply.send(Err(omni_mcp::ToolError::unavailable("There is no query tab")));
                    return;
                };
                let before = tab.read(cx).sql(cx);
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
                crate::mcp::open_proposal(proposal, before, reply, apply, window, cx);
            }
        }
    }

    fn add_tab(&mut self, title: String, conn: Option<String>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let id = format!("tab-{}", uuid::Uuid::new_v4());
        self.add_tab_with_id(id, title, conn, sql, window, cx);
        self.active = self.tabs.len() - 1;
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
            QueryTabEvent::SchemaChanged(conn) => this.explorer.update(cx, |e, cx| e.refresh(conn.clone(), window, cx)),
            QueryTabEvent::OpenHistory => this.open_history(window, cx),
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
        while self.tabs.iter().any(|t| t.read(cx).title == format!("Query {n}")) {
            n += 1;
        }
        format!("Query {n}")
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
        let tab = self.tabs.remove(ix);
        let (id, conn) = {
            let t = tab.read(cx);
            (t.id.clone(), t.connection())
        };
        if let Some(conn) = conn {
            self.engine.close_session(&conn, &id);
        }
        if self.tabs.is_empty() {
            let conn = self.engine.connections().first().map(|c| c.id.clone());
            self.add_tab("Query 1".into(), conn, String::new(), window, cx);
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.sync_explorer(cx);
        self.schedule_save(cx);
        cx.notify();
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab_at(self.active, window, cx);
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.active = (self.active + 1) % self.tabs.len().max(1);
        self.sync_explorer(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.get(self.active) {
            t.update(cx, |t, cx| t.focus_editor(window, cx));
        }
    }

    fn toggle_theme(&mut self, _: &ToggleTheme, window: &mut Window, cx: &mut Context<Self>) {
        let dark = !cx.theme().mode.is_dark();
        Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx);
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

    fn save_tabs(&self, cx: &App) {
        let records: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                t.read(cx).record(i == self.active, cx)
            })
            .collect();
        if let Err(e) = self.engine.store().save_tabs(&records) {
            tracing::warn!("saving tabs: {e:#}");
        }
    }

    /// The explorer follows the active tab's connection.
    fn sync_explorer(&mut self, cx: &mut Context<Self>) {
        let conn = self.tabs.get(self.active).and_then(|t| t.read(cx).connection());
        if conn != self.followed {
            self.followed = conn.clone();
            if let Some(id) = &conn {
                self.check_health(id.clone(), cx);
            }
        }
        self.explorer.update(cx, |e, cx| e.set_active(conn, cx));
    }

    /// Asks the database whether it answers, for the title bar's state.
    fn check_health(&mut self, id: String, cx: &mut Context<Self>) {
        self.health.insert(id.clone(), Health::Checking);
        cx.notify();
        let rx = self.engine.check(&id);
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            this.update(cx, |this, cx| {
                let health = match result {
                    Ok(Ok(())) => Health::Online,
                    Ok(Err(e)) => Health::Offline(format!("{e:#}")),
                    Err(_) => return,
                };
                this.health.insert(id, health);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Edits tab `i`'s title in place: Enter keeps a non-empty title, Esc
    /// (or leaving the field) keeps the old one.
    fn start_rename(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(i) else { return };
        let title = tab.read(cx).title.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        let sub = cx.subscribe_in(&input, window, move |this: &mut Self, input, e: &InputEvent, window, cx| {
            if !this.renaming.as_ref().is_some_and(|(_, r)| r == input) {
                return;
            }
            match e {
                InputEvent::PressEnter { .. } => {
                    let title = input.read(cx).value().trim().to_string();
                    this.renaming = None;
                    if let Some(tab) = this.tabs.get(i).filter(|_| !title.is_empty()) {
                        tab.update(cx, |t, cx| {
                            t.title = title;
                            cx.notify();
                        });
                        this.schedule_save(cx);
                    }
                    this.focus_active(window, cx);
                    cx.notify();
                }
                InputEvent::Blur => {
                    this.renaming = None;
                    cx.notify();
                }
                _ => {}
            }
        });
        self._rename_sub = Some(sub);
        self.renaming = Some((i, input));
        cx.notify();
    }

    fn on_connection_action(&mut self, action: ConnectionAction, window: &mut Window, cx: &mut Context<Self>) {
        // The switcher closes on any choice; Manage connections stays open.
        let from_switcher = self.switcher_open;
        self.switcher_open = false;
        match action {
            ConnectionAction::Select(id) => self.set_tab_connection(id, window, cx),
            ConnectionAction::Edit(id) => self.open_connection_dialog(Some(id), Mode::Edit, window, cx),
            ConnectionAction::Duplicate(id) => self.open_connection_dialog(Some(id), Mode::Duplicate, window, cx),
            ConnectionAction::Remove(id) => self.explorer.update(cx, |e, cx| e.delete_connection(id, window, cx)),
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
                // A move from the switcher's menu keeps the switcher open.
                self.switcher_open = from_switcher;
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
            ExplorerEvent::NewConnection => self.open_connection_dialog(None, Mode::New, window, cx),
            ExplorerEvent::EditConnection(id) => self.open_connection_dialog(Some(id.clone()), Mode::Edit, window, cx),
        }
        cx.notify();
    }

    fn open_connection_dialog(&mut self, id: Option<String>, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let existing = id.and_then(|id| self.engine.connection(&id));
        let workspace = cx.entity().downgrade();
        ConnectionDialog::open(self.engine.clone(), existing, mode, window, cx, move |saved, window, cx| {
            workspace
                .update(cx, |this, cx| {
                    // A new connection becomes the active tab's when it has none.
                    if let Some(tab) = this.tabs.get(this.active)
                        && tab.read(cx).connection().is_none() {
                            tab.update(cx, |t, cx| t.set_connection(Some(saved.clone()), window, cx));
                        }
                    // Edited settings: ask again whether it answers.
                    if this.followed.as_deref() == Some(saved.as_str()) {
                        this.check_health(saved.clone(), cx);
                    }
                    this.sync_explorer(cx);
                    this.explorer.update(cx, |e, cx| {
                        e.rebuild(cx);
                        e.refresh(saved.clone(), window, cx);
                    });
                    cx.notify();
                })
                .ok();
        });
    }

    /// `☰`: what is not about one tab or one connection.
    fn render_app_menu(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let workspace = cx.entity().downgrade();
        let (engine, mcp) = (self.engine.clone(), self.mcp.clone());
        let dialect = self.active_connection(cx).map_or(Dialect::Postgres, |c| c.dialect);
        Button::new("app-menu").ghost().small().icon(Icon::new(Lucide::Menu)).tooltip("Menu").dropdown_menu(move |menu, _, _| {
            let (w1, w2, w3) = (workspace.clone(), workspace.clone(), workspace.clone());
            let (e1, e2, e3) = (engine.clone(), engine.clone(), engine.clone());
            let mcp = mcp.clone();
            menu.item(PopupMenuItem::new("New tab (Ctrl+T)").on_click(move |_, window, cx| {
                w1.update(cx, |this, cx| this.new_tab(&NewTab, window, cx)).ok();
            }))
            .item(PopupMenuItem::new("History…").on_click(move |_, window, cx| {
                w2.update(cx, |this, cx| this.open_history(window, cx)).ok();
            }))
            .separator()
            .item(PopupMenuItem::new("MCP server…").on_click(move |_, window, cx| {
                McpPanel::open(mcp.clone(), e1.clone(), window, cx);
            }))
            .item(PopupMenuItem::new("Background processes…").on_click(move |_, window, cx| {
                crate::info_dialogs::Processes::open(e2.clone(), window, cx);
            }))
            .item(PopupMenuItem::new("Reset layout").on_click(move |_, window, cx| {
                w3.update(cx, |this, cx| this.dock.reset(window, cx)).ok();
            }))
            .item(PopupMenuItem::new("Settings…").on_click(move |_, window, cx| {
                let saved: crate::settings::OnSaved = std::rc::Rc::new(|window, _| window.refresh());
                crate::settings::SettingsDialog::open(e3.clone(), dialect, saved, window, cx);
            }))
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
                    Some(Health::Checking) => (crate::chrome::amber(), "Checking…", None),
                    Some(Health::Offline(e)) if !self.engine.is_connected(&c.id) => (theme.danger, "Offline", Some(e.clone())),
                    _ if self.engine.is_connected(&c.id) || self.health.get(&c.id) == Some(&Health::Online) => (theme.success, "Online", None),
                    _ => (theme.muted_foreground, "Not connected", None),
                };
                let db = crate::chrome::database_name(c);
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(crate::chrome::dialect_icon(c.dialect))
                    .child(div().font_weight(FontWeight::SEMIBOLD).max_w(px(220.)).truncate().child(c.label.clone()))
                    .child(sep())
                    .child(div().text_color(theme.muted_foreground).child(c.dialect.label()))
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
            None => div().text_sm().text_color(theme.muted_foreground).child("Choose a connection").into_any_element(),
        };
        let switcher = self.switcher.clone();
        let workspace = cx.entity().downgrade();
        let active = conn.as_ref().map(|c| c.id.clone());
        Popover::new("connection-switcher")
            .open(self.switcher_open)
            .on_open_change(move |open, window, cx| {
                let (open, active) = (*open, active.clone());
                workspace
                    .update(cx, |this, cx| {
                        this.switcher_open = open;
                        if open {
                            this.switcher.update(cx, |s, cx| s.opened(active, window, cx));
                        }
                        cx.notify();
                    })
                    .ok();
            })
            .trigger(Button::new("connection-pill").outline().small().child(content).dropdown_caret(true).tooltip("Switch connection"))
            .content(move |_, _, _| switcher.clone())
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
                        .tooltip("Toggle theme")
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
        let tabs = self.tabs.iter().enumerate().map(|(i, t)| {
            let t = t.read(cx);
            let conn = t.connection().and_then(|id| self.engine.connection(&id));
            let selected = i == active;
            h_flex()
                .id(("query-tab", i))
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
                .children(conn.as_ref().map(|c| crate::chrome::dialect_icon(c.dialect)))
                .child(
                    v_flex()
                        .max_w(px(200.))
                        .child(match self.renaming.as_ref().filter(|(r, _)| *r == i) {
                            Some((_, input)) => div()
                                .w(px(170.))
                                // Esc leaves the title as it was.
                                .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                                    this.renaming = None;
                                    this.focus_active(window, cx);
                                    cx.stop_propagation();
                                    cx.notify();
                                }))
                                .child(Input::new(input).xsmall())
                                .into_any_element(),
                            None => div().text_sm().truncate().when(selected, |el| el.font_weight(FontWeight::SEMIBOLD)).child(t.title.clone()).into_any_element(),
                        })
                        .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(crate::chrome::tab_subtitle(conn.as_ref()))),
                )
                .when(t.dirty(cx), |el| el.child(div().text_xs().text_color(amber).child("●")))
                .child(
                    Button::new(("close-tab", i))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip("Close (Ctrl+W)")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab_at(i, window, cx);
                        })),
                )
                .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                    // Double-click renames the tab.
                    if e.click_count() == 2 {
                        this.start_rename(i, window, cx);
                        return;
                    }
                    if this.renaming.as_ref().is_some_and(|(r, _)| *r == i) {
                        return;
                    }
                    this.active = i;
                    this.sync_explorer(cx);
                    this.focus_active(window, cx);
                    this.schedule_save(cx);
                    cx.notify();
                }))
        });
        h_flex()
            .h(px(46.))
            .flex_shrink_0()
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.border)
            .child(h_flex().id("query-tabs").h_full().min_w_0().overflow_x_scroll().children(tabs))
            .child(
                div().px_1().child(
                    Button::new("new-tab")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .tooltip("New tab (Ctrl+T)")
                        .on_click(cx.listener(|this, _, window, cx| this.new_tab(&NewTab, window, cx))),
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
        let line_col = self.tabs.get(self.active).map(|t| t.read(cx).line_col(cx));
        // Connections that run on the local DuckDB engine show its memory limit.
        let analysis = conn.as_ref().is_some_and(|c| matches!(c.dialect, Dialect::DuckDb | Dialect::S3 | Dialect::MongoDb));
        let memory = analysis.then(|| {
            let engine = self.engine.clone();
            let view = cx.entity().downgrade();
            Button::new("memory-limit")
                .ghost()
                .xsmall()
                .label(format!("DuckDB memory {}", crate::info_dialogs::format_mb(self.engine.memory_limit_mb())))
                .tooltip("Change the DuckDB memory limit")
                .on_click(move |_, window, cx| {
                    let view = view.clone();
                    let saved: std::rc::Rc<dyn Fn(&mut App)> = std::rc::Rc::new(move |cx| {
                        view.update(cx, |_, cx| cx.notify()).ok();
                    });
                    crate::info_dialogs::MemoryLimit::open(engine.clone(), saved, window, cx);
                })
        });
        let (mcp_ok, mcp_error) = match &self.mcp.read(cx).local {
            Ok(_) => (true, None),
            Err(e) => (false, Some(e.clone())),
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
                Some(c) => h_flex().gap_1p5().child(crate::chrome::dialect_icon(c.dialect).xsmall()).child(c.dialect.label()).into_any_element(),
                None => div().child("No connection").into_any_element(),
            })
            .child(
                h_flex()
                    .id("mcp-status")
                    .gap_1p5()
                    .cursor_pointer()
                    .text_color(if mcp_ok { theme.foreground } else { theme.danger })
                    .child(div().size(px(7.)).rounded_full().bg(if mcp_ok { theme.success } else { theme.danger }))
                    .child(if mcp_ok { "MCP ready · listening" } else { "MCP unavailable" })
                    .tooltip(move |window, cx| {
                        let tip = mcp_error.clone().unwrap_or_else(|| "MCP server: click for clients, access and history".into());
                        gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| McpPanel::open(this.mcp.clone(), this.engine.clone(), window, cx))),
            )
            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().children(comment))
            .children(memory)
            .children(line_col.map(|(l, c)| div().flex_shrink_0().child(format!("Ln {l}, Col {c}"))))
    }
}

impl Workspace {
    /// The editor panel: the tabs' strip and the active tab's toolbar and
    /// editor.
    pub fn render_editor_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let active = self.active.min(self.tabs.len().saturating_sub(1));
        let editor = self.tabs.get(active).cloned().map(|t| t.update(cx, |t, cx| t.render_editor_pane(window, cx)));
        v_flex()
            .size_full()
            .child(self.render_tabs(active, cx))
            .child(div().flex_1().min_h_0().children(editor))
            .into_any_element()
    }

    /// The results panel: the active tab's results.
    pub fn render_results_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let active = self.active.min(self.tabs.len().saturating_sub(1));
        let results = self.tabs.get(active).cloned().map(|t| t.update(cx, |t, cx| t.render_results_pane(window, cx)));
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
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::toggle_theme))
            .on_action(cx.listener(Self::focus_search))
            .child(self.render_title_bar(cx))
            .child(div().flex_1().min_h_0().child(self.dock.area.clone()))
            .child(self.render_status(cx))
    }
}
