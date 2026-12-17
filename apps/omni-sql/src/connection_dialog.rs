//! Create or edit a connection. The password goes to the OS keyring; the
//! rest to the app database.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable as _, WindowExt as _};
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
    /// Host, port and database of the networked databases.
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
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
}

impl ConnectionDialog {
    pub fn open(
        engine: Engine,
        existing: Option<ConnectionConfig>,
        window: &mut Window,
        cx: &mut App,
        on_saved: impl Fn(String, &mut Window, &mut App) + 'static,
    ) {
        let form = cx.new(|cx| Self::new(engine, existing.clone(), window, cx));
        let on_saved: OnSaved = Rc::new(on_saved);
        let title = if existing.is_some() { "Edit connection" } else { "New connection" };
        window.open_dialog(cx, move |dialog, _, cx| {
            let busy = form.read(cx).busy;
            let (f1, f2) = (form.clone(), form.clone());
            let on_saved = on_saved.clone();
            dialog
                .title(title)
                .w(px(680.))
                .child(form.clone())
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            Button::new("test")
                                .outline()
                                .label("Test connection")
                                .disabled(busy)
                                .on_click(move |_, window, cx| f1.update(cx, |f, cx| f.test(window, cx))),
                        )
                        .child(div().flex_1())
                        .child(Button::new("cancel").ghost().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("save").primary().label("Save connection").disabled(busy).on_click(move |_, window, cx| {
                            let saved = f2.update(cx, |f, cx| f.save(window, cx));
                            if let Some(id) = saved {
                                window.close_dialog(cx);
                                on_saved(id, window, cx);
                            }
                        })),
                )
        });
    }

    fn new(engine: Engine, existing: Option<ConnectionConfig>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let c = existing.clone().unwrap_or_else(|| ConnectionConfig::new(Dialect::Postgres));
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
        let (h, p, d) = if networked(c.dialect) { split_endpoint(&c.endpoint) } else { Default::default() };
        let host = input("e.g. 127.0.0.1", &h, window, cx);
        let port = input("", &p, window, cx);
        let database = input("", &d, window, cx);
        let region = input("us-east-1", &text("region"), window, cx);
        let s3_endpoint = input("http://localhost:9000  (empty for AWS)", &text("endpoint"), window, cx);
        let jar_path = input("C:\\drivers\\vendor-jdbc.jar", &text("jarPath"), window, cx);
        let driver_class = input("com.vendor.jdbc.Driver", &text("driverClassName"), window, cx);
        let user = input("user", &c.user, window, cx);
        let environment = c.environment().map(str::to_string);
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(if existing.is_some() { "Unchanged (stored in the system keyring)" } else { "password" })
        });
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
            host,
            port,
            database,
            user,
            password,
            environment,
            region,
            s3_endpoint,
            jar_path,
            driver_class,
            status: None,
            busy: false,
        };
        this.update_placeholder(window, cx);
        this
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
        let port = self.dialect.default_port().map(|p| p.to_string()).unwrap_or_default();
        self.port.update(cx, |s, cx| s.set_placeholder(port, window, cx));
        let database = match self.dialect {
            Dialect::Postgres => "e.g. postgres",
            Dialect::Oracle => "e.g. XEPDB1",
            Dialect::SqlServer => "e.g. master (optional)",
            _ => "optional",
        };
        self.database.update(cx, |s, cx| s.set_placeholder(database, window, cx));
    }

    fn config(&self, cx: &App) -> Result<ConnectionConfig, String> {
        let mut c = self.existing.clone().unwrap_or_else(|| ConnectionConfig::new(self.dialect));
        c.dialect = self.dialect;
        c.endpoint = if networked(self.dialect) {
            join_endpoint(self.host.read(cx).value().as_ref(), self.port.read(cx).value().as_ref(), self.database.read(cx).value().as_ref())
        } else {
            self.endpoint.read(cx).value().trim().to_string()
        };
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
        let password = self.password(cx).or_else(|| self.existing.as_ref().and_then(|c| omni_engine::omni_store::secrets::get(c).ok().flatten()));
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

    fn field(label: &str, input: &Entity<InputState>) -> impl IntoElement {
        v_flex().gap_1().child(div().text_sm().child(label.to_string())).child(Input::new(input))
    }
}

/// Host, port and database are separate fields for these, as in the old app.
fn networked(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::MySql | Dialect::MariaDb | Dialect::SqlServer | Dialect::Oracle)
}

/// `host:port/database` split into its fields; a URL or a connection string
/// stays whole in the host field.
fn split_endpoint(endpoint: &str) -> (String, String, String) {
    let e = endpoint.trim();
    if e.contains("://") || e.contains(';') {
        return (e.to_string(), String::new(), String::new());
    }
    let (hostport, db) = e.split_once('/').unwrap_or((e, ""));
    match hostport.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h.to_string(), p.to_string(), db.to_string()),
        _ => (hostport.to_string(), String::new(), db.to_string()),
    }
}

fn join_endpoint(host: &str, port: &str, db: &str) -> String {
    let (host, port, db) = (host.trim(), port.trim(), db.trim());
    let mut e = host.to_string();
    if !port.is_empty() {
        e.push(':');
        e.push_str(port);
    }
    if !db.is_empty() {
        e.push('/');
        e.push_str(db);
    }
    e
}

impl ConnectionDialog {
    /// A row of buttons, one selected, as the old app's segmented controls.
    fn segmented(&self, id: &'static str, current: &str, choices: &[(&'static str, &'static str)], set: fn(&mut Self, &'static str), cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .flex_wrap()
            .gap_0p5()
            .p_0p5()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .children(choices.iter().enumerate().map(|(i, (value, label))| {
                let selected = *value == current;
                let value = *value;
                div()
                    .id((id, i))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .text_sm()
                    .cursor_pointer()
                    .when(selected, |el| el.bg(theme.secondary_active).font_weight(FontWeight::SEMIBOLD))
                    .when(!selected, |el| el.text_color(theme.muted_foreground).hover(|s| s.bg(theme.list_hover)))
                    .child(*label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        set(this, value);
                        cx.notify();
                    }))
            }))
    }

    /// Environment as a segmented row: none, each defined environment with
    /// its color, and a link to manage them.
    fn environment_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let list = crate::environments::Environments::get(cx).to_vec();
        let current = self.environment.clone();
        let found = current.as_ref().and_then(|v| list.iter().find(|e| &e.id == v || e.name().eq_ignore_ascii_case(v)).map(|e| e.id.clone()));
        let item = |i: usize, label: AnyElement, value: Option<String>, selected: bool, cx: &mut Context<Self>| {
            div()
                .id(("env", i))
                .px_2()
                .py_0p5()
                .rounded_sm()
                .text_sm()
                .cursor_pointer()
                .when(selected, |el| el.bg(theme.secondary_active).font_weight(FontWeight::SEMIBOLD))
                .when(!selected, |el| el.text_color(theme.muted_foreground).hover(|s| s.bg(theme.list_hover)))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.environment = value.clone();
                    cx.notify();
                }))
        };
        let mut items = vec![item(0, div().child("Not specified").into_any_element(), None, current.is_none(), cx)];
        for (i, e) in list.iter().enumerate() {
            let label = h_flex().gap_1p5().child(crate::environments::dot(e.color)).child(e.name()).into_any_element();
            items.push(item(i + 1, label, Some(e.id.clone()), found.as_deref() == Some(e.id.as_str()), cx));
        }
        let engine = self.engine.clone();
        let view = cx.entity().downgrade();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child("Environment"))
                    .child(Button::new("manage-env").ghost().xsmall().label("Environments…").on_click(move |_, window, cx| {
                        let view = view.clone();
                        let saved: crate::settings::OnSaved = Rc::new(move |window, cx| {
                            view.update(cx, |_, cx| cx.notify()).ok();
                            window.refresh();
                        });
                        crate::environments::EnvironmentsDialog::open(engine.clone(), saved, window, cx);
                    })),
            )
            .child(h_flex().flex_wrap().gap_0p5().p_0p5().rounded_md().border_1().border_color(theme.border).children(items))
    }

    fn section(title: &'static str, cx: &App) -> impl IntoElement {
        div().pt_1().text_xs().font_weight(FontWeight::BOLD).text_color(cx.theme().muted_foreground).child(title)
    }
}

impl Render for ConnectionDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = window;
        let theme = cx.theme().clone();
        let dialect = self.dialect;
        let amber = crate::chrome::amber();
        // 1 · the type, as a grid of tiles with each database's logo.
        let tiles = SUPPORTED.iter().map(|&d| {
            let selected = d == dialect;
            h_flex()
                .id(("dialect", d as usize))
                .gap_2()
                .px_2()
                .h(px(32.))
                .rounded_md()
                .border_1()
                .border_color(if selected { amber } else { theme.border })
                .when(selected, |el| el.bg(amber.opacity(0.1)))
                .cursor_pointer()
                .hover(|s| s.bg(theme.list_hover))
                .text_sm()
                .child(crate::chrome::dialect_logo(d, px(16.)))
                .child(div().truncate().child(d.label()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.dialect != d {
                        this.dialect = d;
                        this.status = None;
                        this.update_placeholder(window, cx);
                        cx.notify();
                    }
                }))
        });
        let grid = div().grid().grid_cols(4).gap_2().children(tiles);
        let access_help = match self.mcp_access {
            "off" => "Hidden from AI agents connected through MCP.",
            "read" => "MCP clients can read the schema and run SELECT queries; writes are refused.",
            _ => "MCP clients can run any SQL; each statement still needs your approval unless approval says otherwise.",
        };
        let approval_help = match self.mcp_approval {
            "autoRead" => "SELECT runs without asking, in a read-only transaction. Everything else asks.",
            "auto" => "Any SQL the access allows runs without asking. Destructive SQL (DROP, TRUNCATE, DELETE or UPDATE without WHERE) always asks.",
            _ => "Every statement waits for your approval in the window. Every request stays in the MCP history.",
        };
        let muted = |text: &'static str| div().text_xs().text_color(theme.muted_foreground).child(text);
        // The test or save result on top, where it is seen without scrolling.
        let status = self.status.as_ref().map(|(ok, msg)| {
            let color = if *ok { theme.success } else { theme.danger };
            div().px_3().py_2().rounded_md().border_1().border_color(color.opacity(0.5)).bg(color.opacity(0.1)).text_sm().text_color(color).child(msg.clone())
        });
        v_flex()
            .gap_3()
            .children(status)
            .child(Self::section("1 · DATABASE TYPE", cx))
            .child(grid)
            .child(muted("Local DuckDB holds the datasets of local analysis (results, files, tables copied for joins)."))
            .child(Self::section("2 · DETAILS", cx))
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(div().flex_1().child(Self::field("Name", &self.label)))
                    .child(div().flex_1().child(self.environment_row(cx))),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("MCP access"))
                    .child(h_flex().child(self.segmented("mcp-access", self.mcp_access, &[("off", "Off"), ("read", "Read-only"), ("write", "Read and write")], |this, v| this.mcp_access = v, cx)))
                    .child(muted(access_help)),
            )
            .when(self.mcp_access != "off", |el| {
                el.child(
                    v_flex()
                        .gap_1()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("MCP approval"))
                        .child(h_flex().child(self.segmented(
                            "mcp-approval",
                            self.mcp_approval,
                            &[("ask", "Always ask"), ("autoRead", "Auto-approve SELECT"), ("auto", "Full permission")],
                            |this, v| this.mcp_approval = v,
                            cx,
                        )))
                        .child(muted(approval_help)),
                )
            })
            .when(dialect == Dialect::DuckDb, |el| {
                el.child(muted("The datasets imported on this computer: query results, files and tables copied for joins. They are kept in local.duckdb."))
            })
            .when(networked(dialect), |el| {
                el.child(
                    h_flex()
                        .gap_3()
                        .child(div().flex_1().child(Self::field("Host", &self.host)))
                        .child(div().w(px(110.)).child(Self::field("Port", &self.port))),
                )
                .child(Self::field(if dialect == Dialect::Oracle { "Service" } else { "Database" }, &self.database))
            })
            .when(!networked(dialect) && dialect != Dialect::DuckDb, |el| {
                el.child(Self::field(
                    match dialect {
                        Dialect::Sqlite => "File",
                        Dialect::S3 => "Buckets",
                        Dialect::Jdbc => "JDBC URL",
                        Dialect::MongoDb => "Connection string",
                        Dialect::Odbc => "DSN or connection string",
                        _ => "Server",
                    },
                    &self.endpoint,
                ))
            })
            .when(dialect == Dialect::S3, |el| {
                el.child(
                    h_flex()
                        .gap_3()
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
                .child(muted("JDBC runs in Java 21 or later, started when the connection is first used."))
            })
            .when(!matches!(dialect, Dialect::Sqlite | Dialect::DuckDb), |el| {
                let (user, password) = if dialect == Dialect::S3 { ("Access key ID", "Secret access key") } else { ("User", "Password") };
                el.child(
                    h_flex()
                        .gap_3()
                        .child(div().flex_1().child(Self::field(user, &self.user)))
                        .child(div().flex_1().child(v_flex().gap_1().child(div().text_sm().child(password)).child(Input::new(&self.password).mask_toggle()))),
                )
            })
            .when(dialect == Dialect::SqlServer, |el| {
                el.child(
                    h_flex()
                        .gap_4()
                        .child(Checkbox::new("encrypt").label("Encrypt").checked(self.encrypt).on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.encrypt = *checked;
                            cx.notify();
                        })))
                        .child(Checkbox::new("trust").label("Trust server certificate").checked(self.trust_cert).on_click(cx.listener(
                            |this, checked: &bool, _, cx| {
                                this.trust_cert = *checked;
                                cx.notify();
                            },
                        ))),
                )
            })
    }
}
