//! Create or edit a connection. The password goes to the OS keyring; the
//! rest to the app database.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::*;
use gpui_kit::component::Disableable as _;
use gpui_kit::prelude::FluentBuilder as _;
use omni_core::{ConnectionConfig, Dialect, McpAccess, OptionValue};
use omni_engine::Engine;

type OnSaved = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Dialects with a native driver today.
const SUPPORTED: [Dialect; 11] = [
    Dialect::Postgres,
    Dialect::MySql,
    Dialect::MariaDb,
    Dialect::SqlServer,
    Dialect::Oracle,
    Dialect::Sqlite,
    Dialect::MongoDb,
    Dialect::Odbc,
    Dialect::Jdbc,
    Dialect::DuckDb,
    Dialect::S3,
];

pub struct ConnectionDialog {
    engine: Engine,
    existing: Option<ConnectionConfig>,
    dialect: Dialect,
    label: Entity<InputState>,
    endpoint: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    /// Environment id (or a value saved before environments had ids).
    environment: Option<String>,
    /// S3: region and a custom endpoint (MinIO and other S3-compatible stores).
    region: Entity<InputState>,
    s3_endpoint: Entity<InputState>,
    /// JDBC: the driver `.jar` and its `java.sql.Driver` class.
    jar_path: Entity<InputState>,
    driver_class: Entity<InputState>,
    encrypt: bool,
    trust_cert: bool,
    /// `mcpAccess` (off/read/write) and `mcpApproval` (ask/autoRead/auto).
    mcp_access: &'static str,
    mcp_approval: &'static str,
    status: Option<(bool, String)>,
    busy: bool,
    /// Schemas to sync (empty: all), and the list read from the database.
    schemas: Vec<String>,
    known_schemas: Vec<String>,
    schema_search: Entity<InputState>,
    schemas_loading: bool,
    /// A copy of `existing` saved as a new connection.
    duplicate: bool,
    /// What the form held when opened, to ask before discarding changes.
    initial: String,
    _subs: Vec<Subscription>,
}

/// How the dialog opens.
#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    New,
    Edit,
    /// A copy of an existing connection, with a new id and no password.
    Duplicate,
}

impl ConnectionDialog {
    pub fn open(
        engine: Engine,
        existing: Option<ConnectionConfig>,
        mode: Mode,
        window: &mut Window,
        cx: &mut App,
        on_saved: impl Fn(String, &mut Window, &mut App) + 'static,
    ) {
        let existing = if mode == Mode::New { None } else { existing };
        let form = cx.new(|cx| Self::new(engine, existing, mode == Mode::Duplicate, window, cx));
        let on_saved: OnSaved = Rc::new(on_saved);
        let title = match mode {
            Mode::New => "New connection",
            Mode::Edit => "Edit connection",
            Mode::Duplicate => "Duplicate connection",
        };
        window.open_dialog(cx, move |dialog, _, cx| {
            let busy = form.read(cx).busy;
            let (f1, f2, f3, f4) = (form.clone(), form.clone(), form.clone(), form.clone());
            let on_saved = on_saved.clone();
            dialog
                .title(title)
                .w(px(560.))
                // Escape, the backdrop and × ask first when something was typed.
                .on_cancel(move |_, window, cx| !ask_discard(&f3, window, cx))
                .child(form.clone())
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("test")
                                .outline()
                                .label("Test")
                                .disabled(busy)
                                .on_click(move |_, window, cx| f1.update(cx, |f, cx| f.test(window, cx))),
                        )
                        .child(Button::new("cancel").ghost().label("Cancel").on_click(move |_, window, cx| {
                            if !ask_discard(&f4, window, cx) {
                                window.close_dialog(cx);
                            }
                        }))
                        .child(Button::new("save").primary().label("Save").disabled(busy).on_click(move |_, window, cx| {
                            let saved = f2.update(cx, |f, cx| f.save(window, cx));
                            if let Some(id) = saved {
                                window.close_dialog(cx);
                                on_saved(id, window, cx);
                            }
                        })),
                )
        });
    }

    fn new(engine: Engine, existing: Option<ConnectionConfig>, duplicate: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut c = existing.clone().unwrap_or_else(|| ConnectionConfig::new(Dialect::Postgres));
        if duplicate {
            c.label = format!("{} (copy)", c.label);
        }
        let input = |placeholder: &str, value: &str, window: &mut Window, cx: &mut Context<Self>| {
            let (placeholder, value) = (placeholder.to_string(), value.to_string());
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
        };
        let label = input("My database", &c.label, window, cx);
        let text = |key: &str| match c.options.get(key) {
            Some(OptionValue::Text(t)) => t.clone(),
            _ => String::new(),
        };
        let buckets: Vec<String> = serde_json::from_str(&text("buckets")).unwrap_or_default();
        let endpoint = input("", &if buckets.is_empty() { c.endpoint.clone() } else { buckets.join(" ") }, window, cx);
        let region = input("us-east-1", &text("region"), window, cx);
        let s3_endpoint = input("http://localhost:9000  (empty for AWS)", &text("endpoint"), window, cx);
        let jar_path = input("C:\\drivers\\vendor-jdbc.jar", &text("jarPath"), window, cx);
        let driver_class = input("com.vendor.jdbc.Driver", &text("driverClassName"), window, cx);
        let user = input("user", &c.user, window, cx);
        let environment = c.environment().map(str::to_string);
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(if existing.is_some() && !duplicate { "Unchanged (stored in the system keyring)" } else { "password" })
        });
        let schema_search = input("Search schemas…", "", window, cx);
        // Repaint as fields change: the schema filter, and what Cancel asks.
        let subs = [&label, &endpoint, &user, &password, &region, &s3_endpoint, &jar_path, &driver_class, &schema_search]
            .into_iter()
            .map(|i| cx.observe(i, |_, _, cx| cx.notify()))
            .collect();
        let mut this = Self {
            engine,
            dialect: c.dialect,
            encrypt: c.option_bool("encrypt").unwrap_or(true),
            trust_cert: c.option_bool("trustServerCertificate").unwrap_or(false),
            mcp_access: match c.mcp_access() {
                McpAccess::Off => "off",
                McpAccess::Read => "read",
                McpAccess::Write => "write",
            },
            mcp_approval: match c.option_str("mcpApproval") {
                Some("autoRead") => "autoRead",
                Some("auto") => "auto",
                _ => "ask",
            },            existing,
            label,
            endpoint,
            user,
            password,
            environment,
            region,
            s3_endpoint,
            jar_path,
            driver_class,
            status: None,
            busy: false,
            schemas: c.schemas.clone(),
            known_schemas: Vec::new(),
            schema_search,
            schemas_loading: false,
            duplicate,
            initial: String::new(),
            _subs: subs,
        };
        this.update_placeholder(window, cx);
        this.initial = this.fingerprint(cx);
        this
    }

    /// Everything the form holds, to tell whether it changed since opened.
    fn fingerprint(&self, cx: &App) -> String {
        let inputs = [&self.label, &self.endpoint, &self.user, &self.password, &self.region, &self.s3_endpoint, &self.jar_path, &self.driver_class];
        let values: Vec<String> = inputs.iter().map(|i| i.read(cx).value().to_string()).collect();
        format!(
            "{:?}|{values:?}|{:?}|{}|{}|{}|{}|{:?}",
            self.dialect, self.environment, self.encrypt, self.trust_cert, self.mcp_access, self.mcp_approval, self.schemas
        )
    }

    fn changed(&self, cx: &App) -> bool {
        self.fingerprint(cx) != self.initial
    }
}

/// Asks before discarding the form's typed changes; true when it asked (the
/// dialog stays open until the answer).
fn ask_discard(form: &Entity<ConnectionDialog>, window: &mut Window, cx: &mut App) -> bool {
    if !form.read(cx).changed(cx) {
        return false;
    }
    {
        window.open_alert_dialog(cx, |alert, _, _| {
            alert.title("Discard unsaved changes?").description("The connection details typed here are lost.").footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("discard-keep").outline().label("Keep editing").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("discard-ok").danger().label("Discard").on_click(|_, window, cx| {
                        // The question, then the connection dialog under it.
                        window.close_dialog(cx);
                        window.close_dialog(cx);
                    })),
            )
        });
    }
    true
}

/// The schemas listed for choosing: the selected ones first, then the rest
/// read from the database, each part sorted, filtered by `query` (lowercase).
fn schema_rows(selected: &[String], known: &[String], query: &str) -> Vec<String> {
    let mut chosen = selected.to_vec();
    chosen.sort_by_key(|s| s.to_lowercase());
    let mut rest: Vec<String> = known.iter().filter(|s| !selected.contains(s)).cloned().collect();
    rest.sort_by_key(|s| s.to_lowercase());
    chosen.into_iter().chain(rest).filter(|s| query.is_empty() || s.to_lowercase().contains(query)).collect()
}

impl ConnectionDialog {
    /// Reads the schemas the database has, for choosing which to sync.
    fn load_schemas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = match self.config(cx) {
            Ok(c) => c,
            Err(e) => {
                self.status = Some((false, e));
                cx.notify();
                return;
            }
        };
        let password = self.password(cx).or_else(|| self.stored_password());
        self.schemas_loading = true;
        cx.notify();
        let rx = self.engine.list_schemas(config, password);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update(cx, |this, cx| {
                this.schemas_loading = false;
                match result {
                    Ok(Ok(list)) => this.known_schemas = list,
                    Ok(Err(e)) => this.status = Some((false, format!("Could not load schemas: {e:#}"))),
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The saved password of the connection being edited (not of a copy).
    fn stored_password(&self) -> Option<String> {
        if self.duplicate {
            return None;
        }
        self.existing.as_ref().and_then(|c| omni_engine::omni_store::secrets::get(c).ok().flatten())
    }

    fn render_schemas(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.schema_search.read(cx).value().trim().to_lowercase();
        let rows = schema_rows(&self.schemas, &self.known_schemas, &query);
        let total = schema_rows(&self.schemas, &self.known_schemas, "").len();
        let summary = if self.schemas.is_empty() {
            "All schemas are synced".to_string()
        } else {
            format!("{} selected of {total}", self.schemas.len())
        };
        let theme = cx.theme();
        let list = rows.iter().cloned().map(|name| {
            let checked = self.schemas.contains(&name);
            let id = SharedString::from(format!("schema-{name}"));
            Checkbox::new(id).label(name.clone()).checked(checked).on_click(cx.listener(move |this, v: &bool, _, cx| {
                if *v {
                    if !this.schemas.contains(&name) {
                        this.schemas.push(name.clone());
                    }
                } else {
                    this.schemas.retain(|s| s != &name);
                }
                cx.notify();
            }))
        });
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_sm().child("Schemas to sync"))
                    .child(div().flex_1().text_xs().text_color(theme.muted_foreground).child(summary))
                    .child(
                        Button::new("load-schemas")
                            .outline()
                            .small()
                            .label(if self.schemas_loading { "Loading…" } else { "Load schemas" })
                            .disabled(self.schemas_loading)
                            .on_click(cx.listener(|this, _, window, cx| this.load_schemas(window, cx))),
                    ),
            )
            .when(total > 0, |el| {
                let visible = rows.clone();
                el.child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&self.schema_search).small()))
                        .child(Button::new("schemas-visible").ghost().small().label("Select visible").on_click(cx.listener(move |this, _, _, cx| {
                            for s in &visible {
                                if !this.schemas.contains(s) {
                                    this.schemas.push(s.clone());
                                }
                            }
                            cx.notify();
                        })))
                        .child(Button::new("schemas-clear").ghost().small().label("Clear").on_click(cx.listener(|this, _, _, cx| {
                            this.schemas.clear();
                            cx.notify();
                        }))),
                )
                .child(div().id("schema-list").max_h(px(140.)).overflow_y_scroll().p_1().rounded_md().border_1().border_color(theme.border).child(v_flex().gap_1().children(list)))
            })
            .child(div().text_xs().text_color(theme.muted_foreground).child("With none selected, every schema is synced."))
    }

    fn update_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hint = match self.dialect {
            Dialect::Sqlite => "C:\\path\\to\\database.db".to_string(),
            Dialect::SqlServer => "host[\\instance][:1433][/database]".to_string(),
            Dialect::Oracle => "host:1521/service  (e.g. localhost:1521/XEPDB1)".to_string(),
            Dialect::Odbc => "DSN name, or DRIVER={…};SERVER=…;DATABASE=…  (user and password below)".to_string(),
            Dialect::MongoDb => "mongodb://host:27017/[database][?authSource=admin]  (user and password below)".to_string(),
            Dialect::S3 => "s3://bucket  s3://another-bucket".to_string(),
            Dialect::Jdbc => "jdbc:vendor://host:port/database".to_string(),
            Dialect::DuckDb => String::new(),
            d => format!("host:{}/database  or  {}://…", d.default_port().unwrap_or(0), if d == Dialect::Postgres { "postgres" } else { "mysql" }),
        };
        self.endpoint.update(cx, |s, cx| s.set_placeholder(hint, window, cx));
    }

    fn config(&self, cx: &App) -> Result<ConnectionConfig, String> {
        let mut c = self.existing.clone().unwrap_or_else(|| ConnectionConfig::new(self.dialect));
        c.dialect = self.dialect;
        c.schemas = self.schemas.clone();
        if self.duplicate {
            // Saved as a new connection.
            c.id = ConnectionConfig::new(self.dialect).id;
        }
        c.endpoint = self.endpoint.read(cx).value().trim().to_string();
        c.user = self.user.read(cx).value().trim().to_string();
        match self.dialect {
            // The local datasets: nothing to connect to.
            Dialect::DuckDb => {
                c.endpoint = "local.duckdb".into();
                c.user.clear();
            }
            Dialect::S3 => {
                let buckets: Vec<String> = c.endpoint.split([' ', ',', '\n']).filter(|b| !b.is_empty()).map(|b| b.trim_end_matches('/').to_string()).collect();
                if let Some(b) = buckets.iter().find(|b| !b.starts_with("s3://") || b.len() <= 5) {
                    return Err(format!("{b} is not a bucket URI such as s3://bucket."));
                }
                c.endpoint = buckets.first().cloned().unwrap_or_default();
                c.options.insert("buckets".into(), OptionValue::Text(serde_json::to_string(&buckets).unwrap_or_default()));
                for (key, input) in [("region", &self.region), ("endpoint", &self.s3_endpoint)] {
                    let value = input.read(cx).value().trim().to_string();
                    if value.is_empty() {
                        c.options.remove(key);
                    } else {
                        c.options.insert(key.into(), OptionValue::Text(value));
                    }
                }
            }
            Dialect::Jdbc => {
                if !c.endpoint.is_empty() && !c.endpoint.starts_with("jdbc:") {
                    return Err("A JDBC URL starts with jdbc:".into());
                }
                for (key, input, missing) in [
                    ("jarPath", &self.jar_path, "Choose the driver .jar file."),
                    ("driverClassName", &self.driver_class, "Enter the driver class."),
                ] {
                    let value = input.read(cx).value().trim().to_string();
                    if value.is_empty() {
                        return Err(missing.into());
                    }
                    c.options.insert(key.into(), OptionValue::Text(value));
                }
            }
            _ => {}
        }
        let label = self.label.read(cx).value().trim().to_string();
        c.label = if label.is_empty() {
            if self.dialect == Dialect::DuckDb { "Local DuckDB".into() } else { c.endpoint.clone() }
        } else {
            label
        };
        if c.endpoint.is_empty() {
            if self.dialect == Dialect::S3 {
                return Err("Enter at least one bucket, such as s3://bucket.".into());
            }
            return Err(match self.dialect {
                Dialect::Sqlite => "Choose a database file.",
                Dialect::Jdbc => "Enter the JDBC URL.",
                _ => "Enter the server address.",
            }
            .into());
        }
        match &self.environment {
            None => c.options.remove("environment"),
            Some(env) => c.options.insert("environment".into(), OptionValue::Text(env.clone())),
        };
        c.options.insert("mcpAccess".into(), OptionValue::Text(self.mcp_access.into()));
        c.options.insert("mcpApproval".into(), OptionValue::Text(self.mcp_approval.into()));
        if self.dialect == Dialect::SqlServer {
            c.options.insert("encrypt".into(), OptionValue::Bool(self.encrypt));
            c.options.insert("trustServerCertificate".into(), OptionValue::Bool(self.trust_cert));
        }
        Ok(c)
    }

    fn password(&self, cx: &App) -> Option<String> {
        let p = self.password.read(cx).value().to_string();
        (!p.is_empty()).then_some(p)
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = match self.config(cx) {
            Ok(c) => c,
            Err(e) => {
                self.status = Some((false, e));
                cx.notify();
                return;
            }
        };
        // Editing without retyping the password: test with the stored one.
        let password = self.password(cx).or_else(|| self.stored_password());
        self.busy = true;
        self.status = Some((true, "Connecting…".into()));
        cx.notify();
        let rx = self.engine.test_connection(config, password);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.status = Some(match result {
                    Ok(Ok(msg)) => (true, msg),
                    Ok(Err(e)) => (false, format!("{e:#}")),
                    Err(_) => (false, "Cancelled".into()),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        let config = match self.config(cx) {
            Ok(c) => c,
            Err(e) => {
                self.status = Some((false, e));
                cx.notify();
                return None;
            }
        };
        let id = config.id.clone();
        match self.engine.save_connection(config, self.password(cx)) {
            Ok(()) => Some(id),
            Err(e) => {
                self.status = Some((false, format!("{e:#}")));
                cx.notify();
                None
            }
        }
    }

    fn choose_jar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Choose".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| {
                this.jar_path.update(cx, |s, cx| s.set_value(path.display().to_string(), window, cx));
            })
            .ok();
        })
        .detach();
    }

    /// A labelled dropdown over `choices` (value, label) bound to one field.
    fn choice(
        &self,
        id: &'static str,
        label: &'static str,
        current: &'static str,
        choices: &'static [(&'static str, &'static str)],
        set: fn(&mut Self, &'static str),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let shown = choices.iter().find(|(v, _)| *v == current).map_or(current, |(_, l)| l);
        v_flex().gap_1().child(div().text_sm().child(label)).child(
            Button::new(id).outline().label(shown).icon(IconName::ChevronDown).dropdown_menu(move |mut menu, _, _| {
                for (value, text) in choices {
                    let view = view.clone();
                    menu = menu.item(PopupMenuItem::new(*text).checked(*value == current).on_click(move |_, _, cx| {
                        view.update(cx, |this, cx| {
                            set(this, value);
                            cx.notify();
                        })
                        .ok();
                    }));
                }
                menu
            }),
        )
    }

    fn environment_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let list = crate::environments::Environments::get(cx).to_vec();
        let current = self.environment.clone();
        let found = current.as_ref().and_then(|v| list.iter().find(|e| &e.id == v || e.name().eq_ignore_ascii_case(v)).cloned());
        let shown: AnyElement = match (&current, &found) {
            (_, Some(e)) => h_flex().gap_2().child(crate::environments::dot(e.color)).child(e.name()).into_any_element(),
            (Some(v), None) => div().child(format!("{v} (not defined)")).into_any_element(),
            (None, None) => div().child("None").into_any_element(),
        };
        let view = cx.entity().downgrade();
        let engine = self.engine.clone();
        v_flex().gap_1().child(div().text_sm().child("Environment")).child(
            Button::new("environment").outline().child(h_flex().gap_2().child(shown).child(gpui_kit::component::Icon::new(IconName::ChevronDown))).dropdown_menu(move |mut menu, _, _| {
                let pick = |value: Option<String>, view: WeakEntity<Self>| {
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        view.update(cx, |this, cx| {
                            this.environment = value.clone();
                            cx.notify();
                        })
                        .ok();
                    }
                };
                menu = menu.item(PopupMenuItem::new("None").checked(current.is_none()).on_click(pick(None, view.clone())));
                for e in &list {
                    let checked = found.as_ref().is_some_and(|f| f.id == e.id);
                    menu = menu.item(PopupMenuItem::new(e.name()).checked(checked).on_click(pick(Some(e.id.clone()), view.clone())));
                }
                let (view, engine) = (view.clone(), engine.clone());
                menu.separator().item(PopupMenuItem::new("Manage environments…").on_click(move |_, window, cx| {
                    let view = view.clone();
                    let saved: crate::settings::OnSaved = Rc::new(move |window, cx| {
                        view.update(cx, |_, cx| cx.notify()).ok();
                        window.refresh();
                    });
                    crate::environments::EnvironmentsDialog::open(engine.clone(), saved, window, cx);
                }))
            }),
        )
    }

    fn field(label: &str, input: &Entity<InputState>) -> impl IntoElement {
        v_flex().gap_1().child(div().text_sm().child(label.to_string())).child(Input::new(input))
    }
}

impl Render for ConnectionDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let dialect = self.dialect;
        v_flex()
            .gap_3()
            .child(
                v_flex().gap_1().child(div().text_sm().child("Database")).child(
                    Button::new("dialect")
                        .outline()
                        .label(dialect.label())
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |mut menu, _, _| {
                            for d in SUPPORTED {
                                let view = view.clone();
                                menu = menu.item(PopupMenuItem::new(d.label()).checked(d == dialect).on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| {
                                        this.dialect = d;
                                        this.status = None;
                                        this.update_placeholder(window, cx);
                                        cx.notify();
                                    })
                                    .ok();
                                }));
                            }
                            menu
                        }),
                ),
            )
            .child(Self::field("Name", &self.label))
            .when(dialect == Dialect::DuckDb, |el| {
                el.child(div().text_sm().text_color(cx.theme().muted_foreground).child(
                    "The datasets imported on this computer: query results, files and tables copied for joins. They are kept in local.duckdb.",
                ))
            })
            .when(dialect != Dialect::DuckDb, |el| {
                el.child(Self::field(
                    match dialect {
                        Dialect::Sqlite => "File",
                        Dialect::S3 => "Buckets",
                        Dialect::Jdbc => "JDBC URL",
                        _ => "Server",
                    },
                    &self.endpoint,
                ))
            })
            .when(dialect == Dialect::S3, |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Self::field("Region", &self.region)))
                        .child(div().flex_1().child(Self::field("Endpoint (optional)", &self.s3_endpoint))),
                )
            })
            .when(dialect == Dialect::Jdbc, |el| {
                el.child(
                    v_flex().gap_1().child(div().text_sm().child("Driver .jar")).child(
                        h_flex().gap_2().child(div().flex_1().child(Input::new(&self.jar_path))).child(
                            Button::new("browse-jar").outline().label("Browse…").on_click(cx.listener(|this, _, window, cx| this.choose_jar(window, cx))),
                        ),
                    ),
                )
                .child(Self::field("Driver class", &self.driver_class))
                .child(div().text_sm().text_color(cx.theme().muted_foreground).child("JDBC runs in Java 21 or later, started when the connection is first used."))
            })
            .when(!matches!(dialect, Dialect::Sqlite | Dialect::DuckDb), |el| {
                let (user, password) = if dialect == Dialect::S3 { ("Access key ID", "Secret access key") } else { ("User", "Password") };
                el.child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Self::field(user, &self.user)))
                        .child(
                            div().flex_1().child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child(password))
                                    .child(Input::new(&self.password).mask_toggle()),
                            ),
                        ),
                )
            })
            .when(dialect == Dialect::SqlServer, |el| {
                el.child(
                    h_flex()
                        .gap_4()
                        .child(
                            Checkbox::new("encrypt")
                                .label("Encrypt")
                                .checked(self.encrypt)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.encrypt = *checked;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Checkbox::new("trust")
                                .label("Trust server certificate")
                                .checked(self.trust_cert)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.trust_cert = *checked;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(!matches!(dialect, Dialect::DuckDb | Dialect::S3 | Dialect::Sqlite), |el| el.child(self.render_schemas(cx)))
            .child(self.environment_picker(cx))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(self.choice(
                        "mcp-access",
                        "MCP access",
                        self.mcp_access,
                        &[("off", "Off: hidden from MCP clients"), ("read", "Read: read-only SQL"), ("write", "Write: any SQL")],
                        |this, v| this.mcp_access = v,
                        cx,
                    )))
                    .child(div().flex_1().child(self.choice(
                        "mcp-approval",
                        "MCP approval",
                        self.mcp_approval,
                        &[("ask", "Ask for every statement"), ("autoRead", "Run reads without asking"), ("auto", "Run without asking (Write access)")],
                        |this, v| this.mcp_approval = v,
                        cx,
                    ))),
            )
            .when(self.mcp_approval != "ask", |el| {
                el.child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                    "Destructive statements (DROP, TRUNCATE, DELETE or UPDATE without WHERE…) always ask.",
                ))
            })            .children(self.status.as_ref().map(|(ok, msg)| {
                div()
                    .text_sm()
                    .text_color(if *ok { cx.theme().success } else { cx.theme().danger })
                    .child(msg.clone())
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::schema_rows;

    #[test]
    fn lists_selected_schemas_first_then_the_loaded_ones_filtered() {
        let selected = ["zeta".to_string(), "public".to_string()];
        assert_eq!(schema_rows(&selected, &[], ""), ["public", "zeta"]);
        let known: Vec<String> = ["zeta", "archive", "public", "beta"].map(String::from).to_vec();
        assert_eq!(schema_rows(&selected, &known, ""), ["public", "zeta", "archive", "beta"]);
        assert_eq!(schema_rows(&selected, &known, "ar"), ["archive"]);
    }
}
