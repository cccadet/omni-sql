//! Create or edit a connection. The password goes to the OS keyring; the
//! rest to the app database.

use crate::i18n::{n, t, tr};
use std::collections::BTreeMap;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};

use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable as _, WindowExt as _};
use gpui_kit::*;
use gpui_kit::component::Disableable as _;
use gpui_kit::prelude::FluentBuilder as _;
use omni_core::{ConnectionConfig, Dialect, McpAccess, OptionValue, PRODUCTS, Product};
use omni_engine::Engine;

type OnSaved = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Dialects with a native driver today.
const SUPPORTED: [Dialect; 20] = [
    Dialect::Postgres,
    Dialect::MySql,
    Dialect::MariaDb,
    Dialect::SqlServer,
    Dialect::Oracle,
    Dialect::Hana,
    Dialect::Db2,
    Dialect::Sqlite,
    Dialect::BigQuery,
    Dialect::Snowflake,
    Dialect::ClickHouse,
    Dialect::Trino,
    Dialect::Cassandra,
    Dialect::MongoDb,
    Dialect::Firestore,
    Dialect::Odbc,
    Dialect::Jdbc,
    Dialect::FlightSql,
    Dialect::DuckDb,
    Dialect::S3,
];

/// A text option of one kind of connection, saved under `key`.
struct Extra {
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    /// Has a button to choose a file.
    file: bool,
}

const fn extra(key: &'static str, label: &'static str, placeholder: &'static str) -> Extra {
    Extra { key, label, placeholder, file: false }
}

const DEFAULT_SCHEMA: Extra = extra("schema", n("Default schema"), n("optional"));

fn extras(d: Dialect) -> &'static [Extra] {
    match d {
        Dialect::BigQuery => const { &[
            Extra { file: true, ..extra("keyFile", n("Service account key (.json)"), n("empty to use the gcloud sign-in of this computer")) },
            extra("dataset", n("Default dataset"), n("optional")),
            extra("location", n("Location"), n("e.g. US or southamerica-east1 (optional)")),
            extra("maximumBytesBilled", n("Maximum bytes billed per query"), n("e.g. 10 GB (optional)")),
            extra("apiEndpoint", n("API address"), n("empty for Google; an emulator is http://localhost:9050")),
        ] },
        Dialect::Firestore => const { &[
            Extra { file: true, ..extra("keyFile", n("Service account key (.json)"), n("empty to use the gcloud sign-in of this computer")) },
            extra("database", n("Database"), "(default)"),
            extra("warnReads", n("Warn before reading this many documents"), "10000"),
            extra("apiEndpoint", n("API address"), n("empty for Google; an emulator is http://localhost:8080")),
        ] },
        Dialect::Snowflake => const { &[
            Extra { file: true, ..extra("privateKeyFile", n("Private key (.p8)"), n("empty to sign in with a token as the password")) },
            extra("warehouse", n("Warehouse"), n("optional")),
            extra("role", n("Role"), n("optional")),
            extra("database", n("Database"), n("optional")),
            extra("schema", n("Default schema"), "PUBLIC"),
        ] },
        Dialect::Cassandra => const { &[extra("datacenter", n("Local datacenter"), n("optional"))] },
        Dialect::Hana => const { &[DEFAULT_SCHEMA] },
        Dialect::Db2 => const { &[Extra { file: true, ..extra("driverJar", n("Db2 JDBC driver (.jar)"), "C:\\drivers\\jcc.jar") }, DEFAULT_SCHEMA] },
        _ => &[],
    }
}

/// The fields of a connection: the type's, and a product's own authority.
fn fields(d: Dialect, product: Option<&Product>) -> impl Iterator<Item = &'static Extra> {
    const CA: Extra = Extra { file: true, ..extra("sslrootcert", n("Certificate authority (.pem or .crt)"), n("only for a server with its own authority (optional)")) };
    let relational = product.is_some() && matches!(d, Dialect::Postgres | Dialect::MySql);
    extras(d).iter().chain(relational.then_some(const { &CA }))
}

/// Connections with the options `tls` and `trustServerCertificate`.
fn tls_option(d: Dialect, product: Option<&Product>) -> bool {
    product.is_some() || matches!(d, Dialect::ClickHouse | Dialect::Trino | Dialect::Cassandra | Dialect::Hana | Dialect::Db2)
}

pub struct ConnectionDialog {
    engine: Engine,
    existing: Option<ConnectionConfig>,
    dialect: Dialect,
    /// The product behind a compatible protocol (CockroachDB, TiDB…).
    product: Option<&'static Product>,
    /// Inputs of every [`extras`] field, by option key.
    extra_inputs: BTreeMap<&'static str, Entity<InputState>>,
    tls: bool,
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
    /// Firestore: checks before a query may read (`costChecks`).
    cost_checks: bool,
    /// SQLite: open the file read-only (`readOnly`).
    read_only: bool,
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
    /// S3: DuckLake catalogs, each mapping a bucket or lake root to the
    /// catalog that names its tables (`ducklakeMappings`).
    ducklake: Vec<LakeRow>,
    next_lake: usize,
    /// A copy of `existing` saved as a new connection.
    duplicate: bool,
    /// What the form held when opened, to ask before discarding changes.
    initial: String,
    _subs: Vec<Subscription>,
}

/// DuckLake catalog kinds as `ducklakeMappings` names them, with their labels.
const LAKE_KINDS: [(&str, &str); 3] = [("postgres", "PostgreSQL"), ("sqlite", "SQLite"), ("duckdb", "DuckDB")];

/// One DuckLake catalog of the form.
struct LakeRow {
    /// Stable while rows are added and removed, for element ids.
    uid: usize,
    prefix: Entity<InputState>,
    kind: &'static str,
    /// PostgreSQL: the saved connection that holds the catalog.
    connection_id: Option<String>,
    metadata_schema: Entity<InputState>,
    /// SQLite and DuckDB: the catalog file.
    path: Entity<InputState>,
}

/// A DuckLake catalog's values, as typed.
#[derive(Clone, Debug, Default, PartialEq)]
struct LakeDraft {
    prefix: String,
    kind: &'static str,
    connection_id: Option<String>,
    metadata_schema: String,
    path: String,
}

impl LakeRow {
    fn draft(&self, cx: &App) -> LakeDraft {
        LakeDraft {
            prefix: self.prefix.read(cx).value().to_string(),
            kind: self.kind,
            connection_id: self.connection_id.clone(),
            metadata_schema: self.metadata_schema.read(cx).value().to_string(),
            path: self.path.read(cx).value().to_string(),
        }
    }
}

fn lake_path_hint(kind: &str) -> &'static str {
    if kind == "sqlite" { "C:\\data\\catalog.sqlite" } else { "C:\\data\\catalog.ducklake  or  s3://bucket/catalog.ducklake" }
}

/// `ducklakeMappings` as the engine (and the old app) read it, or why a
/// catalog cannot be saved (named by its position). `None`: no catalogs.
fn lake_mappings_json(drafts: &[LakeDraft], buckets: &[String], postgres: &[String]) -> Result<Option<String>, String> {
    if drafts.is_empty() {
        return Ok(None);
    }
    let example = buckets.first().map_or("s3://bucket", String::as_str);
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for (i, d) in drafts.iter().enumerate() {
        let n = i + 1;
        let prefix = d.prefix.trim().trim_end_matches('/').to_string();
        let in_bucket = buckets.iter().any(|b| prefix == *b || prefix.starts_with(&format!("{b}/")));
        if !prefix.starts_with("s3://") || prefix.contains(['@', '\n', '\r']) || !in_bucket {
            return Err(tr!("DuckLake catalog {n}: the prefix must be one of the buckets above or a path inside it, such as {example}/lake.", n = n, example = example));
        }
        if seen.contains(&prefix) {
            return Err(tr!("DuckLake catalog {n}: another catalog already maps {prefix}.", n = n, prefix = prefix));
        }
        seen.push(prefix.clone());
        let mut m = serde_json::Map::new();
        m.insert("prefix".into(), prefix.into());
        m.insert("kind".into(), d.kind.into());
        if d.kind == "postgres" {
            let Some(id) = d.connection_id.as_ref().filter(|id| postgres.contains(id)) else {
                return Err(tr!("DuckLake catalog {n}: choose the PostgreSQL connection that holds the catalog.", n = n));
            };
            m.insert("connectionId".into(), id.clone().into());
            let schema = d.metadata_schema.trim();
            if !schema.is_empty() {
                m.insert("metadataSchema".into(), schema.into());
            }
        } else {
            let path = d.path.trim();
            if path.is_empty() {
                return Err(tr!("DuckLake catalog {n}: enter the catalog file.", n = n));
            }
            m.insert("path".into(), path.into());
        }
        out.push(serde_json::Value::Object(m));
    }
    Ok(Some(serde_json::Value::Array(out).to_string()))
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
    ) -> Entity<Self> {
        let existing = if mode == Mode::New { None } else { existing };
        let form = cx.new(|cx| Self::new(engine, existing, mode == Mode::Duplicate, window, cx));
        let opened = form.clone();
        let on_saved: OnSaved = Rc::new(on_saved);
        let title = match mode {
            Mode::New => t("New connection"),
            Mode::Edit => t("Edit connection"),
            Mode::Duplicate => t("Duplicate connection"),
        };
        window.open_dialog(cx, move |dialog, _, cx| {
            let dialog = dialog.centered();
            let busy = form.read(cx).busy;
            let (f1, f2, f3, f4) = (form.clone(), form.clone(), form.clone(), form.clone());
            let on_saved = on_saved.clone();
            // The test or save result by the buttons, outside the part that scrolls.
            let status = form.read(cx).status.as_ref().map(|(ok, msg)| {
                let color = if *ok { cx.theme().success } else { cx.theme().danger };
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(color.opacity(0.5))
                    .bg(color.opacity(0.1))
                    .text_sm()
                    .text_color(color)
                    .child(msg.clone())
            });
            dialog
                .title(title)
                .w(px(680.))
                // Escape, the backdrop and × ask first when something was typed.
                .on_cancel(move |_, window, cx| !ask_discard(&f3, window, cx))
                .on_ok(crate::chrome::enter_keeps_open)
                .child(form.clone())
                .footer(v_flex().w_full().gap_3().children(status).child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            Button::new("test")
                                .outline()
                                .label(t("Test connection"))
                                .disabled(busy)
                                .on_click(move |_, window, cx| f1.update(cx, |f, cx| f.test(window, cx))),
                        )
                        .child(div().flex_1())
                        .child(Button::new("cancel").ghost().label(t("Cancel")).on_click(move |_, window, cx| {
                            if !ask_discard(&f4, window, cx) {
                                window.close_dialog(cx);
                            }
                        }))
                        .child(Button::new("save").primary().label(t("Save connection")).disabled(busy).on_click(move |_, window, cx| {
                            let saved = f2.update(cx, |f, cx| f.save(window, cx));
                            if let Some(id) = saved {
                                window.close_dialog(cx);
                                on_saved(id, window, cx);
                            }
                        })),
                ))
        });
        opened
    }

    fn new(engine: Engine, existing: Option<ConnectionConfig>, duplicate: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut c = existing.clone().unwrap_or_else(|| ConnectionConfig::new(Dialect::Postgres));
        if duplicate {
            c.label = tr!("{name} (copy)", name = c.label);
        }
        let input = |placeholder: &str, value: &str, window: &mut Window, cx: &mut Context<Self>| {
            let (placeholder, value) = (placeholder.to_string(), value.to_string());
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
        };
        let label = input(t("My database"), &c.label, window, cx);
        let text = |key: &str| match c.options.get(key) {
            Some(OptionValue::Text(t)) => t.clone(),
            _ => String::new(),
        };
        let buckets: Vec<String> = serde_json::from_str(&text("buckets")).unwrap_or_default();
        let field = |m: &serde_json::Value, key: &str| m.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let lakes: Vec<LakeDraft> = serde_json::from_str::<Vec<serde_json::Value>>(&text("ducklakeMappings"))
            .unwrap_or_default()
            .iter()
            .filter_map(|m| {
                let kind = LAKE_KINDS.iter().find(|(k, _)| *k == field(m, "kind"))?.0;
                Some(LakeDraft {
                    prefix: field(m, "prefix"),
                    kind,
                    connection_id: Some(field(m, "connectionId")).filter(|id| !id.is_empty()),
                    metadata_schema: field(m, "metadataSchema"),
                    path: field(m, "path"),
                })
            })
            .collect();
        let endpoint = input("", &if buckets.is_empty() { c.endpoint.clone() } else { buckets.join(" ") }, window, cx);
        let (h, p, d) = if networked(c.dialect) { split_endpoint(&c.endpoint) } else { Default::default() };
        let host = input(t("e.g. 127.0.0.1"), &h, window, cx);
        let port = input("", &p, window, cx);
        let database = input("", &d, window, cx);
        let region = input("us-east-1", &text("region"), window, cx);
        let s3_endpoint = input(t("http://localhost:9000  (empty for AWS)"), &text("endpoint"), window, cx);
        let jar_path = input("C:\\drivers\\vendor-jdbc.jar", &text("jarPath"), window, cx);
        let driver_class = input("com.vendor.jdbc.Driver", &text("driverClassName"), window, cx);
        let user = input("user", &c.user, window, cx);
        let environment = c.environment().map(str::to_string);
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(if existing.is_some() && !duplicate { t("Unchanged (stored in the system keyring)") } else { t("password") })
        });
        let schema_search = input(t("Search schemas…"), "", window, cx);
        // Repaint as fields change: the schema filter, and what Cancel asks.
        let mut extra_inputs = BTreeMap::new();
        for d in SUPPORTED {
            for e in extras(d) {
                // Shared keys (`schema`) are one input, kept when the type changes.
                extra_inputs.entry(e.key).or_insert_with(|| input("", &text(e.key), window, cx));
            }
        }
        extra_inputs.insert("sslrootcert", input("", &text("sslrootcert"), window, cx));
        let subs = [&label, &endpoint, &user, &password, &region, &s3_endpoint, &jar_path, &driver_class, &schema_search]
            .into_iter()
            .chain(extra_inputs.values())
            .map(|i| cx.observe(i, |_, _, cx| cx.notify()))
            .collect();
        let mut this = Self {
            engine,
            dialect: c.dialect,
            product: c.product(),
            extra_inputs,
            tls: c.option_bool("tls").unwrap_or(false),
            encrypt: c.option_bool("encrypt").unwrap_or(true),
            trust_cert: c.option_bool("trustServerCertificate").unwrap_or(false),
            cost_checks: c.option_bool("costChecks").unwrap_or(true),
            read_only: c.option_bool("readOnly").unwrap_or(false),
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
            schemas: c.schemas.clone(),
            known_schemas: Vec::new(),
            schema_search,
            schemas_loading: false,
            ducklake: Vec::new(),
            next_lake: 0,
            duplicate,
            initial: String::new(),
            _subs: subs,
        };
        for lake in lakes {
            this.add_lake(lake, window, cx);
        }
        this.update_placeholder(window, cx);
        this.initial = this.fingerprint(cx);
        this
    }

    /// Everything the form holds, to tell whether it changed since opened.
    fn fingerprint(&self, cx: &App) -> String {
        let inputs = [&self.label, &self.endpoint, &self.host, &self.port, &self.database, &self.user, &self.password, &self.region, &self.s3_endpoint, &self.jar_path, &self.driver_class];
        let values: Vec<String> = inputs.into_iter().chain(self.extra_inputs.values()).map(|i| i.read(cx).value().to_string()).collect();
        let lakes: Vec<LakeDraft> = self.ducklake.iter().map(|r| r.draft(cx)).collect();
        format!(
            "{:?}|{:?}|{}|{values:?}|{:?}|{}|{}|{}|{}|{}|{:?}|{lakes:?}",
            self.dialect, self.product.map(|p| p.id), self.tls, self.environment, self.encrypt, self.trust_cert, self.read_only, self.mcp_access, self.mcp_approval, self.schemas
        )
    }

    /// Adds a DuckLake catalog row holding `draft`.
    fn add_lake(&mut self, draft: LakeDraft, window: &mut Window, cx: &mut Context<Self>) {
        let input = |placeholder: &str, value: &str, window: &mut Window, cx: &mut Context<Self>| {
            let (placeholder, value) = (placeholder.to_string(), value.to_string());
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
        };
        let kind = if draft.kind.is_empty() { "postgres" } else { draft.kind };
        let row = LakeRow {
            uid: self.next_lake,
            prefix: input("s3://bucket/lake", &draft.prefix, window, cx),
            kind,
            connection_id: draft.connection_id,
            metadata_schema: input("public", &draft.metadata_schema, window, cx),
            path: input(lake_path_hint(kind), &draft.path, window, cx),
        };
        self.next_lake += 1;
        for i in [&row.prefix, &row.metadata_schema, &row.path] {
            self._subs.push(cx.observe(i, |_, _, cx| cx.notify()));
        }
        self.ducklake.push(row);
    }

    /// The kind a new catalog starts with: PostgreSQL when one is saved.
    fn default_lake_kind(&self) -> &'static str {
        if self.postgres_connections().is_empty() { "duckdb" } else { "postgres" }
    }

    fn postgres_connections(&self) -> Vec<(String, String)> {
        self.engine.connections().into_iter().filter(|c| c.dialect == Dialect::Postgres).map(|c| (c.id, c.label)).collect()
    }

    /// From the explorer's "Configure catalog": a catalog to fill in for each
    /// suggested lake root not mapped yet.
    pub fn suggest_ducklake(&mut self, roots: &[String], window: &mut Window, cx: &mut Context<Self>) {
        let mapped: Vec<String> = self.ducklake.iter().map(|r| r.prefix.read(cx).value().trim().trim_end_matches('/').to_string()).collect();
        let kind = self.default_lake_kind();
        let mut added = 0;
        for root in roots.iter().filter(|r| !mapped.contains(r)) {
            self.add_lake(LakeDraft { prefix: root.clone(), kind, ..Default::default() }, window, cx);
            added += 1;
        }
        if added > 0 {
            self.status = Some((true, t("Choose the catalog of the suggested lake root under DuckLake catalogs, then save.").into()));
        }
        cx.notify();
    }

    fn choose_lake_file(&mut self, uid: usize, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Choose").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| {
                if let Some(row) = this.ducklake.iter().find(|r| r.uid == uid) {
                    row.path.update(cx, |s, cx| s.set_value(path.display().to_string(), window, cx));
                }
            })
            .ok();
        })
        .detach();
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
            let alert = alert.centered();
            alert.title(t("Discard unsaved changes?")).description(t("The connection details typed here are lost.")).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("discard-keep").outline().label(t("Keep editing")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("discard-ok").danger().label(t("Discard")).on_click(|_, window, cx| {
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
                    Ok(Err(e)) => this.status = Some((false, tr!("Could not load schemas: {error}", error = format!("{e:#}")))),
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
            t("All schemas are synced").to_string()
        } else {
            tr!("{count} selected of {total}", count = self.schemas.len(), total = total)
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
                    .child(div().text_sm().child(t("Schemas to sync")))
                    .child(div().flex_1().text_xs().text_color(theme.muted_foreground).child(summary))
                    .child(
                        Button::new("load-schemas")
                            .outline()
                            .small()
                            .label(if self.schemas_loading { t("Loading…") } else { t("Load schemas") })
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
                        .child(Button::new("schemas-visible").ghost().small().label(t("Select visible")).on_click(cx.listener(move |this, _, _, cx| {
                            for s in &visible {
                                if !this.schemas.contains(s) {
                                    this.schemas.push(s.clone());
                                }
                            }
                            cx.notify();
                        })))
                        .child(Button::new("schemas-clear").ghost().small().label(t("Clear")).on_click(cx.listener(|this, _, _, cx| {
                            this.schemas.clear();
                            cx.notify();
                        }))),
                )
                .child(div().id("schema-list").max_h(px(140.)).overflow_y_scroll().p_1().rounded_md().border_1().border_color(theme.border).child(v_flex().gap_1().children(list)))
            })
            .child(div().text_xs().text_color(theme.muted_foreground).child(t("With none selected, every schema is synced.")))
    }

    fn update_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hint = match self.dialect {
            Dialect::Sqlite => "C:\\path\\to\\database.db".to_string(),
            Dialect::SqlServer => "host[\\instance][:1433][/database]".to_string(),
            Dialect::Oracle => t("host:1521/service  (e.g. localhost:1521/XEPDB1)").to_string(),
            Dialect::Odbc => t("DSN name, or DRIVER=…;SERVER=…;DATABASE=…  (user and password below)").to_string(),
            Dialect::MongoDb => t("mongodb://host:27017/[database][?authSource=admin]  (user and password below)").to_string(),
            Dialect::S3 => "s3://bucket  s3://another-bucket".to_string(),
            Dialect::Jdbc => "jdbc:vendor://host:port/database".to_string(),
            Dialect::FlightSql => t("grpc://host:32010  or  grpc+tls://host:443").to_string(),
            Dialect::DuckDb => String::new(),
            Dialect::BigQuery | Dialect::Firestore => t("project id, e.g. my-project-123").to_string(),
            Dialect::Snowflake => t("account, e.g. myorg-myaccount").to_string(),
            d => tr!("host:{port}/database  or  {scheme}://…", port = d.default_port().unwrap_or(0), scheme = if d == Dialect::Postgres { "postgres" } else { "mysql" }),
        };
        self.endpoint.update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        let port = self.product.map(|p| p.default_port).or(self.dialect.default_port()).map(|p| p.to_string()).unwrap_or_default();
        self.port.update(cx, |s, cx| s.set_placeholder(port, window, cx));
        for e in fields(self.dialect, self.product) {
            self.extra_inputs[e.key].update(cx, |s, cx| s.set_placeholder(t(e.placeholder), window, cx));
        }
        let database = match self.dialect {
            _ if self.product.is_some_and(|p| !p.database.is_empty()) => self.product.map_or("", |p| p.database),
            Dialect::Hana => t("tenant, e.g. HXE (optional)"),
            Dialect::Db2 => "SAMPLE",
            Dialect::ClickHouse => "default",
            Dialect::Trino => t("catalog or catalog/schema"),
            Dialect::Postgres => t("e.g. postgres"),
            Dialect::Oracle => t("e.g. XEPDB1"),
            Dialect::SqlServer => t("e.g. master (optional)"),
            _ => t("optional"),
        };
        self.database.update(cx, |s, cx| s.set_placeholder(database, window, cx));
    }

    fn config(&self, cx: &App) -> Result<ConnectionConfig, String> {
        let mut c = self.existing.clone().unwrap_or_else(|| ConnectionConfig::new(self.dialect));
        c.dialect = self.dialect;
        c.schemas = self.schemas.clone();
        if self.duplicate {
            // Saved as a new connection.
            c.id = ConnectionConfig::new(self.dialect).id;
        }
        c.endpoint = if networked(self.dialect) {
            join_endpoint(self.host.read(cx).value().as_ref(), self.port.read(cx).value().as_ref(), self.database.read(cx).value().as_ref())
        } else {
            self.endpoint.read(cx).value().trim().to_string()
        };
        c.user = self.user.read(cx).value().trim().to_string();
        match self.product {
            Some(p) => c.options.insert("product".into(), OptionValue::Text(p.id.into())),
            None => c.options.remove("product"),
        };
        if tls_option(self.dialect, self.product) {
            c.options.insert("tls".into(), OptionValue::Bool(self.tls || self.product.is_some_and(|p| p.requires_tls)));
            c.options.insert("trustServerCertificate".into(), OptionValue::Bool(self.trust_cert));
            // Compatible products save the port they use, not the protocol's usual one.
            if let Some(p) = self.product
                && self.port.read(cx).value().trim().is_empty()
                && !self.host.read(cx).value().trim().is_empty()
                && !self.host.read(cx).value().contains("://")
            {
                c.endpoint = join_endpoint(self.host.read(cx).value().as_ref(), &p.default_port.to_string(), self.database.read(cx).value().as_ref());
            }
        } else {
            c.options.remove("tls");
        }
        for (key, input) in &self.extra_inputs {
            let value = input.read(cx).value().trim().to_string();
            // Another kind of connection may have it from its URL or an import.
            if *key == "sslrootcert" && self.product.is_none() && self.dialect == self.existing.as_ref().map_or(Dialect::Postgres, |e| e.dialect) {
                continue;
            }
            if value.is_empty() || !fields(self.dialect, self.product).any(|e| e.key == *key) {
                c.options.remove(*key);
            } else {
                c.options.insert((*key).into(), OptionValue::Text(value));
            }
        }
        if self.dialect == Dialect::Db2 && !c.options.contains_key("driverJar") {
            return Err(t("Choose the driver .jar file.").into());
        }
        match self.dialect {
            // The local datasets: nothing to connect to.
            Dialect::DuckDb => {
                c.endpoint = "local.duckdb".into();
                c.user.clear();
            }
            Dialect::S3 => {
                let buckets: Vec<String> = c.endpoint.split([' ', ',', '\n']).filter(|b| !b.is_empty()).map(|b| b.trim_end_matches('/').to_string()).collect();
                if let Some(b) = buckets.iter().find(|b| !b.starts_with("s3://") || b.len() <= 5) {
                    return Err(tr!("{bucket} is not a bucket URI such as s3://bucket.", bucket = b));
                }
                let drafts: Vec<LakeDraft> = self.ducklake.iter().map(|r| r.draft(cx)).collect();
                let postgres: Vec<String> = self.postgres_connections().into_iter().map(|(id, _)| id).collect();
                match lake_mappings_json(&drafts, &buckets, &postgres)? {
                    Some(json) => c.options.insert("ducklakeMappings".into(), OptionValue::Text(json)),
                    None => c.options.remove("ducklakeMappings"),
                };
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
                    return Err(t("A JDBC URL starts with jdbc:").into());
                }
                for (key, input, missing) in [
                    ("jarPath", &self.jar_path, t("Choose the driver .jar file.")),
                    ("driverClassName", &self.driver_class, t("Enter the driver class.")),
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
                return Err(t("Enter at least one bucket, such as s3://bucket.").into());
            }
            return Err(match self.dialect {
                Dialect::Sqlite => t("Choose a database file."),
                Dialect::Jdbc => t("Enter the JDBC URL."),
                Dialect::BigQuery | Dialect::Firestore => t("Enter the project."),
                Dialect::Snowflake => t("Enter the account."),
                _ => t("Enter the server address."),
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
        c.options.remove("costChecks");
        if self.dialect == Dialect::Firestore {
            c.options.insert("costChecks".into(), OptionValue::Bool(self.cost_checks));
            if c.option_str("warnReads").is_some_and(|n| !n.parse::<u64>().is_ok_and(|n| n > 0)) {
                return Err(t("The number of documents to warn from must be a whole number above zero.").into());
            }
        }
        if self.dialect == Dialect::Sqlite && self.read_only {
            c.options.insert("readOnly".into(), OptionValue::Bool(true));
        } else {
            c.options.remove("readOnly");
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
        self.status = Some((true, t("Connecting…").into()));
        cx.notify();
        let rx = self.engine.test_connection(config, password);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.status = Some(match result {
                    Ok(Ok(ms)) => (true, tr!("Connected in {ms} ms", ms = ms)),
                    Ok(Err(e)) => (false, format!("{e:#}")),
                    Err(_) => (false, t("Cancelled").into()),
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

    /// Fills `target` with a file the user picks (the JDBC driver, a SQLite database).
    fn choose_file(&mut self, target: Entity<InputState>, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Choose").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update_in(cx, |_, window, cx| {
                target.update(cx, |s, cx| s.set_value(path.display().to_string(), window, cx));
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
    matches!(
        d,
        Dialect::Postgres
            | Dialect::MySql
            | Dialect::MariaDb
            | Dialect::SqlServer
            | Dialect::Oracle
            | Dialect::ClickHouse
            | Dialect::Trino
            | Dialect::Cassandra
            | Dialect::Hana
            | Dialect::Db2
    )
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
    fn segmented(
        &self,
        id: &'static str,
        current: &str,
        choices: &[(&'static str, &'static str)],
        set: impl Fn(&mut Self, &'static str, &mut Window, &mut Context<Self>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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
                let set = set.clone();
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
                    .on_click(cx.listener(move |this, _, window, cx| {
                        set(this, value, window, cx);
                        cx.notify();
                    }))
            }))
    }

    /// S3: the DuckLake catalogs, one card each, as the old app's list.
    fn render_ducklake(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = |text: String| div().text_xs().text_color(theme.muted_foreground).child(text);
        let postgres = self.postgres_connections();
        let view = cx.entity().downgrade();
        let rows: Vec<AnyElement> = self
            .ducklake
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let uid = row.uid;
                let header = h_flex()
                    .gap_2()
                    .child(div().flex_1().text_xs().font_weight(FontWeight::BOLD).text_color(theme.muted_foreground).child(tr!("CATALOG {number}", number = i + 1)))
                    .child(Button::new("lake-remove").ghost().xsmall().label(t("Remove")).on_click(cx.listener(move |this, _, _, cx| {
                        this.ducklake.retain(|r| r.uid != uid);
                        cx.notify();
                    })));
                let kind = self.segmented(
                    "lake-kind",
                    row.kind,
                    &LAKE_KINDS,
                    move |this, kind, window, cx| {
                        if let Some(r) = this.ducklake.iter_mut().find(|r| r.uid == uid) {
                            r.kind = kind;
                            r.path.update(cx, |s, cx| s.set_placeholder(lake_path_hint(kind), window, cx));
                        }
                    },
                    cx,
                );
                let target = h_flex()
                    .gap_3()
                    .items_end()
                    .child(div().flex_1().child(Self::field(t("Bucket or lake root"), &row.prefix)))
                    .child(v_flex().gap_1().child(div().text_sm().child(t("Catalog"))).child(kind));
                let source = if row.kind == "postgres" {
                    let chosen = row.connection_id.as_ref().and_then(|id| postgres.iter().find(|(c, _)| c == id));
                    let label = chosen.map_or_else(
                        || if postgres.is_empty() { t("No PostgreSQL connection saved").to_string() } else { t("Choose a connection…").to_string() },
                        |(_, l)| l.clone(),
                    );
                    let (list, current, view) = (postgres.clone(), row.connection_id.clone(), view.clone());
                    let pick = Button::new("lake-conn").outline().label(label).disabled(postgres.is_empty()).dropdown_menu(move |mut menu, _, _| {
                        for (id, name) in &list {
                            let (view, id) = (view.clone(), id.clone());
                            let checked = current.as_deref() == Some(id.as_str());
                            menu = menu.item(PopupMenuItem::new(name.clone()).checked(checked).on_click(move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                view.update(cx, |this, cx| {
                                    if let Some(r) = this.ducklake.iter_mut().find(|r| r.uid == uid) {
                                        r.connection_id = Some(id.clone());
                                    }
                                    cx.notify();
                                })
                                .ok();
                            }));
                        }
                        menu
                    });
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_3()
                                .items_end()
                                .child(v_flex().flex_1().gap_1().child(div().text_sm().child(t("PostgreSQL connection with the catalog"))).child(h_flex().child(pick)))
                                .child(div().w(px(200.)).child(Self::field(t("Metadata schema (optional)"), &row.metadata_schema))),
                        )
                        .when(postgres.is_empty(), |el| el.child(muted(t("Save the PostgreSQL connection that holds the catalog first, then choose it here.").into())))
                        .into_any_element()
                } else {
                    let help = if row.kind == "sqlite" { t("A SQLite catalog file on this computer.") } else { t("A .ducklake file on this computer, or in S3 (s3://…, read with this connection's credentials).") };
                    v_flex()
                        .gap_1()
                        .child(div().text_sm().child(t("Catalog file")))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&row.path)))
                                .child(Button::new("lake-browse").outline().label(t("Browse…")).on_click(cx.listener(move |this, _, window, cx| this.choose_lake_file(uid, window, cx)))),
                        )
                        .child(muted(help.into()))
                        .into_any_element()
                };
                v_flex()
                    .id(("lake-row", uid))
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .child(header)
                    .child(target)
                    .child(source)
                    .into_any_element()
            })
            .collect();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("DuckLake catalogs")))
                    .child(div().flex_1().text_xs().text_color(theme.muted_foreground).child(t("optional")))
                    .child(Button::new("lake-add").outline().small().label(t("Add catalog")).on_click(cx.listener(|this, _, window, cx| {
                        let bucket = this.endpoint.read(cx).value().split([' ', ',', '\n']).find(|b| !b.is_empty()).unwrap_or("s3://").trim_end_matches('/').to_string();
                        let kind = this.default_lake_kind();
                        this.add_lake(LakeDraft { prefix: bucket, kind, ..Default::default() }, window, cx);
                        cx.notify();
                    }))),
            )
            .child(muted(t("Map a bucket or a lake root (the DuckLake data path) to the catalog that names its tables. The most specific prefix wins.").into()))
            .children(rows)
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
        let mut items = vec![item(0, div().child(t("Not specified")).into_any_element(), None, current.is_none(), cx)];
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
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("Environment")))
                    .child(Button::new("manage-env").ghost().xsmall().label(t("Environments…")).on_click(move |_, window, cx| {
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
        // Every DuckDB connection is the local datasets, which have theirs from the start.
        let local = self.existing.as_ref().is_some_and(|c| c.dialect == Dialect::DuckDb);
        let kinds = SUPPORTED.iter().filter(move |&&d| (d == Dialect::DuckDb) == local).flat_map(|&d| std::iter::once((d, None)).chain(PRODUCTS.iter().filter(move |p| p.dialect == d).map(move |p| (d, Some(p)))));
        let product = self.product;
        let tiles = kinds.enumerate().map(|(i, (d, p))| {
            let selected = d == dialect && p == product;
            let logo = match p {
                Some(p) => crate::chrome::product_logo(p, px(16.)).into_any_element(),
                None => crate::chrome::dialect_logo(d, px(16.)).into_any_element(),
            };
            h_flex()
                .id(("dialect", i))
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
                .child(logo)
                .child(div().truncate().child(p.map_or(d.label(), |p| p.label)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.dialect != d || this.product != p {
                        this.dialect = d;
                        this.product = p;
                        this.status = None;
                        this.update_placeholder(window, cx);
                        cx.notify();
                    }
                }))
        });
        let grid = div().grid().grid_cols(4).gap_2().children(tiles);
        let access_help = match self.mcp_access {
            "off" => t("Hidden from AI agents connected through MCP."),
            "read" => t("MCP clients can read the schema and run SELECT queries; writes are refused."),
            _ => t("MCP clients can run any SQL; each statement still needs your approval unless approval says otherwise."),
        };
        let approval_help = match self.mcp_approval {
            "autoRead" => t("SELECT runs without asking, in a read-only transaction. Everything else asks."),
            "auto" => t("Any SQL the access allows runs without asking. Destructive SQL (DROP, TRUNCATE, DELETE or UPDATE without WHERE) always asks."),
            _ => t("Every statement waits for your approval in the window. Every request stays in the MCP history."),
        };
        let muted = |text: &'static str| div().text_xs().text_color(theme.muted_foreground).child(text);
        v_flex()
            .gap_3()
            .child(Self::section(t("1 · DATABASE TYPE"), cx))
            .child(grid)
            .child(Self::section(t("2 · DETAILS"), cx))
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(div().flex_1().child(Self::field(t("Name"), &self.label)))
                    .child(div().flex_1().child(self.environment_row(cx))),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("MCP access")))
                    .child(h_flex().child(self.segmented("mcp-access", self.mcp_access, &[("off", t("Off")), ("read", t("Read-only")), ("write", t("Read and write"))], |this, v, _, _| this.mcp_access = v, cx)))
                    .child(muted(access_help)),
            )
            .when(self.mcp_access != "off", |el| {
                el.child(
                    v_flex()
                        .gap_1()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("MCP approval")))
                        .child(h_flex().child(self.segmented(
                            "mcp-approval",
                            self.mcp_approval,
                            &[("ask", t("Always ask")), ("autoRead", t("Auto-approve SELECT")), ("auto", t("Full permission"))],
                            |this, v, _, _| this.mcp_approval = v,
                            cx,
                        )))
                        .child(muted(approval_help)),
                )
            })
            .when(dialect == Dialect::DuckDb, |el| {
                el.child(muted(t("The datasets imported on this computer: query results, files and tables copied for joins. They are kept in local.duckdb.")))
            })
            .when(networked(dialect), |el| {
                el.child(
                    h_flex()
                        .gap_3()
                        .child(div().flex_1().child(Self::field(t("Host"), &self.host)))
                        .child(div().w(px(110.)).child(Self::field(t("Port"), &self.port))),
                )
                .child(Self::field(match dialect { Dialect::Oracle => t("Service"), Dialect::Cassandra => t("Keyspace"), Dialect::Trino => t("Catalog"), _ => t("Database") }, &self.database))
            })
            .when(dialect == Dialect::Sqlite, |el| {
                el.child(
                    v_flex().gap_1().child(div().text_sm().child(t("File"))).child(
                        h_flex().gap_2().child(div().flex_1().child(Input::new(&self.endpoint))).child(
                            Button::new("browse-sqlite").outline().label(t("Browse…")).on_click(cx.listener(|this, _, window, cx| this.choose_file(this.endpoint.clone(), window, cx))),
                        ),
                    ),
                )
                .child(Checkbox::new("sqlite-read-only").label(t("Open read-only")).checked(self.read_only).on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.read_only = *checked;
                    cx.notify();
                })))
            })
            .when(!networked(dialect) && !matches!(dialect, Dialect::DuckDb | Dialect::Sqlite), |el| {
                el.child(Self::field(
                    match dialect {
                        Dialect::S3 => t("Buckets"),
                        Dialect::Jdbc => t("JDBC URL"),
                        Dialect::MongoDb => t("Connection string"),
                        Dialect::Odbc => t("DSN or connection string"),
                        Dialect::BigQuery | Dialect::Firestore => t("Project"),
                        Dialect::Snowflake => t("Account"),
                        _ => t("Server"),
                    },
                    &self.endpoint,
                ))
            })
            .when(dialect == Dialect::S3, |el| {
                el.child(
                    h_flex()
                        .gap_3()
                        .child(div().flex_1().child(Self::field(t("Region"), &self.region)))
                        .child(div().flex_1().child(Self::field(t("Endpoint (optional)"), &self.s3_endpoint))),
                )
            })
            .when(dialect == Dialect::Jdbc, |el| {
                el.child(
                    v_flex().gap_1().child(div().text_sm().child(t("Driver .jar"))).child(
                        h_flex().gap_2().child(div().flex_1().child(Input::new(&self.jar_path))).child(
                            Button::new("browse-jar").outline().label(t("Browse…")).on_click(cx.listener(|this, _, window, cx| this.choose_file(this.jar_path.clone(), window, cx))),
                        ),
                    ),
                )
                .child(Self::field(t("Driver class"), &self.driver_class))
                .child(muted(t("JDBC runs in Java 21 or later, started when the connection is first used.")))
            })
            .when(dialect == Dialect::FlightSql, |el| {
                el.child(muted(t("grpc+tls:// encrypts the connection; grpc:// does not. To sign in with a token, leave the user empty and enter the token as the password.")))
            })
            .children(fields(dialect, product).map(|e| {
                let input = &self.extra_inputs[e.key];
                if !e.file {
                    return Self::field(t(e.label), input).into_any_element();
                }
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child(t(e.label)))
                    .child(h_flex().gap_2().child(div().flex_1().child(Input::new(input))).child(
                        Button::new(SharedString::from(format!("browse-{}", e.key))).outline().label(t("Browse…")).on_click(cx.listener(
                            |this, _, window, cx| this.choose_file(this.extra_inputs[e.key].clone(), window, cx),
                        )),
                    ))
                    .into_any_element()
            }))
            .when(dialect == Dialect::BigQuery, |el| {
                el.child(muted(t("Google charges for the bytes a query reads, not for the rows shown. The limit refuses a query that would read more.")))
            })
            .when(dialect == Dialect::Firestore, |el| {
                el.child(
                    Checkbox::new("cost-checks").label(t("Check indexes and size before large queries")).checked(self.cost_checks).on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.cost_checks = *checked;
                        cx.notify();
                    })),
                )
                .child(muted(t("Google charges for each document read. Connecting only lists the collections; the checks cost from 1 to about 10 reads and are kept for a while. This connection only reads.")))
            })
            .when(dialect == Dialect::Snowflake, |el| {
                el.child(muted(t("With a private key, the password field takes the key's passphrase, if it has one.")))
            })
            .when(dialect == Dialect::Db2, |el| {
                el.child(muted(t("Db2 uses IBM's JDBC driver, which you download from IBM. It runs in Java 21 or later, started when the connection is first used.")))
            })
            // BigQuery and Firestore sign in with the key file or gcloud.
            .when(!matches!(dialect, Dialect::Sqlite | Dialect::DuckDb | Dialect::BigQuery | Dialect::Firestore), |el| {
                let (user, password) = match dialect {
                    Dialect::S3 => (t("Access key ID"), t("Secret access key")),
                    Dialect::Snowflake => (t("User"), t("Token or key passphrase")),
                    _ => (t("User"), t("Password")),
                };
                el.child(
                    h_flex()
                        .gap_3()
                        .child(div().flex_1().child(Self::field(user, &self.user)))
                        .child(div().flex_1().child(v_flex().gap_1().child(div().text_sm().child(password)).child(Input::new(&self.password).mask_toggle()))),
                )
            })
            .when(dialect == Dialect::S3, |el| el.child(self.render_ducklake(cx)))
            .when(dialect == Dialect::SqlServer, |el| {
                el.child(
                    h_flex()
                        .gap_4()
                        .child(Checkbox::new("encrypt").label(t("Encrypt")).checked(self.encrypt).on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.encrypt = *checked;
                            cx.notify();
                        })))
                        .child(Checkbox::new("trust").label(t("Trust server certificate")).checked(self.trust_cert).on_click(cx.listener(
                            |this, checked: &bool, _, cx| {
                                this.trust_cert = *checked;
                                cx.notify();
                            },
                        ))),
                )
            })
            .when(tls_option(dialect, product), |el| {
                let required = product.is_some_and(|p| p.requires_tls);
                el.child(
                    h_flex()
                        .gap_4()
                        .child(Checkbox::new("tls").label(t("Encrypt")).checked(self.tls || required).disabled(required).on_click(cx.listener(
                            |this, checked: &bool, _, cx| {
                                this.tls = *checked;
                                cx.notify();
                            },
                        )))
                        .child(Checkbox::new("tls-trust").label(t("Trust server certificate")).checked(self.trust_cert).on_click(cx.listener(
                            |this, checked: &bool, _, cx| {
                                this.trust_cert = *checked;
                                cx.notify();
                            },
                        ))),
                )
            })
            .when(!matches!(dialect, Dialect::DuckDb | Dialect::S3 | Dialect::Sqlite | Dialect::Firestore), |el| el.child(self.render_schemas(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::{lake_mappings_json, schema_rows, LakeDraft};

    #[test]
    fn ducklake_catalogs_save_in_the_format_the_engine_reads() {
        let buckets = ["s3://omni-test".to_string()];
        let postgres = ["pg-1".to_string()];
        assert_eq!(lake_mappings_json(&[], &buckets, &postgres), Ok(None));
        let file = LakeDraft { prefix: "s3://omni-test/ducklake/data/".into(), kind: "duckdb", path: " s3://omni-test/ducklake/omni.ducklake ".into(), ..Default::default() };
        let pg = LakeDraft { prefix: "s3://omni-test".into(), kind: "postgres", connection_id: Some("pg-1".into()), metadata_schema: " ".into(), ..Default::default() };
        let json = lake_mappings_json(&[file.clone(), pg.clone()], &buckets, &postgres).unwrap().unwrap();
        let saved: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            saved,
            serde_json::json!([
                {"prefix": "s3://omni-test/ducklake/data", "kind": "duckdb", "path": "s3://omni-test/ducklake/omni.ducklake"},
                {"prefix": "s3://omni-test", "kind": "postgres", "connectionId": "pg-1"}
            ])
        );
        // Outside the buckets, a PostgreSQL catalog without its connection (or
        // one that is gone), a file catalog without a path, the same prefix twice.
        let outside = LakeDraft { prefix: "s3://other/lake".into(), ..file.clone() };
        assert!(lake_mappings_json(&[outside], &buckets, &postgres).unwrap_err().starts_with("DuckLake catalog 1:"));
        let gone = LakeDraft { connection_id: Some("deleted".into()), ..pg.clone() };
        assert!(lake_mappings_json(&[file.clone(), gone], &buckets, &postgres).unwrap_err().starts_with("DuckLake catalog 2:"));
        let empty = LakeDraft { path: " ".into(), ..file.clone() };
        assert!(lake_mappings_json(&[empty], &buckets, &postgres).is_err());
        assert!(lake_mappings_json(&[file.clone(), file], &buckets, &postgres).unwrap_err().contains("already maps"));
    }

    #[test]
    fn lists_selected_schemas_first_then_the_loaded_ones_filtered() {
        let selected = ["zeta".to_string(), "public".to_string()];
        assert_eq!(schema_rows(&selected, &[], ""), ["public", "zeta"]);
        let known: Vec<String> = ["zeta", "archive", "public", "beta"].map(String::from).to_vec();
        assert_eq!(schema_rows(&selected, &known, ""), ["public", "zeta", "archive", "beta"]);
        assert_eq!(schema_rows(&selected, &known, "ar"), ["archive"]);
    }
}
