//! The explorer, as in the old app: OBJECTS of the active tab's connection
//! (schema → Tables / Views / Functions → columns) from its cached catalog,
//! with a search, and LOCAL ANALYSIS (the DuckDB datasets) below. Columns
//! are added when a table is expanded, so large catalogs stay cheap.
//! Connections themselves are picked and managed from the title bar.

use crate::i18n::{t, tr};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tree::{tree, TreeEvent, TreeItem, TreeState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use omni_core::{DefinitionKind, Dialect, RelationKind};
use omni_engine::omni_analysis::DatasetRef;
use omni_engine::omni_store::analyses::Analysis;
use omni_engine::Engine;

const SEP: char = '\u{1}';
/// Objects shown per list before "Show more": a schema can hold thousands.
const PAGE: usize = 100;
/// S3 table formats as the engine names them (`<format> · <uri>`), with the
/// code a relation's id carries.
const S3_FORMATS: [(&str, &str); 5] = [("Delta", "d"), ("Parquet", "p"), ("CSV", "c"), ("DuckLake", "l"), ("Iceberg", "i")];

pub enum ExplorerEvent {
    /// Show an analysis in its tab.
    OpenAnalysis(i64),
    /// Open a query saved in an analysis.
    OpenSavedQuery { title: String, sql: String, conn: Option<String> },
    /// The analyses and datasets were read again.
    AnalysesLoaded,
    /// Open a new tab with this SQL on this connection.
    NewQuery { conn: String, title: String, sql: String },
    /// The same, and run it: the rows of a local dataset.
    ShowRows { conn: String, title: String, sql: String },
    NewConnection,
    /// Put this text at the cursor of the active tab's editor.
    InsertText(String),
    /// Open the connection dialog with a DuckLake catalog to fill in for each
    /// suggested lake root.
    ConfigureDuckLake { conn: String, roots: Vec<String> },
}

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Schema(String, String),
    /// Tables, views or functions of a schema: (connection, schema, kind).
    Category(String, String, char),
    Relation(String, String, String, RelationKind),
    Function(String, String, String),
    Column,
    /// "COLUMNS (n)" above a table's columns.
    Heading,
    Placeholder(String),
    /// "Show more" under a category: the category's id.
    More(SharedString),
}

fn parse(id: &str) -> Node {
    let parts: Vec<&str> = id.splitn(5, SEP).collect();
    match parts.as_slice() {
        ["s", c, s] => Node::Schema(c.to_string(), s.to_string()),
        ["g", c, s, k] => Node::Category(c.to_string(), s.to_string(), k.chars().next().unwrap_or('t')),
        ["r", c, s, r, k] => Node::Relation(
            c.to_string(),
            s.to_string(),
            r.to_string(),
            if *k == "v" { RelationKind::View } else { RelationKind::Table },
        ),
        ["f", c, s, f] => Node::Function(c.to_string(), s.to_string(), f.to_string()),
        ["x", c] => Node::Placeholder(c.to_string()),
        ["m", c, s, k] => Node::More(format!("g{SEP}{c}{SEP}{s}{SEP}{k}").into()),
        ["h", ..] => Node::Heading,
        _ => Node::Column,
    }
}

/// The S3 format of a relation whose description is `<format> · <uri>`.
fn s3_format(description: Option<&str>) -> Option<&'static str> {
    let name = description?.split(" · ").next()?;
    S3_FORMATS.iter().find(|(f, _)| *f == name).map(|(f, _)| *f)
}

fn format_icon(code: &str) -> Option<Lucide> {
    Some(match code {
        "d" => Lucide::Triangle,
        "p" => Lucide::Columns3,
        "c" => Lucide::FileSpreadsheet,
        "l" => Lucide::Bird,
        "i" => Lucide::Snowflake,
        _ => return None,
    })
}

/// The lake root of a directory of DuckLake data files: DuckLake writes them
/// to `<data path>/<schema>/<table>/`, so two levels up, never above the bucket.
fn lake_root(dir: &str) -> Vec<&str> {
    let parts: Vec<&str> = dir.trim_end_matches('/').split('/').collect();
    // "s3:", "", bucket: anything longer is below the bucket.
    parts[..parts.len().saturating_sub(2).max(3).min(parts.len())].to_vec()
}

/// DuckLake candidate prefixes by bucket, with the lake root they share: the
/// prefix a catalog should map (the old explorer showed the common prefix).
fn group_ducklake(prefixes: &[String]) -> Vec<(String, String, Vec<String>)> {
    let mut by_bucket: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for p in prefixes {
        let Some(rest) = p.strip_prefix("s3://") else { continue };
        let bucket = format!("s3://{}", rest.split('/').next().unwrap_or(rest));
        by_bucket.entry(bucket).or_default().push(p.clone());
    }
    by_bucket
        .into_iter()
        .map(|(bucket, mut items)| {
            items.sort();
            items.dedup();
            let mut common = lake_root(&items[0]);
            for item in &items[1..] {
                let parts = lake_root(item);
                let n = common.iter().zip(&parts).take_while(|(a, b)| a == b).count();
                common.truncate(n);
            }
            let root = if common.len() > 3 { common.join("/") } else { bucket.clone() };
            (bucket, root, items)
        })
        .collect()
}

/// Opens generated SQL in a new tab on `conn`.
fn open_sql(view: WeakEntity<Explorer>, conn: String) -> crate::table_dialogs::OpenSql {
    Rc::new(move |title, sql, _, cx| {
        view.update(cx, |_, cx| cx.emit(ExplorerEvent::NewQuery { conn: conn.clone(), title, sql })).ok();
    })
}

/// Connections a SQL dump can read from.
fn dumpable(d: Dialect) -> bool {
    d.dumps()
}

/// The short spelling of the long SQL type names, for the explorer.
fn short_type(t: &str) -> String {
    let lower = t.to_ascii_lowercase();
    let replaced = [
        ("character varying", "varchar"),
        ("timestamp with time zone", "timestamptz"),
        ("timestamp without time zone", "timestamp"),
        ("time with time zone", "timetz"),
        ("time without time zone", "time"),
        ("double precision", "double"),
        ("character", "char"),
    ]
    .iter()
    .find(|(long, _)| lower.starts_with(long))
    .map(|(long, short)| format!("{short}{}", &t[long.len()..]));
    replaced.unwrap_or_else(|| t.to_string())
}

/// A table's name as its database takes it in SQL.
fn table_name(dialect: Dialect, schema: &str, rel: &str) -> String {
    let d = omni_sql::SqlDialect::get(dialect);
    // A Firestore connection reads one database.
    if dialect == Dialect::Firestore { d.ident(rel, true) } else { format!("{}.{}", d.ident(schema, true), d.ident(rel, true)) }
}

fn id(parts: &[&str]) -> SharedString {
    parts.join(&SEP.to_string()).into()
}

pub struct Explorer {
    engine: Engine,
    /// The active tab's connection.
    active: Option<String>,
    tree: Entity<TreeState>,
    filter: Entity<InputState>,
    expanded: HashSet<SharedString>,
    collapsed: HashSet<SharedString>,
    loading: HashSet<String>,
    /// Collections whose fields are being read (Firestore), by their id.
    sampling: HashSet<SharedString>,
    datasets: Vec<omni_engine::omni_analysis::DatasetRef>,
    analyses: Vec<Analysis>,
    /// Analyses whose queries and datasets are listed; `None` is the group
    /// of datasets that belong to none.
    open_analyses: HashSet<Option<i64>>,
    analysis_open: bool,
    /// Objects shown per category list (its id), past the first page.
    limits: HashMap<SharedString, usize>,
    /// The S3 format the tables are filtered to.
    format_filter: Option<&'static str>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ExplorerEvent> for Explorer {}

impl Explorer {
    pub fn new(engine: Engine, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search tables, columns…")));
        let subs = vec![
            cx.subscribe_in(&tree, window, |this, _, event: &TreeEvent, window, cx| {
                match event {
                    TreeEvent::Expanded(id) => {
                        this.collapsed.remove(id);
                        this.expanded.insert(id.clone());
                        if matches!(parse(id), Node::Relation(..)) {
                            this.sample(id.clone(), window, cx);
                            this.rebuild(cx);
                        }
                    }
                    TreeEvent::Collapsed(id) => {
                        this.collapsed.insert(id.clone());
                        this.expanded.remove(id);
                    }
                    #[allow(unreachable_patterns)]
                    _ => {}
                }
            }),
            cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild(cx);
                }
            }),
        ];
        let mut this = Self {
            engine,
            active: None,
            tree,
            filter,
            expanded: HashSet::new(),
            collapsed: HashSet::new(),
            loading: HashSet::new(),
            sampling: HashSet::new(),
            datasets: vec![],
            analyses: vec![],
            open_analyses: HashSet::new(),
            analysis_open: false,
            limits: HashMap::new(),
            format_filter: None,
            _subs: subs,
        };
        this.load_datasets(cx);
        this.analysis_open = !this.analyses.is_empty();
        this.open_analyses = this.analyses.first().map(|a| Some(a.id)).into_iter().collect();
        this.rebuild(cx);
        this
    }

    /// Shows the objects of `conn` (the active tab's connection).
    pub fn set_active(&mut self, conn: Option<String>, cx: &mut Context<Self>) {
        if self.active != conn {
            self.active = conn;
            self.format_filter = None;
            self.rebuild(cx);
        }
    }

    pub fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |f, cx| f.focus(window, cx));
    }

    /// Reads the analyses and the local datasets again.
    pub fn load_datasets(&mut self, cx: &mut Context<Self>) {
        self.datasets = self.engine.datasets(omni_engine::LOCAL_WORKSPACE).unwrap_or_default();
        let known: HashSet<i64> = self.analyses.iter().map(|a| a.id).collect();
        self.analyses = self.engine.store().analyses().unwrap_or_default();
        // A new one shows itself.
        for a in self.analyses.iter().filter(|a| !known.contains(&a.id)) {
            self.open_analyses.insert(Some(a.id));
            self.analysis_open = true;
        }
        cx.emit(ExplorerEvent::AnalysesLoaded);
        cx.notify();
    }

    pub fn rebuild(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).value().to_lowercase();
        let mut items: Vec<TreeItem> = Vec::new();
        if let Some(c) = self.active.as_ref().and_then(|id| self.engine.connection(id)) {
            let catalog = self.engine.catalog(&c.id);
            if self.loading.contains(&c.id) {
                items.push(TreeItem::new(id(&["x", &c.id]), t("Loading metadata…")).disabled(true));
            } else if catalog.schemas.is_empty() {
                items.push(TreeItem::new(id(&["x", &c.id]), t("Load metadata (click here)")));
            }
            let single = catalog.schemas.len() == 1;
            for s in &catalog.schemas {
                let sid = id(&["s", &c.id, &s.name]);
                let schema_name = &s.name;
                let matches = |name: &str, cols: &[omni_core::ColumnMeta]| {
                    filter.is_empty() || name.to_lowercase().contains(&filter) || cols.iter().any(|col| col.name.to_lowercase().contains(&filter))
                };
                let format_filter = self.format_filter.filter(|_| c.dialect == Dialect::S3);
                let relations = |kind: RelationKind| -> Vec<TreeItem> {
                    s.relations
                        .iter()
                        .filter(|r| r.kind == kind && matches(&r.name, &r.columns))
                        .filter(|r| format_filter.is_none_or(|f| s3_format(r.description.as_deref()) == Some(f)))
                        .map(|r| {
                            // S3 tables carry their format's code, for the icon.
                            let format = s3_format(r.description.as_deref()).and_then(|f| S3_FORMATS.iter().find(|(n, _)| *n == f)).map(|(_, code)| *code);
                            let k = if r.kind == RelationKind::View { "v" } else { format.unwrap_or("t") };
                            let rid = id(&["r", &c.id, &s.name, &r.name, k]);
                            let open = self.expanded.contains(&rid);
                            // As in the old explorer: a "COLUMNS (n)" heading, then each
                            // column with its key badge and its type on the right. The
                            // label carries name, type and key, split when drawn.
                            let cols: Vec<TreeItem> = if open {
                                let label = if self.sampling.contains(&rid) { t("Loading fields…").to_string() } else { tr!("COLUMNS ({count})", count = r.columns.len()) };
                                let heading = TreeItem::new(id(&["h", &c.id, &s.name, &r.name]), label).disabled(true);
                                let stats = r.stats.as_ref().map(|s| {
                                    let date = chrono::DateTime::from_timestamp_millis(s.counted_at).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default();
                                    tr!("≈ {count} documents · {date}", count = s.rows, date = date)
                                });
                                let stats = stats.map(|label| TreeItem::new(id(&["h", &c.id, &s.name, &r.name, "rows"]), label).disabled(true));
                                let indexes = r.stats.as_ref().map(|s| {
                                    let label = s.indexes.as_ref().map_or_else(|| t("Indexes not available").to_string(), |i| tr!("COMPOSITE INDEXES ({count})", count = i.len()));
                                    let heading = TreeItem::new(id(&["h", &c.id, schema_name, &r.name, "indexes"]), label).disabled(true);
                                    let rows = s.indexes.iter().flatten().map(|i| TreeItem::new(id(&["i", &c.id, schema_name, &r.name, &i.name]), format!("{}{SEP}{SEP}", i.columns.join(", "))));
                                    std::iter::once(heading).chain(rows).collect::<Vec<_>>()
                                });
                                stats
                                    .into_iter()
                                    .chain(std::iter::once(heading))
                                    .chain(r.columns.iter().map(|col| {
                                        let key = if col.is_primary_key { "PK" } else if col.foreign_key_to.is_some() { "FK" } else { "" };
                                        let label = format!("{}{SEP}{}{SEP}{key}", col.name, col.data_type);
                                        TreeItem::new(id(&["k", &c.id, &s.name, &r.name, &col.name]), label)
                                    }))
                                    .chain(indexes.into_iter().flatten())
                                    .collect()
                            } else {
                                vec![]
                            };
                            TreeItem::new(rid, r.name.clone()).folder(true).children(cols).expanded(open)
                        })
                        .collect()
                };
                let tables = relations(RelationKind::Table);
                let views = relations(RelationKind::View);
                let functions: Vec<TreeItem> = s
                    .functions
                    .iter()
                    .filter(|f| filter.is_empty() || f.name.to_lowercase().contains(&filter))
                    .map(|f| TreeItem::new(id(&["f", &c.id, &s.name, &f.name]), f.name.clone()))
                    .collect();
                if (!filter.is_empty() || format_filter.is_some()) && tables.is_empty() && views.is_empty() && functions.is_empty() {
                    continue;
                }
                let mut groups = Vec::new();
                for (k, label, mut children) in [("t", t("Tables"), tables), ("v", t("Views"), views), ("f", t("Functions"), functions)] {
                    let gid = id(&["g", &c.id, &s.name, k]);
                    let open = !filter.is_empty() || self.expanded.contains(&gid);
                    let total = children.len();
                    let limit = self.limits.get(&gid).copied().unwrap_or(PAGE);
                    if total > limit {
                        children.truncate(limit);
                        let rest = total - limit;
                        children.push(TreeItem::new(id(&["m", &c.id, &s.name, k]), tr!("Show {count} more of {rest}", count = rest.min(PAGE), rest = rest)));
                    }
                    groups.push(TreeItem::new(gid, format!("{label} ({total})")).folder(true).children(children).expanded(open));
                }
                // A connection with one schema starts open; others are remembered.
                let open = !filter.is_empty() || self.expanded.contains(&sid) || (single && !self.collapsed.contains(&sid));
                items.push(TreeItem::new(sid, s.name.clone()).folder(true).children(groups).expanded(open));
            }
        }
        self.tree.update(cx, |t, cx| t.set_items(items, cx));
        cx.notify();
    }

    /// Reads the fields of a Firestore collection opened for the first time.
    fn sample(&mut self, rid: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let Node::Relation(c, s, r, _) = parse(&rid) else { return };
        let unknown = || Some(self.engine.catalog(&c).schemas.iter().find(|x| x.name == s)?.relations.iter().find(|x| x.name == r)?.columns.is_empty());
        if self.engine.connection(&c).is_none_or(|x| x.dialect != Dialect::Firestore) || unknown() != Some(true) || !self.sampling.insert(rid.clone()) {
            return;
        }
        let rx = self.engine.sample_columns(&c, &s, &r);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.sampling.remove(&rid);
                this.rebuild(cx);
                if let Ok(Err(e)) = result {
                    window.push_notification(format!("{r}: {e:#}"), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Counts a collection and reads its fields and indexes again.
    fn update_statistics(&mut self, rid: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let Node::Relation(c, s, r, _) = parse(&rid) else { return };
        if !self.sampling.insert(rid.clone()) {
            return;
        }
        self.rebuild(cx);
        let rx = self.engine.update_statistics(&c, &s, &r);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.sampling.remove(&rid);
                this.rebuild(cx);
                match result {
                    Ok(Ok(rows)) => window.push_notification(tr!("{name}: {count} documents", name = r, count = rows), cx),
                    Ok(Err(e)) => window.push_notification(format!("{r}: {e:#}"), cx),
                    Err(_) => {}
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn refresh(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.loading.insert(conn.clone()) {
            return;
        }
        self.rebuild(cx);
        let rx = self.engine.refresh_metadata(&conn);
        let label = self.engine.connection(&conn).map(|c| c.label).unwrap_or_default();
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.loading.remove(&conn);
                this.rebuild(cx);
                match result {
                    Ok(Ok(n)) => window.push_notification(tr!("{connection}: {count} tables and views loaded", connection = label, count = n), cx),
                    Ok(Err(e)) => window.push_notification(format!("{label}: {e:#}"), cx),
                    Err(_) => {}
                }
            })
            .ok();
        })
        .detach();
    }

    /// The sync button: asks first, except for DuckDB and S3, whose catalogs
    /// are local or a bucket listing (as the old app).
    fn confirm_refresh(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.engine.connection(&conn).is_some_and(|c| matches!(c.dialect, Dialect::DuckDb | Dialect::S3)) {
            self.refresh(conn, window, cx);
            return;
        }
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let alert = alert.centered();
            let refresh = {
                let (this, conn) = (this.clone(), conn.clone());
                move |window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    this.update(cx, |this, cx| this.refresh(conn.clone(), window, cx)).ok();
                }
            };
            let entered = refresh.clone();
            alert
                .title(t("Refresh metadata"))
                .description(t("Do you want to force refresh this connection's metadata?"))
                .on_ok(move |_, window, cx| {
                    entered(window, cx);
                    false
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("refresh-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("refresh-ok").primary().label(t("Refresh")).on_click(move |_, window, cx| refresh(window, cx))),
                )
        });
    }

    /// The prefixes with DuckLake data and no catalog, by bucket.
    fn show_ducklake(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        let groups = group_ducklake(&self.engine.catalog_notes(&conn).ducklake_candidates);
        let roots: Vec<String> = groups.iter().map(|(_, root, _)| root.clone()).collect();
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let dialog = dialog.centered();
            let muted = cx.theme().muted_foreground;
            let (this, conn, roots) = (this.clone(), conn.clone(), roots.clone());
            dialog
                .title(t("Possible DuckLake prefixes"))
                .width(px(720.))
                .child(
                    v_flex()
                        .id("ducklake-groups")
                        .gap_3()
                        .max_h(px(420.))
                        .overflow_y_scroll()
                        .child(div().text_sm().text_color(muted).child(t("Map a catalog to the lake root to identify its tables. Prefixes covered by a catalog leave this list.")))
                        .children(groups.iter().map(|(bucket, common, prefixes)| {
                            v_flex()
                                .gap_1()
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("{bucket} ({})", prefixes.len())))
                                .child(div().text_sm().text_color(muted).child(tr!("Lake root: {root}", root = common)))
                                .children(prefixes.iter().map(|p| div().pl_3().text_xs().font_family(cx.theme().mono_font_family.clone()).child(p.clone())))
                        })),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("ducklake-close").outline().label(t("Close")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("ducklake-configure").primary().label(t("Configure catalog")).on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            this.update(cx, |_, cx| cx.emit(ExplorerEvent::ConfigureDuckLake { conn: conn.clone(), roots: roots.clone() })).ok();
                        })),
                )
        });
    }

    /// Warnings over the search for S3: a listing cut short, DuckLake data
    /// with no catalog (where the old explorer showed them).
    fn render_s3_notes(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let conn = self.active.clone()?;
        if self.engine.connection(&conn)?.dialect != Dialect::S3 {
            return None;
        }
        let notes = self.engine.catalog_notes(&conn);
        if !notes.truncated && notes.ducklake_candidates.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let row = || h_flex().gap_2().items_start().px_2().py_1().rounded(theme.radius).bg(theme.warning.opacity(0.12)).text_xs();
        let warn = || Icon::new(Lucide::TriangleAlert).xsmall().text_color(theme.warning);
        Some(
            v_flex()
                .gap_1()
                .px_2()
                .pb_2()
                .when(notes.truncated, |el| {
                    el.child(row().child(warn()).child(div().flex_1().child(t("The S3 listing hit its size limit, so some tables may be missing."))))
                })
                .when(!notes.ducklake_candidates.is_empty(), |el| {
                    let count = notes.ducklake_candidates.len();
                    el.child(
                        row()
                            .items_center()
                            .child(warn())
                            .child(div().flex_1().min_w_0().child(tr!("{count} possible DuckLake prefixes without a catalog", count = count)))
                            .child(Button::new("ducklake-view").ghost().xsmall().label(t("View")).on_click(cx.listener(move |this, _, window, cx| {
                                this.show_ducklake(conn.clone(), window, cx);
                            }))),
                    )
                })
                .into_any_element(),
        )
    }

    /// The S3 format filter beside the search.
    fn render_format_filter(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let conn = self.active.as_ref()?;
        if self.engine.connection(conn)?.dialect != Dialect::S3 {
            return None;
        }
        let current = self.format_filter;
        let view = cx.entity().downgrade();
        let tip = tr!("Format: {format}", format = current.unwrap_or(t("All formats")));
        Some(
            Button::new("format-filter")
                .ghost()
                .small()
                .icon(Icon::new(Lucide::Funnel))
                .when(current.is_some(), |b| b.selected(true))
                .tooltip(tip)
                .dropdown_menu(move |menu, _, _| {
                    let set = |format: Option<&'static str>| {
                        let view = view.clone();
                        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                            view.update(cx, |this, cx| {
                                this.format_filter = format;
                                this.rebuild(cx);
                            })
                            .ok();
                        }
                    };
                    let mut menu = menu.item(PopupMenuItem::new(t("All formats")).checked(current.is_none()).on_click(set(None)));
                    for (name, _) in S3_FORMATS {
                        menu = menu.item(PopupMenuItem::new(name).checked(current == Some(name)).on_click(set(Some(name))));
                    }
                    menu
                })
                .into_any_element(),
        )
    }

    /// Reloads the tables of the DuckDB and S3 connections already loaded,
    /// after a dataset was added or removed.
    pub fn refresh_analysis(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_datasets(cx);
        for c in self.engine.connections() {
            if matches!(c.dialect, Dialect::DuckDb | Dialect::S3) && !self.engine.catalog(&c.id).schemas.is_empty() {
                self.refresh(c.id, window, cx);
            }
        }
    }

    /// Copies a CSV, Excel, Parquet or JSON file into the local datasets, and
    /// into `analysis`.
    pub fn import_file(&mut self, analysis: Option<i64>, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some(t("Import").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            this.update_in(cx, |this, window, cx| this.import_paths(paths, analysis, window, cx)).ok();
        })
        .detach();
    }

    /// Imports the files one by one; a CSV first asks for its delimiter and
    /// a workbook for its sheet.
    fn import_paths(&mut self, mut paths: Vec<std::path::PathBuf>, analysis: Option<i64>, window: &mut Window, cx: &mut Context<Self>) {
        if paths.is_empty() {
            self.refresh_analysis(window, cx);
            return;
        }
        let path = paths.remove(0);
        let is = |kind: &str| path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case(kind));
        let (csv, excel) = (is("csv") || is("tsv"), is("xlsx"));
        let this = cx.entity().downgrade();
        let engine = self.engine.clone();
        let preview_path = path.clone();
        let import = Rc::new(move |options: omni_engine::FileOptions, window: &mut Window, cx: &mut App| {
            let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("dataset").to_string();
            let rx = engine.import_file(path.clone(), &name, options, Default::default());
            let (this, path, rest) = (this.clone(), path.clone(), paths.clone());
            window
                .spawn(cx, async move |cx| {
                    let result = rx.await;
                    this.update_in(cx, |this, window, cx| {
                        match result {
                            Ok(Ok(d)) => {
                                window.push_notification(tr!("{file} imported: {count} rows as {name}", file = path.display(), count = d.row_count, name = d.relation_name), cx);
                                if let Some(Err(e)) = analysis.map(|a| this.engine.store().link_dataset(a, &d.id)) {
                                    window.push_notification(format!("{e:#}"), cx);
                                }
                            }
                            Ok(Err(e)) => window.push_notification(format!("{}: {e:#}", path.display()), cx),
                            Err(_) => {}
                        }
                        this.import_paths(rest, analysis, window, cx);
                    })
                    .ok();
                })
                .detach();
        });
        if csv {
            let on_done: crate::csv_dialog::OnDelimiter = Rc::new(move |d, window, cx| import(omni_engine::FileOptions { delimiter: Some(d), ..Default::default() }, window, cx));
            crate::csv_dialog::CsvOptions::open(self.engine.clone(), Some(preview_path), on_done, window, cx);
        } else if excel {
            let on_done: crate::excel_dialog::OnExcel = Rc::new(move |excel, window, cx| import(omni_engine::FileOptions { excel, ..Default::default() }, window, cx));
            crate::excel_dialog::ExcelImport::open(self.engine.clone(), preview_path, on_done, window, cx);
        } else {
            import(Default::default(), window, cx);
        }
    }

    fn drop_dataset(&mut self, relation: String, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let engine = self.engine.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let alert = alert.centered();
            let (this, relation, engine) = (this.clone(), relation.clone(), engine.clone());
            let title = tr!("Delete dataset “{name}”?", name = relation);
            let delete = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
                window.close_dialog(cx);
                let rx = engine.drop_dataset(&relation);
                let this = this.clone();
                window
                    .spawn(cx, async move |cx| {
                        let result = rx.await;
                        this.update_in(cx, |this, window, cx| {
                            if let Ok(Err(e)) = result {
                                window.push_notification(format!("{e:#}"), cx);
                            }
                            this.refresh_analysis(window, cx);
                        })
                        .ok();
                    })
                    .detach();
            });
            let entered = delete.clone();
            alert
                .title(title)
                .on_ok(move |_, window, cx| {
                    entered(window, cx);
                    false
                })
                .description(t("Its rows are removed from local.duckdb. The source it came from is not touched."))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("drop-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("drop-ok").danger().label(t("Delete")).on_click(move |_, window, cx| delete(window, cx))),
                )
        });
    }

    fn select_sql(dialect: Dialect, schema: &str, rel: &str) -> String {
        let target = table_name(dialect, schema, rel);
        match dialect {
            Dialect::MongoDb => serde_json::to_string_pretty(
                &serde_json::json!({ "database": schema, "collection": rel, "operation": "find", "filter": {} }),
            )
            .unwrap_or_default(),
            Dialect::SqlServer => format!("SELECT TOP 100 * FROM {target}"),
            Dialect::Oracle | Dialect::Db2 => format!("SELECT * FROM {target} FETCH FIRST 100 ROWS ONLY"),
            _ => format!("SELECT * FROM {target} LIMIT 100"),
        }
    }

    fn show_definition(&mut self, conn: String, kind: DefinitionKind, schema: String, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let rx = self.engine.definition(&conn, kind, &schema, &name);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |_, window, cx| match result {
                Ok(Ok(text)) => cx.emit(ExplorerEvent::NewQuery { conn, title: format!("{name} DDL"), sql: text }),
                Ok(Err(e)) => window.push_notification(format!("{e:#}"), cx),
                Err(_) => {}
            })
            .ok();
        })
        .detach();
    }

    pub fn delete_connection(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        let label = self.engine.connection(&conn).map(|c| c.label).unwrap_or_default();
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let alert = alert.centered();
            let (this, conn) = (this.clone(), conn.clone());
            alert
                .title(tr!("Delete connection “{name}”?", name = label))
                .description(t("Its saved password and cached metadata are removed too. Your databases are not touched."))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("del-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("del-ok").danger().label(t("Delete")).on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            this.update(cx, |this, cx| {
                                if let Err(e) = this.engine.delete_connection(&conn) {
                                    window.push_notification(format!("{e:#}"), cx);
                                }
                                this.rebuild(cx);
                            })
                            .ok();
                        })),
                )
        });
    }

    fn activate(&mut self, node_id: &str, double: bool, window: &mut Window, cx: &mut Context<Self>) {
        match parse(node_id) {
            Node::Placeholder(c) => self.refresh(c, window, cx),
            Node::More(gid) => {
                *self.limits.entry(gid).or_insert(PAGE) += PAGE;
                self.rebuild(cx);
            }
            Node::Relation(c, s, r, _) if double => {
                let dialect = self.engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
                cx.emit(ExplorerEvent::NewQuery { conn: c, title: r.clone(), sql: Self::select_sql(dialect, &s, &r) });
            }
            _ => {}
        }
    }

    /// A table or view's name, qualified and quoted for its database, into the active editor.
    fn insert_name(&mut self, node_id: &str, cx: &mut Context<Self>) {
        let Node::Relation(c, s, r, _) = parse(node_id) else { return };
        let dialect = self.engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
        cx.emit(ExplorerEvent::InsertText(table_name(dialect, &s, &r)));
    }

    /// Shows the first rows of a local dataset in a new tab of the DuckDB connection.
    pub fn open_dataset(&mut self, relation: String, window: &mut Window, cx: &mut Context<Self>) {
        let duck = match self.engine.local_analysis_connection(t("Local analysis")) {
            Ok(c) => c,
            Err(e) => {
                window.push_notification(format!("{e:#}"), cx);
                return;
            }
        };
        let sql = Self::select_sql(Dialect::DuckDb, "main", &relation);
        cx.emit(ExplorerEvent::ShowRows { conn: duck.id, title: relation, sql });
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let synced = self.active.as_ref().map(|c| match self.engine.synced_at(c) {
            Some(ms) => (tr!("synced {age}", age = crate::chrome::age(ms)), omni_engine::omni_store::now_ms() - ms > 24 * 3_600_000),
            None => (t("not synced").to_string(), true),
        });
        let loading = self.active.as_ref().is_some_and(|c| self.loading.contains(c));
        h_flex()
            .h(px(36.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .child(Icon::new(IconName::ChevronDown).xsmall().text_color(theme.muted_foreground))
            .child(div().flex_1().text_xs().font_weight(FontWeight::BOLD).text_color(theme.muted_foreground).child(t("Objects").to_uppercase()))
            .children(synced.map(|(text, stale)| {
                h_flex()
                    .gap_1()
                    .text_xs()
                    .text_color(if stale { theme.warning } else { theme.muted_foreground })
                    .when(stale, |el| el.child(Icon::new(Lucide::TriangleAlert).xsmall()))
                    .child(text)
            }))
            .when_some(self.active.clone(), |el, conn| {
                if loading {
                    // The button's own size, so the header does not move.
                    return el.child(
                        div()
                            .id("syncing")
                            .size(px(20.))
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new(t("Loading metadata…")).build(window, cx))
                            .child(crate::loading::loading_disc("syncing-disc", px(18.))),
                    );
                }
                el.child(
                    Button::new("sync")
                        .ghost()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .tooltip(t("Sync metadata"))
                        .on_click(cx.listener(move |this, _, window, cx| this.confirm_refresh(conn.clone(), window, cx))),
                )
            })
    }

    /// What a dialog calls after changing an analysis.
    fn analysis_changed(cx: &mut Context<Self>) -> crate::analyses::OnSaved {
        let this = cx.entity().downgrade();
        Rc::new(move |_, _, cx| {
            this.update(cx, |this, cx| this.load_datasets(cx)).ok();
        })
    }

    fn new_analysis(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let created: crate::analyses::OnSaved = Rc::new(move |id, _, cx| {
            this.update(cx, |this, cx| {
                this.load_datasets(cx);
                cx.emit(ExplorerEvent::OpenAnalysis(id));
            })
            .ok();
        });
        crate::analyses::edit(self.engine.clone(), None, created, window, cx);
    }

    /// A line of the analyses' list.
    fn analysis_row(id: (&'static str, usize), indent: bool, icon: Lucide, label: String, cx: &App) -> Stateful<Div> {
        let theme = cx.theme();
        h_flex()
            .id(id)
            .role(Role::Button)
            .aria_label(label.clone())
            .px_3()
            .when(indent, |el| el.pl(px(34.)))
            .py_1()
            .gap_2()
            .text_sm()
            .cursor_pointer()
            .hover(|s| s.bg(theme.list_hover))
            .child(Icon::new(icon).small().text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().truncate().child(label))
    }

    /// A dataset, under `analysis` or on its own. `key` is its place in the list.
    fn dataset_row(&self, key: usize, d: &DatasetRef, analysis: Option<i64>, indent: bool, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let relation = d.relation_name.clone();
        let (menu_relation, menu_id) = (d.relation_name.clone(), d.id.clone());
        Self::analysis_row(("dataset", key), indent, Lucide::Table, d.relation_name.clone(), cx)
            .child(div().flex_shrink_0().text_xs().text_color(cx.theme().muted_foreground).child(tr!("{count} rows", count = d.row_count)))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                // The second click of a double click opens nothing more.
                if event.click_count() <= 1 {
                    this.open_dataset(relation.clone(), window, cx);
                }
            }))
            .context_menu(move |menu, _, _| {
                let (add, unlink, drop) = (view.clone(), view.clone(), view.clone());
                let (relation, dropped) = (menu_relation.clone(), menu_relation.clone());
                let (id, unlinked) = (menu_id.clone(), menu_id.clone());
                menu.item(PopupMenuItem::new(t("Add to an analysis…")).on_click(move |_, window, cx| {
                    add.update(cx, |this, cx| {
                        let item = crate::analyses::Item::Dataset { id: id.clone(), relation: relation.clone() };
                        let changed = Self::analysis_changed(cx);
                        crate::analyses::add_to(this.engine.clone(), item, None, changed, window, cx);
                    })
                    .ok();
                }))
                .when_some(analysis, |menu, analysis| {
                    menu.item(PopupMenuItem::new(t("Remove from this analysis")).on_click(move |_, window, cx| {
                        unlink.update(cx, |this, cx| match this.engine.store().unlink_dataset(analysis, &unlinked) {
                            Ok(()) => this.load_datasets(cx),
                            Err(e) => window.push_notification(format!("{e:#}"), cx),
                        })
                        .ok();
                    }))
                })
                .separator()
                .item(PopupMenuItem::new(t("Delete dataset…")).danger().on_click(move |_, window, cx| {
                    drop.update(cx, |this, cx| this.drop_dataset(dropped.clone(), window, cx)).ok();
                }))
            })
            .into_any_element()
    }

    /// The name of an analysis, or of the group of datasets without one.
    fn group_row(&self, key: usize, analysis: Option<&Analysis>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = analysis.map(|a| a.id);
        let open = self.open_analyses.contains(&id);
        let label = analysis.map_or_else(|| t("Data without an analysis").to_string(), |a| a.title.clone());
        let toggle = Button::new(("analysis-expand", key))
            .ghost()
            .xsmall()
            .icon(Icon::new(if open { Lucide::ChevronDown } else { Lucide::ChevronRight }))
            .accessibility_label(tr!("Show or hide {name}", name = label))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_group(id, cx);
            }));
        let row = h_flex()
            .id(("analysis", key))
            .role(Role::Button)
            .aria_label(label.clone())
            .mx_1()
            .px_1()
            .py_1()
            .gap_1()
            .text_sm()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(theme.list_hover))
            .child(toggle);
        let Some(a) = analysis.cloned() else {
            return row
                .text_color(theme.muted_foreground)
                .child(div().flex_1().min_w_0().truncate().child(label))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(None, cx)))
                .into_any_element();
        };
        let view = cx.entity().downgrade();
        let opened = a.id;
        row.font_weight(FontWeight::SEMIBOLD)
            .when(open, |el| el.bg(crate::chrome::amber().opacity(0.16)))
            .child(Icon::new(Lucide::ChartPie).small().text_color(crate::chrome::amber()))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.click_count() <= 1 {
                    this.open_analyses.insert(Some(opened));
                    cx.emit(ExplorerEvent::OpenAnalysis(opened));
                    cx.notify();
                }
            }))
            .context_menu(move |menu, _, _| {
                let (v1, v2, v3) = (view.clone(), view.clone(), view.clone());
                let (edited, deleted, id) = (a.clone(), a.clone(), a.id);
                menu.item(PopupMenuItem::new(t("Edit…")).on_click(move |_, window, cx| {
                    v1.update(cx, |this, cx| {
                        let changed = Self::analysis_changed(cx);
                        crate::analyses::edit(this.engine.clone(), Some(edited.clone()), changed, window, cx);
                    })
                    .ok();
                }))
                .item(PopupMenuItem::new(t("Import a file into it…")).on_click(move |_, window, cx| {
                    v2.update(cx, |this, cx| this.import_file(Some(id), window, cx)).ok();
                }))
                .separator()
                .item(PopupMenuItem::new(t("Delete analysis…")).danger().on_click(move |_, window, cx| {
                    v3.update(cx, |this, cx| {
                        let changed = Self::analysis_changed(cx);
                        crate::analyses::confirm_delete(this.engine.clone(), &deleted, changed, window, cx);
                    })
                    .ok();
                }))
            })
            .into_any_element()
    }

    fn toggle_group(&mut self, id: Option<i64>, cx: &mut Context<Self>) {
        if !self.open_analyses.remove(&id) {
            self.open_analyses.insert(id);
        }
        cx.notify();
    }

    /// Each analysis with its queries and datasets, then the datasets of none.
    fn analysis_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows: Vec<AnyElement> = vec![];
        for a in &self.analyses {
            rows.push(self.group_row(rows.len(), Some(a), cx));
            if !self.open_analyses.contains(&Some(a.id)) {
                continue;
            }
            for q in &a.queries {
                let (open, deleted, analysis, view) = (q.clone(), q.clone(), a.id, cx.entity().downgrade());
                let row = Self::analysis_row(("saved-query", rows.len()), true, Lucide::FileText, q.title.clone(), cx)
                    .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                        if event.click_count() <= 1 {
                            cx.emit(ExplorerEvent::OpenSavedQuery { title: open.title.clone(), sql: open.sql.clone(), conn: open.connection_id.clone() });
                        }
                    }))
                    .context_menu(move |menu, _, _| {
                        let (view, deleted) = (view.clone(), deleted.clone());
                        menu.item(PopupMenuItem::new(t("Delete query…")).danger().on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| {
                                let changed = Self::analysis_changed(cx);
                                crate::analyses::confirm_delete_query(this.engine.clone(), analysis, &deleted, changed, window, cx);
                            })
                            .ok();
                        }))
                    });
                rows.push(row.into_any_element());
            }
            for d in crate::analyses::datasets_of(a, &self.datasets) {
                rows.push(self.dataset_row(rows.len(), &d, Some(a.id), true, cx));
            }
        }
        let loose: Vec<&DatasetRef> = self.datasets.iter().filter(|d| !self.analyses.iter().any(|a| a.datasets.contains(&d.id))).collect();
        // Without analyses the datasets need no group.
        let grouped = !self.analyses.is_empty();
        if grouped && !loose.is_empty() {
            rows.push(self.group_row(rows.len(), None, cx));
        }
        if !grouped || self.open_analyses.contains(&None) {
            for d in loose {
                rows.push(self.dataset_row(rows.len(), d, None, grouped, cx));
            }
        }
        rows
    }

    fn render_analysis(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let open = self.analysis_open;
        let rows = if open { self.analysis_rows(cx) } else { vec![] };
        let view = cx.entity().downgrade();
        let count = if self.analyses.is_empty() { self.datasets.len() } else { self.analyses.len() };
        v_flex()
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border)
            .when(open, |el| el.max_h(relative(0.5)))
            .child(
                h_flex()
                    .id("analysis-toggle")
                    .h(px(36.))
                    .flex_shrink_0()
                    .px_3()
                    .gap_2()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.analysis_open = !this.analysis_open;
                        cx.notify();
                    }))
                    .child(Icon::new(if open { Lucide::ChevronDown } else { Lucide::ChevronRight }).xsmall().text_color(theme.muted_foreground))
                    .child(div().flex_1().text_xs().font_weight(FontWeight::BOLD).text_color(theme.muted_foreground).child(t("Analyses").to_uppercase()))
                    .when(count > 0, |el| el.child(div().text_xs().text_color(theme.muted_foreground).child(count.to_string())))
                    .child(div().id("analysis-add").on_click(|_, _, cx| cx.stop_propagation()).child(
                        Button::new("import-file").ghost().xsmall().icon(IconName::Plus).tooltip(t("New analysis or import a file")).dropdown_menu(move |menu, _, _| {
                            let (v1, v2) = (view.clone(), view.clone());
                            menu.item(PopupMenuItem::new(t("New analysis…")).on_click(move |_, window, cx| {
                                v1.update(cx, |this, cx| this.new_analysis(window, cx)).ok();
                            }))
                            .item(PopupMenuItem::new(t("Import a CSV, Excel, Parquet or JSON file…")).on_click(move |_, window, cx| {
                                v2.update(cx, |this, cx| this.import_file(None, window, cx)).ok();
                            }))
                        }),
                    )),
            )
            .when(open, |el| {
                el.child(div().id("datasets").flex_1().min_h_0().overflow_y_scroll().pb_2().child(if rows.is_empty() {
                    div().px_3().py_1().text_xs().text_color(theme.muted_foreground).child(t("No analyses or data yet. Create an analysis, import a file, or send a result with Analyze locally.")).into_any_element()
                } else {
                    v_flex().children(rows).into_any_element()
                }))
            })
    }
}

impl Render for Explorer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let menu_view = view.clone();
        let engine = self.engine.clone();
        let header = self.render_header(cx);
        let analysis = self.render_analysis(cx);
        let body: AnyElement = if self.active.is_none() {
            v_flex()
                .flex_1()
                .p_3()
                .gap_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(t("This tab has no connection. Pick one in the connection menu at the top."))
                .child(
                    Button::new("new-conn")
                        .outline()
                        .small()
                        .icon(IconName::Plus)
                        .label(t("New connection"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ExplorerEvent::NewConnection))),
                )
                .into_any_element()
        } else if self.active.as_ref().is_some_and(|c| self.loading.contains(c) && self.engine.catalog(c).schemas.is_empty()) {
            // The first sync: there is no list to keep on screen.
            div()
                .flex_1()
                .min_h_0()
                .child(crate::loading::loading_panel("loading-objects", t("Loading metadata…"), cx.theme().muted_foreground))
                .into_any_element()
        } else {
            div()
                .id("objects")
                // The tree itself takes no name.
                .role(Role::Group)
                .aria_label(t("Objects"))
                .flex_1()
                .min_h_0()
                .child(
                    tree(&self.tree, move |ix, entry, _selected, _, cx| {
                        let item = entry.item();
                        let node = parse(&item.id);
                        let theme = cx.theme();
                        let icon: Option<Icon> = match &node {
                            Node::Schema(..) => Some(Icon::new(Lucide::Database)),
                            Node::Category(.., 'v') => Some(Icon::new(IconName::Eye)),
                            Node::Category(.., 'f') => Some(Icon::new(Lucide::SquareFunction)),
                            Node::Category(..) => Some(Icon::new(Lucide::Grid3x3)),
                            Node::Relation(.., RelationKind::View) => Some(Icon::new(IconName::Eye)),
                            // An S3 table's id ends with its format's code.
                            Node::Relation(..) => Some(Icon::new(item.id.rsplit(SEP).next().and_then(format_icon).unwrap_or(Lucide::Table))),
                            Node::Function(..) => Some(Icon::new(Lucide::SquareFunction)),
                            Node::Column | Node::Heading => None,
                            // Disabled while its sync runs, which shows the disk instead.
                            Node::Placeholder(_) => (!item.is_disabled()).then(|| Icon::new(IconName::RefreshCw)),
                            Node::More(_) => Some(Icon::new(IconName::Ellipsis)),
                        };
                        let format = matches!(node, Node::Relation(..))
                            .then(|| item.id.rsplit(SEP).next().and_then(|code| S3_FORMATS.iter().find(|(_, c)| *c == code)).map(|(name, _)| *name))
                            .flatten();
                        let node_id = item.id.clone();
                        let view = view.clone();
                        let bold = matches!(node, Node::Schema(..));
                        let content: AnyElement = match &node {
                            Node::Heading => div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.muted_foreground)
                                .child(item.label.clone())
                                .into_any_element(),
                            Node::Column => {
                                let mut parts = item.label.split(SEP);
                                let (name, data_type, key) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                                let badge = (!key.is_empty()).then(|| {
                                    let color = if key == "PK" { rgb(0xe5534b) } else { rgb(0x4b8bd6) };
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .rounded_sm()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(color)
                                        .bg(Hsla::from(color).opacity(0.15))
                                        .child(key.to_string())
                                });
                                // The name keeps its room; a long type is cut first.
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .gap_1p5()
                                    .text_sm()
                                    .children(badge)
                                    .when(key.is_empty(), |el| el.child(div().w(px(22.)).flex_shrink_0()))
                                    .child(div().flex_shrink_0().max_w(px(150.)).truncate().child(name.to_string()))
                                    .child(div().flex_1().min_w_0())
                                    .child(div().flex_shrink_1().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(short_type(data_type)))
                                    .into_any_element()
                            }
                            _ => h_flex()
                                .w_full()
                                .min_w_0()
                                .gap_1p5()
                                .text_sm()
                                .when(bold, |el| el.font_weight(FontWeight::SEMIBOLD))
                                .when(matches!(node, Node::More(_)), |el| el.text_color(theme.muted_foreground))
                                .when(matches!(node, Node::Placeholder(_)) && item.is_disabled(), |el| {
                                    el.child(crate::loading::loading_disc("loading-row", px(16.)))
                                })
                                .children(icon.map(|i| i.small().flex_shrink_0().text_color(theme.muted_foreground)))
                                .child({
                                    // Nested folders share a long prefix: cut the middle, so both ends show.
                                    let label = item.label.clone();
                                    let named = matches!(node, Node::Schema(..) | Node::Relation(..) | Node::Function(..));
                                    div()
                                        .id(("explorer-label", ix))
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis_middle()
                                        .child(item.label.clone())
                                        .when(named, |el| {
                                            el.tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(label.clone()).build(window, cx))
                                        })
                                })
                                .when_some(format, |el, f| el.child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(f)))
                                .into_any_element(),
                        };
                        // A chevron on folders (a spacer elsewhere keeps the labels aligned).
                        let chevron = div().w(px(12.)).flex_shrink_0().when(entry.is_folder(), |el| {
                            el.child(Icon::new(if entry.is_expanded() { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall().text_color(theme.muted_foreground))
                        });
                        // Tables and views: open and insert-into-editor on hover, as in the old app.
                        let quick = matches!(node, Node::Relation(..)).then(|| {
                            let (open_view, insert_view, open_id, insert_id) = (view.clone(), view.clone(), node_id.clone(), node_id.clone());
                            h_flex()
                                .flex_shrink_0()
                                .invisible()
                                .group_hover("explorer-row", |s| s.visible())
                                .child(Button::new(("explorer-open", ix)).ghost().xsmall().icon(Icon::new(IconName::ExternalLink)).tooltip(t("Open in a new tab")).on_click(
                                    move |_, window, cx| {
                                        // Not also a click on the row (which would expand it).
                                        cx.stop_propagation();
                                        open_view.update(cx, |this, cx| this.activate(&open_id, true, window, cx)).ok();
                                    },
                                ))
                                .child(Button::new(("explorer-insert", ix)).ghost().xsmall().icon(Icon::new(Lucide::TextCursorInput)).tooltip(t("Insert name in the editor")).on_click(
                                    move |_, _, cx| {
                                        cx.stop_propagation();
                                        insert_view.update(cx, |this, cx| this.insert_name(&insert_id, cx)).ok();
                                    },
                                ))
                        });
                        ListItem::new(ix)
                            .pl(px(4. + entry.depth() as f32 * 14.))
                            .pr_1()
                            .child(
                                h_flex()
                                    .id(("explorer-row", ix))
                                    .group("explorer-row")
                                    .w_full()
                                    .min_w_0()
                                    .gap_1()
                                    .child(chevron)
                                    .child(div().flex_1().min_w_0().overflow_hidden().child(content))
                                    .children(quick),
                            )
                            .on_click(move |event: &ClickEvent, window, cx| {
                                let double = event.click_count() >= 2;
                                view.update(cx, |this, cx| this.activate(&node_id, double, window, cx)).ok();
                            })
                    })
                    .context_menu(move |_, entry, menu, _, _| {
                        let view = menu_view.clone();
                        let node = parse(&entry.item().id);
                        match node {
                            Node::Relation(c, s, r, kind) => {
                                let dialect = engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
                                let sql = Explorer::select_sql(dialect, &s, &r);
                                let (v1, v2) = (view.clone(), view.clone());
                                let (c1, c2, s2, r1, r2) = (c.clone(), c.clone(), s.clone(), r.clone(), r.clone());
                                let qualified = table_name(dialect, &s, &r);
                                let (v4, rid) = (view.clone(), entry.item().id.clone());
                                // A dataset: a table of the DuckDB connection, or under `local` in an S3 one.
                                let dataset = (dialect == Dialect::DuckDb || (dialect == Dialect::S3 && s == "local")).then(|| r.clone());
                                let v3 = view.clone();
                                menu.item(PopupMenuItem::new(t("Select top 100")).on_click(move |_, _, cx| {
                                    v1.update(cx, |_, cx| cx.emit(ExplorerEvent::NewQuery { conn: c1.clone(), title: r1.clone(), sql: sql.clone() })).ok();
                                }))
                                .when_some(dataset, |menu, relation| {
                                    menu.item(PopupMenuItem::new(t("Delete dataset…")).danger().on_click(move |_, window, cx| {
                                        v3.update(cx, |this, cx| this.drop_dataset(relation.clone(), window, cx)).ok();
                                    }))
                                })
                                .when(dialect != Dialect::Firestore, |menu| {
                                    menu.item(PopupMenuItem::new(t("Show DDL")).on_click(move |_, window, cx| {
                                        let kind = if kind == RelationKind::View { DefinitionKind::View } else { DefinitionKind::Table };
                                        v2.update(cx, |this, cx| this.show_definition(c2.clone(), kind, s2.clone(), r2.clone(), window, cx)).ok();
                                    }))
                                })
                                .when(dialect == Dialect::Firestore, |menu| {
                                    menu.item(PopupMenuItem::new(t("Update statistics")).on_click(move |_, window, cx| {
                                        v4.update(cx, |this, cx| this.update_statistics(rid.clone(), window, cx)).ok();
                                    }))
                                })
                                .item(PopupMenuItem::new(t("Copy name")).on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(qualified.clone()));
                                }))
                                .when(dialect == Dialect::S3 && s != "local", |menu| {
                                    let (engine, c, s, r) = (engine.clone(), c.clone(), s.clone(), r.clone());
                                    // The explorer shows "<format> · <uri>" as the table's description.
                                    let format = engine
                                        .catalog(&c)
                                        .schemas
                                        .iter()
                                        .find(|x| x.name == s)
                                        .and_then(|x| x.relations.iter().find(|t| t.name == r))
                                        .and_then(|t| t.description.clone())
                                        .and_then(|d| d.split(" · ").next().map(str::to_string))
                                        .unwrap_or_default();
                                    menu.item(PopupMenuItem::new(t("Table info…")).on_click(move |_, window, cx| {
                                        crate::info_dialogs::S3Info::open(engine.clone(), c.clone(), s.clone(), r.clone(), format.clone(), window, cx);
                                    }))
                                })
                                .when(dumpable(dialect) && kind == RelationKind::Table, |menu| {
                                    let (engine, c, s, r) = (engine.clone(), c.clone(), s.clone(), r.clone());
                                    let open = open_sql(view.clone(), c.clone());
                                    menu.item(PopupMenuItem::new(t("Structure…")).on_click(move |_, window, cx| {
                                        crate::table_dialogs::TableDialog::structure(engine.clone(), c.clone(), s.clone(), r.clone(), open.clone(), window, cx);
                                    }))
                                })
                                .when(dumpable(dialect) && kind == RelationKind::Table, |menu| {
                                    let engine = engine.clone();
                                    menu.item(PopupMenuItem::new(t("Dump…")).on_click(move |_, window, cx| {
                                        crate::dump_dialog::DumpDialog::open(engine.clone(), c.clone(), s.clone(), Some(r.clone()), window, cx);
                                    }))
                                })
                            }
                            Node::Function(c, s, f) => {
                                let dialect = engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
                                let qualified = format!("{}.{}", omni_sql::SqlDialect::get(dialect).ident(&s, true), omni_sql::SqlDialect::get(dialect).ident(&f, true));
                                let procedure = engine
                                    .catalog(&c)
                                    .schemas
                                    .iter()
                                    .find(|x| x.name == s)
                                    .and_then(|x| x.functions.iter().find(|x| x.name == f))
                                    .is_some_and(|x| x.kind == omni_core::FunctionKind::Procedure);
                                menu.item(PopupMenuItem::new(t("Show DDL")).on_click(move |_, window, cx| {
                                    let kind = if procedure { DefinitionKind::Procedure } else { DefinitionKind::Function };
                                    view.update(cx, |this, cx| this.show_definition(c.clone(), kind, s.clone(), f.clone(), window, cx)).ok();
                                }))
                                .item(PopupMenuItem::new(t("Copy name")).on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(qualified.clone()));
                                }))
                            }
                            Node::Schema(c, s) if engine.connection(&c).is_some_and(|x| dumpable(x.dialect)) => {
                                let dialect = engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
                                let (e1, c1, s1) = (engine.clone(), c.clone(), s.clone());
                                let open = open_sql(view.clone(), c.clone());
                                menu.item(PopupMenuItem::new(t("Create table…")).on_click(move |_, window, cx| {
                                    crate::table_dialogs::TableDialog::create(dialect, s.clone(), open.clone(), window, cx);
                                }))
                                .item(PopupMenuItem::new(t("Dump schema…")).on_click(move |_, window, cx| {
                                    crate::dump_dialog::DumpDialog::open(e1.clone(), c1.clone(), s1.clone(), None, window, cx);
                                }))
                            }
                            _ => menu,
                        }
                    }),
                )
                .into_any_element()
        };
        let notes = self.render_s3_notes(cx);
        let format_filter = self.render_format_filter(cx);
        v_flex()
            .size_full()
            .child(header)
            .children(notes)
            .when(self.active.is_some(), |el| {
                el.child(
                    h_flex()
                        .gap_1()
                        .px_2()
                        .pb_2()
                        .child(div().flex_1().min_w_0().child(Input::new(&self.filter).small().cleanable(true).prefix(Icon::new(Lucide::Search).small()).suffix(div().text_xs().text_color(cx.theme().muted_foreground).child(t("Ctrl+P")))))
                        .children(format_filter),
                )
            })
            .child(body)
            .child(analysis)
    }
}

#[cfg(test)]
mod tests {
    use super::{group_ducklake, s3_format};

    #[test]
    fn ducklake_prefixes_group_by_bucket_with_their_lake_root() {
        let prefixes: Vec<String> = ["s3://b/lake/main/orders", "s3://a/x", "s3://b/lake/main/items", "s3://b/lake/main/orders", "s3://b/lake/sales/x"]
            .map(String::from)
            .to_vec();
        let groups = group_ducklake(&prefixes);
        assert_eq!(groups.len(), 2);
        // `<root>/<schema>/<table>`: a directory right under the bucket has the bucket as root.
        assert_eq!((groups[0].0.as_str(), groups[0].1.as_str()), ("s3://a", "s3://a"));
        assert_eq!(groups[0].2, ["s3://a/x"]);
        assert_eq!(groups[1].1, "s3://b/lake");
        assert_eq!(groups[1].2, ["s3://b/lake/main/items", "s3://b/lake/main/orders", "s3://b/lake/sales/x"]);
        let fixture = group_ducklake(&["s3://omni-test/ducklake/data/main/orders".to_string()]);
        assert_eq!(fixture[0].1, "s3://omni-test/ducklake/data");
    }

    #[test]
    fn firestore_collections_go_without_the_database() {
        use super::{table_name, Dialect};
        assert_eq!(table_name(Dialect::Firestore, "(default)", "users"), "users");
        assert_eq!(table_name(Dialect::Firestore, "(default)", "my-users"), "\"my-users\"");
        assert_eq!(table_name(Dialect::Postgres, "public", "users"), "public.users");
    }

    #[test]
    fn s3_tables_are_known_by_the_format_in_their_description() {
        assert_eq!(s3_format(Some("Delta · s3://b/t")), Some("Delta"));
        assert_eq!(s3_format(Some("DuckLake · s3://b/l")), Some("DuckLake"));
        assert_eq!(s3_format(Some("a comment")), None);
        assert_eq!(s3_format(None), None);
    }
}
