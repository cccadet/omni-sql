//! The explorer: groups → connections → schemas → tables/views → columns,
//! from each connection's cached catalog. Columns are added when a table is
//! expanded, so large catalogs stay cheap.

use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tree::{tree, TreeEvent, TreeItem, TreeState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use omni_core::{ConnectionConfig, DefinitionKind, Dialect, RelationKind};
use omni_engine::Engine;

const SEP: char = '\u{1}';

pub enum ExplorerEvent {
    /// Use this connection in the active tab.
    Use(String),
    /// Open a new tab with this SQL on this connection.
    NewQuery { conn: String, title: String, sql: String },
    NewConnection,
    EditConnection(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Group,
    Connection(String),
    Schema(String, String),
    Relation(String, String, String, RelationKind),
    Column,
    Placeholder(String),
}

fn parse(id: &str) -> Node {
    let parts: Vec<&str> = id.splitn(5, SEP).collect();
    match parts.as_slice() {
        ["g", ..] => Node::Group,
        ["c", c] => Node::Connection(c.to_string()),
        ["s", c, s] => Node::Schema(c.to_string(), s.to_string()),
        ["r", c, s, r, k] => Node::Relation(
            c.to_string(),
            s.to_string(),
            r.to_string(),
            if *k == "v" { RelationKind::View } else { RelationKind::Table },
        ),
        ["x", c] => Node::Placeholder(c.to_string()),
        _ => Node::Column,
    }
}

/// Opens generated SQL in a new tab on `conn`.
fn open_sql(view: WeakEntity<Explorer>, conn: String) -> crate::table_dialogs::OpenSql {
    Rc::new(move |title, sql, _, cx| {
        view.update(cx, |_, cx| cx.emit(ExplorerEvent::NewQuery { conn: conn.clone(), title, sql })).ok();
    })
}

/// Connections a SQL dump can read from.
fn dumpable(d: Dialect) -> bool {
    !matches!(d, Dialect::MongoDb | Dialect::S3 | Dialect::DuckDb)
}

fn id(parts: &[&str]) -> SharedString {
    parts.join(&SEP.to_string()).into()
}

pub struct Explorer {
    engine: Engine,
    tree: Entity<TreeState>,
    filter: Entity<InputState>,
    expanded: HashSet<SharedString>,
    collapsed: HashSet<SharedString>,
    loading: HashSet<String>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ExplorerEvent> for Explorer {}

impl Explorer {
    pub fn new(engine: Engine, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tables"));
        let subs = vec![
            cx.subscribe(&tree, |this, _, event: &TreeEvent, cx| {
                match event {
                    TreeEvent::Expanded(id) => {
                        this.collapsed.remove(id);
                        this.expanded.insert(id.clone());
                        if matches!(parse(id), Node::Relation(..)) {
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
        let mut this = Self { engine, tree, filter, expanded: HashSet::new(), collapsed: HashSet::new(), loading: HashSet::new(), _subs: subs };
        this.rebuild(cx);
        this
    }

    pub fn rebuild(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).value().to_lowercase();
        let groups = self.engine.store().groups().unwrap_or_default();
        let conns = self.engine.connections();
        let conn_item = |c: &ConnectionConfig| -> TreeItem {
            let cid = id(&["c", &c.id]);
            let catalog = self.engine.catalog(&c.id);
            let mut children = Vec::new();
            if self.loading.contains(&c.id) {
                children.push(TreeItem::new(id(&["x", &c.id]), "Loading metadata…").disabled(true));
            } else if catalog.schemas.is_empty() {
                children.push(TreeItem::new(id(&["x", &c.id]), "Load metadata (right-click → Refresh)"));
            }
            for s in &catalog.schemas {
                let sid = id(&["s", &c.id, &s.name]);
                let rels: Vec<TreeItem> = s
                    .relations
                    .iter()
                    .filter(|r| filter.is_empty() || r.name.to_lowercase().contains(&filter))
                    .map(|r| {
                        let kind = if r.kind == RelationKind::View { "v" } else { "t" };
                        let rid = id(&["r", &c.id, &s.name, &r.name, kind]);
                        let open = self.expanded.contains(&rid);
                        let cols: Vec<TreeItem> = if open {
                            r.columns
                                .iter()
                                .map(|col| {
                                    let mut label = format!("{}  {}", col.name, col.data_type);
                                    if col.is_primary_key {
                                        label.push_str("  PK");
                                    } else if col.foreign_key_to.is_some() {
                                        label.push_str("  FK");
                                    }
                                    TreeItem::new(id(&["k", &c.id, &s.name, &r.name, &col.name]), label)
                                })
                                .collect()
                        } else {
                            vec![]
                        };
                        TreeItem::new(rid, r.name.clone()).folder(true).children(cols).expanded(open)
                    })
                    .collect();
                if !filter.is_empty() && rels.is_empty() {
                    continue;
                }
                let open = !filter.is_empty() || self.expanded.contains(&sid);
                children.push(TreeItem::new(sid, s.name.clone()).children(rels).expanded(open));
            }
            let open = !filter.is_empty() || self.expanded.contains(&cid);
            TreeItem::new(cid, c.label.clone()).folder(true).children(children).expanded(open)
        };
        let mut items: Vec<TreeItem> = Vec::new();
        for g in &groups {
            let gid = id(&["g", &g.id]);
            let members: Vec<TreeItem> = conns.iter().filter(|c| c.group_id.as_deref() == Some(g.id.as_str())).map(&conn_item).collect();
            // Groups start open; collapsing one is remembered.
            let open = !self.collapsed.contains(&gid);
            items.push(TreeItem::new(gid, g.name.clone()).folder(true).children(members).expanded(open));
        }
        for c in conns.iter().filter(|c| c.group_id.as_ref().is_none_or(|g| !groups.iter().any(|x| &x.id == g))) {
            items.push(conn_item(c));
        }
        self.tree.update(cx, |t, cx| t.set_items(items, cx));
        cx.notify();
    }

    pub fn refresh(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.loading.insert(conn.clone()) {
            return;
        }
        self.expanded.insert(id(&["c", &conn]));
        self.rebuild(cx);
        let rx = self.engine.refresh_metadata(&conn);
        let label = self.engine.connection(&conn).map(|c| c.label).unwrap_or_default();
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.loading.remove(&conn);
                this.rebuild(cx);
                match result {
                    Ok(Ok(n)) => window.push_notification(format!("{label}: {n} tables and views loaded"), cx),
                    Ok(Err(e)) => window.push_notification(format!("{label}: {e:#}"), cx),
                    Err(_) => {}
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reloads the tables of the DuckDB and S3 connections already loaded,
    /// after a dataset was added or removed.
    pub fn refresh_analysis(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for c in self.engine.connections() {
            if matches!(c.dialect, Dialect::DuckDb | Dialect::S3) && !self.engine.catalog(&c.id).schemas.is_empty() {
                self.refresh(c.id, window, cx);
            }
        }
    }

    /// Copies a CSV, Parquet or JSON file into the local datasets.
    fn import_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Import".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            this.update_in(cx, |this, window, cx| this.import_paths(paths, window, cx)).ok();
        })
        .detach();
    }

    /// Imports the files one by one; a CSV first asks for its delimiter.
    fn import_paths(&mut self, mut paths: Vec<std::path::PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if paths.is_empty() {
            self.refresh_analysis(window, cx);
            return;
        }
        let path = paths.remove(0);
        let csv = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("csv") || e.eq_ignore_ascii_case("tsv"));
        let this = cx.entity().downgrade();
        let engine = self.engine.clone();
        let preview_path = path.clone();
        let import = Rc::new(move |delimiter: Option<String>, window: &mut Window, cx: &mut App| {
            let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("dataset").to_string();
            let rx = engine.import_file(path.clone(), &name, delimiter);
            let (this, path, rest) = (this.clone(), path.clone(), paths.clone());
            window
                .spawn(cx, async move |cx| {
                    let result = rx.await;
                    this.update_in(cx, |this, window, cx| {
                        match result {
                            Ok(Ok(d)) => window.push_notification(format!("{} imported: {} rows as {}", path.display(), d.row_count, d.relation_name), cx),
                            Ok(Err(e)) => window.push_notification(format!("{}: {e:#}", path.display()), cx),
                            Err(_) => {}
                        }
                        this.import_paths(rest, window, cx);
                    })
                    .ok();
                })
                .detach();
        });
        if csv {
            let on_done: crate::csv_dialog::OnDelimiter = Rc::new(move |d, window, cx| import(Some(d), window, cx));
            crate::csv_dialog::CsvOptions::open(self.engine.clone(), Some(preview_path), on_done, window, cx);
        } else {
            import(None, window, cx);
        }
    }

    fn drop_dataset(&mut self, relation: String, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let engine = self.engine.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, relation, engine) = (this.clone(), relation.clone(), engine.clone());
            alert
                .title(format!("Delete dataset “{relation}”?"))
                .description("Its rows are removed from local.duckdb. The source it came from is not touched.")
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("drop-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("drop-ok").danger().label("Delete").on_click(move |_, window, cx| {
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
                        })),
                )
        });
    }

    fn select_sql(dialect: Dialect, schema: &str, rel: &str) -> String {
        let q = |s: &str| omni_sql::SqlDialect::get(dialect).ident(s, true);
        let target = format!("{}.{}", q(schema), q(rel));
        match dialect {
            Dialect::MongoDb => serde_json::to_string_pretty(
                &serde_json::json!({ "database": schema, "collection": rel, "operation": "find", "filter": {} }),
            )
            .unwrap_or_default(),
            Dialect::SqlServer => format!("SELECT TOP 100 * FROM {target}"),
            Dialect::Oracle => format!("SELECT * FROM {target} FETCH FIRST 100 ROWS ONLY"),
            _ => format!("SELECT * FROM {target} LIMIT 100"),
        }
    }

    fn activate(&mut self, node_id: &str, double: bool, window: &mut Window, cx: &mut Context<Self>) {
        match parse(node_id) {
            Node::Connection(c) => {
                cx.emit(ExplorerEvent::Use(c.clone()));
                if double && self.engine.catalog(&c).schemas.is_empty() {
                    self.refresh(c, window, cx);
                }
            }
            Node::Placeholder(c) => self.refresh(c, window, cx),
            Node::Relation(c, s, r, _) if double => {
                let dialect = self.engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
                cx.emit(ExplorerEvent::NewQuery { conn: c, title: r.clone(), sql: Self::select_sql(dialect, &s, &r) });
            }
            Node::Schema(c, _) | Node::Relation(c, ..) => cx.emit(ExplorerEvent::Use(c)),
            _ => {}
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

    fn delete_connection(&mut self, conn: String, window: &mut Window, cx: &mut Context<Self>) {
        let label = self.engine.connection(&conn).map(|c| c.label).unwrap_or_default();
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, conn) = (this.clone(), conn.clone());
            alert
                .title(format!("Delete connection “{label}”?"))
                .description("Its saved password and cached metadata are removed too. Your databases are not touched.")
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("del-cancel").outline().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("del-ok").danger().label("Delete").on_click(move |_, window, cx| {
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
}

impl Render for Explorer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let menu_view = view.clone();
        // Environment color of each connection, for its row.
        let env_colors: std::collections::HashMap<String, crate::environments::EnvColor> = self
            .engine
            .connections()
            .iter()
            .filter_map(|c| crate::environments::Environments::of(cx, c).map(|e| (c.id.clone(), e.color)))
            .collect();
        let engine = self.engine.clone();
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .gap_1()
                    .p_2()
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child("Connections"))
                    .child(
                        Button::new("new-conn")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("New connection")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ExplorerEvent::NewConnection))),
                    )
                    .child({
                        let (view, engine) = (cx.entity().downgrade(), self.engine.clone());
                        Button::new("conn-more").ghost().xsmall().icon(IconName::Ellipsis).tooltip("More").dropdown_menu(move |menu, _, _| {
                            let (view, e1, e2) = (view.clone(), engine.clone(), engine.clone());
                            menu.item(PopupMenuItem::new("Import connections…").on_click(move |_, window, cx| {
                                let view = view.clone();
                                let done: crate::connection_import::OnImported = Rc::new(move |_, cx| {
                                    view.update(cx, |this, cx| this.rebuild(cx)).ok();
                                });
                                crate::connection_import::ConnectionImport::open(e1.clone(), done, window, cx);
                            }))
                            .item(PopupMenuItem::new("Export connections…").on_click(move |_, window, cx| {
                                crate::connection_import::export(&e2, window, cx);
                            }))
                        })
                    }),
            )
            .child(div().px_2().pb_2().child(Input::new(&self.filter).small().cleanable(true)))
            .child(
                div().flex_1().min_h_0().child(
                    tree(&self.tree, move |ix, entry, _selected, _, cx| {
                        let item = entry.item();
                        let node = parse(&item.id);
                        let icon = match &node {
                            Node::Group => IconName::Folder,
                            Node::Connection(_) => IconName::HardDrive,
                            Node::Schema(..) => IconName::FolderOpen,
                            Node::Relation(.., RelationKind::View) => IconName::Eye,
                            Node::Relation(..) => IconName::LayoutDashboard,
                            Node::Column => IconName::Minus,
                            Node::Placeholder(_) => IconName::RefreshCw,
                        };
                        let node_id = item.id.clone();
                        let view = view.clone();
                        ListItem::new(ix)
                            .pl(px(8. + entry.depth() as f32 * 14.))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .text_sm()
                                    .child(Icon::new(icon).small().text_color(cx.theme().muted_foreground))
                                    .child(item.label.clone())
                                    .children(match &node {
                                        Node::Connection(c) => env_colors.get(c).map(|color| crate::environments::dot(*color)),
                                        _ => None,
                                    }),
                            )
                            .on_click(move |event: &ClickEvent, window, cx| {
                                let double = event.click_count() >= 2;
                                view.update(cx, |this, cx| this.activate(&node_id, double, window, cx)).ok();
                            })
                    })
                    .context_menu(move |_, entry, menu, _, cx| {
                        let view = menu_view.clone();
                        let node = parse(&entry.item().id);
                        match node {
                            Node::Connection(c) | Node::Placeholder(c) => {
                                let (v1, v2, v3, v4, v5) = (view.clone(), view.clone(), view.clone(), view.clone(), view.clone());
                                let (c1, c2, c3, c4) = (c.clone(), c.clone(), c.clone(), c.clone());
                                let local = engine.connection(&c).is_some_and(|x| x.dialect == Dialect::DuckDb);
                                menu.item(PopupMenuItem::new("New query").on_click(move |_, _, cx| {
                                    v1.update(cx, |_, cx| cx.emit(ExplorerEvent::NewQuery { conn: c1.clone(), title: "Query".into(), sql: String::new() })).ok();
                                }))
                                .when(local, |menu| {
                                    menu.item(PopupMenuItem::new("Import file…").on_click(move |_, window, cx| {
                                        v5.update(cx, |this, cx| this.import_file(window, cx)).ok();
                                    }))
                                })
                                .item(PopupMenuItem::new("Refresh metadata").on_click(move |_, window, cx| {
                                    v2.update(cx, |this, cx| this.refresh(c2.clone(), window, cx)).ok();
                                }))
                                .item(PopupMenuItem::new("Edit…").on_click(move |_, _, cx| {
                                    v3.update(cx, |_, cx| cx.emit(ExplorerEvent::EditConnection(c3.clone()))).ok();
                                }))
                                .separator()
                                .item(PopupMenuItem::new("Delete…").danger().on_click(move |_, window, cx| {
                                    v4.update(cx, |this, cx| this.delete_connection(c4.clone(), window, cx)).ok();
                                }))
                            }
                            Node::Relation(c, s, r, kind) => {
                                let dialect = engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
                                let sql = Explorer::select_sql(dialect, &s, &r);
                                let (v1, v2) = (view.clone(), view.clone());
                                let (c1, c2, s2, r1, r2) = (c.clone(), c.clone(), s.clone(), r.clone(), r.clone());
                                let qualified = format!("{}.{}", omni_sql::SqlDialect::get(dialect).ident(&s, true), omni_sql::SqlDialect::get(dialect).ident(&r, true));
                                let _ = cx;
                                // A dataset: a table of the DuckDB connection, or under `local` in an S3 one.
                                let dataset = (dialect == Dialect::DuckDb || (dialect == Dialect::S3 && s == "local")).then(|| r.clone());
                                let v3 = view.clone();
                                menu.item(PopupMenuItem::new("Select top 100").on_click(move |_, _, cx| {
                                    v1.update(cx, |_, cx| cx.emit(ExplorerEvent::NewQuery { conn: c1.clone(), title: r1.clone(), sql: sql.clone() })).ok();
                                }))
                                .when_some(dataset, |menu, relation| {
                                    menu.item(PopupMenuItem::new("Delete dataset…").danger().on_click(move |_, window, cx| {
                                        v3.update(cx, |this, cx| this.drop_dataset(relation.clone(), window, cx)).ok();
                                    }))
                                })
                                .item(PopupMenuItem::new("Show DDL").on_click(move |_, window, cx| {
                                    let kind = if kind == RelationKind::View { DefinitionKind::View } else { DefinitionKind::Table };
                                    v2.update(cx, |this, cx| this.show_definition(c2.clone(), kind, s2.clone(), r2.clone(), window, cx)).ok();
                                }))
                                .item(PopupMenuItem::new("Copy name").on_click(move |_, _, cx| {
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
                                    menu.item(PopupMenuItem::new("Table info…").on_click(move |_, window, cx| {
                                        crate::info_dialogs::S3Info::open(engine.clone(), c.clone(), s.clone(), r.clone(), format.clone(), window, cx);
                                    }))
                                })
                                .when(dumpable(dialect) && kind == RelationKind::Table, |menu| {
                                    let (engine, c, s, r) = (engine.clone(), c.clone(), s.clone(), r.clone());
                                    let open = open_sql(view.clone(), c.clone());
                                    menu.item(PopupMenuItem::new("Structure…").on_click(move |_, window, cx| {
                                        crate::table_dialogs::TableDialog::structure(engine.clone(), c.clone(), s.clone(), r.clone(), open.clone(), window, cx);
                                    }))
                                })
                                .when(dumpable(dialect) && kind == RelationKind::Table, |menu| {
                                    let engine = engine.clone();
                                    menu.item(PopupMenuItem::new("Dump…").on_click(move |_, window, cx| {
                                        crate::dump_dialog::DumpDialog::open(engine.clone(), c.clone(), s.clone(), Some(r.clone()), window, cx);
                                    }))
                                })
                            }
                            Node::Schema(c, s) if engine.connection(&c).is_some_and(|x| dumpable(x.dialect)) => {
                                let dialect = engine.connection(&c).map_or(Dialect::Postgres, |x| x.dialect);
                                let (e1, c1, s1) = (engine.clone(), c.clone(), s.clone());
                                let open = open_sql(view.clone(), c.clone());
                                menu.item(PopupMenuItem::new("Create table…").on_click(move |_, window, cx| {
                                    crate::table_dialogs::TableDialog::create(dialect, s.clone(), open.clone(), window, cx);
                                }))
                                .item(PopupMenuItem::new("Dump schema…").on_click(move |_, window, cx| {
                                    crate::dump_dialog::DumpDialog::open(e1.clone(), c1.clone(), s1.clone(), None, window, cx);
                                }))
                            }
                            _ => menu,
                        }
                    }),
                ),
            )
    }
}
