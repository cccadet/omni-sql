//! Create or edit a connection. The password goes to the OS keyring; the
//! rest to the app database.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, IconName, WindowExt as _};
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
                .w(px(560.))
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
                        .child(Button::new("cancel").ghost().label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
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
    }

    fn config(&self, cx: &App) -> Result<ConnectionConfig, String> {
        let mut c = self.existing.clone().unwrap_or_else(|| ConnectionConfig::new(self.dialect));
        c.dialect = self.dialect;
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
                    let saved: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(move |window, cx| {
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
