//! The connection switcher, as in the old app: the title bar's connection
//! button opens a panel with a search, the connections by folder (logo,
//! name, environment, engine, a `…` menu each) and New / Import / Export
//! below, and Manage connections. Recent ones come first. ↑↓ move, Enter switches, Escape closes; Ctrl+Alt+O opens it.

use crate::i18n::{t, tr};
use std::collections::{BTreeSet, HashSet};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::{ConnectionConfig, Dialect};
use omni_engine::Engine;

pub enum SwitcherEvent {
    /// The tab takes this connection.
    Choose(String),
    New,
    Edit(String),
    Delete(String),
    Import,
    Export,
    /// Manage connections: folders and moving several at once.
    Manage,
    /// Connections or folders changed (duplicate, move).
    Changed,
    Close,
}

impl EventEmitter<SwitcherEvent> for ConnectionSwitcher {}

/// A connection being dragged onto a folder; also draws itself under the
/// pointer while dragged.
#[derive(Clone)]
struct DraggedConnection {
    id: String,
    label: String,
    config: Rc<ConnectionConfig>,
}

impl Render for DraggedConnection {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(crate::chrome::amber())
            .bg(theme.popover)
            .text_sm()
            .child(crate::chrome::connection_logo(&self.config, px(14.)))
            .child(self.label.clone())
    }
}

pub struct ConnectionSwitcher {
    engine: Engine,
    search: Entity<InputState>,
    /// The tab's connection and whether it is connected.
    active: Option<String>,
    /// Row under the keyboard, among the shown connections.
    highlighted: usize,
    /// Folders closed by the user (`connections::ROOT` is "No folder").
    collapsed: BTreeSet<String>,
    _subs: Vec<Subscription>,
}

/// Moves a connection to a folder in the store and in the engine's list
/// (the engine keeps its own copy; the session stays connected).
fn move_connection(engine: &Engine, id: &str, group: Option<String>) -> anyhow::Result<()> {
    let Some(mut c) = engine.connection(id) else { return Ok(()) };
    c.group_id = group;
    engine.save_connection(c, None)
}

/// One folder of the list and its shown connections.
struct Section {
    key: String,
    title: String,
    folder: bool,
    collapsed: bool,
    items: Vec<ConnectionConfig>,
}

impl ConnectionSwitcher {
    pub fn new(engine: Engine, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search connections, folders, hosts…")));
        let sub = cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| match event {
            InputEvent::Change => {
                this.highlighted = 0;
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                if let Some(c) = this.options(cx).get(this.highlighted) {
                    cx.emit(SwitcherEvent::Choose(c.id.clone()));
                }
            }
            _ => {}
        });
        let collapsed = crate::connections::collapsed(&engine).into_iter().collect();
        Self { engine, search, active: None, highlighted: 0, collapsed, _subs: vec![sub] }
    }

    /// What the popover focuses when it opens, also by its shortcut.
    pub fn search_focus(&self, cx: &App) -> FocusHandle {
        self.search.focus_handle(cx)
    }

    /// Called when the panel opens: clears the search and focuses it.
    pub fn reset(&mut self, active: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        self.highlighted = 0;
        self.search.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// Recent first, then each folder and "No folder" (see `connections::sections`).
    fn sections(&self, cx: &App) -> Vec<Section> {
        let groups = self.engine.store().groups().unwrap_or_default();
        let conns = self.engine.connections();
        let usage = crate::connections::usage(&self.engine);
        let collapsed: HashSet<String> = self.collapsed.iter().cloned().collect();
        let env = crate::connections::environment_name(cx);
        crate::connections::sections(&conns, &groups, &usage, &collapsed, &self.search.read(cx).value(), &env)
            .into_iter()
            .map(|s| Section {
                folder: s.folder.is_some(),
                // Recent and the folderless list are headings, as the old app.
                title: if s.folder.is_some() { s.title } else { s.title.to_uppercase() },
                key: s.folder.unwrap_or_default(),
                collapsed: s.collapsed,
                items: s.items,
            })
            .collect()
    }

    /// Opens or closes a folder; the choice is kept between sessions.
    fn toggle_folder(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&key) {
            self.collapsed.insert(key);
        }
        if let Err(e) = self.engine.store().set_setting(crate::connections::COLLAPSED, &self.collapsed) {
            tracing::warn!("saving collapsed folders: {e:#}");
        }
        cx.notify();
    }

    /// The connections the keyboard moves through, in shown order.
    fn options(&self, cx: &App) -> Vec<ConnectionConfig> {
        self.sections(cx).into_iter().filter(|s| !s.collapsed).flat_map(|s| s.items).collect()
    }

    fn move_highlight(&mut self, step: isize, cx: &mut Context<Self>) {
        let n = self.options(cx).len() as isize;
        if n > 0 {
            self.highlighted = ((self.highlighted as isize + step).rem_euclid(n)) as usize;
            cx.notify();
        }
    }

    /// A copy of the connection (and its stored password) next to it.
    fn duplicate(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(c) = self.engine.connection(id) else { return };
        let password = omni_engine::omni_store::secrets::get(&c).ok().flatten();
        let mut copy = ConnectionConfig::new(c.dialect);
        copy.label = tr!("{name} (copy)", name = c.label);
        copy.endpoint = c.endpoint.clone();
        copy.user = c.user.clone();
        copy.options = c.options.clone();
        copy.schemas = c.schemas.clone();
        copy.group_id = c.group_id.clone();
        if let Err(e) = self.engine.save_connection(copy, password) {
            tracing::warn!("duplicate connection: {e:#}");
        }
        cx.emit(SwitcherEvent::Changed);
        cx.notify();
    }

    fn move_to(&mut self, id: &str, group: Option<String>, cx: &mut Context<Self>) {
        if let Err(e) = move_connection(&self.engine, id, group) {
            tracing::warn!("move connection: {e:#}");
        }
        cx.emit(SwitcherEvent::Changed);
        cx.notify();
    }

    /// Asks a folder name in a small dialog; `done` gets the trimmed name.
    fn prompt_folder(title: &'static str, initial: String, window: &mut Window, cx: &mut App, done: impl Fn(String, &mut App) + 'static) {
        use gpui_kit::component::WindowExt as _;
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("Folder name")).default_value(initial));
        // After the panel closes (which gives the focus back to the editor).
        let focus = input.clone();
        window.defer(cx, move |window, cx| focus.update(cx, |s, cx| s.focus(window, cx)));
        let done = std::rc::Rc::new(done);
        let field = input.clone();
        let save = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
            let name = field.read(cx).value().trim().to_string();
            if !name.is_empty() {
                done(name, cx);
                window.close_dialog(cx);
            }
        });
        // Enter in the field saves.
        let on_enter = save.clone();
        window
            .subscribe(&input, cx, move |_, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    on_enter(window, cx);
                }
            })
            .detach();
        window.open_dialog(cx, move |dialog, _, _| {
            // Enter saves through the input.
            let dialog = dialog.centered().on_ok(crate::chrome::enter_keeps_open);
            let save = save.clone();
            dialog
                .title(title)
                .w(px(360.))
                .child(Input::new(&input))
                .footer(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .gap_2()
                        .child(Button::new("folder-cancel").ghost().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("folder-save").primary().label(t("Save")).on_click(move |_, window, cx| save(window, cx))),
                )
        });
    }

    /// New empty folder (the panel's footer button).
    fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SwitcherEvent::Close);
        let (engine, view) = (self.engine.clone(), cx.entity().downgrade());
        Self::prompt_folder(t("New folder"), String::new(), window, cx, move |name, cx| {
            let group = omni_core::ConnectionGroup { id: format!("group-{}", uuid::Uuid::new_v4()), name };
            if let Err(e) = engine.store().save_group(&group) {
                tracing::warn!("new folder: {e:#}");
            }
            view.update(cx, |_, cx| cx.emit(SwitcherEvent::Changed)).ok();
        });
    }

    /// New folder, with the connection moved into it.
    fn new_folder_with(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SwitcherEvent::Close);
        let (engine, view) = (self.engine.clone(), cx.entity().downgrade());
        Self::prompt_folder(t("New folder"), String::new(), window, cx, move |name, cx| {
            let group = omni_core::ConnectionGroup { id: format!("group-{}", uuid::Uuid::new_v4()), name };
            if engine.store().save_group(&group).is_ok() {
                let _ = move_connection(&engine, &conn, Some(group.id.clone()));
            }
            view.update(cx, |_, cx| cx.emit(SwitcherEvent::Changed)).ok();
        });
    }

    fn rename_folder(&mut self, id: String, name: String, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SwitcherEvent::Close);
        let (engine, view) = (self.engine.clone(), cx.entity().downgrade());
        Self::prompt_folder(t("Rename folder"), name, window, cx, move |name, cx| {
            let _ = engine.store().save_group(&omni_core::ConnectionGroup { id: id.clone(), name });
            view.update(cx, |_, cx| cx.emit(SwitcherEvent::Changed)).ok();
        });
    }

    /// Deletes the folder; its connections move to "No folder".
    fn delete_folder(&mut self, id: &str, cx: &mut Context<Self>) {
        for c in self.engine.connections().iter().filter(|c| c.group_id.as_deref() == Some(id)) {
            let _ = move_connection(&self.engine, &c.id, None);
        }
        if let Err(e) = self.engine.store().delete_group(id) {
            tracing::warn!("delete folder: {e:#}");
        }
        self.collapsed.remove(id);
        cx.emit(SwitcherEvent::Changed);
        cx.notify();
    }

    fn render_row(&self, c: &ConnectionConfig, index: usize, nested: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let amber = crate::chrome::amber();
        let is_active = self.active.as_deref() == Some(c.id.as_str());
        let highlighted = index == self.highlighted;
        let online = is_active && self.engine.is_connected(&c.id);
        let env = crate::environments::Environments::of(cx, c).cloned();
        let id = c.id.clone();
        let view = cx.entity().downgrade();
        let groups = self.engine.store().groups().unwrap_or_default();
        // A copy would open the same datasets; the last one stays.
        let (copies, removes) = (c.dialect != Dialect::DuckDb, !self.engine.is_local_analysis(&c.id));
        let current_group = c.group_id.clone();
        let actions = Button::new(("conn-actions", index)).ghost().xsmall().icon(Icon::new(IconName::Ellipsis)).dropdown_menu(move |menu, window, cx| {
            let (v1, v2, v3, v4) = (view.clone(), view.clone(), view.clone(), view.clone());
            let (i1, i2, i3, i4) = (id.clone(), id.clone(), id.clone(), id.clone());
            let groups = groups.clone();
            let current_group = current_group.clone();
            menu.item(PopupMenuItem::new(t("Edit connection")).on_click(move |_, _, cx| {
                v1.update(cx, |_, cx| cx.emit(SwitcherEvent::Edit(i1.clone()))).ok();
            }))
            .when(copies, |menu| {
                menu.item(PopupMenuItem::new(t("Duplicate connection")).on_click(move |_, _, cx| {
                    v2.update(cx, |this, cx| this.duplicate(&i2, cx)).ok();
                }))
            })
            .submenu(t("Move to folder"), window, cx, move |mut sub, _, _| {
                for g in &groups {
                    let (v, i, gid) = (v3.clone(), i3.clone(), g.id.clone());
                    sub = sub.item(PopupMenuItem::new(g.name.clone()).checked(current_group.as_deref() == Some(g.id.as_str())).on_click(move |_, _, cx| {
                        v.update(cx, |this, cx| this.move_to(&i, Some(gid.clone()), cx)).ok();
                    }));
                }
                let (v, i) = (v3.clone(), i3.clone());
                let loose = current_group.as_ref().is_none_or(|g| !groups.iter().any(|x| &x.id == g));
                let (vn, iname) = (v3.clone(), i3.clone());
                sub.item(PopupMenuItem::new(t("No folder")).checked(loose).on_click(move |_, _, cx| {
                    v.update(cx, |this, cx| this.move_to(&i, None, cx)).ok();
                }))
                .separator()
                .item(PopupMenuItem::new(t("New folder…")).on_click(move |_, window, cx| {
                    vn.update(cx, |this, cx| this.new_folder_with(iname.clone(), window, cx)).ok();
                }))
            })
            .when(removes, |menu| {
                menu.separator().item(PopupMenuItem::new(t("Remove…")).danger().on_click(move |_, _, cx| {
                    v4.update(cx, |_, cx| cx.emit(SwitcherEvent::Delete(i4.clone()))).ok();
                }))
            })
        });
        let choose = c.id.clone();
        h_flex()
            // Recent repeats a connection shown in its folder.
            .id(SharedString::from(format!("conn-row-{index}-{}", c.id)))
            .h(px(30.))
            .pl(if nested { px(22.) } else { px(8.) })
            .pr_1()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(if is_active { amber.opacity(0.7) } else { gpui_kit::transparent_black() })
            .when(highlighted, |el| el.bg(theme.list_hover))
            .cursor_pointer()
            .text_sm()
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.highlighted != index {
                    this.highlighted = index;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(SwitcherEvent::Choose(choose.clone()))))
            .on_drag(DraggedConnection { id: c.id.clone(), label: c.label.clone(), config: Rc::new(c.clone()) }, |d, _, _, cx| cx.new(|_| d.clone()))
            .child(crate::chrome::connection_logo(c, px(14.)))
            .child(div().min_w_0().truncate().when(is_active, |el| el.font_weight(FontWeight::SEMIBOLD)).child(c.label.clone()))
            .children(env.map(|e| crate::environments::badge(&e)))
            .child(div().flex_1())
            .child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(c.type_label()))
            .when(online, |el| el.child(div().size(px(7.)).rounded_full().bg(theme.success)))
            .child(div().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(actions))
    }
}

impl Render for ConnectionSwitcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let sections = self.sections(cx);
        let total = self.engine.connections().len();
        let shown: usize = sections.iter().filter(|s| !s.collapsed).map(|s| s.items.len()).sum();
        if self.highlighted >= shown.max(1) {
            self.highlighted = shown.saturating_sub(1);
        }
        let mut index = 0;
        let mut list: Vec<AnyElement> = Vec::new();
        for s in sections {
            if s.folder {
                let key = s.key.clone();
                // A real folder (not "No folder") can be renamed or deleted.
                let folder_menu = (s.key != crate::connections::ROOT).then(|| {
                    let (view, id, name) = (cx.entity().downgrade(), s.key.clone(), s.title.clone());
                    div().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(
                        Button::new(SharedString::from(format!("folder-actions-{}", s.key))).ghost().xsmall().icon(Icon::new(IconName::Ellipsis)).dropdown_menu(
                            move |menu, _, _| {
                                let (v1, v2, i1, i2, n) = (view.clone(), view.clone(), id.clone(), id.clone(), name.clone());
                                menu.item(PopupMenuItem::new(t("Rename folder…")).on_click(move |_, window, cx| {
                                    v1.update(cx, |this, cx| this.rename_folder(i1.clone(), n.clone(), window, cx)).ok();
                                }))
                                .item(PopupMenuItem::new(t("Delete folder")).danger().on_click(move |_, _, cx| {
                                    v2.update(cx, |this, cx| this.delete_folder(&i2, cx)).ok();
                                }))
                            },
                        ),
                    )
                });
                list.push(
                    h_flex()
                        .id(SharedString::from(format!("conn-folder-{}", s.key)))
                        .h(px(26.))
                        .px_2()
                        .gap_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|st| st.bg(theme.list_hover))
                        .text_sm()
                        .child(Icon::new(if s.collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).xsmall().text_color(theme.muted_foreground))
                        .child(Icon::new(IconName::Folder).small().text_color(theme.muted_foreground))
                        .child(div().flex_1().truncate().child(s.title.clone()))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(s.items.len().to_string()))
                        .children(folder_menu)
                        // Drop a connection here to move it into this folder.
                        .drag_over::<DraggedConnection>(|st, _, _, _| st.bg(crate::chrome::amber().opacity(0.18)).border_1().border_color(crate::chrome::amber()))
                        .on_drop(cx.listener({
                            let target = (s.key != crate::connections::ROOT).then(|| s.key.clone());
                            move |this, d: &DraggedConnection, _, cx| this.move_to(&d.id, target.clone(), cx)
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_folder(key.clone(), cx)))
                        .into_any_element(),
                );
            } else {
                list.push(div().px_2().pt_1().pb_0p5().text_xs().font_weight(FontWeight::BOLD).text_color(theme.muted_foreground).child(s.title.clone()).into_any_element());
            }
            if s.collapsed {
                continue;
            }
            for c in &s.items {
                list.push(self.render_row(c, index, s.folder, cx).into_any_element());
                index += 1;
            }
        }
        let empty = if total == 0 {
            Some(
                v_flex()
                    .p_3()
                    .gap_1()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("No connections configured")))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(t("Connect a database to start exploring."))),
            )
        } else if shown == 0 && list.iter().len() == 0 {
            Some(v_flex().p_3().child(div().text_sm().text_color(theme.muted_foreground).child(t("No connections match."))))
        } else {
            None
        };
        v_flex()
            .key_context("ConnectionSwitcher")
            .w(px(440.))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| match ev.keystroke.key.as_str() {
                "down" => {
                    this.move_highlight(1, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    this.move_highlight(-1, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    cx.emit(SwitcherEvent::Close);
                    cx.stop_propagation();
                }
                _ => {}
            }))
            .child(
                h_flex()
                    .gap_2()
                    .pb_2()
                    .child(div().flex_1().child(Input::new(&self.search).small().prefix(Icon::new(IconName::Search).small().text_color(theme.muted_foreground))))
                    .child(div().px_1p5().py_0p5().rounded_sm().border_1().border_color(theme.border).text_xs().text_color(theme.muted_foreground).child(t("Ctrl+Alt+O"))),
            )
            .child(div().h(px(1.)).bg(theme.border))
            .child(div().id("conn-switcher-list").max_h(px(360.)).overflow_y_scroll().py_1().child(v_flex().gap_0p5().children(list).children(empty)))
            .child(div().h(px(1.)).bg(theme.border))
            .child(
                h_flex()
                    .pt_2()
                    .gap_2()
                    // Amber, as the old app's primary button (and the Run button).
                    .child(
                        h_flex()
                            .id("switcher-new")
                            .h(px(26.))
                            .px_2p5()
                            .gap_1p5()
                            .rounded_md()
                            .bg(crate::chrome::amber())
                            .hover(|s| s.bg(rgb(0xffc94d)))
                            .text_color(black())
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .child(Icon::new(IconName::Plus).xsmall())
                            .child(t("New connection"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SwitcherEvent::New))),
                    )
                    .child(
                        Button::new("switcher-folder")
                            .outline()
                            .small()
                            .icon(Icon::new(IconName::FolderOpen))
                            .label(t("New folder"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_folder(window, cx))),
                    )
                    .child(div().flex_1())
                    // The rest in a menu: six buttons did not fit the popup.
                    .child({
                        let view = cx.entity().downgrade();
                        Button::new("switcher-more").ghost().small().icon(Icon::new(IconName::Ellipsis)).tooltip(t("More actions")).dropdown_menu(move |menu, _, _| {
                            let (v1, v2, v3) = (view.clone(), view.clone(), view.clone());
                            menu.item(PopupMenuItem::new(t("Manage…")).on_click(move |_, _, cx| {
                                v1.update(cx, |_, cx| cx.emit(SwitcherEvent::Manage)).ok();
                            }))
                            .item(PopupMenuItem::new(t("Import…")).on_click(move |_, _, cx| {
                                v2.update(cx, |_, cx| cx.emit(SwitcherEvent::Import)).ok();
                            }))
                            .item(PopupMenuItem::new(t("Export…")).on_click(move |_, _, cx| {
                                v3.update(cx, |_, cx| cx.emit(SwitcherEvent::Export)).ok();
                            }))
                        })
                    }),
            )
            .child(div().pt_1p5().text_xs().text_color(theme.muted_foreground).child(t("↑↓ move · Enter switch · Esc close")))
    }
}
