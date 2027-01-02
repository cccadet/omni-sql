//! Connections as the old app listed them: the switcher's sections
//! (recent ones first, folders that collapse and stay so, search by name,
//! host, type, folder or environment) and Manage connections (folders, and
//! moving or removing several connections at once).

use crate::i18n::{t, tr};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::{ConnectionConfig, ConnectionGroup};
use omni_engine::Engine;

const LAST_USED: &str = "connectionLastUsed";
pub(crate) const COLLAPSED: &str = "collapsedConnectionFolders";
/// The collapsed-state id of "No folder".
pub(crate) const ROOT: &str = "__root__";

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

pub(crate) fn collapsed(engine: &Engine) -> HashSet<String> {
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
        || [c.label.as_str(), c.endpoint.as_str(), c.type_label(), folder.unwrap_or(""), environment.unwrap_or("")]
            .iter()
            .any(|v| v.to_lowercase().contains(needle))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Section {
    pub title: String,
    /// The id that collapses it (a folder id or [`ROOT`]); None for Recent.
    pub folder: Option<String>,
    pub collapsed: bool,
    pub items: Vec<ConnectionConfig>,
}

/// Recent (without a search, when there are more connections than recent
/// ones), each folder, then the connections in no folder.
pub(crate) fn sections(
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
            out.push(Section { title: t("Recent").into(), folder: None, collapsed: false, items: recent });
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
        let title = if groups.is_empty() { t("Connections") } else { t("No folder") };
        let shut = needle.is_empty() && !groups.is_empty() && collapsed.contains(ROOT);
        out.push(Section { title: title.into(), folder: (!groups.is_empty()).then(|| ROOT.to_string()), collapsed: shut, items: loose });
    }
    out
}

/// What the switcher and Manage connections ask the window to do.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionAction {
    Edit(String),
    New,
    Manage,
    Import,
    Export(Option<Vec<String>>),
    /// Connections or folders changed here: lists must be rebuilt.
    Changed,
}

pub type OnAction = Rc<dyn Fn(ConnectionAction, &mut Window, &mut App)>;

pub(crate) fn environment_name(cx: &App) -> impl Fn(&ConnectionConfig) -> Option<String> + '_ {
    move |c| crate::environments::Environments::of(cx, c).map(|e| e.name().to_string())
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
            let filter = cx.new(|cx| InputState::new(window, cx).placeholder(t("Filter connections")));
            let subs = vec![cx.observe(&filter, |_, _, cx| cx.notify())];
            Self { engine, on_action, folder: Folder::All, filter, selected: Vec::new(), new_folder: None, renaming: None, error: None, _subs: subs }
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let dialog = dialog.centered();
            let v = view.clone();
            dialog
                .title(t("Manage connections"))
                .w(px(900.))
                // Enter saves the folder name being typed, through its input.
                .on_ok(crate::chrome::enter_keeps_open)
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
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("Folder name")));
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
            self.error = Some(tr!("A folder named “{name}” already exists.", name = name));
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
            let alert = alert.centered();
            let (this, group, on_action) = (this.clone(), group.clone(), on_action.clone());
            alert
                .title(tr!("Delete folder “{name}”?", name = group.name))
                .description(t("Its connections move to No folder."))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("folder-del-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("folder-del-ok").danger().label(t("Delete")).on_click(move |_, window, cx| {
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
        let ids: Vec<String> = self.selected.iter().filter(|id| !self.engine.is_local_analysis(id)).cloned().collect();
        if ids.is_empty() {
            self.error = Some(t("Local analysis is part of the app and cannot be removed.").into());
            cx.notify();
            return;
        }
        let this = cx.entity().downgrade();
        let on_action = self.on_action.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let alert = alert.centered();
            let (this, ids, on_action) = (this.clone(), ids.clone(), on_action.clone());
            alert
                .title(tr!("Remove {count} connections?", count = ids.len()))
                .description(t("Their saved passwords and cached metadata are removed too. Your databases are not touched."))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("conns-del-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("conns-del-ok").danger().label(t("Remove")).on_click(move |_, window, cx| {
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
        let mut col = v_flex().w(px(230.)).flex_shrink_0().gap_1().child(entry("f-all".into(), t("All connections").into(), conns.len(), Folder::All, &self.folder, cx));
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
                                .tooltip(tr!("Rename folder {name}", name = g.name))
                                .on_click(cx.listener(move |this, _, window, cx| this.start_rename(rename.clone(), window, cx))),
                        )
                        .child(
                            Button::new(SharedString::from(format!("f-del-{}", g.id)))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Delete)
                                .tooltip(tr!("Delete folder {name}", name = g.name))
                                .on_click(cx.listener(move |this, _, window, cx| this.delete_folder(delete.clone(), window, cx))),
                        )
                        .into_any_element()
                }
            };
            col = col.child(row);
        }
        col = col.child(entry("f-none".into(), t("No folder").into(), loose, Folder::None, &self.folder, cx));
        match &self.new_folder {
            Some(input) => col.child(Input::new(input).small()),
            None => col.child(
                Button::new("f-new")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .label(t("New folder"))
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
            .child(Checkbox::new("sel-all").checked(all_selected).tooltip(t("Select all")).on_click(cx.listener(move |this, v: &bool, _, cx| {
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
            .child(div().flex_1().child(t("Name")))
            .child(cell(110.).child(t("Type")))
            .child(cell(170.).child(t("Host")))
            .child(cell(110.).child(t("Folder")))
            .child(cell(60.).child(t("Used")));
        let list = rows.iter().enumerate().map(|(i, c)| {
            let checked = self.selected.contains(&c.id);
            let id = c.id.clone();
            let folder = c.group_id.as_ref().and_then(|g| groups.iter().find(|x| &x.id == g)).map_or("—".to_string(), |g| g.name.clone());
            let age = format_age(usage.get(&c.id).copied(), now).map_or("—".to_string(), |a| if a == "now" { t("now").to_string() } else { tr!("{age} ago", age = a) });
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
                .child(cell(110.).text_color(theme.muted_foreground).child(c.type_label()))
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
        let targets: Vec<(Option<String>, String)> = groups.iter().map(|g| (Some(g.id.clone()), g.name.clone())).chain([(None, t("No folder").to_string())]).collect();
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
                            .child(Button::new("m-new").outline().small().icon(IconName::Plus).label(t("New connection")).on_click(move |_, window, cx| new_action(ConnectionAction::New, window, cx)))
                            .child(Button::new("m-import").outline().small().label(t("Import…")).on_click(move |_, window, cx| import_action(ConnectionAction::Import, window, cx))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .h(px(28.))
                            .child(div().text_sm().text_color(theme.muted_foreground).child(if count == 0 { t("Select connections to move, export or remove them.").to_string() } else { tr!("{count} selected", count = count) }))
                            .child(div().flex_1())
                            .when(count > 0, |el| {
                                el.child(Button::new("m-move").outline().small().label(t("Move to…")).icon(IconName::ChevronDown).dropdown_menu(move |mut menu, _, _| {
                                    for (target, name) in &targets {
                                        let (view, target) = (view.clone(), target.clone());
                                        menu = menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, window, cx| {
                                            view.update(cx, |this, cx| this.move_selected(target.clone(), window, cx)).ok();
                                        }));
                                    }
                                    menu
                                }))
                                .child(Button::new("m-export").outline().small().label(t("Export")).on_click(move |_, window, cx| {
                                    export_action(ConnectionAction::Export(Some(export_ids.clone())), window, cx)
                                }))
                                .child(Button::new("m-remove").danger().small().label(t("Remove")).on_click(cx.listener(|this, _, window, cx| this.remove_selected(window, cx))))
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
                                    .when(rows.is_empty(), |el| el.child(div().p_3().text_sm().text_color(theme.muted_foreground).child(t("No connections here."))))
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
