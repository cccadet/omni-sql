//! The main window: explorer on the left, query tabs on the right, status
//! bar below. Tabs and their SQL are restored from the app database.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, IconName, Sizable as _, Theme, ThemeMode};
use futures::StreamExt as _;
use gpui_kit::*;
use omni_engine::omni_store::TabRecord;
use omni_core::Dialect;
use omni_engine::Engine;

use crate::connection_dialog::ConnectionDialog;
use crate::explorer::{Explorer, ExplorerEvent};
use crate::mcp::{McpPanel, McpService, UiRequest};
use crate::query_tab::{QueryTab, QueryTabEvent};

actions!(omni, [RunStatement, RunAll, Cancel, Explain, FormatSql, NewTab, CloseTab, ToggleTheme, NextTab]);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-enter", RunStatement, Some("QueryTab")),
        KeyBinding::new("f5", RunAll, Some("QueryTab")),
        KeyBinding::new("ctrl-shift-enter", RunAll, Some("QueryTab")),
        KeyBinding::new("ctrl-shift-c", Cancel, Some("QueryTab")),
        KeyBinding::new("ctrl-e", Explain, Some("QueryTab")),
        KeyBinding::new("ctrl-alt-l", FormatSql, Some("QueryTab")),
        KeyBinding::new("ctrl-space", gpui_kit::component::input::ShowCompletions, Some("Input && mode == editor")),
        KeyBinding::new("ctrl-t", NewTab, Some("Workspace")),
        KeyBinding::new("ctrl-w", CloseTab, Some("Workspace")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Workspace")),
    ]);
}

pub struct Workspace {
    engine: Engine,
    explorer: Entity<Explorer>,
    tabs: Vec<Entity<QueryTab>>,
    active: usize,
    focus: FocusHandle,
    save_pending: bool,
    mcp: Entity<McpService>,
    _subs: Vec<Subscription>,
}

impl Workspace {
    pub fn new(engine: Engine, window: &mut Window, cx: &mut Context<Self>) -> Self {
        if let Some(mode) = engine.store().setting::<String>("theme") {
            Theme::change(if mode == "dark" { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx);
        }
        let explorer = cx.new(|cx| Explorer::new(engine.clone(), window, cx));
        let sub = cx.subscribe_in(&explorer, window, Self::on_explorer);
        let mut this = Self {
            engine: engine.clone(),
            explorer,
            tabs: vec![],
            active: 0,
            focus: cx.focus_handle(),
            save_pending: false,
            mcp: Self::start_mcp(&engine, window, cx),
            _subs: vec![sub],
        };
        let saved = engine.store().tabs().unwrap_or_default();
        let default_conn = engine.connections().first().map(|c| c.id.clone());
        if saved.is_empty() {
            this.add_tab("Query 1".into(), default_conn, String::new(), window, cx);
        } else {
            for t in &saved {
                let conn = t.connection_id.clone().filter(|c| engine.connection(c).is_some());
                this.add_tab_with_id(t.id.clone(), t.title.clone(), conn, t.sql.clone(), window, cx);
            }
            this.active = saved.iter().position(|t| t.active).unwrap_or(0);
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
        self.schedule_save(cx);
    }

    fn add_tab_with_id(&mut self, id: String, title: String, conn: Option<String>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        let tab = cx.new(|cx| QueryTab::new(engine, id, title, conn, sql, window, cx));
        let sub = cx.subscribe_in(&tab, window, |this, tab, event: &QueryTabEvent, window, cx| match event {
            QueryTabEvent::Changed => this.schedule_save(cx),
            QueryTabEvent::Open { title, text } => {
                let conn = tab.read(cx).connection();
                this.add_tab(title.clone(), conn, text.clone(), window, cx);
                cx.notify();
            }
            QueryTabEvent::DatasetsChanged => this.explorer.update(cx, |e, cx| e.refresh_analysis(window, cx)),
            QueryTabEvent::OpenHistory => this.open_history(window, cx),
            QueryTabEvent::ColumnComment => cx.notify(),
        });
        self._subs.push(sub);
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
        self.schedule_save(cx);
        cx.notify();
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab_at(self.active, window, cx);
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.active = (self.active + 1) % self.tabs.len().max(1);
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
        let records: Vec<TabRecord> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let t = t.read(cx);
                TabRecord { id: t.id.clone(), title: t.title.clone(), connection_id: t.connection(), sql: t.sql(cx), active: i == self.active }
            })
            .collect();
        if let Err(e) = self.engine.store().save_tabs(&records) {
            tracing::warn!("saving tabs: {e:#}");
        }
    }

    fn on_explorer(&mut self, _: &Entity<Explorer>, event: &ExplorerEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ExplorerEvent::Use(conn) => {
                if let Some(tab) = self.tabs.get(self.active) {
                    tab.update(cx, |t, cx| t.set_connection(Some(conn.clone()), cx));
                }
            }
            ExplorerEvent::NewQuery { conn, title, sql } => {
                self.add_tab(title.clone(), Some(conn.clone()), sql.clone(), window, cx);
                self.focus_active(window, cx);
            }
            ExplorerEvent::NewConnection => self.open_connection_dialog(None, window, cx),
            ExplorerEvent::EditConnection(id) => self.open_connection_dialog(Some(id.clone()), window, cx),
        }
        cx.notify();
    }

    fn open_connection_dialog(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let existing = id.and_then(|id| self.engine.connection(&id));
        let explorer = self.explorer.downgrade();
        let workspace = cx.entity().downgrade();
        ConnectionDialog::open(self.engine.clone(), existing, window, cx, move |saved, window, cx| {
            explorer.update(cx, |e, cx| e.rebuild(cx)).ok();
            workspace
                .update(cx, |this, cx| {
                    // A new connection becomes the active tab's when it has none.
                    if let Some(tab) = this.tabs.get(this.active)
                        && tab.read(cx).connection().is_none() {
                            tab.update(cx, |t, cx| t.set_connection(Some(saved.clone()), cx));
                        }
                    this.explorer.update(cx, |e, cx| e.refresh(saved.clone(), window, cx));
                })
                .ok();
        });
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let conn = self.tabs.get(self.active).and_then(|t| t.read(cx).connection()).and_then(|id| self.engine.connection(&id));
        let text = match &conn {
            Some(c) => {
                let synced = self
                    .engine
                    .synced_at(&c.id)
                    .map(|ms| {
                        let mins = (omni_engine::omni_store::now_ms() - ms) / 60_000;
                        if mins < 1 { "metadata just synced".to_string() } else { format!("metadata synced {mins} min ago") }
                    })
                    .unwrap_or_else(|| "metadata not loaded".into());
                let env = c.environment().map(|e| format!(" · {e}")).unwrap_or_default();
                format!("{} · {}{} · {}", c.label, c.dialect.label(), env, synced)
            }
            None => "No connection".into(),
        };
        let comment = self.tabs.get(self.active).and_then(|t| t.read(cx).column_comment.clone());
        let production = conn.as_ref().and_then(|c| c.environment()).is_some_and(|e| e.eq_ignore_ascii_case("production"));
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
        h_flex()
            .px_3()
            .py_1()
            .gap_3()
            .text_xs()
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(if production { cx.theme().danger.opacity(0.15) } else { cx.theme().secondary })
            .text_color(cx.theme().muted_foreground)
            .child(div().flex_shrink_0().child(text))
            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().children(comment))
            .children(memory)
            .child(format!("omni-sql {}", env!("CARGO_PKG_VERSION")))
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active.min(self.tabs.len().saturating_sub(1));
        let tabs = TabBar::new("query-tabs")
            .small()
            .selected_index(active)
            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                this.active = *ix;
                this.focus_active(window, cx);
                this.schedule_save(cx);
                cx.notify();
            }))
            .children(self.tabs.iter().enumerate().map(|(i, t)| {
                let title = t.read(cx).title.clone();
                Tab::new().label(title).suffix(
                    Button::new(("close-tab", i))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(move |this, _, window, cx| this.close_tab_at(i, window, cx))),
                )
            }))
            .suffix(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("new-tab")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("New tab (Ctrl+T)")
                            .on_click(cx.listener(|this, _, window, cx| this.new_tab(&NewTab, window, cx))),
                    )
                    .child(
                        Button::new("mcp")
                            .ghost()
                            .xsmall()
                            .label("MCP")
                            .tooltip("MCP server")
                            .on_click(cx.listener(|this, _, window, cx| McpPanel::open(this.mcp.clone(), this.engine.clone(), window, cx))),
                    )
                    .child({
                        let engine = self.engine.clone();
                        let dialect = self.tabs.get(self.active).and_then(|t| t.read(cx).connection()).and_then(|id| self.engine.connection(&id)).map_or(Dialect::Postgres, |c| c.dialect);
                        Button::new("app-more").ghost().xsmall().icon(IconName::Ellipsis).tooltip("More").dropdown_menu(move |menu, _, _| {
                            let e = engine.clone();
                            menu.item(PopupMenuItem::new("Background processes…").on_click(move |_, window, cx| {
                                crate::info_dialogs::Processes::open(e.clone(), window, cx);
                            }))
                            .item(PopupMenuItem::new("Settings…").on_click({
                                let engine = engine.clone();
                                move |_, window, cx| {
                                    let saved: std::rc::Rc<dyn Fn(&mut Window, &mut App)> = std::rc::Rc::new(|window, _| window.refresh());
                                    crate::settings::SettingsDialog::open(engine.clone(), dialect, saved, window, cx);
                                }
                            }))
                        })
                    })
                    .child(
                        Button::new("theme")
                            .ghost()
                            .xsmall()
                            .icon(if cx.theme().mode.is_dark() { IconName::Sun } else { IconName::Moon })
                            .tooltip("Toggle theme")
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_theme(&ToggleTheme, window, cx))),
                    ),
            );
        let current = self.tabs.get(active).cloned();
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
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("main-split")
                        .child(resizable_panel().size(px(280.)).size_range(px(180.)..px(600.)).child(self.explorer.clone()))
                        .child(
                            resizable_panel().child(
                                v_flex()
                                    .size_full()
                                    .child(tabs)
                                    .child(div().flex_1().min_h_0().children(current)),
                            ),
                        ),
                ),
            )
            .child(self.render_status(cx))
    }
}
