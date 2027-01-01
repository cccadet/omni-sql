//! The engine: everything between the UI (or MCP) and the databases.
//!
//! It owns a Tokio runtime for the drivers, the app database, and one
//! entry per configured connection holding its catalog, a connection for
//! metadata and one session per editor tab (so a tab's transaction and
//! session settings persist between runs). Callers get results back as
//! `ResultSet`s they can read while rows are still arriving, and futures
//! that work on any executor (GPUI's included).

mod analysis;
mod dump;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, bail, Context as _, Result};
use futures::channel::oneshot;
use omni_core::*;
use omni_sql::Catalog;
use omni_store::{installed, secrets, HistoryEntry, Store};
use parking_lot::{Mutex, RwLock};

pub use analysis::{s3_format_name, sniff_delimiter, JOIN_WORKSPACE, LOCAL_WORKSPACE};
pub use dump::{DumpRequest, DumpSummary};
pub use omni_analysis;
pub use omni_store;

use omni_analysis::DataEngine;

type Session = Arc<tokio::sync::Mutex<Option<Box<dyn Connection>>>>;

struct ConnEntry {
    config: RwLock<ConnectionConfig>,
    password: Mutex<Option<Option<String>>>,
    catalog: RwLock<Arc<Catalog>>,
    synced_at: RwLock<Option<i64>>,
    notes: RwLock<CatalogNotes>,
    meta: Session,
    sessions: Mutex<HashMap<String, Session>>,
    /// The latest run of each tab, cancelled when the tab closes.
    runs: Mutex<HashMap<String, CancellationToken>>,
}

/// Session used for grid edits, apart from the tabs' own sessions.
const EDIT_SESSION: &str = "__omni_edit__";
/// Session for SQL run by MCP clients.
const MCP_SESSION: &str = "__omni_mcp__";
/// MCP's read-only statements, where the driver itself refuses writes.
const MCP_READ_SESSION: &str = "__omni_mcp_read__";
/// Rows [`Engine::import_query`] copies from a connection whose results
/// cannot stream into DuckDB.
pub const IMPORT_ROWS: usize = 10_000;
/// How long the checks before a run may hold it back.
const PREFLIGHT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Setting with the DuckDB memory limit (MB) the user chose.
const MEMORY_LIMIT_SETTING: &str = "analysis.memoryLimitMb";
/// Memory limits offered for local analysis, in MB.
pub const MEMORY_LIMIT_OPTIONS_MB: [u32; 8] = [256, 512, 1024, 2048, 4096, 8192, 16384, 32768];

/// How to read a file being imported; each field matters to its own format.
#[derive(Debug, Clone, Default)]
pub struct FileOptions {
    /// CSV: `None` detects it.
    pub delimiter: Option<String>,
    pub excel: omni_analysis::ExcelOptions,
}

/// Whether a query's rows go straight from the driver into DuckDB.
fn streams_to_analysis(dialect: Dialect) -> bool {
    omni_drivers::driver_for(dialect).is_some() && !matches!(dialect, Dialect::MongoDb | Dialect::Firestore)
}

/// Why a result's rows cannot be edited in the grid: a type so the app can
/// word each case in its own language; `Display` is the English.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotEditable {
    /// The connection could not be reached (the error, as text).
    Connection(String),
    /// Editing is not offered for this kind of connection.
    Dialect(Dialect),
    /// The query's shape (JOIN, GROUP BY…).
    Query(omni_sql::NotEditableReason),
    /// The table is not in the cached catalog.
    NotCached(String),
    /// The session could not tell which table the query read (another
    /// database, a temporary table…), so an edit could reach the wrong one.
    Unresolved(String),
    /// The relation is a view.
    View(String),
    /// The result columns do not match the query's columns.
    ColumnsMismatch,
    /// The table has no known primary key.
    NoPrimaryKey(String),
    /// A primary key column is missing from the result.
    KeyNotInResult(String),
}

impl std::fmt::Display for NotEditable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connection(e) => f.write_str(e),
            Self::Dialect(d) => write!(f, "Editing rows is not available for {} connections.", d.label()),
            Self::Query(r) => write!(f, "{r}"),
            Self::NotCached(t) => write!(f, "Table {t} is not in the cached metadata; refresh the connection's metadata."),
            Self::Unresolved(t) => write!(f, "Could not confirm which table {t} the query read, so its rows cannot be edited safely."),
            Self::View(v) => write!(f, "{v} is a view; only tables can be edited."),
            Self::ColumnsMismatch => f.write_str("The result columns do not match the query."),
            Self::NoPrimaryKey(t) => write!(f, "{t} has no known primary key, so rows cannot be identified safely."),
            Self::KeyNotInResult(k) => write!(f, "The primary key column {k} is not in the result."),
        }
    }
}

/// An edit matched another number of rows than it should; nothing was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditConflict {
    pub affected: u64,
    pub expected: u64,
}

impl std::fmt::Display for EditConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the edit would change {} rows instead of {}; nothing was changed (is the result out of date?)", self.affected, self.expected)
    }
}

impl std::error::Error for EditConflict {}

/// The result was read before its connection was changed to another
/// database: writing there would change rows nobody looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceChanged;

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the connection now points to another database; run the query again before editing its rows")
    }
}

impl std::error::Error for SourceChanged {}

/// How an editable result maps to its table.
#[derive(Debug, Clone)]
pub struct EditableResult {
    pub dialect: Dialect,
    /// The connection's endpoint when the result was read: edits go nowhere else.
    pub endpoint: String,
    pub schema: String,
    pub table: String,
    /// Per result column, the table column it shows (`None`: expression).
    pub columns: Vec<Option<String>>,
    /// Primary-key columns: (result column index, table column).
    pub key: Vec<(usize, String)>,
    pub table_columns: Vec<ColumnMeta>,
}

impl EditableResult {
    /// The key of one result row, for an update or delete.
    pub fn row_key(&self, rs: &ResultSet, row: usize) -> Vec<(String, CellValue)> {
        self.key.iter().map(|(i, name)| (name.clone(), rs.cell_value(row, *i))).collect()
    }
}

/// Progress callback: called (from a runtime thread) whenever a running
/// query has something new to show.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// A run of one or more statements.
#[derive(Clone)]
pub struct Run {
    pub results: Arc<Mutex<Vec<ResultSet>>>,
    pub cancel: CancellationToken,
}

/// The engine's Tokio runtime. Tasks running on it (the MCP server's) hold the
/// engine too, so the last copy may be dropped on one of its own threads,
/// where a plain `Runtime` panics: it would block there to shut down.
struct EngineRuntime(Option<tokio::runtime::Runtime>);

impl std::ops::Deref for EngineRuntime {
    type Target = tokio::runtime::Runtime;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("taken only on drop")
    }
}

impl Drop for EngineRuntime {
    fn drop(&mut self) {
        if tokio::runtime::Handle::try_current().is_ok()
            && let Some(rt) = self.0.take() {
                rt.shutdown_background();
            }
    }
}

#[derive(Clone)]
pub struct Engine {
    rt: Arc<EngineRuntime>,
    store: Store,
    conns: Arc<RwLock<HashMap<String, Arc<ConnEntry>>>>,
    /// Local analysis (DuckDB), opened on first use.
    analysis: Arc<Mutex<Option<Arc<DataEngine>>>>,
    /// Runs and dumps in progress.
    working: Arc<Mutex<Vec<Arc<CancellationToken>>>>,
}

/// Keeps a run or dump among [`Engine::working`] until it ends.
struct Working {
    all: Arc<Mutex<Vec<Arc<CancellationToken>>>>,
    token: Arc<CancellationToken>,
}

impl Drop for Working {
    fn drop(&mut self) {
        self.all.lock().retain(|t| !Arc::ptr_eq(t, &self.token));
    }
}

/// How long a cancelled statement may take to stop before its session is
/// dropped. ODBC cannot interrupt a statement, so waiting gains nothing.
fn cancel_grace(dialect: Dialect) -> std::time::Duration {
    if dialect == Dialect::Odbc { std::time::Duration::from_millis(500) } else { std::time::Duration::from_secs(3) }
}

/// Whether a database refused the user or the password, by its error text.
pub fn is_auth_error(message: &str) -> bool {
    let m = message.to_lowercase();
    ["28p01", "28000", "password authentication failed", "error 1045", "access denied for user", "login failed for user", "18456", "ora-01017", "authentication failed", "wrong user name or password"]
        .iter()
        .any(|p| m.contains(p))
}

/// Whether nothing answered at the server's address, by the error's text: the
/// network's own words and what the drivers say when the wait ends.
pub fn is_unreachable(message: &str) -> bool {
    let m = message.to_lowercase();
    [
        "connection refused", "timed out", "timeout", "did not answer", "no answer in", "dns error", "failed to lookup address",
        "no such host", "unknown host", "unknownhostexception", "network is unreachable", "no route to host",
        // Windows words these in its own language: refused, timed out, network
        // and host unreachable, name not found.
        "(os error 10061)", "(os error 10060)", "(os error 10051)", "(os error 10065)", "(os error 11001)", "(os error 11004)",
    ]
    .iter()
    .any(|p| m.contains(p))
}

/// What a driver needs to open `e`, password from the keyring included.
fn connect_params(e: &ConnEntry) -> Result<ConnectParams> {
    let password = {
        let mut cached = e.password.lock();
        match cached.as_ref() {
            Some(p) => p.clone(),
            None => {
                let p = secrets::get(&e.config.read())?;
                *cached = Some(p.clone());
                p
            }
        }
    };
    Ok(ConnectParams { config: e.config.read().clone(), password })
}

/// The schema the session reads the table of a single-table SELECT from, asked
/// before the statement runs: `SET search_path`, `USE` and the like change
/// what an unqualified name means, and edits run in another session. `None`
/// when `sql` is another kind of statement or the table cannot be told.
async fn source_schema(conn: &mut Box<dyn Connection>, dialect: Dialect, sql: &str, cancel: &CancellationToken) -> Option<String> {
    let d = omni_sql::SqlDialect::get(dialect);
    let first = omni_sql::lexer::tokenize(sql, d).into_iter().find(|t| !t.is_trivia())?;
    if !(first.is_kw("SELECT") || first.is_kw("WITH")) {
        return None;
    }
    let omni_sql::Editability::Editable { table, .. } = omni_sql::analyze_editability(sql, dialect) else { return None };
    let text = |s: &str| omni_sql::edit::literal(dialect, &CellValue::Text(s.into()), "text").ok();
    let ask = match dialect {
        // A database other than the connection's is out of the edits' reach.
        Dialect::SqlServer => {
            let object = text(&dialect.quote_ident(&table.name))?;
            let catalog = match &table.catalog {
                Some(c) => text(c)?,
                None => "DB_NAME()".into(),
            };
            let schema = match &table.schema {
                Some(s) => text(s)?,
                None => format!("OBJECT_SCHEMA_NAME(OBJECT_ID({object}))"),
            };
            format!(
                "SELECT {schema} WHERE DB_NAME() = {catalog} AND DB_NAME() = COALESCE(NULLIF(ORIGINAL_DB_NAME(), ''), CAST(LOGINPROPERTY(ORIGINAL_LOGIN(), 'DefaultDatabase') AS nvarchar(128)), N'master')"
            )
        }
        _ if table.schema.is_some() => return table.schema,
        Dialect::Postgres => format!(
            "SELECT n.nspname::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relname = {} AND pg_catalog.pg_table_is_visible(c.oid)",
            text(&table.name)?
        ),
        Dialect::MySql | Dialect::MariaDb => "SELECT DATABASE()".into(),
        Dialect::Oracle => "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual".into(),
        // A temporary table hides the file's own.
        Dialect::Sqlite => format!("SELECT 'main' WHERE NOT EXISTS (SELECT 1 FROM temp.sqlite_master WHERE lower(name) = lower({}))", text(&table.name)?),
        _ => return None,
    };
    let rs = ResultSet::with_budget(ask.clone(), 1 << 16, 2);
    conn.execute(&ask, &rs, cancel).await.ok()?;
    rs.cell_text(0, 0)
}

fn default_schemas(config: &ConnectionConfig) -> Vec<String> {
    match config.dialect {
        Dialect::Postgres => vec!["public".into()],
        Dialect::DuckDb => vec!["main".into()],
        Dialect::SqlServer => vec!["dbo".into()],
        Dialect::Sqlite => vec!["main".into()],
        Dialect::Oracle => vec![config.user.to_uppercase()],
        Dialect::MySql | Dialect::MariaDb | Dialect::Cassandra => omni_drivers::endpoint::parse_host_endpoint(&config.endpoint).database.into_iter().collect(),
        Dialect::ClickHouse => vec![omni_drivers::endpoint::parse_host_endpoint(&config.endpoint).database.unwrap_or_else(|| "default".into())],
        // catalog/schema
        Dialect::Trino => omni_drivers::endpoint::parse_host_endpoint(&config.endpoint).database.and_then(|d| Some(d.split_once('/')?.1.to_string())).into_iter().collect(),
        Dialect::BigQuery => config.option_str("dataset").map(str::to_string).into_iter().collect(),
        Dialect::Firestore => vec![config.option_str("database").map(str::trim).filter(|d| !d.is_empty()).unwrap_or("(default)").to_string()],
        Dialect::Snowflake => vec![config.option_str("schema").unwrap_or("PUBLIC").to_string()],
        Dialect::Hana | Dialect::Db2 => vec![config.option_str("schema").map_or_else(|| config.user.to_uppercase(), str::to_string)],
        _ => vec![],
    }
}

/// The root collection whose every field `sql` shows, without a filter, as
/// the catalog has it.
fn learned_relation<'a>(catalog: &'a Catalog, sql: &str) -> Option<(&'a str, &'a RelationMeta)> {
    let q = omni_sql::firestore_query(sql).ok().filter(|q| q.shows_all_fields())?;
    let schema = catalog.schemas.first()?;
    Some((&schema.name, schema.relations.iter().find(|r| r.name == q.collection)?))
}

/// Carries the columns and counts read for each table into a new listing.
fn keep_learned(new: &mut [SchemaMeta], old: &[SchemaMeta]) {
    for schema in new {
        let Some(old) = old.iter().find(|s| s.name == schema.name) else { continue };
        for r in &mut schema.relations {
            if let Some(old) = old.relations.iter().find(|o| o.name == r.name) {
                r.columns = old.columns.clone();
                r.stats = old.stats.clone();
            }
        }
    }
}

/// What `Engine::stage_installed` could not bring over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedImport {
    /// Passwords that could not be copied; the app asks for them.
    pub passwords_missing: usize,
    /// The local analysis data here was kept instead of the installed copy's.
    pub analysis_kept: bool,
}

impl Engine {
    /// Opens the app database at its default location, importing the
    /// previous app's connections the first time.
    pub fn open_default() -> Result<Self> {
        let path = omni_store::default_path();
        match installed::apply(&path, &analysis::default_path()) {
            Ok(true) => tracing::info!("imported the installed copy's data"),
            Ok(false) => {}
            Err(e) => tracing::warn!("importing the installed copy's data failed: {e:#}"),
        }
        let store = Store::open(path)?;
        // An installed copy already has the previous app's data, and newer.
        if installed::source().is_some() {
            return Self::with_store(store);
        }
        if let Some(legacy) = omni_store::legacy_path() {
            match store.import_legacy_once(&legacy) {
                Ok(n) if n > 0 => {
                    tracing::info!("imported {n} connections from {}", legacy.display());
                    for c in store.connections()? {
                        if let Err(e) = secrets::adopt(&c) {
                            tracing::warn!("password of an imported connection: {e:#}");
                        }
                    }
                }
                Err(e) => tracing::warn!("legacy import failed: {e:#}"),
                _ => {}
            }
        }
        if let Some(location) = omni_store::local_storage::default_location() {
            match store.import_local_storage_once(&location) {
                Ok(n) if n != Default::default() => {
                    tracing::info!("imported from the previous app's localStorage: {} tabs, {} history entries, {} settings", n.tabs, n.history, n.settings)
                }
                Err(e) => tracing::warn!("localStorage import failed: {e:#}"),
                _ => {}
            }
        }
        Self::with_store(store)
    }

    /// Copies the installed copy's data, to be merged the next time the app
    /// starts (`omni_store::installed`). May take a while: not on the UI thread.
    pub fn stage_installed(&self) -> Result<StagedImport> {
        let from = installed::source().ok_or_else(|| anyhow!("no installed omni-sql was found"))?;
        // Datasets already here stay: two databases cannot become one.
        let theirs = installed::analysis_in(&from).exists();
        let ours = theirs && analysis::default_path().exists() && self.analysis()?.has_datasets().map_err(|e| anyhow!(e))?;
        let passwords_missing = installed::stage(&from, self.store.path(), theirs && !ours)?;
        Ok(StagedImport { passwords_missing, analysis_kept: ours })
    }

    pub fn with_store(store: Store) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("omni-db")
            .enable_all()
            .build()?;
        let engine = Self { rt: Arc::new(EngineRuntime(Some(rt))), store, conns: Default::default(), analysis: Default::default(), working: Default::default() };
        for c in engine.store.connections()? {
            engine.install(c);
        }
        Ok(engine)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.rt
    }

    fn track(&self, cancel: &CancellationToken) -> Working {
        let token = Arc::new(cancel.clone());
        self.working.lock().push(token.clone());
        Working { all: self.working.clone(), token }
    }

    /// Runs and dumps in progress.
    pub fn running(&self) -> usize {
        self.working.lock().len()
    }

    /// Before the app closes: cancels what is running, on the server too,
    /// and waits a moment for it to end (a dump removes its partial file).
    pub fn shutdown(&self) {
        for t in self.working.lock().iter() {
            t.cancel();
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while self.running() > 0 && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn install(&self, config: ConnectionConfig) -> Arc<ConnEntry> {
        let (schemas, synced) = self.store.metadata(&config.id).unwrap_or_default();
        let catalog = Catalog::new(schemas, default_schemas(&config));
        let entry = Arc::new(ConnEntry {
            config: RwLock::new(config.clone()),
            password: Mutex::new(None),
            catalog: RwLock::new(Arc::new(catalog)),
            synced_at: RwLock::new(synced),
            notes: Default::default(),
            meta: Default::default(),
            sessions: Default::default(),
            runs: Default::default(),
        });
        self.conns.write().insert(config.id, entry.clone());
        entry
    }

    fn entry(&self, id: &str) -> Result<Arc<ConnEntry>> {
        self.conns.read().get(id).cloned().ok_or_else(|| anyhow!("unknown connection {id}"))
    }

    // ───────── connections

    pub fn connections(&self) -> Vec<ConnectionConfig> {
        let mut out: Vec<ConnectionConfig> = self.conns.read().values().map(|e| e.config.read().clone()).collect();
        out.sort_by_key(|a| a.label.to_lowercase());
        out
    }

    pub fn connection(&self, id: &str) -> Option<ConnectionConfig> {
        self.conns.read().get(id).map(|e| e.config.read().clone())
    }

    /// Saves a connection. `password`: `Some` replaces the stored secret
    /// (empty string removes it), `None` keeps it.
    pub fn save_connection(&self, config: ConnectionConfig, password: Option<String>) -> Result<()> {
        self.store.save_connection(&config)?;
        if let Some(pw) = &password {
            if pw.is_empty() { secrets::delete(&config)? } else { secrets::set(&config, pw)? }
        }
        let existing = self.conns.read().get(&config.id).cloned();
        match existing {
            Some(e) => {
                let changed = {
                    let old = e.config.read();
                    old.endpoint != config.endpoint || old.user != config.user || old.options != config.options || old.dialect != config.dialect
                };
                *e.config.write() = config.clone();
                if password.is_some() || changed {
                    *e.password.lock() = password.map(|p| Some(p).filter(|p| !p.is_empty()));
                    self.disconnect(&config.id);
                }
            }
            None => {
                let e = self.install(config);
                if let Some(pw) = password {
                    *e.password.lock() = Some(Some(pw).filter(|p| !p.is_empty()));
                }
            }
        }
        Ok(())
    }

    /// The connection to the local analysis datasets, created with `label` when
    /// there is none. MCP clients may only read a created one.
    pub fn local_analysis_connection(&self, label: &str) -> Result<ConnectionConfig> {
        if let Some(c) = self.connections().into_iter().find(|c| c.dialect == Dialect::DuckDb) {
            return Ok(c);
        }
        let mut c = ConnectionConfig::new(Dialect::DuckDb);
        c.label = label.into();
        c.endpoint = "local.duckdb".into();
        c.options.insert("mcpAccess".into(), OptionValue::Text("read".into()));
        self.save_connection(c.clone(), None)?;
        Ok(c)
    }

    /// Whether this is the only connection to the local datasets, which stays:
    /// they would have nowhere to open. Older versions allowed several.
    pub fn is_local_analysis(&self, id: &str) -> bool {
        let mut local = self.connections().into_iter().filter(|c| c.dialect == Dialect::DuckDb);
        local.next().is_some_and(|c| c.id == id) && local.next().is_none()
    }

    pub fn delete_connection(&self, id: &str) -> Result<()> {
        if self.is_local_analysis(id) {
            bail!("the local analysis connection is part of the app and cannot be removed");
        }
        if let Some(e) = self.conns.write().remove(id) {
            e.runs.lock().values().for_each(CancellationToken::cancel);
            let cfg = e.config.read().clone();
            let _ = secrets::delete(&cfg);
        }
        self.store.delete_connection(id)
    }

    /// Puts a connection in a folder (`None`: no folder).
    pub fn move_connection(&self, id: &str, group_id: Option<&str>) -> Result<()> {
        self.store.move_connection(id, group_id)?;
        if let Ok(e) = self.entry(id) {
            e.config.write().group_id = group_id.map(str::to_string);
        }
        Ok(())
    }

    /// Deletes a folder; its connections move to no folder.
    pub fn delete_group(&self, id: &str) -> Result<()> {
        for c in self.connections().iter().filter(|c| c.group_id.as_deref() == Some(id)) {
            self.move_connection(&c.id, None)?;
        }
        self.store.delete_group(id)
    }

    /// Drops every open session of a connection (they reconnect on demand).
    pub fn disconnect(&self, id: &str) {
        if let Ok(e) = self.entry(id) {
            e.sessions.lock().clear();
            if let Ok(mut m) = e.meta.try_lock() {
                *m = None;
            }
        }
    }

    /// Whether the connection names a user but no password is stored for it
    /// (an imported one): some servers accept that, the others have to ask.
    pub fn missing_password(&self, id: &str) -> bool {
        self.entry(id).is_ok_and(|e| {
            let c = e.config.read().clone();
            !c.user.is_empty()
                && !c.option_bool("integratedSecurity").unwrap_or(false)
                && !matches!(c.dialect, Dialect::Sqlite | Dialect::DuckDb)
                && connect_params(&e).is_ok_and(|p| p.password.is_none_or(|p| p.is_empty()))
        })
    }

    /// Whether another password could solve the failure `why` to connect: the
    /// database refused it, or none is stored. A server that is off or out of
    /// reach never got to ask for one; any other text may be a database
    /// complaining of the missing password in its own words.
    pub fn password_may_help(&self, id: &str, why: &str) -> bool {
        is_auth_error(why) || (!is_unreachable(why) && self.missing_password(id))
    }

    /// Whether a session is open now, or busy.
    pub fn is_connected(&self, id: &str) -> bool {
        self.entry(id).is_ok_and(|e| e.meta.try_lock().map(|m| m.is_some()).unwrap_or(true) || e.sessions.lock().values().any(|s| s.try_lock().map(|c| c.is_some()).unwrap_or(true)))
    }

    pub fn catalog(&self, id: &str) -> Arc<Catalog> {
        self.entry(id).map(|e| e.catalog.read().clone()).unwrap_or_default()
    }

    pub fn synced_at(&self, id: &str) -> Option<i64> {
        self.entry(id).ok().and_then(|e| *e.synced_at.read())
    }

    /// What the last metadata refresh of this session found but the catalog
    /// cannot show (an S3 listing cut short, unmapped DuckLake data).
    pub fn catalog_notes(&self, id: &str) -> CatalogNotes {
        self.entry(id).map(|e| e.notes.read().clone()).unwrap_or_default()
    }

    fn params(&self, e: &ConnEntry) -> Result<ConnectParams> {
        connect_params(e)
    }

    /// Uses the DuckDB file at `path` instead of the default one, importing
    /// nothing from the previous app (tests).
    pub fn open_analysis_at(&self, path: &std::path::Path) -> Result<()> {
        *self.analysis.lock() = Some(analysis::open_at(path, self.conns.clone())?);
        Ok(())
    }

    /// The local analysis engine (`local.duckdb`), opened (and the previous
    /// app's copied) on first use.
    pub fn analysis(&self) -> Result<Arc<DataEngine>> {
        let mut slot = self.analysis.lock();
        if let Some(data) = slot.as_ref() {
            return Ok(data.clone());
        }
        let path = analysis::default_path();
        let open = || analysis::open(&path, self.conns.clone());
        // Opening may copy the previous app's database: off the runtime's async threads.
        let data = match tokio::runtime::Handle::try_current() {
            Ok(_) => tokio::task::block_in_place(open)?,
            Err(_) => open()?,
        };
        // The memory limit chosen in a previous run.
        if let Some(mb) = self.store.setting::<u32>(MEMORY_LIMIT_SETTING)
            && mb != data.memory_limit_mb()
            && let Err(e) = data.set_memory_limit_mb(mb)
        {
            tracing::warn!("analysis memory limit {mb} MB not applied: {e}");
        }
        *slot = Some(data.clone());
        Ok(data)
    }

    fn driver(&self, dialect: Dialect) -> Result<Arc<dyn Driver>> {
        match dialect {
            Dialect::DuckDb | Dialect::S3 => Ok(Arc::new(analysis::AnalysisDriver { data: self.analysis()?, conns: self.conns.clone() })),
            d => omni_drivers::driver_for(d).ok_or_else(|| anyhow!("{} is not supported yet", d.label())),
        }
    }

    fn spawn<T: Send + 'static>(&self, fut: impl std::future::Future<Output = T> + Send + 'static) -> oneshot::Receiver<T> {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(async move {
            let _ = tx.send(fut.await);
        });
        rx
    }

    /// Opens a throwaway connection with the given settings; the time it took,
    /// in milliseconds.
    pub fn test_connection(&self, config: ConnectionConfig, password: Option<String>) -> oneshot::Receiver<Result<u128>> {
        let this = self.clone();
        self.spawn(async move {
            let driver = this.driver(config.dialect)?;
            let started = Instant::now();
            let mut c = driver.connect(&ConnectParams { config, password }).await?;
            c.ping().await?;
            Ok(started.elapsed().as_millis())
        })
    }

    /// The schemas a throwaway connection with these settings can see, for
    /// choosing which to sync.
    pub fn list_schemas(&self, config: ConnectionConfig, password: Option<String>) -> oneshot::Receiver<Result<Vec<String>>> {
        let this = self.clone();
        self.spawn(async move {
            let driver = this.driver(config.dialect)?;
            let mut c = driver.connect(&ConnectParams { config, password }).await?;
            c.list_schemas().await
        })
    }

    /// Opens (or reuses) the connection's metadata session and pings it:
    /// whether the database answers now.
    pub fn check(&self, id: &str) -> oneshot::Receiver<Result<()>> {
        let this = self.clone();
        let id = id.to_string();
        self.spawn(async move {
            let e = this.entry(&id)?;
            let params = this.params(&e)?;
            let mut guard = this.ensure(params.clone(), &e.meta).await?;
            if guard.as_mut().unwrap().ping().await.is_ok() {
                return Ok(());
            }
            // A dropped connection: reconnect once.
            *guard = None;
            drop(guard);
            let mut guard = this.ensure(params, &e.meta).await?;
            guard.as_mut().unwrap().ping().await
        })
    }

    async fn ensure<'a>(&self, params: ConnectParams, slot: &'a Session) -> Result<tokio::sync::MutexGuard<'a, Option<Box<dyn Connection>>>> {
        let mut guard = slot.lock().await;
        if guard.is_none() {
            let driver = self.driver(params.config.dialect)?;
            *guard = Some(driver.connect(&params).await?);
        }
        Ok(guard)
    }

    // ───────── metadata

    /// Reads the catalog from the database and caches it. Resolves to the
    /// number of relations found.
    pub fn refresh_metadata(&self, id: &str) -> oneshot::Receiver<Result<usize>> {
        let this = self.clone();
        let id = id.to_string();
        self.spawn(async move {
            let e = this.entry(&id)?;
            let params = this.params(&e)?;
            let schemas_filter = params.config.schemas.clone();
            let params_dialect = params.config.dialect;
            let mut guard = this.ensure(params.clone(), &e.meta).await?;
            let conn = guard.as_mut().unwrap();
            let (mut meta, notes) = match conn.introspect(&schemas_filter).await {
                Ok(m) => (m, conn.catalog_notes()),
                Err(err) => {
                    // A dropped connection: reconnect once.
                    *guard = None;
                    drop(guard);
                    let mut guard = this.ensure(params, &e.meta).await.context(format!("{err:#}"))?;
                    let conn = guard.as_mut().unwrap();
                    (conn.introspect(&schemas_filter).await?, conn.catalog_notes())
                }
            };
            *e.notes.write() = notes;
            if params_dialect == Dialect::Firestore {
                // Its listing has no fields, and reading them again costs.
                keep_learned(&mut meta, &e.catalog.read().schemas);
            }
            let count = meta.iter().map(|s| s.relations.len()).sum();
            this.store.save_metadata(&id, &meta)?;
            let (all, synced) = this.store.metadata(&id)?;
            *e.catalog.write() = Arc::new(Catalog::new(all, default_schemas(&e.config.read())));
            *e.synced_at.write() = synced;
            Ok(count)
        })
    }

    /// Changes one relation of the cached catalog.
    fn update_relation(&self, e: &ConnEntry, id: &str, schema: &str, table: &str, change: impl FnOnce(&mut RelationMeta)) -> Result<()> {
        let mut catalog = e.catalog.write();
        let mut schemas = catalog.schemas.clone();
        let relation = schemas.iter_mut().find(|s| s.name == schema).and_then(|s| s.relations.iter_mut().find(|r| r.name == table));
        change(relation.with_context(|| format!("{table} is not in the cached metadata"))?);
        self.store.update_metadata(id, &schemas)?;
        *catalog = Arc::new(Catalog::new(schemas, default_schemas(&e.config.read())));
        Ok(())
    }

    /// Reads a table's columns from a few of its rows, for databases whose
    /// listing has none (Firestore).
    pub fn sample_columns(&self, id: &str, schema: &str, table: &str) -> oneshot::Receiver<Result<()>> {
        let (this, id, schema, table) = (self.clone(), id.to_string(), schema.to_string(), table.to_string());
        self.spawn(async move {
            let e = this.entry(&id)?;
            let columns = this.ensure(this.params(&e)?, &e.meta).await?.as_mut().unwrap().sample(&schema, &table).await?;
            this.update_relation(&e, &id, &schema, &table, |r| r.columns = columns)
        })
    }

    /// Counts a table's rows, and reads its columns and indexes again.
    pub fn update_statistics(&self, id: &str, schema: &str, table: &str) -> oneshot::Receiver<Result<u64>> {
        let (this, id, schema, table) = (self.clone(), id.to_string(), schema.to_string(), table.to_string());
        self.spawn(async move {
            let e = this.entry(&id)?;
            let mut guard = this.ensure(this.params(&e)?, &e.meta).await?;
            let conn = guard.as_mut().unwrap();
            let rows = conn.count_rows(&schema, &table).await?;
            let columns = conn.sample(&schema, &table).await?;
            // Listing indexes takes a permission that reading does not.
            let indexes = conn.indexes(&schema, &table).await.inspect_err(|e| tracing::debug!("cannot list the indexes: {e:#}")).ok();
            drop(guard);
            this.update_relation(&e, &id, &schema, &table, |r| {
                r.columns = columns;
                r.stats = Some(RelationStats { rows, counted_at: omni_store::now_ms(), indexes });
            })?;
            Ok(rows)
        })
    }

    /// What `sql` would meet if it ran now keeping `max_rows` rows, on
    /// databases that charge by document. Checks that fail or take long say
    /// nothing: they never keep a query from running.
    pub fn preflight(&self, id: &str, sql: &str, max_rows: usize) -> oneshot::Receiver<Result<Vec<RunWarning>>> {
        let (this, id, sql) = (self.clone(), id.to_string(), sql.to_string());
        self.spawn(async move {
            let e = this.entry(&id)?;
            if e.config.read().dialect != Dialect::Firestore {
                return Ok(vec![]);
            }
            let params = this.params(&e)?;
            let check = async {
                let mut guard = this.ensure(params, &e.meta).await?;
                let conn = guard.as_mut().unwrap();
                let mut out = vec![];
                for st in omni_sql::split(&sql, omni_sql::SqlDialect::get(Dialect::Firestore)) {
                    let st = &sql[st.range];
                    let known = learned_relation(&e.catalog.read(), st).and_then(|(_, r)| Some(r.stats.as_ref()?.rows));
                    out.extend(conn.preflight(st, max_rows, known).await?);
                }
                anyhow::Ok(out)
            };
            Ok(match tokio::time::timeout(PREFLIGHT_TIMEOUT, check).await {
                Ok(Ok(warnings)) => warnings,
                Ok(Err(e)) => {
                    tracing::debug!("cannot check the query before running it: {e:#}");
                    vec![]
                }
                Err(_) => vec![],
            })
        })
    }

    /// Fields a `SELECT *` already paid for, for a collection without any yet.
    fn learn_columns(&self, e: &ConnEntry, id: &str, sql: &str, rs: &ResultSet) {
        if e.config.read().dialect != Dialect::Firestore || rs.row_count() == 0 {
            return;
        }
        let Some((schema, table)) = learned_relation(&e.catalog.read(), sql).filter(|(_, r)| r.columns.is_empty()).map(|(s, r)| (s.to_string(), r.name.clone())) else { return };
        let columns = rs.columns().into_iter().enumerate().map(|(i, c)| ColumnMeta {
            name: c.name,
            data_type: c.data_type,
            nullable: i > 0,
            // The document's id comes first.
            is_primary_key: i == 0,
            default_value: None,
            description: None,
            foreign_key_to: None,
            fields: vec![],
        });
        if let Err(err) = self.update_relation(e, id, &schema, &table, |r| r.columns = columns.collect()) {
            tracing::debug!("cannot keep the fields of {table}: {err:#}");
        }
    }

    pub fn indexes(&self, id: &str, schema: &str, table: &str) -> oneshot::Receiver<Result<Vec<IndexMeta>>> {
        let (this, id, schema, table) = (self.clone(), id.to_string(), schema.to_string(), table.to_string());
        self.spawn(async move {
            let e = this.entry(&id)?;
            let mut g = this.ensure(this.params(&e)?, &e.meta).await?;
            g.as_mut().unwrap().indexes(&schema, &table).await
        })
    }

    pub fn definition(&self, id: &str, kind: DefinitionKind, schema: &str, name: &str) -> oneshot::Receiver<Result<String>> {
        let (this, id, schema, name) = (self.clone(), id.to_string(), schema.to_string(), name.to_string());
        self.spawn(async move {
            let e = this.entry(&id)?;
            let mut g = this.ensure(this.params(&e)?, &e.meta).await?;
            g.as_mut().unwrap().definition(kind, &schema, &name).await
        })
    }

    pub fn explain(&self, id: &str, tab: &str, sql: &str) -> oneshot::Receiver<Result<Plan>> {
        let (this, id, sql) = (self.clone(), id.to_string(), sql.to_string());
        let tab = tab.to_string();
        self.spawn(async move {
            let e = this.entry(&id)?;
            let dialect = e.config.read().dialect;
            // Some databases would run what follows the explained statement.
            if omni_sql::split(&sql, omni_sql::SqlDialect::get(dialect)).len() > 1 {
                bail!("Explain takes one statement at a time");
            }
            let session = e.sessions.lock().entry(tab).or_default().clone();
            let mut g = this.ensure(this.params(&e)?, &session).await?;
            g.as_mut().unwrap().explain(&sql).await
        })
    }

    /// The plan of a query of MongoDB's SQL mode.
    pub fn explain_mongo_sql(&self, conn_id: &str, sql: &str) -> oneshot::Receiver<Result<Plan>> {
        let (this, conn_id, sql) = (self.clone(), conn_id.to_string(), sql.to_string());
        self.spawn(async move {
            let data = this.analysis()?;
            let request = omni_analysis::MongoQueryRequest { operation_id: analysis::operation_id(), connection_id: conn_id, sql, limit: 1000, explain: true };
            let result = tokio::task::spawn_blocking(move || data.query_mongo(request)).await?.map_err(|e| anyhow!(e))?;
            let cell = |v: &serde_json::Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
            let text = result.rows.iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join("\n")).collect::<Vec<_>>().join("\n\n");
            Ok(Plan { format: PlanFormat::Text, text })
        })
    }

    // ───────── execution

    /// Runs `sql` (one or more statements) in the tab's session. Each
    /// statement gets its own `ResultSet`; execution stops at the first
    /// error. `notify` is called when something new can be shown.
    pub fn run(&self, conn_id: &str, tab: &str, sql: &str, notify: Notify) -> Run {
        self.run_limited(conn_id, tab, sql, usize::MAX, notify)
    }

    /// [`Self::run`] keeping at most `max_rows` rows per statement (the
    /// tab's Row limit); a statement with more ends `Truncated`.
    pub fn run_limited(&self, conn_id: &str, tab: &str, sql: &str, max_rows: usize, notify: Notify) -> Run {
        let run = Run { results: Default::default(), cancel: CancellationToken::new() };
        let (this, conn_id, tab, sql) = (self.clone(), conn_id.to_string(), tab.to_string(), sql.to_string());
        let out = run.clone();
        let working = self.track(&run.cancel);
        self.keep_run(&conn_id, &tab, &run.cancel);
        self.rt.spawn(async move {
            let _working = working;
            let fail = |msg: String| {
                let rs = ResultSet::new(sql.clone());
                rs.finish(ResultState::Failed(msg), Default::default());
                out.results.lock().push(rs);
                notify();
            };
            let e = match this.entry(&conn_id) {
                Ok(e) => e,
                Err(err) => return fail(format!("{err:#}")),
            };
            let dialect = e.config.read().dialect;
            let statements: Vec<String> = omni_sql::split(&sql, omni_sql::SqlDialect::get(dialect))
                .into_iter()
                .map(|s| sql[s.range].to_string())
                .collect();
            if statements.is_empty() {
                return;
            }
            let session = e.sessions.lock().entry(tab).or_default().clone();
            let params = match this.params(&e) {
                Ok(p) => p,
                Err(err) => return fail(format!("{err:#}")),
            };
            let mut guard = match this.ensure(params, &session).await {
                Ok(g) => g,
                Err(err) => return fail(format!("{err:#}")),
            };
            for st in statements {
                let rs = ResultSet::with_budget(st.clone(), omni_core::result::DEFAULT_RESULT_BUDGET_BYTES, max_rows);
                out.results.lock().push(rs.clone());
                notify();
                // Keep the UI fed while rows stream in.
                let ticker = {
                    let (rs, notify) = (rs.clone(), notify.clone());
                    tokio::spawn(async move {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                            if rs.state().is_finished() {
                                break;
                            }
                            notify();
                        }
                    })
                };
                let started = Instant::now();
                let conn = guard.as_mut().unwrap();
                let result = tokio::select! {
                    // Cancelled while connecting or between statements: nothing more is sent.
                    biased;
                    _ = std::future::ready(()), if out.cancel.is_cancelled() => Err(anyhow!("query cancelled")),
                    r = async {
                        if let Some(schema) = source_schema(conn, dialect, &st, &out.cancel).await {
                            rs.set_source_schema(schema);
                        }
                        conn.execute(&st, &rs, &out.cancel).await
                    } => r,
                    _ = async { out.cancel.cancelled().await; tokio::time::sleep(cancel_grace(dialect)).await } => Err(anyhow!("query cancelled (the server did not stop in time; the session was reset)")),
                };
                let elapsed = started.elapsed();
                ticker.abort();
                let failed = match &result {
                    Ok(()) => {
                        this.learn_columns(&e, &conn_id, &st, &rs);
                        rs.finish(ResultState::Done, elapsed);
                        false
                    }
                    Err(_) if out.cancel.is_cancelled() => {
                        rs.finish(ResultState::Cancelled, elapsed);
                        true
                    }
                    Err(err) => {
                        rs.finish(ResultState::Failed(format!("{err:#}")), elapsed);
                        true
                    }
                };
                // A connection that died or did not honor the cancel is dropped.
                if failed && (out.cancel.is_cancelled() || guard.as_mut().unwrap().ping().await.is_err()) {
                    *guard = None;
                }
                let _ = this.store.add_history(&HistoryEntry {
                    id: 0,
                    connection_id: Some(conn_id.clone()),
                    sql: st.clone(),
                    executed_at: omni_store::now_ms(),
                    elapsed_ms: elapsed.as_millis() as i64,
                    rows: if rs.has_columns() { Some(rs.row_count() as i64) } else { rs.rows_affected().map(|n| n as i64) },
                    error: match rs.state() {
                        ResultState::Failed(m) => Some(m),
                        ResultState::Cancelled => Some(omni_store::CANCELLED.into()),
                        _ => None,
                    },
                });
                notify();
                if failed {
                    break;
                }
                if guard.is_none() {
                    break;
                }
            }
        });
        run
    }

    /// One statement from an MCP client: keeps at most `limit + 1` rows (the
    /// extra row says more exist). `read_only` runs it inside a read-only
    /// transaction that is always rolled back on PostgreSQL, MySQL and
    /// MariaDB, and on a connection opened read-only for SQLite and for the
    /// drivers that enforce it (`Dialect::enforces_read_only`); other
    /// databases rely on the caller's text check alone.
    pub fn run_bounded(&self, conn_id: &str, sql: &str, limit: usize, read_only: bool, cancel: CancellationToken) -> oneshot::Receiver<Result<ResultSet>> {
        let (this, conn_id, sql) = (self.clone(), conn_id.to_string(), sql.to_string());
        let working = self.track(&cancel);
        self.spawn(async move {
            let _working = working;
            let e = this.entry(&conn_id)?;
            let mut params = this.params(&e)?;
            let dialect = params.config.dialect;
            let rs = ResultSet::with_budget(sql.clone(), 64 << 20, limit.saturating_add(1));
            let started = Instant::now();
            let result: Result<()> = if read_only && dialect == Dialect::Sqlite {
                params.config.options.insert("readOnly".into(), OptionValue::Bool(true));
                let mut c = this.driver(dialect)?.connect(&params).await?;
                c.execute(&sql, &rs, &cancel).await
            } else {
                let own = read_only && dialect.enforces_read_only();
                if own {
                    params.config.options.insert("readOnly".into(), OptionValue::Bool(true));
                }
                let session = e.sessions.lock().entry(if own { MCP_READ_SESSION } else { MCP_SESSION }.into()).or_default().clone();
                let mut guard = this.ensure(params, &session).await?;
                let conn = guard.as_mut().unwrap();
                let result = tokio::select! {
                    r = conn.execute(&sql, &rs, &cancel) => r,
                    _ = async { cancel.cancelled().await; tokio::time::sleep(cancel_grace(dialect)).await } => Err(anyhow!("query cancelled")),
                };
                if result.is_err() && (cancel.is_cancelled() || conn.ping().await.is_err()) {
                    *guard = None;
                }
                result
            };
            let elapsed = started.elapsed();
            if result.is_ok() {
                this.learn_columns(&e, &conn_id, &sql, &rs);
            }
            rs.finish(
                match &result {
                    Ok(()) => ResultState::Done,
                    Err(_) if cancel.is_cancelled() => ResultState::Cancelled,
                    Err(err) => ResultState::Failed(format!("{err:#}")),
                },
                elapsed,
            );
            let _ = this.store.add_history(&HistoryEntry {
                id: 0,
                connection_id: Some(conn_id.clone()),
                sql: sql.clone(),
                executed_at: omni_store::now_ms(),
                elapsed_ms: elapsed.as_millis() as i64,
                rows: if rs.has_columns() { Some(rs.row_count() as i64) } else { rs.rows_affected().map(|n| n as i64) },
                error: result.as_ref().err().map(|e| format!("{e:#}")),
            });
            result.map(|()| rs)
        })
    }
    // ───────── editing rows

    /// Whether the rows of `rs` can be edited in the grid, and how its
    /// columns map to the table. Uses the cached catalog: the table must be
    /// known, have a primary key, and show every key column.
    pub fn editability(&self, conn_id: &str, rs: &ResultSet) -> std::result::Result<EditableResult, NotEditable> {
        let e = self.entry(conn_id).map_err(|e| NotEditable::Connection(format!("{e:#}")))?;
        let (dialect, endpoint) = {
            let c = e.config.read();
            (c.dialect, c.endpoint.clone())
        };
        if !dialect.edits_rows() {
            return Err(NotEditable::Dialect(dialect));
        }
        let (source, select_star, mapped) = match omni_sql::analyze_editability(&rs.sql, dialect) {
            omni_sql::Editability::Editable { table, select_star, columns } => (table, select_star, columns),
            omni_sql::Editability::NotEditable(reason) => return Err(NotEditable::Query(reason)),
        };
        let catalog = e.catalog.read().clone();
        // The schema the tab's session read, never the connection's default.
        let Some(read_from) = rs.source_schema() else {
            return Err(NotEditable::Unresolved(source.name));
        };
        let Some((schema, relation)) = catalog.relation_in(dialect, &read_from, &source.name, source.exact) else {
            return Err(NotEditable::NotCached(source.name));
        };
        if relation.kind != RelationKind::Table {
            return Err(NotEditable::View(relation.name.clone()));
        }
        let result_names: Vec<String> = rs.columns().into_iter().map(|c| c.name).collect();
        let find = |name: &str| relation.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)).map(|c| c.name.clone());
        let columns: Vec<Option<String>> = if select_star {
            result_names.iter().map(|n| find(n)).collect()
        } else {
            if mapped.len() != result_names.len() {
                return Err(NotEditable::ColumnsMismatch);
            }
            mapped.iter().map(|m| m.as_deref().and_then(find)).collect()
        };
        let pk = relation.primary_key();
        if pk.is_empty() {
            return Err(NotEditable::NoPrimaryKey(relation.name.clone()));
        }
        let mut key = Vec::new();
        for k in pk {
            match columns.iter().position(|c| c.as_deref() == Some(k)) {
                Some(i) => key.push((i, k.to_string())),
                None => return Err(NotEditable::KeyNotInResult(k.to_string())),
            }
        }
        Ok(EditableResult { dialect, endpoint, schema: schema.to_string(), table: relation.name.clone(), columns, key, table_columns: relation.columns.clone() })
    }

    /// Applies one edit in its own transaction: kept only when exactly the
    /// expected rows changed. Resolves to the rows affected.
    pub fn apply_edit(&self, conn_id: &str, target: &EditableResult, edit: omni_sql::RowEdit) -> oneshot::Receiver<Result<u64>> {
        self.apply_edits(conn_id, target, vec![edit])
    }

    /// Applies `edits` in one transaction (the grid's pending changes): all
    /// are kept only when each changed exactly its expected rows; otherwise
    /// none is. Resolves to the rows affected.
    pub fn apply_edits(&self, conn_id: &str, target: &EditableResult, edits: Vec<omni_sql::RowEdit>) -> oneshot::Receiver<Result<u64>> {
        let (this, conn_id, target) = (self.clone(), conn_id.to_string(), target.clone());
        self.spawn(async move {
            let t = omni_sql::EditTarget { dialect: target.dialect, schema: &target.schema, table: &target.table, columns: &target.table_columns };
            let statements: Vec<(String, u64)> =
                edits.iter().map(|edit| Ok((omni_sql::edit_sql(&t, edit)?, edit.expected_rows()))).collect::<Result<_>>()?;
            if statements.is_empty() {
                return Ok(0);
            }
            let e = this.entry(&conn_id)?;
            {
                let c = e.config.read();
                if c.dialect != target.dialect || c.endpoint != target.endpoint {
                    return Err(SourceChanged.into());
                }
            }
            let session = e.sessions.lock().entry(EDIT_SESSION.into()).or_default().clone();
            let mut guard = this.ensure(this.params(&e)?, &session).await?;
            let conn = guard.as_mut().unwrap();
            let token = CancellationToken::new();
            let run = |sql: String| {
                let rs = ResultSet::new(sql.clone());
                (rs, sql)
            };
            let total: u64 = statements.iter().map(|(_, n)| n).sum();
            let result: Result<u64> = async {
                if target.dialect == Dialect::Oracle {
                    let (rs, sql) = run(omni_sql::edit::oracle_guarded_all(&statements));
                    conn.execute(&sql, &rs, &token).await?;
                    return Ok(total);
                }
                let (begin, commit, rollback) = match target.dialect {
                    Dialect::SqlServer => ("BEGIN TRANSACTION", "COMMIT TRANSACTION", "ROLLBACK TRANSACTION"),
                    Dialect::MySql | Dialect::MariaDb => ("START TRANSACTION", "COMMIT", "ROLLBACK"),
                    _ => ("BEGIN", "COMMIT", "ROLLBACK"),
                };
                let (rs, sql) = run(begin.into());
                conn.execute(&sql, &rs, &token).await?;
                // The first statement that fails or changes another number of
                // rows stops the rest, and everything is rolled back.
                let mut failure: Option<anyhow::Error> = None;
                for (statement, expected) in &statements {
                    let (rs, sql) = run(statement.clone());
                    match conn.execute(&sql, &rs, &token).await {
                        Err(err) => failure = Some(err),
                        Ok(()) => {
                            let affected = rs.rows_affected().unwrap_or(0);
                            if affected != *expected {
                                failure = Some(EditConflict { affected, expected: *expected }.into());
                            }
                        }
                    }
                    if failure.is_some() {
                        break;
                    }
                }
                let (end, end_sql) = run(if failure.is_none() { commit } else { rollback }.into());
                let ended = conn.execute(&end_sql, &end, &token).await;
                if let Some(err) = failure {
                    return Err(err);
                }
                ended?;
                Ok(total)
            }
            .await;
            if result.is_err() && conn.ping().await.is_err() {
                *guard = None;
            }
            let _ = this.store.add_history(&HistoryEntry {
                id: 0,
                connection_id: Some(conn_id.clone()),
                sql: statements.iter().map(|(s, _)| format!("{s};")).collect::<Vec<_>>().join("\n"),
                executed_at: omni_store::now_ms(),
                elapsed_ms: 0,
                rows: result.as_ref().ok().map(|n| *n as i64),
                error: result.as_ref().err().map(|e| format!("{e:#}")),
            });
            result
        })
    }

    // ───────── local analysis

    /// Copies a result into a dataset of the DuckDB connection, straight
    /// from its Arrow batches. A result cut short by the memory budget is
    /// read again from its connection, in full, into DuckDB.
    pub fn import_result(&self, conn_id: &str, rs: &ResultSet, name: &str) -> oneshot::Receiver<Result<omni_analysis::DatasetRef>> {
        let (this, conn_id, rs, name) = (self.clone(), conn_id.to_string(), rs.clone(), name.to_string());
        self.spawn(async move {
            let data = this.analysis()?;
            let dialect = this.entry(&conn_id)?.config.read().dialect;
            let streamable = streams_to_analysis(dialect);
            tokio::task::spawn_blocking(move || {
                let truncated = rs.state() == ResultState::Truncated;
                if truncated && streamable {
                    return data.import_source(omni_analysis::SourceImportRequest {
                        operation_id: analysis::operation_id(),
                        workspace_id: LOCAL_WORKSPACE.into(),
                        name,
                        connection_id: conn_id,
                        sql: rs.sql.to_string(),
                        selection: omni_analysis::ImportSelection::Full,
                        read_only: false,
                    });
                }
                let schema = rs.schema().ok_or("the result has no rows to import")?;
                data.import_result(omni_analysis::ImportResultRequest {
                    operation_id: analysis::operation_id(),
                    workspace_id: LOCAL_WORKSPACE.into(),
                    name,
                    schema,
                    batches: rs.batches(),
                    rows_more_available: truncated,
                    source_connection_id: Some(conn_id),
                    source_sql: Some(rs.sql.to_string()),
                    selection: omni_analysis::ImportSelection::Full,
                })
            })
            .await?
            .map_err(|e| anyhow!(e))
        })
    }

    /// Runs a read-only query and copies its rows into a dataset (MCP). They
    /// stream to the end where the driver can; elsewhere at most
    /// [`IMPORT_ROWS`] are kept and the dataset says it is truncated.
    pub fn import_query(&self, conn_id: &str, sql: &str, name: &str, cancel: CancellationToken) -> oneshot::Receiver<Result<omni_analysis::DatasetRef>> {
        let (this, conn_id, sql, name) = (self.clone(), conn_id.to_string(), sql.to_string(), name.to_string());
        let working = self.track(&cancel);
        self.spawn(async move {
            let _working = working;
            let data = this.analysis()?;
            let dialect = this.entry(&conn_id)?.config.read().dialect;
            if streams_to_analysis(dialect) {
                return analysis::run_import(data, &cancel, move |data, operation_id| {
                    data.import_source(omni_analysis::SourceImportRequest {
                        operation_id,
                        workspace_id: LOCAL_WORKSPACE.into(),
                        name,
                        connection_id: conn_id,
                        sql,
                        selection: omni_analysis::ImportSelection::Full,
                        read_only: true,
                    })
                })
                .await;
            }
            let rs = this.run_bounded(&conn_id, &sql, IMPORT_ROWS, true, cancel.clone()).await??;
            analysis::run_import(data, &cancel, move |data, operation_id| {
                data.import_result(omni_analysis::ImportResultRequest {
                    operation_id,
                    workspace_id: LOCAL_WORKSPACE.into(),
                    name,
                    schema: rs.schema().ok_or("the query returns no rows to import")?,
                    batches: rs.batches(),
                    rows_more_available: rs.state() == ResultState::Truncated,
                    source_connection_id: Some(conn_id),
                    source_sql: Some(sql),
                    selection: omni_analysis::ImportSelection::Full,
                })
            })
            .await
        })
    }

    /// The first rows of a dataset, outside the query history.
    pub fn dataset_sample(&self, relation: &str, limit: usize) -> oneshot::Receiver<Result<omni_analysis::AnalysisQueryResult>> {
        let (this, relation) = (self.clone(), relation.to_string());
        self.spawn(async move {
            let data = this.analysis()?;
            let sql = format!("SELECT * FROM {}", Dialect::DuckDb.quote_ident(&relation));
            let request = omni_analysis::QueryRequest { operation_id: analysis::operation_id(), workspace_id: LOCAL_WORKSPACE.into(), sql, limit };
            tokio::task::spawn_blocking(move || data.query(request)).await?.map_err(|e| anyhow!(e))
        })
    }

    /// The row a foreign-key value points to (at most 2 rows are kept: a
    /// second one means the target column is not unique). Runs on the
    /// connection's metadata session. Resolves to the SQL and its result.
    pub fn lookup_related(&self, conn_id: &str, target: ColumnRef, value: CellValue) -> oneshot::Receiver<Result<(String, ResultSet)>> {
        let (this, conn_id) = (self.clone(), conn_id.to_string());
        self.spawn(async move {
            let e = this.entry(&conn_id)?;
            let dialect = e.config.read().dialect;
            let catalog = e.catalog.read().clone();
            let (_, relation) = catalog
                .relation(dialect, Some(&target.schema), &target.table)
                .ok_or_else(|| anyhow!("{}.{} is not in the cached metadata", target.schema, target.table))?;
            let column = relation
                .columns
                .iter()
                .find(|c| c.name == target.column)
                .ok_or_else(|| anyhow!("{}.{}.{} is not in the cached metadata", target.schema, target.table, target.column))?;
            if matches!(value, CellValue::Null) {
                bail!("NULL references no row");
            }
            let q = |s: &str| dialect.quote_ident(s);
            let sql = format!(
                "SELECT * FROM {}.{} WHERE {} = {}",
                q(&target.schema),
                q(&target.table),
                q(&target.column),
                omni_sql::edit::literal(dialect, &value, &column.data_type)?
            );
            let rs = ResultSet::with_budget(sql.clone(), 4 << 20, 2);
            let mut g = this.ensure(this.params(&e)?, &e.meta).await?;
            g.as_mut().unwrap().execute(&sql, &rs, &CancellationToken::new()).await?;
            rs.finish(ResultState::Done, Default::default());
            Ok((sql, rs))
        })
    }

    /// DuckDB's memory limit for local analysis, in MB (the saved choice
    /// before the engine is opened).
    pub fn memory_limit_mb(&self) -> u32 {
        match self.analysis.lock().as_ref() {
            Some(data) => data.memory_limit_mb(),
            None => self.store.setting::<u32>(MEMORY_LIMIT_SETTING).unwrap_or(omni_analysis::DEFAULT_MEMORY_LIMIT_MB),
        }
    }

    /// Applies and saves a new memory limit; resolves to the limit in effect.
    pub fn set_memory_limit_mb(&self, mb: u32) -> oneshot::Receiver<Result<u32>> {
        let this = self.clone();
        self.spawn(async move {
            let data = this.analysis()?;
            let applied = tokio::task::spawn_blocking(move || data.set_memory_limit_mb(mb)).await?.map_err(|e| anyhow!(e))?;
            this.store.set_setting(MEMORY_LIMIT_SETTING, &applied)?;
            Ok(applied)
        })
    }

    /// Storage metadata (format, files, partitions, versions) of a table of
    /// an S3 connection.
    pub fn s3_table_info(&self, conn_id: &str, schema: &str, name: &str) -> oneshot::Receiver<Result<omni_analysis::S3TableInfo>> {
        let (this, conn_id, schema, name) = (self.clone(), conn_id.to_string(), schema.to_string(), name.to_string());
        self.spawn(async move {
            let e = this.entry(&conn_id)?;
            let params = this.params(&e)?;
            let data = this.analysis()?;
            let conns = this.conns.clone();
            tokio::task::spawn_blocking(move || {
                let resolve = move |id: &str| conns.read().get(id).cloned().and_then(|e| connect_params(&e).ok());
                analysis::s3_table_info(&data, &params, resolve, &schema, &name)
            })
            .await?
        })
    }

    /// The JDBC JVM's process id, while it runs.
    pub fn jvm_pid(&self) -> Option<u32> {
        omni_drivers::jdbc::jvm_pid()
    }

    /// Stops the JDBC JVM; JDBC sessions are dropped and reconnect on next use.
    pub fn stop_jvm(&self) -> bool {
        let stopped = omni_drivers::jdbc::stop_jvm();
        let jdbc: Vec<String> = self.conns.read().values().map(|e| e.config.read().clone()).filter(|c| matches!(c.dialect, Dialect::Jdbc | Dialect::Db2)).map(|c| c.id).collect();
        for id in jdbc {
            self.disconnect(&id);
        }
        stopped
    }

    /// The first rows of a CSV file read with `delimiter` (`None`: detected).
    pub fn preview_csv(&self, path: std::path::PathBuf, delimiter: Option<String>) -> oneshot::Receiver<Result<omni_analysis::CsvPreview>> {
        self.spawn(async move {
            tokio::task::spawn_blocking(move || omni_analysis::preview_csv(omni_analysis::CsvPreviewRequest { path, delimiter }))
                .await?
                .map_err(|e| anyhow!(e))
        })
    }

    /// The first rows of a sheet of an Excel workbook.
    pub fn preview_excel(&self, path: std::path::PathBuf, options: omni_analysis::ExcelOptions) -> oneshot::Receiver<Result<omni_analysis::CsvPreview>> {
        self.spawn(async move { tokio::task::spawn_blocking(move || omni_analysis::preview_excel(&path, &options)).await?.map_err(|e| anyhow!(e)) })
    }

    /// Imports a CSV, Excel, Parquet or JSON file into the DuckDB connection's
    /// datasets. A CSV uses `delimiter`, else the one sniffed (`;`, tab or `,`).
    pub fn import_file(&self, path: std::path::PathBuf, name: &str, options: FileOptions, cancel: CancellationToken) -> oneshot::Receiver<Result<omni_analysis::DatasetRef>> {
        let (this, name) = (self.clone(), name.to_string());
        let working = self.track(&cancel);
        self.spawn(async move {
            let _working = working;
            let data = this.analysis()?;
            let dataset = this.read_file(path, name, options.clone(), &cancel).await?;
            let options = omni_analysis::FileSourceOptions { delimiter: options.delimiter, excel: options.excel };
            tokio::task::spawn_blocking(move || data.set_source_options(&dataset.id, options)).await?.map_err(|e| anyhow!(e))
        })
    }

    async fn read_file(&self, path: std::path::PathBuf, name: String, options: FileOptions, cancel: &CancellationToken) -> Result<omni_analysis::DatasetRef> {
        let FileOptions { delimiter, excel } = options;
        let data = self.analysis()?;
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
        if extension == "xlsx" {
            return analysis::run_import(data, cancel, move |data, operation_id| {
                data.import_excel(omni_analysis::ExcelImportRequest { operation_id, workspace_id: LOCAL_WORKSPACE.into(), name, path, options: excel })
            })
            .await;
        }
        let (format, delimiter) = match extension.as_str() {
            "csv" => (omni_analysis::FileFormat::Csv, Some(delimiter.unwrap_or_else(|| analysis::sniff_delimiter(&path)))),
            "tsv" => (omni_analysis::FileFormat::Csv, Some(delimiter.unwrap_or_else(|| "\t".to_string()))),
            "parquet" => (omni_analysis::FileFormat::Parquet, None),
            "json" | "jsonl" | "ndjson" => (omni_analysis::FileFormat::Json, None),
            _ => anyhow::bail!("import CSV, TSV, Excel (.xlsx), Parquet or JSON files"),
        };
        analysis::run_import(data, cancel, move |data, operation_id| {
            data.import_file(omni_analysis::FileImportRequest {
                operation_id,
                workspace_id: LOCAL_WORKSPACE.into(),
                name,
                path,
                format,
                delimiter,
                selection: omni_analysis::ImportSelection::Full,
            })
        })
        .await
    }

    /// Makes a query of another connection a table S3 queries can join
    /// (`local.<name>`). Linked: only its columns are read now, and each S3
    /// query fetches the rows it needs (filters and join keys pushed down).
    /// Otherwise its rows are copied now, for the session.
    pub fn add_join_table(&self, source_conn: &str, sql: &str, name: &str, linked: bool) -> oneshot::Receiver<Result<omni_analysis::DatasetRef>> {
        let (this, conn_id, sql, name) = (self.clone(), source_conn.to_string(), sql.to_string(), name.to_string());
        self.spawn(async move {
            let data = this.analysis()?;
            let dialect = this.entry(&conn_id)?.config.read().dialect;
            tokio::task::spawn_blocking(move || {
                if linked {
                    data.link_source(omni_analysis::SourceLinkRequest {
                        operation_id: analysis::operation_id(),
                        name,
                        connection_id: conn_id,
                        sql,
                        dialect: dialect.id().to_string(),
                    })
                } else {
                    data.import_source(omni_analysis::SourceImportRequest {
                        operation_id: analysis::operation_id(),
                        workspace_id: JOIN_WORKSPACE.into(),
                        name,
                        connection_id: conn_id,
                        sql,
                        selection: omni_analysis::ImportSelection::Full,
                        read_only: false,
                    })
                }
            })
            .await?
            .map_err(|e| anyhow!(e))
        })
    }

    /// Datasets of a workspace (`LOCAL_WORKSPACE` or `JOIN_WORKSPACE`).
    pub fn datasets(&self, workspace: &str) -> Result<Vec<omni_analysis::DatasetRef>> {
        self.analysis()?.list_datasets(workspace).map_err(|e| anyhow!(e))
    }

    /// Reads a dataset's file, or runs its source query, again: the same table
    /// gets the new rows. If that fails the old rows stay.
    pub fn refresh_dataset(&self, relation: &str) -> oneshot::Receiver<Result<omni_analysis::DatasetRef>> {
        let (this, relation) = (self.clone(), relation.to_string());
        self.spawn(async move {
            let data = this.analysis()?;
            let old = this.datasets(LOCAL_WORKSPACE)?.into_iter().find(|d| d.relation_name == relation).ok_or_else(|| anyhow!("the dataset no longer exists"))?;
            if !old.refreshable() {
                bail!("this dataset does not know where its rows came from");
            }
            let fresh = match (old.source_file(), &old.source_connection_id, &old.source_sql) {
                (Some(path), ..) => {
                    let o = old.source_options.clone().unwrap_or_default();
                    this.import_file(path.into(), &old.name, FileOptions { delimiter: o.delimiter, excel: o.excel }, Default::default()).await??
                }
                (None, Some(conn), Some(sql)) => {
                    let dialect = this.entry(conn)?.config.read().dialect;
                    // It may have come from a statement that writes and returns rows.
                    omni_sql::check_read_only(sql, dialect).map_err(|reason| anyhow!("its query is not read-only, so it is not run again. {reason}"))?;
                    this.import_query(conn, sql, &old.name, Default::default()).await??
                }
                _ => bail!("this dataset does not know where its rows came from"),
            };
            tokio::task::spawn_blocking(move || {
                data.replace_dataset(LOCAL_WORKSPACE, &old.id, &fresh.id).map_err(|e| {
                    let _ = data.drop_dataset(LOCAL_WORKSPACE, &fresh.id);
                    anyhow!(e)
                })
            })
            .await?
        })
    }

    /// Deletes the dataset shown as `relation` (a table of the DuckDB
    /// connection, or `local.<relation>` of an S3 one).
    pub fn drop_dataset(&self, relation: &str) -> oneshot::Receiver<Result<bool>> {
        let (this, relation) = (self.clone(), relation.to_string());
        self.spawn(async move {
            let data = this.analysis()?;
            tokio::task::spawn_blocking(move || {
                for workspace in [LOCAL_WORKSPACE, JOIN_WORKSPACE] {
                    let datasets = data.list_datasets(workspace)?;
                    if let Some(d) = datasets.iter().find(|d| d.relation_name == relation) {
                        let dropped = data.drop_dataset(workspace, &d.id)?;
                        if let Err(e) = this.store.forget_dataset(&d.id) {
                            tracing::warn!("removing a dataset from its analyses: {e:#}");
                        }
                        return Ok(dropped);
                    }
                }
                Ok::<_, String>(false)
            })
            .await?
            .map_err(|e| anyhow!(e))
        })
    }

    /// MongoDB's read-only SQL mode: DuckDB runs `sql` over the collections
    /// of a MongoDB connection (`<database>.<collection>`).
    pub fn run_mongo_sql(&self, conn_id: &str, sql: &str, notify: Notify) -> Run {
        self.run_mongo_sql_limited(conn_id, "", sql, usize::MAX, notify)
    }

    /// [`Self::run_mongo_sql`] of a tab, keeping at most `max_rows` rows.
    pub fn run_mongo_sql_limited(&self, conn_id: &str, tab: &str, sql: &str, max_rows: usize, notify: Notify) -> Run {
        let run = Run { results: Default::default(), cancel: CancellationToken::new() };
        // Statements separated by `;` run one after another, each with its
        // own result, stopping at the first failure (as `run_limited`).
        let mut statements: Vec<String> =
            omni_sql::split(sql, omni_sql::SqlDialect::get(Dialect::DuckDb)).into_iter().map(|s| sql[s.range].to_string()).collect();
        if statements.is_empty() {
            statements.push(sql.to_string());
        }
        let (this, conn_id, cancel, out) = (self.clone(), conn_id.to_string(), run.cancel.clone(), run.clone());
        let working = self.track(&run.cancel);
        self.keep_run(&conn_id, tab, &run.cancel);
        self.rt.spawn(async move {
            let _working = working;
            for sql in statements {
                let rs = ResultSet::with_budget(sql.clone(), omni_core::result::DEFAULT_RESULT_BUDGET_BYTES, max_rows);
                out.results.lock().push(rs.clone());
                notify();
                let started = Instant::now();
                let result = async {
                    let data = this.analysis()?;
                    let request =
                        omni_analysis::MongoQueryRequest { operation_id: String::new(), connection_id: conn_id.clone(), sql: sql.clone(), limit: 0, explain: false };
                    analysis::run_blocking(&data, &rs, &cancel, move |data, op, on_batch| {
                        data.query_mongo_arrow(omni_analysis::MongoQueryRequest { operation_id: op.to_string(), ..request }, on_batch)
                    })
                    .await
                }
                .await;
                rs.finish(
                    match result {
                        Ok(()) => ResultState::Done,
                        Err(_) if cancel.is_cancelled() => ResultState::Cancelled,
                        Err(e) => ResultState::Failed(format!("{e:#}")),
                    },
                    started.elapsed(),
                );
                let failed = matches!(rs.state(), ResultState::Failed(_) | ResultState::Cancelled);
                let _ = this.store.add_history(&HistoryEntry {
                    id: 0,
                    connection_id: Some(conn_id.clone()),
                    sql,
                    executed_at: omni_store::now_ms(),
                    elapsed_ms: started.elapsed().as_millis() as i64,
                    rows: Some(rs.row_count() as i64),
                    error: match rs.state() {
                        ResultState::Failed(m) => Some(m),
                        _ => None,
                    },
                });
                notify();
                if failed {
                    break;
                }
            }
        });
        run
    }

    /// Closes a tab's session: cancels what it is running, on the server too,
    /// and rolls back anything uncommitted.
    pub fn close_session(&self, conn_id: &str, tab: &str) {
        if let Ok(e) = self.entry(conn_id) {
            if let Some(run) = e.runs.lock().remove(tab) {
                run.cancel();
            }
            e.sessions.lock().remove(tab);
        }
    }

    fn keep_run(&self, conn_id: &str, tab: &str, cancel: &CancellationToken) {
        if let Ok(e) = self.entry(conn_id) {
            e.runs.lock().insert(tab.to_string(), cancel.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The MCP server's tasks hold the engine too, and one may be the last to let it go.
    #[test]
    fn the_last_engine_can_go_away_inside_its_own_runtime() {
        let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
        let (go, wait) = oneshot::channel::<()>();
        let (done, finished) = std::sync::mpsc::channel();
        let held = engine.clone();
        engine.runtime().spawn(async move {
            wait.await.unwrap();
            drop(held);
            done.send(()).unwrap();
        });
        drop(engine);
        go.send(()).unwrap();
        finished.recv_timeout(std::time::Duration::from_secs(10)).expect("dropping the engine panicked");
    }

    #[test]
    fn a_server_that_is_off_is_not_a_missing_password() {
        let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
        // A port nothing listens on.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let host = format!("127.0.0.1:{port}");
        let (plain, http) = (format!("{host}/db"), format!("http://{host}"));
        let checks: Vec<_> = [
            (Dialect::Postgres, plain.clone()),
            (Dialect::MySql, plain.clone()),
            (Dialect::SqlServer, plain.clone()),
            (Dialect::MongoDb, format!("mongodb://{host}/db?serverSelectionTimeoutMS=1000")),
            (Dialect::FlightSql, format!("grpc://{host}")),
            (Dialect::ClickHouse, http.clone()),
            (Dialect::Trino, http.clone()),
            (Dialect::Cassandra, host.clone()),
        ]
        .into_iter()
        .map(|(dialect, endpoint)| {
            let mut cfg = ConnectionConfig::new(dialect);
            cfg.endpoint = endpoint;
            cfg.user = "someone".into();
            engine.save_connection(cfg.clone(), None).unwrap();
            // None stored, without asking the system's keyring.
            *engine.entry(&cfg.id).unwrap().password.lock() = Some(None);
            (dialect, cfg.id.clone(), engine.check(&cfg.id))
        })
        .collect();
        let mut asked = Vec::new();
        for (dialect, id, rx) in checks {
            let why = format!("{:#}", futures::executor::block_on(rx).unwrap().unwrap_err());
            assert!(engine.missing_password(&id), "{dialect:?}");
            if engine.password_may_help(&id, &why) {
                asked.push(format!("{dialect:?}: {why}"));
            }
            // A server that answers still gets to ask, whatever its words.
            assert!(engine.password_may_help(&id, "password missing"), "{dialect:?}");
            assert!(engine.password_may_help(&id, "node 1: connection refused; node 2: authentication failed"), "{dialect:?}");
        }
        assert!(asked.is_empty(), "asked for a password: {asked:#?}");
    }

    #[test]
    fn closing_a_tab_cancels_its_query() {
        let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        let dir = std::env::temp_dir().join(format!("omni-engine-close-{}", omni_store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        cfg.endpoint = dir.join("t.db").display().to_string();
        std::fs::File::create(&cfg.endpoint).unwrap();
        engine.save_connection(cfg.clone(), None).unwrap();
        let endless = "with recursive n(x) as (select 1 union all select x + 1 from n) select count(*) from n";
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + std::time::Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let closed = engine.run(&cfg.id, "tab1", endless, Arc::new(|| {}));
        let other = engine.run(&cfg.id, "tab2", endless, Arc::new(|| {}));
        wait("both start", &|| closed.results.lock().len() + other.results.lock().len() == 2);
        std::thread::sleep(std::time::Duration::from_millis(100));

        engine.close_session(&cfg.id, "tab1");
        wait("the closed tab's query goes on", &|| engine.running() == 1);
        assert_eq!(closed.results.lock()[0].state(), ResultState::Cancelled);
        assert!(!other.results.lock()[0].state().is_finished());

        engine.delete_connection(&cfg.id).unwrap();
        wait("the removed connection's query goes on", &|| engine.running() == 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn local_analysis_has_one_connection_that_stays() {
        let store = Store::open_in_memory().unwrap();
        let engine = Engine::with_store(store.clone()).unwrap();
        let local = engine.local_analysis_connection("Local analysis").unwrap();
        assert_eq!((local.dialect, local.mcp_access()), (Dialect::DuckDb, McpAccess::Read));
        assert!(engine.delete_connection(&local.id).is_err());
        // The next start finds it, in any language.
        let engine = Engine::with_store(store).unwrap();
        assert_eq!(engine.local_analysis_connection("Análise local").unwrap(), local);
        assert_eq!(engine.connections().len(), 1);
        // Older versions allowed more than one: the extra ones can go.
        let mut extra = ConnectionConfig::new(Dialect::DuckDb);
        extra.label = "Local DuckDB".into();
        extra.endpoint = "local.duckdb".into();
        engine.save_connection(extra.clone(), None).unwrap();
        engine.delete_connection(&extra.id).unwrap();
        assert!(engine.is_local_analysis(&local.id));
    }

    #[test]
    fn runs_statements_and_refreshes_metadata_on_sqlite() {
        let store = Store::open_in_memory().unwrap();
        let engine = Engine::with_store(store).unwrap();
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        cfg.label = "mem".into();
        let dir = std::env::temp_dir().join(format!("omni-engine-{}", omni_store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        cfg.endpoint = dir.join("t.db").display().to_string();
        std::fs::File::create(&cfg.endpoint).unwrap();
        engine.save_connection(cfg.clone(), None).unwrap();

        let run = engine.run(&cfg.id, "tab1", "create table t (id integer primary key, name text); insert into t (name) values ('a'), ('b'); select * from t", Arc::new(|| {}));
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while run.results.lock().len() < 3 || !run.results.lock().iter().all(|r| r.state().is_finished()) {
            assert!(Instant::now() < deadline, "run did not finish");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let results = run.results.lock().clone();
        assert_eq!(results[1].rows_affected(), Some(2));
        assert_eq!(results[2].row_count(), 2);

        // The Row limit keeps the first rows and marks the result as cut short.
        let limited = engine.run_limited(&cfg.id, "tab1", "select * from t order by id", 1, Arc::new(|| {}));
        while limited.results.lock().is_empty() || !limited.results.lock()[0].state().is_finished() {
            assert!(Instant::now() < deadline, "limited run did not finish");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let first = limited.results.lock()[0].clone();
        assert_eq!((first.row_count(), first.state()), (1, ResultState::Truncated));
        assert_eq!(first.cell_text(0, 1).as_deref(), Some("a"));

        let n = futures::executor::block_on(engine.refresh_metadata(&cfg.id)).unwrap().unwrap();
        assert_eq!(n, 1);
        let cat = engine.catalog(&cfg.id);
        let c = omni_sql::complete("select  from t", 7, Dialect::Sqlite, &cat);
        assert!(c.items.iter().any(|i| i.label == "name"));
        assert_eq!(engine.store().history(Some(&cfg.id), "", 10).unwrap().len(), 4);

        let failing = engine.run(&cfg.id, "tab1", "select * from missing; select 1", Arc::new(|| {}));
        while failing.results.lock().is_empty() || !failing.results.lock()[0].state().is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(failing.results.lock().len(), 1, "stops at the first error");
        assert!(matches!(failing.results.lock()[0].state(), ResultState::Failed(_)));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn looks_up_the_row_a_foreign_key_points_to() {
        let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
        let dir = std::env::temp_dir().join(format!("omni-fk-{}", omni_store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        cfg.endpoint = dir.join("fk.db").display().to_string();
        std::fs::File::create(&cfg.endpoint).unwrap();
        engine.save_connection(cfg.clone(), None).unwrap();
        let run = engine.run(&cfg.id, "t", "create table a (id integer primary key, name text); create table b (id integer primary key, a_id integer references a(id)); insert into a values (1, 'x'), (2, 'it''s')", Arc::new(|| {}));
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while run.results.lock().len() < 3 || !run.results.lock().iter().all(|r| r.state().is_finished()) {
            assert!(Instant::now() < deadline, "run did not finish");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        futures::executor::block_on(engine.refresh_metadata(&cfg.id)).unwrap().unwrap();
        let (schema, b) = engine.catalog(&cfg.id).relation(Dialect::Sqlite, None, "b").map(|(s, r)| (s.to_string(), r.clone())).unwrap();
        let target = b.columns.iter().find(|c| c.name == "a_id").and_then(|c| c.foreign_key_to.clone()).expect("a_id references a");
        assert_eq!((target.table.as_str(), target.column.as_str(), target.schema.as_str()), ("a", "id", schema.as_str()));
        let (sql, rs) = futures::executor::block_on(engine.lookup_related(&cfg.id, target.clone(), CellValue::Int(2))).unwrap().unwrap();
        assert!(sql.ends_with("= 2"), "{sql}");
        assert_eq!((rs.row_count(), rs.cell_text(0, 1).as_deref()), (1, Some("it's")));
        let (_, none) = futures::executor::block_on(engine.lookup_related(&cfg.id, target, CellValue::Int(9))).unwrap().unwrap();
        assert_eq!(none.row_count(), 0);
        std::fs::remove_dir_all(dir).ok();
    }
}
