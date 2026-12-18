//! Connections as the old app listed them: the title bar's switcher (recent
//! ones first, folders that collapse and stay so, search by name, host,
//! type, folder or environment, arrows and Enter) and Manage connections
//! (folders, and moving or removing several connections at once).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::{ConnectionConfig, ConnectionGroup};
use omni_engine::Engine;

const LAST_USED: &str = "connectionLastUsed";
const COLLAPSED: &str = "collapsedConnectionFolders";
/// The collapsed-state id of "No folder".
const ROOT: &str = "__root__";

/// When each connection was last switched to (ms since the epoch).
pub type Usage = HashMap<String, i64>;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn usage(engine: &Engine) -> Usage {
    engine.store().setting(LAST_USED).or_else(|| crate::settings::legacy(engine, LAST_USED)).unwrap_or_default()
}

pub fn record_use(engine: &Engine, id: &str) {
    let mut u = usage(engine);
    u.insert(id.to_string(), now_ms());
    if let Err(e) = engine.store().set_setting(LAST_USED, &u) {
        tracing::warn!("saving recent connections: {e:#}");
    }
}

fn collapsed(engine: &Engine) -> HashSet<String> {
    engine.store().setting(COLLAPSED).or_else(|| crate::settings::legacy(engine, COLLAPSED)).unwrap_or_default()
}

/// Most recently used first, only connections that still exist.
fn recent_ids(usage: &Usage, existing: &[String], limit: usize) -> Vec<String> {
    let mut used: Vec<(&String, &i64)> = usage.iter().filter(|(id, _)| existing.contains(id)).collect();
    used.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    used.into_iter().take(limit).map(|(id, _)| id.clone()).collect()
}

/// Compact age: "now", "5m", "3h", "2d", "4w"; None when missing or ahead.
pub fn format_age(at: Option<i64>, now: i64) -> Option<String> {
    let at = at.filter(|a| *a <= now)?;
    let minutes = (now - at) / 60_000;
    Some(match minutes {
        0 => "now".into(),
        m if m < 60 => format!("{m}m"),
        m if m < 24 * 60 => format!("{}h", m / 60),
        m if m < 14 * 24 * 60 => format!("{}d", m / (24 * 60)),
        m => format!("{}w", m / (7 * 24 * 60)),
    })
}

/// Name, host, type, folder or environment contains the search (lowercase).
fn matches(c: &ConnectionConfig, folder: Option<&str>, environment: Option<&str>, needle: &str) -> bool {
    needle.is_empty()
        || [c.label.as_str(), c.endpoint.as_str(), c.dialect.label(), folder.unwrap_or(""), environment.unwrap_or("")]
            .iter()
            .any(|v| v.to_lowercase().contains(needle))
}

#[derive(Debug, Clone, PartialEq)]
struct Section {
    title: String,
    /// The id that collapses it (a folder id or [`ROOT`]); None for Recent.
    folder: Option<String>,
    collapsed: bool,
    items: Vec<ConnectionConfig>,
}

/// Recent (without a search, when there are more connections than recent
/// ones), each folder, then the connections in no folder.
fn sections(
    conns: &[ConnectionConfig],
    groups: &[ConnectionGroup],
    usage: &Usage,
    collapsed: &HashSet<String>,
    query: &str,
    environment: &dyn Fn(&ConnectionConfig) -> Option<String>,
) -> Vec<Section> {
    let needle = query.trim().to_lowercase();
    let folder_of = |c: &ConnectionConfig| c.group_id.as_ref().and_then(|g| groups.iter().find(|x| &x.id == g)).map(|g| g.name.clone());
    let hit = |c: &ConnectionConfig| matches(c, folder_of(c).as_deref(), environment(c).as_deref(), &needle);
    let mut out = Vec::new();
    if needle.is_empty() {
        let ids: Vec<String> = conns.iter().map(|c| c.id.clone()).collect();
        let recent: Vec<ConnectionConfig> = recent_ids(usage, &ids, 3).iter().filter_map(|id| conns.iter().find(|c| &c.id == id).cloned()).collect();
        if !recent.is_empty() && conns.len() > recent.len() {
            out.push(Section { title: "Recent".into(), folder: None, collapsed: false, items: recent });
        }
    }
    for g in groups {
        let items: Vec<ConnectionConfig> = conns.iter().filter(|c| c.group_id.as_deref() == Some(g.id.as_str()) && hit(c)).cloned().collect();
        if !needle.is_empty() && items.is_empty() {
            continue;
        }
        let shut = needle.is_empty() && collapsed.contains(&g.id);
        out.push(Section { title: g.name.clone(), folder: Some(g.id.clone()), collapsed: shut, items });
    }
    let loose: Vec<ConnectionConfig> = conns.iter().filter(|c| folder_of(c).is_none() && hit(c)).cloned().collect();
    if !loose.is_empty() {
        let title = if groups.is_empty() { "Connections" } else { "No folder" };
        let shut = needle.is_empty() && !groups.is_empty() && collapsed.contains(ROOT);
        out.push(Section { title: title.into(), folder: (!groups.is_empty()).then(|| ROOT.to_string()), collapsed: shut, items: loose });
    }
    out
}

/// What the switcher and Manage connections ask the window to do.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionAction {
    Select(String),
    Edit(String),
    Duplicate(String),
    Remove(String),
    New,
    Manage,
    Import,
    Export(Option<Vec<String>>),
    /// Connections or folders changed here: lists must be rebuilt.
    Changed,
}

pub type OnAction = Rc<dyn Fn(ConnectionAction, &mut Window, &mut App)>;

fn environment_name(cx: &App) -> impl Fn(&ConnectionConfig) -> Option<String> + '_ {
    move |c| crate::environments::Environments::of(cx, c).map(|e| e.name().to_string())
}

/// The row actions shared by the switcher and Manage connections.
fn row_menu(id: String, groups: Vec<ConnectionGroup>, current: Option<String>, engine: Engine, on_action: OnAction) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let act = |a: ConnectionAction| {
            let on_action = on_action.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| on_action(a.clone(), window, cx)
        };
        let mut menu = menu
            .item(PopupMenuItem::new("Edit connection").on_click(act(ConnectionAction::Edit(id.clone()))))
            .item(PopupMenuItem::new("Duplicate").on_click(act(ConnectionAction::Duplicate(id.clone()))))
            .separator()
            .label("Move to folder");
        let targets = groups.iter().map(|g| (Some(g.id.clone()), g.name.clone())).chain([(None, "No folder".to_string())]);
        for (target, name) in targets {
            let (engine, on_action, id) = (engine.clone(), on_action.clone(), id.clone());
            let here = target == current;
            menu = menu.item(PopupMenuItem::new(name).checked(here).on_click(move |_, window, cx| {
                if let Err(e) = engine.move_connection(&id, target.as_deref()) {
                    window.push_notification(format!("{e:#}"), cx);
                }
                on_action(ConnectionAction::Changed, window, cx);
            }));
        }
        menu.separator().item(PopupMenuItem::new("Remove…").danger().on_click(act(ConnectionAction::Remove(id.clone()))))
    }
}

// ───────────────────────── switcher

pub struct ConnectionSwitcher {
    engine: Engine,
    on_action: OnAction,
    search: Entity<InputState>,
    highlight: usize,
    collapsed: HashSet<String>,
    active: Option<String>,
    _subs: Vec<Subscription>,
}

impl ConnectionSwitcher {
    pub fn new(engine: Engine, on_action: OnAction, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search connections"));
        let subs = vec![cx.subscribe_in(&search, window, |this: &mut Self, _, e: &InputEvent, window, cx| match e {
            InputEvent::Change => {
                this.highlight = 0;
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                if let Some(id) = this.visible(cx).get(this.highlight).cloned() {
                    (this.on_action)(ConnectionAction::Select(id), window, cx);
                }
            }
            _ => {}
        })];
        let collapsed = collapsed(&engine);
        Self { engine, on_action, search, highlight: 0, collapsed, active: None, _subs: subs }
    }

    /// Called as the panel opens: an empty search, the active connection
    /// highlighted.
    pub fn opened(&mut self, active: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        self.search.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        let visible = self.visible(cx);
        self.highlight = self.active.as_ref().and_then(|a| visible.iter().position(|v| v == a)).unwrap_or(0);
        cx.notify();
    }

    fn sections(&self, cx: &App) -> Vec<Section> {
        let groups = self.engine.store().groups().unwrap_or_default();
        let query = self.search.read(cx).value().to_string();
        sections(&self.engine.connections(), &groups, &usage(&self.engine), &self.collapsed, &query, &environment_name(cx))
    }

    /// The ids the arrows walk through, in order.
    fn visible(&self, cx: &App) -> Vec<String> {
        self.sections(cx).into_iter().filter(|s| !s.collapsed).flat_map(|s| s.items.into_iter().map(|c| c.id)).collect()
    }

    fn toggle(&mut self, folder: String, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&folder) {
            self.collapsed.insert(folder);
        }
        if let Err(e) = self.engine.store().set_setting(COLLAPSED, &self.collapsed) {
            tracing::warn!("saving collapsed folders: {e:#}");
        }
        cx.notify();
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let n = self.visible(cx).len();
        if n > 0 {
            self.highlight = (self.highlight as isize + by).rem_euclid(n as isize) as usize;
            cx.notify();
        }
    }
}

impl Render for ConnectionSwitcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let amber = crate::chrome::amber();
        let all = self.engine.connections();
        let groups = self.engine.store().groups().unwrap_or_default();
        let sections = self.sections(cx);
        let usage = usage(&self.engine);
        let now = now_ms();
        let highlighted = self.visible(cx).get(self.highlight).cloned();
        let act = |a: ConnectionAction, on_action: &OnAction| {
            let on_action = on_action.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| on_action(a.clone(), window, cx)
        };
        let mut list = v_flex().gap_1();
        for (si, s) in sections.iter().enumerate() {
            let count = s.items.len();
            let header = h_flex()
                .id(("sw-section", si))
                .gap_1()
                .px_1()
                .pt_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .when_some(s.folder.clone(), |el, folder| {
                    el.cursor_pointer()
                        .child(Icon::new(if s.collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).xsmall())
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle(folder.clone(), cx)))
                })
                .child(s.title.to_uppercase())
                .child(format!("{count}"));
            list = list.child(header);
            if s.collapsed {
                continue;
            }
            for (ci, c) in s.items.iter().enumerate() {
                let active = self.active.as_deref() == Some(c.id.as_str());
                let lit = highlighted.as_deref() == Some(c.id.as_str());
                let env = crate::environments::Environments::of(cx, c).cloned();
                let age = (s.folder.is_none()).then(|| format_age(usage.get(&c.id).copied(), now)).flatten();
                let sub = format!("{}  ·  {}", c.dialect.label(), c.endpoint);
                let menu = row_menu(c.id.clone(), groups.clone(), c.group_id.clone(), self.engine.clone(), self.on_action.clone());
                list = list.child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_l_2()
                        .border_color(if active { amber } else { transparent_black() })
                        .when(lit, |el| el.bg(theme.list_active))
                        .hover(|st| st.bg(theme.list_hover))
                        .child(
                            h_flex()
                                .id(SharedString::from(format!("sw-{si}-{ci}")))
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .cursor_pointer()
                                .child(crate::chrome::dialect_icon(c.dialect))
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .child(div().text_sm().truncate().when(active, |el| el.font_weight(FontWeight::SEMIBOLD)).child(c.label.clone()))
                                        .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(sub)),
                                )
                                .on_click(act(ConnectionAction::Select(c.id.clone()), &self.on_action)),
                        )
                        .when_some(env, |el, e| el.child(crate::environments::badge(&e)))
                        .when_some(age, |el, a| el.child(div().text_xs().text_color(theme.muted_foreground).child(a)))
                        .child(
                            Button::new(SharedString::from(format!("sw-act-{si}-{ci}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Ellipsis)
                                .tooltip(format!("Actions for {}", c.label))
                                .dropdown_menu(menu),
                        ),
                );
            }
        }
        let query = self.search.read(cx).value().trim().to_string();
        let body = if all.is_empty() {
            v_flex()
                .gap_2()
                .p_3()
                .items_center()
                .child(div().text_sm().text_color(theme.muted_foreground).child("Connect a database to start exploring."))
                .child(Button::new("sw-first").primary().small().label("New connection").on_click(act(ConnectionAction::New, &self.on_action)))
                .into_any_element()
        } else if !query.is_empty() && sections.iter().all(|s| s.items.is_empty()) {
            div().p_3().text_sm().text_color(theme.muted_foreground).child("No connections match the search.").into_any_element()
        } else {
            div().id("sw-list").max_h(px(420.)).overflow_y_scroll().child(list).into_any_element()
        };
        v_flex()
            .w(px(420.))
            .gap_2()
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.step(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.step(-1, cx);
                cx.stop_propagation();
            }))
            .child(Input::new(&self.search).small().prefix(Icon::new(IconName::Search).xsmall()))
            .child(body)
            .child(
                h_flex()
                    .gap_1()
                    .pt_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(Button::new("sw-new").ghost().xsmall().icon(IconName::Plus).label("New connection").on_click(act(ConnectionAction::New, &self.on_action)))
                    .child(Button::new("sw-manage").ghost().xsmall().label("Manage connections…").on_click(act(ConnectionAction::Manage, &self.on_action)))
                    .child(div().flex_1())
                    .child(Button::new("sw-import").ghost().xsmall().label("Import…").on_click(act(ConnectionAction::Import, &self.on_action)))
                    .child(Button::new("sw-export").ghost().xsmall().label("Export…").on_click(act(ConnectionAction::Export(None), &self.on_action))),
            )
    }
}

// ───────────────────────── manage

#[derive(Debug, Clone, PartialEq)]
enum Folder {
    All,
    Group(String),
    None,
}

pub struct ManageConnections {
    engine: Engine,
    on_action: OnAction,
    folder: Folder,
    filter: Entity<InputState>,
    /// Selected connection ids, in the order they were picked.
    selected: Vec<String>,
    new_folder: Option<Entity<InputState>>,
    renaming: Option<(String, Entity<InputState>)>,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl ManageConnections {
    pub fn open(engine: Engine, on_action: OnAction, window: &mut Window, cx: &mut App) {
        let view = cx.new(|cx| {
            let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter connections"));
            let subs = vec![cx.observe(&filter, |_, _, cx| cx.notify())];
            Self { engine, on_action, folder: Folder::All, filter, selected: Vec::new(), new_folder: None, renaming: None, error: None, _subs: subs }
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let v = view.clone();
            dialog
                .title("Manage connections")
                .w(px(900.))
                // Escape first leaves a folder name being typed.
                .on_cancel(move |_, _, cx| {
                    v.update(cx, |this, cx| {
                        let editing = this.new_folder.take().is_some() | this.renaming.take().is_some();
                        cx.notify();
                        !editing
                    })
                })
                .child(view.clone())
        });
    }

    fn rows(&self, cx: &App) -> Vec<ConnectionConfig> {
        let groups = self.engine.store().groups().unwrap_or_default();
        let needle = self.filter.read(cx).value().trim().to_lowercase();
        let env = environment_name(cx);
        self.engine
            .connections()
            .into_iter()
            .filter(|c| {
                let folder = c.group_id.as_ref().and_then(|g| groups.iter().find(|x| &x.id == g));
                let in_folder = match &self.folder {
                    Folder::All => true,
                    Folder::Group(id) => folder.is_some_and(|f| &f.id == id),
                    Folder::None => folder.is_none(),
                };
                in_folder && matches(c, folder.map(|f| f.name.as_str()), env(c).as_deref(), &needle)
            })
            .collect()
    }

    fn start_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Folder name"));
        input.update(cx, |s, cx| s.focus(window, cx));
        self._subs.push(cx.subscribe_in(&input, window, |this: &mut Self, input, e: &InputEvent, _, cx| {
            if matches!(e, InputEvent::PressEnter { .. }) {
                let name = input.read(cx).value().trim().to_string();
                this.save_folder(None, name, cx);
            }
        }));
        self.renaming = None;
        self.new_folder = Some(input);
        cx.notify();
    }

    fn start_rename(&mut self, group: ConnectionGroup, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(group.name.clone()));
        input.update(cx, |s, cx| s.focus(window, cx));
        let id = group.id.clone();
        self._subs.push(cx.subscribe_in(&input, window, move |this: &mut Self, input, e: &InputEvent, _, cx| {
            if matches!(e, InputEvent::PressEnter { .. }) {
                let name = input.read(cx).value().trim().to_string();
                this.save_folder(Some(id.clone()), name, cx);
            }
        }));
        self.new_folder = None;
        self.renaming = Some((group.id, input));
        cx.notify();
    }

    /// Creates (`id` None) or renames a folder; names are unique.
    fn save_folder(&mut self, id: Option<String>, name: String, cx: &mut Context<Self>) {
        if name.is_empty() {
            return;
        }
        let groups = self.engine.store().groups().unwrap_or_default();
        if groups.iter().any(|g| g.name.eq_ignore_ascii_case(&name) && Some(&g.id) != id.as_ref()) {
            self.error = Some(format!("A folder named “{name}” already exists."));
            cx.notify();
            return;
        }
        let group = ConnectionGroup { id: id.unwrap_or_else(|| format!("group-{}", uuid::Uuid::new_v4())), name };
        match self.engine.store().save_group(&group) {
            Ok(()) => {
                self.error = None;
                self.new_folder = None;
                self.renaming = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
        cx.notify();
    }

    fn delete_folder(&mut self, group: ConnectionGroup, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let on_action = self.on_action.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, group, on_action) = (this.clone(), group.clone(), on_action.clone());
            alert
                .title(format!("Delete folder “{}”?", group.name))
                .description("Its connections move to No folder.")
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("folder-del-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("folder-del-ok").danger().label("Delete").on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            this.update(cx, |this, cx| {
                                match this.engine.delete_group(&group.id) {
                                    Ok(()) => {
                                        if this.folder == Folder::Group(group.id.clone()) {
                                            this.folder = Folder::All;
                                        }
                                        this.error = None;
                                    }
                                    Err(e) => this.error = Some(format!("{e:#}")),
                                }
                                cx.notify();
                            })
                            .ok();
                            on_action(ConnectionAction::Changed, window, cx);
                        })),
                )
        });
    }

    fn move_selected(&mut self, target: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        for id in &self.selected {
            if let Err(e) = self.engine.move_connection(id, target.as_deref()) {
                self.error = Some(format!("{e:#}"));
                break;
            }
        }
        (self.on_action)(ConnectionAction::Changed, window, cx);
        cx.notify();
    }

    fn remove_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selected.clone();
        let this = cx.entity().downgrade();
        let on_action = self.on_action.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, ids, on_action) = (this.clone(), ids.clone(), on_action.clone());
            alert
                .title(format!("Remove {} connections?", ids.len()))
                .description("Their saved passwords and cached metadata are removed too. Your databases are not touched.")
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("conns-del-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("conns-del-ok").danger().label("Remove").on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            this.update(cx, |this, cx| {
                                for id in &ids {
                                    if let Err(e) = this.engine.delete_connection(id) {
                                        this.error = Some(format!("{e:#}"));
                                    }
                                }
                                this.selected.retain(|s| !ids.contains(s));
                                cx.notify();
                            })
                            .ok();
                            on_action(ConnectionAction::Changed, window, cx);
                        })),
                )
        });
    }

    fn render_folders(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let conns = self.engine.connections();
        let groups = self.engine.store().groups().unwrap_or_default();
        let loose = conns.iter().filter(|c| c.group_id.as_ref().is_none_or(|g| !groups.iter().any(|x| &x.id == g))).count();
        let entry = |id: SharedString, label: String, count: usize, folder: Folder, current: &Folder, cx: &mut Context<Self>| {
            let selected = &folder == current;
            h_flex()
                .id(id)
                .flex_1()
                .min_w_0()
                .gap_2()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .when(selected, |el| el.bg(theme.list_active))
                .hover(|s| s.bg(theme.list_hover))
                .child(div().flex_1().text_sm().truncate().child(label))
                .child(div().text_xs().text_color(theme.muted_foreground).child(count.to_string()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.folder = folder.clone();
                    cx.notify();
                }))
        };
        let mut col = v_flex().w(px(230.)).flex_shrink_0().gap_1().child(entry("f-all".into(), "All connections".into(), conns.len(), Folder::All, &self.folder, cx));
        for g in &groups {
            let count = conns.iter().filter(|c| c.group_id.as_deref() == Some(g.id.as_str())).count();
            let editing = self.renaming.as_ref().filter(|(id, _)| id == &g.id).map(|(_, i)| i.clone());
            let row = match editing {
                Some(input) => h_flex().gap_1().child(div().flex_1().child(Input::new(&input).small())).into_any_element(),
                None => {
                    let (rename, delete) = (g.clone(), g.clone());
                    h_flex()
                        .gap_1()
                        .child(entry(format!("f-{}", g.id).into(), g.name.clone(), count, Folder::Group(g.id.clone()), &self.folder, cx))
                        .child(
                            Button::new(SharedString::from(format!("f-ren-{}", g.id)))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(gpui_kit::assets::IconName::Pencil))
                                .tooltip(format!("Rename folder {}", g.name))
                                .on_click(cx.listener(move |this, _, window, cx| this.start_rename(rename.clone(), window, cx))),
                        )
                        .child(
                            Button::new(SharedString::from(format!("f-del-{}", g.id)))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Delete)
                                .tooltip(format!("Delete folder {}", g.name))
                                .on_click(cx.listener(move |this, _, window, cx| this.delete_folder(delete.clone(), window, cx))),
                        )
                        .into_any_element()
                }
            };
            col = col.child(row);
        }
        col = col.child(entry("f-none".into(), "No folder".into(), loose, Folder::None, &self.folder, cx));
        match &self.new_folder {
            Some(input) => col.child(Input::new(input).small()),
            None => col.child(
                Button::new("f-new")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .label("New folder")
                    .on_click(cx.listener(|this, _, window, cx| this.start_new_folder(window, cx))),
            ),
        }
    }
}

impl Render for ManageConnections {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let rows = self.rows(cx);
        let groups = self.engine.store().groups().unwrap_or_default();
        let usage = usage(&self.engine);
        let now = now_ms();
        let visible: Vec<String> = rows.iter().map(|c| c.id.clone()).collect();
        let all_selected = !visible.is_empty() && visible.iter().all(|id| self.selected.contains(id));
        let count = self.selected.len();
        let cell = |w: f32| div().w(px(w)).flex_shrink_0().truncate();
        let header = h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .border_b_1()
            .border_color(theme.border)
            .child(Checkbox::new("sel-all").checked(all_selected).tooltip("Select all").on_click(cx.listener(move |this, v: &bool, _, cx| {
                if *v {
                    for id in &visible {
                        if !this.selected.contains(id) {
                            this.selected.push(id.clone());
                        }
                    }
                } else {
                    this.selected.clear();
                }
                cx.notify();
            })))
            .child(div().flex_1().child("Name"))
            .child(cell(110.).child("Type"))
            .child(cell(170.).child("Host"))
            .child(cell(110.).child("Folder"))
            .child(cell(60.).child("Used"));
        let list = rows.iter().enumerate().map(|(i, c)| {
            let checked = self.selected.contains(&c.id);
            let id = c.id.clone();
            let folder = c.group_id.as_ref().and_then(|g| groups.iter().find(|x| &x.id == g)).map_or("—".to_string(), |g| g.name.clone());
            let age = format_age(usage.get(&c.id).copied(), now).map_or("—".to_string(), |a| if a == "now" { a } else { format!("{a} ago") });
            let edit = c.id.clone();
            let on_action = self.on_action.clone();
            h_flex()
                .id(("conn-row", i))
                .gap_2()
                .px_2()
                .py_1()
                .text_sm()
                .rounded_md()
                .hover(|s| s.bg(theme.list_hover))
                .child(Checkbox::new(("sel", i)).checked(checked).on_click(cx.listener(move |this, v: &bool, _, cx| {
                    if *v {
                        if !this.selected.contains(&id) {
                            this.selected.push(id.clone());
                        }
                    } else {
                        this.selected.retain(|s| s != &id);
                    }
                    cx.notify();
                })))
                .child(h_flex().flex_1().min_w_0().gap_2().child(crate::chrome::dialect_icon(c.dialect)).child(div().truncate().child(c.label.clone())))
                .child(cell(110.).text_color(theme.muted_foreground).child(c.dialect.label()))
                .child(cell(170.).text_color(theme.muted_foreground).child(c.endpoint.clone()))
                .child(cell(110.).text_color(theme.muted_foreground).child(folder))
                .child(cell(60.).text_color(theme.muted_foreground).child(age))
                // Double-click edits, as a row's name in the old dialog.
                .on_click(move |e, window, cx| {
                    if e.click_count() == 2 {
                        on_action(ConnectionAction::Edit(edit.clone()), window, cx);
                    }
                })
        }).collect::<Vec<_>>();
        let targets: Vec<(Option<String>, String)> = groups.iter().map(|g| (Some(g.id.clone()), g.name.clone())).chain([(None, "No folder".to_string())]).collect();
        let view = cx.entity().downgrade();
        let (export_ids, export_action) = (self.selected.clone(), self.on_action.clone());
        let new_action = self.on_action.clone();
        let import_action = self.on_action.clone();
        h_flex()
            .gap_4()
            .items_start()
            .child(self.render_folders(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.filter).small()))
                            .child(Button::new("m-new").outline().small().icon(IconName::Plus).label("New connection").on_click(move |_, window, cx| new_action(ConnectionAction::New, window, cx)))
                            .child(Button::new("m-import").outline().small().label("Import…").on_click(move |_, window, cx| import_action(ConnectionAction::Import, window, cx))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .h(px(28.))
                            .child(div().text_sm().text_color(theme.muted_foreground).child(if count == 0 { "Select connections to move, export or remove them.".to_string() } else { format!("{count} selected") }))
                            .child(div().flex_1())
                            .when(count > 0, |el| {
                                el.child(Button::new("m-move").outline().small().label("Move to…").icon(IconName::ChevronDown).dropdown_menu(move |mut menu, _, _| {
                                    for (target, name) in &targets {
                                        let (view, target) = (view.clone(), target.clone());
                                        menu = menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, window, cx| {
                                            view.update(cx, |this, cx| this.move_selected(target.clone(), window, cx)).ok();
                                        }));
                                    }
                                    menu
                                }))
                                .child(Button::new("m-export").outline().small().label("Export").on_click(move |_, window, cx| {
                                    export_action(ConnectionAction::Export(Some(export_ids.clone())), window, cx)
                                }))
                                .child(Button::new("m-remove").danger().small().label("Remove").on_click(cx.listener(|this, _, window, cx| this.remove_selected(window, cx))))
                            }),
                    )
                    .when_some(self.error.clone(), |el, e| el.child(div().text_sm().text_color(theme.danger).child(e)))
                    .child(
                        v_flex()
                            .border_1()
                            .border_color(theme.border)
                            .rounded_md()
                            .child(header)
                            .child(
                                div()
                                    .id("conn-rows")
                                    .h(px(380.))
                                    .overflow_y_scroll()
                                    .when(rows.is_empty(), |el| el.child(div().p_3().text_sm().text_color(theme.muted_foreground).child("No connections here.")))
                                    .children(list),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use omni_core::{ConnectionConfig, ConnectionGroup, Dialect};

    use super::{format_age, sections, Usage, ROOT};

    fn conn(id: &str, label: &str, dialect: Dialect, endpoint: &str, group: Option<&str>) -> ConnectionConfig {
        let mut c = ConnectionConfig::new(dialect);
        c.id = id.into();
        c.label = label.into();
        c.endpoint = endpoint.into();
        c.group_id = group.map(str::to_string);
        c
    }

    fn fixture() -> (Vec<ConnectionConfig>, Vec<ConnectionGroup>) {
        let conns = vec![
            conn("laudos", "Laudos HOMO", Dialect::MongoDb, "mongo-homo:27017", Some("homo")),
            conn("billing", "Billing HOMO", Dialect::SqlServer, "sqlhomo01:1433", Some("homo")),
            conn("orders", "Orders", Dialect::Postgres, "pg-prod:5432/orders", Some("prod")),
            conn("local", "Local MySQL", Dialect::MySql, "localhost:3306", None),
        ];
        let groups = vec![ConnectionGroup { id: "homo".into(), name: "HOMO".into() }, ConnectionGroup { id: "prod".into(), name: "PROD".into() }];
        (conns, groups)
    }

    fn env(c: &ConnectionConfig) -> Option<String> {
        (c.id == "orders").then(|| "Production".to_string())
    }

    #[test]
    fn lists_recent_first_then_folders_then_no_folder() {
        let (conns, groups) = fixture();
        let usage: Usage = [("orders".to_string(), 2_000), ("laudos".to_string(), 3_000)].into();
        let s = sections(&conns, &groups, &usage, &HashSet::new(), "", &env);
        let titles: Vec<&str> = s.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Recent", "HOMO", "PROD", "No folder"]);
        assert_eq!(s[0].items.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["laudos", "orders"]);
    }

    #[test]
    fn searches_name_host_type_folder_and_environment() {
        let (conns, groups) = fixture();
        let ids = |q: &str| -> Vec<String> {
            sections(&conns, &groups, &Usage::new(), &HashSet::new(), q, &env).into_iter().flat_map(|s| s.items.into_iter().map(|c| c.id)).collect()
        };
        assert_eq!(ids("sqlhomo"), ["billing"]);
        assert_eq!(ids("production"), ["orders"]);
        assert_eq!(ids("homo"), ["laudos", "billing"]);
        assert_eq!(ids("PostgreSQL"), ["orders"]);
        assert!(ids("nothing like this").is_empty());
    }

    #[test]
    fn collapsed_folders_stay_shut_until_a_search() {
        let (conns, groups) = fixture();
        let shut: HashSet<String> = ["prod".to_string(), ROOT.to_string()].into();
        let s = sections(&conns, &groups, &Usage::new(), &shut, "", &env);
        assert_eq!(s.iter().map(|s| s.collapsed).collect::<Vec<_>>(), [false, true, true]);
        let found = sections(&conns, &groups, &Usage::new(), &shut, "orders", &env);
        assert!(found.iter().all(|s| !s.collapsed));
    }

    #[test]
    fn ages_are_compact() {
        let now = 100 * 24 * 3_600_000;
        assert_eq!(format_age(Some(now - 2 * 3_600_000), now).as_deref(), Some("2h"));
        assert_eq!(format_age(Some(now - 30_000), now).as_deref(), Some("now"));
        assert_eq!(format_age(Some(now - 20 * 24 * 3_600_000), now).as_deref(), Some("2w"));
        assert_eq!(format_age(Some(now + 1), now), None);
    }
}
