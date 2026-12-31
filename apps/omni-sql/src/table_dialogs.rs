//! Create-table and table-structure dialogs (the old app's
//! `TableDialogs.tsx`). They generate SQL (CREATE TABLE, ALTER TABLE,
//! index statements) and open it in a tab; they never run it.

use crate::i18n::{t, tr};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::{CancellationToken, ColumnMeta, ConstraintKind, Dialect, IndexMeta, RelationMeta};
use omni_engine::Engine;
use omni_sql::table_ddl::{self, DraftColumn, DraftIndex};

/// Opens generated SQL in a new tab: (title, sql).
pub type OpenSql = Rc<dyn Fn(String, String, &mut Window, &mut App)>;

struct ColRow {
    original: Option<String>,
    name: Entity<InputState>,
    ty: Entity<InputState>,
    default: Entity<InputState>,
    nullable: bool,
    pk: bool,
}

struct IdxRow {
    original: Option<String>,
    name: Entity<InputState>,
    columns: Entity<InputState>,
    unique: bool,
    primary: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Columns,
    Indexes,
    Ddl,
}

pub struct TableDialog {
    dialect: Dialect,
    /// `None`: creating a table.
    existing: Option<Existing>,
    schema: Entity<InputState>,
    table: Entity<InputState>,
    page: Page,
    editing: bool,
    cols: Vec<ColRow>,
    idxs: Vec<IdxRow>,
    open_sql: OpenSql,
    subs: Vec<Subscription>,
}

struct Existing {
    schema: String,
    table: String,
    relation: RelationMeta,
    indexes: Option<Result<Vec<IndexMeta>, String>>,
    ddl: Option<Result<String, String>>,
    sample: Option<Vec<(String, Option<String>)>>,
}

fn text(e: &Entity<InputState>, cx: &App) -> String {
    e.read(cx).value().to_string()
}

impl TableDialog {
    pub fn create(dialect: Dialect, schema: String, open_sql: OpenSql, window: &mut Window, cx: &mut App) {
        let view = cx.new(|cx| {
            let mut this = Self::new(dialect, None, &schema, "", open_sql, window, cx);
            this.editing = true;
            let first = table_ddl::type_options(dialect).first().copied().unwrap_or("INTEGER");
            this.add_column(Some(("id", first, false, true)), window, cx);
            this
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Create table")).w(px(920.)).child(view.clone()));
    }

    pub fn structure(engine: Engine, conn: String, schema: String, table: String, open_sql: OpenSql, window: &mut Window, cx: &mut App) {
        let dialect = engine.connection(&conn).map_or(Dialect::Postgres, |c| c.dialect);
        let catalog = engine.catalog(&conn);
        let Some(relation) = catalog.schemas.iter().find(|s| s.name == schema).and_then(|s| s.relations.iter().find(|r| r.name == table)).cloned() else {
            window.push_notification(tr!("{table} is not in the cached metadata; refresh the connection.", table = format!("{schema}.{table}")), cx);
            return;
        };
        let existing = Existing { schema: schema.clone(), table: table.clone(), relation, indexes: None, ddl: None, sample: None };
        let view = cx.new(|cx| Self::new(dialect, Some(existing), &schema, &table, open_sql, window, cx));
        // Indexes, DDL and one sample row load in the background.
        let (idx, ddl) = (engine.indexes(&conn, &schema, &table), engine.definition(&conn, omni_core::DefinitionKind::Table, &schema, &table));
        let q = |s: &str| omni_sql::SqlDialect::get(dialect).ident(s, true);
        let sample = engine.run_bounded(&conn, &format!("SELECT * FROM {}.{}", q(&schema), q(&table)), 1, true, CancellationToken::new());
        let weak = view.downgrade();
        window
            .spawn(cx, async move |cx| {
                let idx = idx.await.map_or_else(|_| Err("cancelled".to_string()), |r| r.map_err(|e| format!("{e:#}")));
                let ddl = ddl.await.map_or_else(|_| Err("cancelled".to_string()), |r| r.map_err(|e| format!("{e:#}")));
                let sample = sample.await.ok().and_then(|r| r.ok()).map(|rs| {
                    rs.columns().iter().enumerate().map(|(i, c)| (c.name.clone(), if rs.row_count() > 0 { rs.cell_text(0, i) } else { None })).collect::<Vec<_>>()
                });
                weak.update(cx, |v, cx| {
                    if let Some(e) = v.existing.as_mut() {
                        e.indexes = Some(idx);
                        e.ddl = Some(ddl);
                        e.sample = sample;
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(tr!("Table structure: {table}", table = format!("{schema}.{table}"))).w(px(920.)).child(view.clone()));
    }

    fn new(dialect: Dialect, existing: Option<Existing>, schema: &str, table: &str, open_sql: OpenSql, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let schema = cx.new(|cx| InputState::new(window, cx).placeholder("schema").default_value(schema.to_string()));
        let table = cx.new(|cx| InputState::new(window, cx).placeholder("table_name").default_value(table.to_string()));
        let subs = vec![Self::watch(&schema, cx), Self::watch(&table, cx)];
        Self { dialect, existing, schema, table, page: Page::Columns, editing: false, cols: vec![], idxs: vec![], open_sql, subs }
    }

    fn watch(input: &Entity<InputState>, cx: &mut Context<Self>) -> Subscription {
        cx.subscribe(input, |_, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                cx.notify();
            }
        })
    }

    fn input(&mut self, value: &str, placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        let e = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value.to_string()));
        self.subs.push(Self::watch(&e, cx));
        e
    }

    fn add_column(&mut self, init: Option<(&str, &str, bool, bool)>, window: &mut Window, cx: &mut Context<Self>) {
        let first = table_ddl::type_options(self.dialect).first().copied().unwrap_or("INTEGER");
        let (name, ty, nullable, pk) = match init {
            Some(v) => (v.0.to_string(), v.1.to_string(), v.2, v.3),
            None => {
                let used: Vec<String> = self.cols.iter().map(|c| text(&c.name, cx).to_lowercase()).collect();
                let mut n = "new_column".to_string();
                let mut i = 2;
                while used.contains(&n) {
                    n = format!("new_column_{i}");
                    i += 1;
                }
                (n, first.to_string(), true, false)
            }
        };
        let row = ColRow { original: None, name: self.input(&name, "column_name", window, cx), ty: self.input(&ty, "type", window, cx), default: self.input("", "default", window, cx), nullable, pk };
        self.cols.push(row);
        cx.notify();
    }

    fn begin_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = &self.existing else { return };
        match self.page {
            Page::Columns => {
                let mut cols = e.relation.columns.clone();
                if let (Dialect::MySql | Dialect::MariaDb, Some(Ok(ddl))) = (self.dialect, &e.ddl) {
                    for c in &mut cols {
                        c.default_value = table_ddl::mysql_default(ddl, &c.name).or(c.default_value.take());
                    }
                }
                self.cols.clear();
                for c in cols {
                    let row = ColRow {
                        original: Some(c.name.clone()),
                        name: self.input(&c.name, "column_name", window, cx),
                        ty: self.input(&c.data_type, "type", window, cx),
                        default: self.input(c.default_value.as_deref().unwrap_or(""), "default", window, cx),
                        nullable: c.nullable,
                        pk: c.is_primary_key,
                    };
                    self.cols.push(row);
                }
            }
            Page::Indexes => {
                let idx = e.indexes.clone().and_then(Result::ok).unwrap_or_default();
                self.idxs.clear();
                for i in idx {
                    let row = IdxRow {
                        original: Some(i.name.clone()),
                        name: self.input(&i.name, "index_name", window, cx),
                        columns: self.input(&i.columns.join(", "), "column_a, column_b", window, cx),
                        unique: i.unique,
                        primary: i.primary,
                    };
                    self.idxs.push(row);
                }
            }
            Page::Ddl => return,
        }
        self.editing = true;
        cx.notify();
    }

    fn draft_columns(&self, cx: &App) -> Vec<DraftColumn> {
        self.cols
            .iter()
            .map(|c| DraftColumn {
                original: c.original.clone(),
                name: text(&c.name, cx).trim().to_string(),
                data_type: text(&c.ty, cx).trim().to_string(),
                nullable: c.nullable && !c.pk,
                primary_key: c.pk,
                default_value: text(&c.default, cx),
            })
            .collect()
    }

    fn draft_indexes(&self, cx: &App) -> Vec<DraftIndex> {
        self.idxs
            .iter()
            .map(|i| DraftIndex {
                original: i.original.clone(),
                name: text(&i.name, cx).trim().to_string(),
                columns: text(&i.columns, cx).split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect(),
                unique: i.unique,
                primary: i.primary,
            })
            .collect()
    }

    /// The SQL for the current edits, or why there is none.
    fn sql(&self, cx: &App) -> Result<String, &'static str> {
        let d = self.dialect;
        match (&self.existing, self.page) {
            (_, Page::Ddl) => Err(""),
            (None, _) => {
                let table = text(&self.table, cx);
                let cols: Vec<DraftColumn> = self.draft_columns(cx).into_iter().filter(|c| !c.name.is_empty() && !c.data_type.is_empty()).collect();
                if table.trim().is_empty() || cols.is_empty() {
                    return Err(t("Name the table and at least one column."));
                }
                Ok(table_ddl::create_table_sql(d, &text(&self.schema, cx), &table, &cols))
            }
            (Some(e), Page::Columns) => {
                let cols = self.draft_columns(cx);
                let names: Vec<String> = cols.iter().map(|c| c.name.to_lowercase()).collect();
                let unique = names.iter().collect::<std::collections::HashSet<_>>().len() == names.len();
                if cols.iter().any(|c| c.name.is_empty() || c.data_type.is_empty()) || !unique {
                    return Err(t("Every column needs a name and a type, and names must be unique."));
                }
                let pk = e.relation.constraints.iter().find(|c| c.kind == ConstraintKind::Primary).map(|c| c.name.as_str());
                let ddl = e.ddl.as_ref().and_then(|r| r.as_deref().ok());
                Ok(table_ddl::alter_table_sql(d, &e.schema, &e.table, &e.relation.columns, &cols, pk, ddl))
            }
            (Some(e), Page::Indexes) => {
                let idx = self.draft_indexes(cx);
                let names: Vec<String> = idx.iter().map(|i| i.name.to_lowercase()).collect();
                let unique = names.iter().collect::<std::collections::HashSet<_>>().len() == names.len();
                if idx.iter().any(|i| i.name.is_empty() || i.columns.is_empty()) || !unique {
                    return Err(t("Every index needs a unique name and at least one column."));
                }
                let original = e.indexes.clone().and_then(Result::ok).unwrap_or_default();
                Ok(table_ddl::alter_indexes_sql(d, &e.schema, &e.table, &original, &idx))
            }
        }
    }

    fn options_button(id: impl Into<ElementId>, options: &'static [&'static str], target: Entity<InputState>) -> impl IntoElement {
        Button::new(id).ghost().xsmall().icon(IconName::ChevronDown).disabled(options.is_empty()).dropdown_menu(move |mut menu, _, _| {
            for o in options {
                let target = target.clone();
                menu = menu.item(PopupMenuItem::new(*o).on_click(move |_, window, cx| {
                    target.update(cx, |s, cx| s.set_value(o.to_string(), window, cx));
                }));
            }
            menu
        })
    }

    fn render_edit_columns(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let d = self.dialect;
        let head = |s: &'static str, w: f32| div().w(px(w)).flex_shrink_0().text_xs().font_weight(FontWeight::SEMIBOLD).child(s);
        v_flex()
            .gap_1()
            .child(h_flex().gap_2().child(head(t("Name"), 200.)).child(head(t("Type"), 210.)).child(head(t("Null"), 44.)).child(head("PK", 44.)).child(head(t("Default"), 230.)))
            .children(self.cols.iter().enumerate().map(|(i, c)| {
                h_flex()
                    .gap_2()
                    .child(div().w(px(200.)).child(Input::new(&c.name).small()))
                    .child(h_flex().w(px(210.)).child(div().flex_1().child(Input::new(&c.ty).small())).child(Self::options_button(("ty-opt", i), table_ddl::type_options(d), c.ty.clone())))
                    .child(div().w(px(44.)).child(Checkbox::new(("null", i)).checked(c.nullable && !c.pk).disabled(c.pk).on_click(cx.listener(move |this, v: &bool, _, cx| {
                        this.cols[i].nullable = *v;
                        cx.notify();
                    }))))
                    .child(div().w(px(44.)).child(Checkbox::new(("pk", i)).checked(c.pk).on_click(cx.listener(move |this, v: &bool, _, cx| {
                        this.cols[i].pk = *v;
                        cx.notify();
                    }))))
                    .child(h_flex().w(px(230.)).child(div().flex_1().child(Input::new(&c.default).small())).child(Self::options_button(("def-opt", i), table_ddl::default_options(d), c.default.clone())))
                    .child(Button::new(("del-col", i)).ghost().xsmall().icon(IconName::Delete).tooltip(t("Remove column")).disabled(self.existing.is_none() && self.cols.len() == 1).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.cols.remove(i);
                            cx.notify();
                        },
                    )))
            }))
            .child(h_flex().child(Button::new("add-col").ghost().small().icon(IconName::Plus).label(t("Add column")).on_click(cx.listener(|this, _, window, cx| this.add_column(None, window, cx)))))
    }

    fn render_edit_indexes(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let head = |s: &'static str, w: f32| div().w(px(w)).flex_shrink_0().text_xs().font_weight(FontWeight::SEMIBOLD).child(s);
        v_flex()
            .gap_1()
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(t("Columns in index order, separated by commas.")))
            .child(h_flex().gap_2().child(head(t("Name"), 240.)).child(head(t("Columns"), 380.)).child(head(t("Unique"), 60.)))
            .children(self.idxs.iter().enumerate().map(|(i, x)| {
                h_flex()
                    .gap_2()
                    .child(div().w(px(240.)).child(Input::new(&x.name).small()))
                    .child(div().w(px(380.)).child(Input::new(&x.columns).small()))
                    .child(div().w(px(60.)).child(Checkbox::new(("uniq", i)).checked(x.unique || x.primary).disabled(x.primary).on_click(cx.listener(move |this, v: &bool, _, cx| {
                        this.idxs[i].unique = *v;
                        cx.notify();
                    }))))
                    .when(x.primary, |el| el.child(div().text_xs().child(t("primary key"))))
                    .child(Button::new(("del-idx", i)).ghost().xsmall().icon(IconName::Delete).tooltip(t("Drop index")).on_click(cx.listener(move |this, _, _, cx| {
                        this.idxs.remove(i);
                        cx.notify();
                    })))
            }))
            .child(h_flex().child(Button::new("add-idx").ghost().small().icon(IconName::Plus).label(t("Add index")).on_click(cx.listener(|this, _, window, cx| {
                let table = this.existing.as_ref().map(|e| e.table.clone()).unwrap_or_default();
                let row = IdxRow { original: None, name: this.input(&format!("idx_{table}_"), "index_name", window, cx), columns: this.input("", "column_a, column_b", window, cx), unique: false, primary: false };
                this.idxs.push(row);
                cx.notify();
            }))))
    }

    fn render_view(&self, e: &Existing, cx: &Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let cell = |s: String, w: f32| div().w(px(w)).flex_shrink_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(s);
        match self.page {
            Page::Columns => {
                let sample = |name: &str| e.sample.as_ref().and_then(|s| s.iter().find(|(n, _)| n == name)).map(|(_, v)| v.clone().unwrap_or_else(|| "NULL".into()));
                v_flex()
                    .gap_1()
                    .text_sm()
                    .when_some(e.relation.description.clone(), |el, d| el.child(div().text_xs().text_color(muted).child(d)))
                    .child(
                        h_flex().gap_2().text_xs().font_weight(FontWeight::SEMIBOLD).child(cell(t("Name").into(), 170.)).child(cell(t("Type").into(), 150.)).child(cell(t("Null").into(), 44.)).child(cell("PK".into(), 36.))
                            .child(cell(t("Default").into(), 120.)).child(cell(t("References").into(), 150.)).child(cell(t("Sample").into(), 120.)),
                    )
                    .children(e.relation.columns.iter().map(|c: &ColumnMeta| {
                        let fk = c.foreign_key_to.as_ref().map(|f| format!("{}.{}.{}", f.schema, f.table, f.column)).unwrap_or_default();
                        v_flex()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(cell(c.name.clone(), 170.))
                                    .child(cell(c.data_type.clone(), 150.))
                                    .child(cell(if c.nullable { t("yes").into() } else { t("no").into() }, 44.))
                                    .child(cell(if c.is_primary_key { "✓".into() } else { String::new() }, 36.))
                                    .child(cell(c.default_value.clone().unwrap_or_default(), 120.))
                                    .child(cell(fk, 150.))
                                    .child(div().text_color(muted).child(cell(sample(&c.name).unwrap_or_default(), 120.))),
                            )
                            .when_some(c.description.clone(), |el, d| el.child(div().pl_2().text_xs().text_color(muted).child(d)))
                    }))
                    .into_any_element()
            }
            Page::Indexes => match &e.indexes {
                None => div().text_sm().text_color(muted).child(t("Loading indexes…")).into_any_element(),
                Some(Err(err)) => div().text_sm().text_color(cx.theme().danger).child(err.clone()).into_any_element(),
                Some(Ok(list)) if list.is_empty() => div().text_sm().child(t("No indexes.")).into_any_element(),
                Some(Ok(list)) => v_flex()
                    .gap_1()
                    .text_sm()
                    .children(list.iter().map(|i| {
                        let kind = if i.primary { t("primary key") } else if i.unique { t("unique") } else { "" };
                        h_flex().gap_2().child(cell(i.name.clone(), 240.)).child(cell(i.columns.join(", "), 360.)).child(div().text_color(muted).child(kind))
                    }))
                    .into_any_element(),
            },
            Page::Ddl => match &e.ddl {
                None => div().text_sm().text_color(muted).child(t("Loading DDL…")).into_any_element(),
                Some(Err(err)) => div().text_sm().text_color(cx.theme().danger).child(err.clone()).into_any_element(),
                Some(Ok(sql)) => div().p_2().rounded_md().bg(cx.theme().secondary).font_family(cx.theme().mono_font_family.clone()).text_xs().child(sql.clone()).into_any_element(),
            },
        }
    }
}

impl Render for TableDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sql = if self.editing { Some(self.sql(cx)) } else { None };
        let creating = self.existing.is_none();
        let (page, editing) = (self.page, self.editing);
        let tab = |id: &'static str, label: &'static str, p: Page, cx: &mut Context<Self>| {
            // Leaving the page being edited would hide its changes: Back first.
            Button::new(id).small().label(label).selected(page == p).disabled(editing && page != p).on_click(cx.listener(move |this, _, _, cx| {
                if !this.editing {
                    this.page = p;
                    cx.notify();
                }
            }))
        };
        let body: AnyElement = match (self.editing, page) {
            (true, Page::Indexes) => self.render_edit_indexes(cx).into_any_element(),
            (true, _) => self.render_edit_columns(cx).into_any_element(),
            (false, _) => match self.existing.as_ref() {
                Some(e) => self.render_view(e, cx),
                None => div().into_any_element(),
            },
        };
        let open_sql = self.open_sql.clone();
        let title = if creating { tr!("Create table {table}", table = text(&self.table, cx).trim()) } else { tr!("Alter {table}", table = text(&self.table, cx)) };
        let ready = matches!(&sql, Some(Ok(s)) if !s.trim().is_empty());
        v_flex()
            .gap_3()
            .when(creating, |el| {
                el.child(
                    h_flex()
                        .gap_3()
                        .child(v_flex().w(px(240.)).gap_1().child(div().text_sm().child(t("Schema"))).child(Input::new(&self.schema)))
                        .child(v_flex().flex_1().gap_1().child(div().text_sm().child(t("Table name"))).child(Input::new(&self.table))),
                )
            })
            .when(!creating, |el| {
                el.child(
                    h_flex()
                        .gap_1()
                        .child(tab("tab-cols", t("Columns"), Page::Columns, cx))
                        .child(tab("tab-idx", t("Indexes"), Page::Indexes, cx))
                        .child(tab("tab-ddl", "DDL", Page::Ddl, cx))
                        .child(div().flex_1())
                        .when(!self.editing && page != Page::Ddl, |el| {
                            el.child(Button::new("edit").outline().small().label(t("Edit…")).on_click(cx.listener(|this, _, window, cx| this.begin_editing(window, cx))))
                        }),
                )
            })
            .when(self.editing && !creating && page == Page::Columns, |el| {
                el.child(div().text_xs().text_color(cx.theme().warning).child(t("Removing a column drops it and its data when the SQL runs.")))
            })
            .child(div().id("table-body").max_h(px(380.)).overflow_y_scroll().child(body))
            .when_some(sql.clone(), |el, sql| {
                let text = match sql {
                    Ok(s) if s.trim().is_empty() => format!("-- {}", t("No changes")),
                    Ok(s) => s,
                    Err(why) => format!("-- {why}"),
                };
                el.child(
                    v_flex()
                        .gap_1()
                        .child(div().text_sm().child("SQL"))
                        .child(div().id("sql-preview").max_h(px(180.)).overflow_y_scroll().p_2().rounded_md().bg(cx.theme().secondary).font_family(cx.theme().mono_font_family.clone()).text_xs().child(text)),
                )
            })
            .when(matches!(self.dialect, Dialect::Jdbc | Dialect::Odbc | Dialect::FlightSql), |el| {
                el.child(div().text_xs().text_color(cx.theme().muted_foreground).child(t("Generic connection: review the SQL for your database before running it.")))
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .when(self.editing && !creating, |el| {
                        el.child(Button::new("back").outline().label(t("Back")).on_click(cx.listener(|this, _, _, cx| {
                            this.editing = false;
                            cx.notify();
                        })))
                    })
                    .child(Button::new("tbl-close").outline().label(if self.editing { t("Cancel") } else { t("Close") }).on_click(|_, window, cx| window.close_dialog(cx)))
                    .when(self.editing, |el| {
                        el.child(Button::new("open-sql").primary().label(t("Open SQL")).disabled(!ready).on_click(move |_, window, cx| {
                            if let Some(Ok(sql)) = sql.clone() {
                                window.close_dialog(cx);
                                open_sql(title.clone(), sql, window, cx);
                            }
                        }))
                    }),
            )
    }
}
