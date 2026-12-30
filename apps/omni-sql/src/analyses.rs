//! Analyses in the window: the tab of one (its question and saved queries
//! above, its datasets in the results' place) and the dialogs that create
//! an analysis and add queries and datasets to it.

use crate::i18n::{t, tr};
use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_engine::omni_analysis::{DatasetCoverage, DatasetRef};
use omni_engine::omni_store::analyses::{Analysis, AnalysisQuery, NewQuery};
use omni_engine::Engine;

/// Called with the analysis that was created or changed.
pub type OnSaved = Rc<dyn Fn(i64, &mut Window, &mut App)>;

type Action = Rc<dyn Fn(&mut Window, &mut App)>;

/// Lines of a saved query shown before "Show all".
const PREVIEW_LINES: usize = 6;

// ───────── dialogs

/// Creates an analysis, or edits the title and notes of one.
pub fn edit(engine: Engine, analysis: Option<Analysis>, on_saved: OnSaved, window: &mut Window, cx: &mut App) {
    let (id, title, notes) = analysis.map_or((None, String::new(), String::new()), |a| (Some(a.id), a.title, a.notes));
    let title = cx.new(|cx| InputState::new(window, cx).placeholder(t("Sales 2026")).default_value(title));
    let notes = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 8).placeholder(t("What question does it answer?")).default_value(notes));
    let focus = title.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let (engine, on_saved, title, notes) = (engine.clone(), on_saved.clone(), title.clone(), notes.clone());
        let (title_input, notes_input) = (title.clone(), notes.clone());
        let save = Rc::new(move |window: &mut Window, cx: &mut App| {
            let (title, notes) = (title.read(cx).value().to_string(), notes.read(cx).value().to_string());
            if title.trim().is_empty() {
                return;
            }
            match save_analysis(&engine, id, &title, &notes) {
                Ok(id) => {
                    window.close_dialog(cx);
                    on_saved(id, window, cx);
                }
                Err(e) => window.push_notification(e, cx),
            }
        });
        let entered = save.clone();
        dialog
            .centered()
            .title(if id.is_some() { t("Edit analysis") } else { t("New analysis") })
            .w(px(520.))
            .on_ok(move |_, window, cx| {
                entered(window, cx);
                false
            })
            .child(
                v_flex()
                    .gap_2()
                    .text_sm()
                    .child(t("Name"))
                    .child(Input::new(&title_input))
                    .child(t("Notes"))
                    .child(Textarea::new(&notes_input)),
            )
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("analysis-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("analysis-save").primary().label(t("Save")).on_click(move |_, window, cx| save(window, cx))),
            )
    });
    // After the dialog has taken focus for itself.
    window.defer(cx, move |window, cx| focus.update(cx, |s, cx| s.focus(window, cx)));
}

fn save_analysis(engine: &Engine, id: Option<i64>, title: &str, notes: &str) -> Result<i64, String> {
    let store = engine.store();
    if store.analysis_titled(title).ok().flatten().is_some_and(|a| Some(a.id) != id) {
        return Err(t("There is already an analysis with this name.").into());
    }
    match id {
        Some(id) => store.update_analysis(id, title, notes).map(|()| id),
        None => store.create_analysis(title, notes),
    }
    .map_err(|e| format!("{e:#}"))
}

/// What goes into an analysis.
pub enum Item {
    Query { title: String, sql: String, conn: Option<String> },
    Dataset { id: String, relation: String },
}

/// Asks which analysis (an existing one or a new one) an item goes into.
struct AddTo {
    engine: Engine,
    item: Item,
    analyses: Vec<(i64, String)>,
    /// `None`: a new one, named in `new`.
    chosen: Option<i64>,
    new: Entity<InputState>,
    title: Entity<InputState>,
    notes: Entity<TextareaState>,
    on_saved: OnSaved,
}

/// `preferred` starts chosen, when it still exists.
pub fn add_to(engine: Engine, item: Item, preferred: Option<i64>, on_saved: OnSaved, window: &mut Window, cx: &mut App) {
    let analyses: Vec<(i64, String)> = engine.store().analyses().unwrap_or_default().into_iter().map(|a| (a.id, a.title)).collect();
    let chosen = preferred.filter(|id| analyses.iter().any(|(a, _)| a == id)).or(analyses.first().map(|(id, _)| *id));
    let suggested = match &item {
        Item::Query { title, .. } => title.clone(),
        Item::Dataset { .. } => String::new(),
    };
    let dialog_title = match &item {
        Item::Query { .. } => t("Save query to an analysis"),
        Item::Dataset { .. } => t("Add dataset to an analysis"),
    };
    let view = cx.new(|cx| AddTo {
        engine,
        item,
        analyses,
        chosen,
        new: cx.new(|cx| InputState::new(window, cx).placeholder(t("Name of the new analysis"))),
        title: cx.new(|cx| InputState::new(window, cx).default_value(suggested)),
        notes: cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 6).placeholder(t("What it shows, assumptions…"))),
        on_saved,
    });
    window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(dialog_title).w(px(520.)).child(view.clone()));
}

impl AddTo {
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let new = self.new.read(cx).value().trim().to_string();
        let title = self.title.read(cx).value().trim().to_string();
        if (self.chosen.is_none() && new.is_empty()) || (matches!(self.item, Item::Query { .. }) && title.is_empty()) {
            window.push_notification(t("Fill in the name."), cx);
            return;
        }
        let analysis = match self.chosen {
            Some(id) => Ok(id),
            None => save_analysis(&self.engine, None, &new, ""),
        };
        let saved = analysis.and_then(|id| {
            // Kept if the next step fails, so trying again does not create it twice.
            self.chosen = Some(id);
            let store = self.engine.store();
            match &self.item {
                Item::Query { sql, conn, .. } => store
                    .save_analysis_query(id, &NewQuery { title, notes: self.notes.read(cx).value().to_string(), sql: sql.clone(), connection_id: conn.clone(), by_agent: false })
                    .map(|_| ()),
                Item::Dataset { id: dataset, .. } => store.link_dataset(id, dataset),
            }
            .map(|()| id)
            .map_err(|e| format!("{e:#}"))
        });
        match saved {
            Ok(id) => {
                window.close_dialog(cx);
                let name = self.engine.store().analysis(id).ok().flatten().map(|a| a.title).unwrap_or_default();
                window.push_notification(tr!("Saved in {analysis}", analysis = name), cx);
                (self.on_saved)(id, window, cx);
            }
            Err(e) => window.push_notification(e, cx),
        }
    }
}

impl Render for AddTo {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let (chosen, analyses) = (self.chosen, self.analyses.clone());
        let label = chosen.and_then(|id| analyses.iter().find(|(a, _)| *a == id)).map_or_else(|| t("New analysis").to_string(), |(_, title)| title.clone());
        let is_query = matches!(self.item, Item::Query { .. });
        v_flex()
            .gap_2()
            .text_sm()
            .when_some(if let Item::Dataset { relation, .. } = &self.item { Some(relation.clone()) } else { None }, |el, relation| {
                el.child(div().font_weight(FontWeight::SEMIBOLD).child(relation))
            })
            .child(t("Analysis"))
            .child(h_flex().child(Button::new("analysis-choice").outline().label(label).dropdown_caret(true).dropdown_menu(move |mut menu, _, _| {
                for (id, title) in &analyses {
                    let (this, id) = (this.clone(), *id);
                    menu = menu.item(PopupMenuItem::new(title.clone()).checked(chosen == Some(id)).on_click(move |_, _, cx| {
                        this.update(cx, |v, cx| {
                            v.chosen = Some(id);
                            cx.notify();
                        })
                        .ok();
                    }));
                }
                let this = this.clone();
                menu.separator().item(PopupMenuItem::new(t("New analysis")).checked(chosen.is_none()).on_click(move |_, _, cx| {
                    this.update(cx, |v, cx| {
                        v.chosen = None;
                        cx.notify();
                    })
                    .ok();
                }))
            })))
            .when(chosen.is_none(), |el| el.child(Input::new(&self.new)))
            .when(is_query, |el| el.child(t("Query name")).child(Input::new(&self.title)).child(t("Notes")).child(Textarea::new(&self.notes)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("add-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("add-ok").primary().label(t("Save")).on_click(cx.listener(|this, _, window, cx| this.save(window, cx)))),
            )
    }
}

/// Asks before `delete` runs.
fn confirm(title: String, description: &'static str, label: &'static str, delete: Action, window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, move |alert, _, _| {
        let (entered, clicked) = (delete.clone(), delete.clone());
        alert
            .centered()
            .title(title.clone())
            .description(description)
            .on_ok(move |_, window, cx| {
                window.close_dialog(cx);
                entered(window, cx);
                false
            })
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("confirm-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("confirm-ok").danger().label(label).on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        clicked(window, cx);
                    })),
            )
    });
}

pub fn confirm_delete(engine: Engine, a: &Analysis, on_deleted: OnSaved, window: &mut Window, cx: &mut App) {
    let id = a.id;
    let delete = Rc::new(move |window: &mut Window, cx: &mut App| match engine.store().delete_analysis(id) {
        Ok(()) => on_deleted(id, window, cx),
        Err(e) => window.push_notification(format!("{e:#}"), cx),
    });
    let title = tr!("Delete analysis “{name}”?", name = a.title);
    confirm(title, t("Its saved queries are deleted. Its datasets stay in the app, outside of it."), t("Delete"), delete, window, cx);
}

pub fn confirm_delete_query(engine: Engine, analysis: i64, q: &AnalysisQuery, on_deleted: OnSaved, window: &mut Window, cx: &mut App) {
    let id = q.id;
    let delete = Rc::new(move |window: &mut Window, cx: &mut App| match engine.store().delete_analysis_query(id) {
        Ok(()) => on_deleted(analysis, window, cx),
        Err(e) => window.push_notification(format!("{e:#}"), cx),
    });
    confirm(tr!("Delete query “{name}”?", name = q.title), t("Its SQL is removed from the analysis. This cannot be undone."), t("Delete"), delete, window, cx);
}

// ───────── the tab

pub enum AnalysisEvent {
    /// The analysis, or its datasets, changed here.
    Changed,
    /// Rows of a local dataset changed.
    DatasetsChanged,
    OpenQuery { title: String, sql: String, conn: Option<String> },
    /// An empty query tab on the local datasets.
    NewQuery,
    OpenDataset(String),
    /// Import a file into this analysis.
    AddFile,
}

pub struct AnalysisView {
    engine: Engine,
    pub id: i64,
    analysis: Option<Analysis>,
    datasets: Vec<DatasetRef>,
    /// Relations being read again from their source.
    refreshing: HashSet<String>,
    /// Saved queries whose SQL is shown whole.
    expanded: HashSet<i64>,
}

impl EventEmitter<AnalysisEvent> for AnalysisView {}

fn date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// The datasets of an analysis, in the order they were added.
pub fn datasets_of(a: &Analysis, all: &[DatasetRef]) -> Vec<DatasetRef> {
    a.datasets.iter().filter_map(|id| all.iter().find(|d| &d.id == id).cloned()).collect()
}

impl AnalysisView {
    pub fn new(engine: Engine, id: i64) -> Self {
        let mut this = Self { engine, id, analysis: None, datasets: vec![], refreshing: HashSet::new(), expanded: HashSet::new() };
        this.load();
        this
    }

    fn load(&mut self) {
        self.analysis = self.engine.store().analysis(self.id).ok().flatten();
        let all = self.engine.datasets(omni_engine::LOCAL_WORKSPACE).unwrap_or_default();
        self.datasets = self.analysis.as_ref().map(|a| datasets_of(a, &all)).unwrap_or_default();
    }

    /// Reads it again; `false` when it was deleted.
    pub fn reload(&mut self, cx: &mut Context<Self>) -> bool {
        self.load();
        cx.notify();
        self.analysis.is_some()
    }

    pub fn title(&self) -> String {
        self.analysis.as_ref().map(|a| a.title.clone()).unwrap_or_default()
    }

    fn changed(cx: &mut Context<Self>) -> OnSaved {
        let this = cx.entity().downgrade();
        Rc::new(move |_, _, cx| {
            this.update(cx, |_, cx| cx.emit(AnalysisEvent::Changed)).ok();
        })
    }

    fn refresh(&mut self, relation: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.refreshing.insert(relation.clone()) {
            return;
        }
        cx.notify();
        let rx = self.engine.refresh_dataset(&relation);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.refreshing.remove(&relation);
                match result {
                    Ok(Ok(d)) => {
                        window.push_notification(tr!("{name} updated: {count} rows", name = relation, count = d.row_count), cx);
                        cx.emit(AnalysisEvent::DatasetsChanged);
                    }
                    Ok(Err(e)) => window.push_notification(tr!("{name} was not updated: {error}", name = relation, error = format!("{e:#}")), cx),
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The title, the notes and the saved queries.
    pub fn render_main(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(a) = &self.analysis else { return div().into_any_element() };
        let theme = cx.theme().clone();
        let (editing, deleting) = (a.clone(), a.clone());
        let queries = a.queries.iter().enumerate().rev().map(|(i, q)| {
            let conn = q.connection_id.as_ref().and_then(|id| self.engine.connection(id)).map(|c| c.label);
            let by = if q.by_agent { t("Saved by the agent") } else { t("Saved by you") };
            let about = [Some(by.to_string()), Some(date(q.created_at)), conn].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            let sql = q.sql.trim();
            let (id, lines) = (q.id, sql.lines().count());
            let expanded = self.expanded.contains(&id);
            let preview = if expanded { sql.to_string() } else { sql.lines().take(PREVIEW_LINES).collect::<Vec<_>>().join("\n") };
            let (open, delete) = (q.clone(), q.clone());
            h_flex()
                .py_2()
                .gap_3()
                .items_start()
                .border_t_1()
                .border_color(theme.border)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(q.title.clone()))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(about))
                        .when(!q.notes.is_empty(), |el| el.child(div().text_sm().whitespace_normal().child(q.notes.clone())))
                        .child(div().p_2().rounded_md().bg(theme.secondary).overflow_hidden().font_family(theme.mono_font_family.clone()).text_xs().child(preview))
                        .when(lines > PREVIEW_LINES, |el| {
                            let label = if expanded { t("Show less").to_string() } else { tr!("Show all {count} lines", count = lines) };
                            el.child(h_flex().child(Button::new(("expand-saved-query", i)).ghost().xsmall().icon(if expanded { IconName::ChevronUp } else { IconName::ChevronDown }).label(label).on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if !this.expanded.remove(&id) {
                                        this.expanded.insert(id);
                                    }
                                    cx.notify();
                                },
                            ))))
                        }),
                )
                .child(Button::new(("open-saved-query", i)).outline().small().label(t("Open")).accessibility_label(tr!("Open {name}", name = q.title)).on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(AnalysisEvent::OpenQuery { title: open.title.clone(), sql: open.sql.clone(), conn: open.connection_id.clone() });
                })))
                .child(Button::new(("delete-saved-query", i)).ghost().small().icon(IconName::Delete).tooltip(t("Delete query")).on_click(cx.listener(move |this, _, window, cx| {
                    let changed = Self::changed(cx);
                    confirm_delete_query(this.engine.clone(), this.id, &delete, changed, window, cx);
                })))
        });
        v_flex()
            .id("analysis-main")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(a.title.clone()))
                            .when(!a.notes.is_empty(), |el| el.child(div().text_sm().whitespace_normal().text_color(theme.muted_foreground).child(a.notes.clone()))),
                    )
                    .child(Button::new("analysis-edit").outline().small().label(t("Edit")).on_click(cx.listener(move |this, _, window, cx| {
                        let changed = Self::changed(cx);
                        edit(this.engine.clone(), Some(editing.clone()), changed, window, cx);
                    })))
                    .child(Button::new("analysis-delete").ghost().small().icon(IconName::Delete).tooltip(t("Delete analysis")).on_click(cx.listener(move |this, _, window, cx| {
                        let changed = Self::changed(cx);
                        confirm_delete(this.engine.clone(), &deleting, changed, window, cx);
                    }))),
            )
            .child(
                v_flex()
                    .child(
                        h_flex()
                            .pb_2()
                            .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(t("Queries")))
                            .child(Button::new("analysis-new-query").outline().small().icon(IconName::Plus).label(t("New query")).on_click(cx.listener(|_, _, _, cx| cx.emit(AnalysisEvent::NewQuery)))),
                    )
                    .when(a.queries.is_empty(), |el| {
                        el.child(div().text_sm().whitespace_normal().text_color(theme.muted_foreground).child(t("No queries yet. In a query tab, choose ⋮ → Save to an analysis…; an agent can save them too.")))
                    })
                    .children(queries),
            )
            .into_any_element()
    }

    /// The datasets, where a query tab has its results.
    pub fn render_data(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let rows = self.datasets.iter().enumerate().map(|(i, d)| {
            let origin = match (d.source_file(), &d.source_connection_id, &d.source_uri) {
                (Some(path), ..) => {
                    let file = std::path::Path::new(path).file_name().map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned());
                    match d.source_options.as_ref().and_then(|o| o.excel.sheet.as_ref()) {
                        Some(sheet) => tr!("File {file}, sheet {sheet}", file = file, sheet = sheet),
                        None => tr!("File {file}", file = file),
                    }
                }
                (None, Some(id), _) => match self.engine.connection(id) {
                    Some(c) => tr!("Query on {connection}", connection = c.label),
                    None => t("Query on a connection that was removed").to_string(),
                },
                (None, None, Some(uri)) => uri.clone(),
                _ => String::new(),
            };
            let partial = !matches!(d.coverage, DatasetCoverage::Complete);
            let about = [Some(origin).filter(|o| !o.is_empty()), Some(tr!("{count} rows", count = d.row_count)), partial.then(|| t("incomplete").to_string()), Some(date(d.created_at_ms as i64))]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            let busy = self.refreshing.contains(&d.relation_name);
            let (open, refresh, unlink) = (d.relation_name.clone(), d.relation_name.clone(), d.id.clone());
            h_flex()
                .py_2()
                .gap_3()
                .border_t_1()
                .border_color(theme.border)
                .child(Icon::new(Lucide::Table).small().text_color(theme.muted_foreground))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(d.relation_name.clone()))
                        .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(about)),
                )
                .child(Button::new(("open-dataset", i)).outline().small().label(t("Open")).accessibility_label(tr!("Open {name}", name = d.relation_name)).on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(AnalysisEvent::OpenDataset(open.clone()));
                })))
                .when(d.refreshable(), |el| {
                    el.child(
                        Button::new(("refresh-dataset", i))
                            .outline()
                            .small()
                            .label(if busy { t("Updating…") } else { t("Refresh") })
                            .disabled(busy)
                            .tooltip(t("Read the file or run the source query again; the table keeps its name"))
                            .on_click(cx.listener(move |this, _, window, cx| this.refresh(refresh.clone(), window, cx))),
                    )
                })
                .child(Button::new(("unlink-dataset", i)).ghost().small().icon(IconName::Close).tooltip(t("Remove from this analysis (the dataset stays)")).on_click(cx.listener(
                    move |this, _, window, cx| match this.engine.store().unlink_dataset(this.id, &unlink) {
                        Ok(()) => cx.emit(AnalysisEvent::Changed),
                        Err(e) => window.push_notification(format!("{e:#}"), cx),
                    },
                )))
        });
        v_flex()
            .id("analysis-data")
            .size_full()
            .overflow_y_scroll()
            .px_6()
            .py_4()
            .child(
                h_flex()
                    .pb_2()
                    .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(t("Data")))
                    .child(Button::new("analysis-add-file").outline().small().icon(IconName::Plus).label(t("Add file")).on_click(cx.listener(|_, _, _, cx| cx.emit(AnalysisEvent::AddFile)))),
            )
            .when(self.datasets.is_empty(), |el| {
                el.child(div().text_sm().whitespace_normal().text_color(theme.muted_foreground).child(t("No data yet. Add a file, or right-click a dataset in the sidebar and choose Add to an analysis….")))
            })
            .children(rows)
            .into_any_element()
    }
}
