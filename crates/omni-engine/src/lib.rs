//! The engine: everything between the UI (or MCP) and the databases.
//!
//! It owns a Tokio runtime for the drivers, the app database, and one
//! entry per configured connection holding its catalog, a connection for
//! metadata and one session per editor tab (so a tab's transaction and
//! session settings persist between runs). Callers get results back as
//! `ResultSet`s they can read while rows are still arriving, and futures
//! that work on any executor (GPUI's included).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Context as _, Result};
use futures::channel::oneshot;
use omni_core::*;
use omni_sql::Catalog;
use omni_store::{secrets, HistoryEntry, Store};
use parking_lot::{Mutex, RwLock};

pub use omni_store;

type Session = Arc<tokio::sync::Mutex<Option<Box<dyn Connection>>>>;

struct ConnEntry {
    config: RwLock<ConnectionConfig>,
    password: Mutex<Option<Option<String>>>,
    catalog: RwLock<Arc<Catalog>>,
    synced_at: RwLock<Option<i64>>,
    meta: Session,
    sessions: Mutex<HashMap<String, Session>>,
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

#[derive(Clone)]
pub struct Engine {
    rt: Arc<tokio::runtime::Runtime>,
    store: Store,
    conns: Arc<RwLock<HashMap<String, Arc<ConnEntry>>>>,
}

fn default_schemas(config: &ConnectionConfig) -> Vec<String> {
    match config.dialect {
        Dialect::Postgres | Dialect::DuckDb => vec!["public".into()],
        Dialect::SqlServer => vec!["dbo".into()],
        Dialect::Sqlite => vec!["main".into()],
        Dialect::Oracle => vec![config.user.to_uppercase()],
        Dialect::MySql | Dialect::MariaDb => omni_drivers::endpoint::parse_host_endpoint(&config.endpoint).database.into_iter().collect(),
        _ => vec![],
    }
}

impl Engine {
    /// Opens the app database at its default location, importing the
    /// previous app's connections the first time.
    pub fn open_default() -> Result<Self> {
        let store = Store::open(omni_store::default_path())?;
        if let Some(legacy) = omni_store::legacy_path() {
            match store.import_legacy_once(&legacy) {
                Ok(n) if n > 0 => tracing::info!("imported {n} connections from {}", legacy.display()),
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

    pub fn with_store(store: Store) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("omni-db")
            .enable_all()
            .build()?;
        let engine = Self { rt: Arc::new(rt), store, conns: Default::default() };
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

    fn install(&self, config: ConnectionConfig) -> Arc<ConnEntry> {
        let (schemas, synced) = self.store.metadata(&config.id).unwrap_or_default();
        let catalog = Catalog::new(schemas, default_schemas(&config));
        let entry = Arc::new(ConnEntry {
            config: RwLock::new(config.clone()),
            password: Mutex::new(None),
            catalog: RwLock::new(Arc::new(catalog)),
            synced_at: RwLock::new(synced),
            meta: Default::default(),
            sessions: Default::default(),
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
        out.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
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

    pub fn delete_connection(&self, id: &str) -> Result<()> {
        if let Some(e) = self.conns.write().remove(id) {
            let cfg = e.config.read().clone();
            let _ = secrets::delete(&cfg);
        }
        self.store.delete_connection(id)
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

    pub fn is_connected(&self, id: &str) -> bool {
        self.entry(id).is_ok_and(|e| e.meta.try_lock().map(|m| m.is_some()).unwrap_or(true) || !e.sessions.lock().is_empty())
    }

    pub fn catalog(&self, id: &str) -> Arc<Catalog> {
        self.entry(id).map(|e| e.catalog.read().clone()).unwrap_or_default()
    }

    pub fn synced_at(&self, id: &str) -> Option<i64> {
        self.entry(id).ok().and_then(|e| *e.synced_at.read())
    }

    fn password(&self, e: &ConnEntry) -> Result<Option<String>> {
        let mut cached = e.password.lock();
        if let Some(p) = cached.as_ref() {
            return Ok(p.clone());
        }
        let p = secrets::get(&e.config.read())?;
        *cached = Some(p.clone());
        Ok(p)
    }

    fn params(&self, e: &ConnEntry) -> Result<ConnectParams> {
        Ok(ConnectParams { config: e.config.read().clone(), password: self.password(e)? })
    }

    fn spawn<T: Send + 'static>(&self, fut: impl std::future::Future<Output = T> + Send + 'static) -> oneshot::Receiver<T> {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn(async move {
            let _ = tx.send(fut.await);
        });
        rx
    }

    /// Opens a throwaway connection with the given settings.
    pub fn test_connection(&self, config: ConnectionConfig, password: Option<String>) -> oneshot::Receiver<Result<String>> {
        self.spawn(async move {
            let driver = omni_drivers::driver_for(config.dialect).ok_or_else(|| anyhow!("{} is not supported yet", config.dialect.label()))?;
            let started = Instant::now();
            let mut c = driver.connect(&ConnectParams { config, password }).await?;
            c.ping().await?;
            Ok(format!("Connected in {} ms", started.elapsed().as_millis()))
        })
    }

    async fn ensure(params: ConnectParams, slot: &Session) -> Result<tokio::sync::MutexGuard<'_, Option<Box<dyn Connection>>>> {
        let mut guard = slot.lock().await;
        if guard.is_none() {
            let driver = omni_drivers::driver_for(params.config.dialect)
                .ok_or_else(|| anyhow!("{} is not supported yet", params.config.dialect.label()))?;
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
            let mut guard = Self::ensure(params.clone(), &e.meta).await?;
            let conn = guard.as_mut().unwrap();
            let meta = match conn.introspect(&schemas_filter).await {
                Ok(m) => m,
                Err(err) => {
                    // A dropped connection: reconnect once.
                    *guard = None;
                    drop(guard);
                    let mut guard = Self::ensure(params, &e.meta).await.context(format!("{err:#}"))?;
                    guard.as_mut().unwrap().introspect(&schemas_filter).await?
                }
            };
            let count = meta.iter().map(|s| s.relations.len()).sum();
            this.store.save_metadata(&id, &meta, schemas_filter.is_empty())?;
            let (all, synced) = this.store.metadata(&id)?;
            *e.catalog.write() = Arc::new(Catalog::new(all, default_schemas(&e.config.read())));
            *e.synced_at.write() = synced;
            Ok(count)
        })
    }

    pub fn indexes(&self, id: &str, schema: &str, table: &str) -> oneshot::Receiver<Result<Vec<IndexMeta>>> {
        let (this, id, schema, table) = (self.clone(), id.to_string(), schema.to_string(), table.to_string());
        self.spawn(async move {
            let e = this.entry(&id)?;
            let mut g = Self::ensure(this.params(&e)?, &e.meta).await?;
            g.as_mut().unwrap().indexes(&schema, &table).await
        })
    }

    pub fn definition(&self, id: &str, kind: DefinitionKind, schema: &str, name: &str) -> oneshot::Receiver<Result<String>> {
        let (this, id, schema, name) = (self.clone(), id.to_string(), schema.to_string(), name.to_string());
        self.spawn(async move {
            let e = this.entry(&id)?;
            let mut g = Self::ensure(this.params(&e)?, &e.meta).await?;
            g.as_mut().unwrap().definition(kind, &schema, &name).await
        })
    }

    pub fn explain(&self, id: &str, tab: &str, sql: &str) -> oneshot::Receiver<Result<Plan>> {
        let (this, id, sql) = (self.clone(), id.to_string(), sql.to_string());
        let tab = tab.to_string();
        self.spawn(async move {
            let e = this.entry(&id)?;
            let session = e.sessions.lock().entry(tab).or_default().clone();
            let mut g = Self::ensure(this.params(&e)?, &session).await?;
            g.as_mut().unwrap().explain(&sql).await
        })
    }

    // ───────── execution

    /// Runs `sql` (one or more statements) in the tab's session. Each
    /// statement gets its own `ResultSet`; execution stops at the first
    /// error. `notify` is called when something new can be shown.
    pub fn run(&self, conn_id: &str, tab: &str, sql: &str, notify: Notify) -> Run {
        let run = Run { results: Default::default(), cancel: CancellationToken::new() };
        let (this, conn_id, tab, sql) = (self.clone(), conn_id.to_string(), tab.to_string(), sql.to_string());
        let out = run.clone();
        self.rt.spawn(async move {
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
            let mut guard = match Self::ensure(params, &session).await {
                Ok(g) => g,
                Err(err) => return fail(format!("{err:#}")),
            };
            for st in statements {
                let rs = ResultSet::new(st.clone());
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
                    r = conn.execute(&st, &rs, &out.cancel) => r,
                    _ = async { out.cancel.cancelled().await; tokio::time::sleep(std::time::Duration::from_secs(5)).await } => Err(anyhow!("query cancelled (the server did not stop in time; the session was reset)")),
                };
                let elapsed = started.elapsed();
                ticker.abort();
                let failed = match &result {
                    Ok(()) => {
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

    /// Closes a tab's session (rolls back anything uncommitted).
    pub fn close_session(&self, conn_id: &str, tab: &str) {
        if let Ok(e) = self.entry(conn_id) {
            e.sessions.lock().remove(tab);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_statements_and_refreshes_metadata_on_sqlite() {
        let store = Store::open_in_memory().unwrap();
        let engine = Engine::with_store(store).unwrap();
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        cfg.label = "mem".into();
        let dir = std::env::temp_dir().join(format!("omni-engine-{}", omni_store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        cfg.endpoint = dir.join("t.db").display().to_string();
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

        let n = futures::executor::block_on(engine.refresh_metadata(&cfg.id)).unwrap().unwrap();
        assert_eq!(n, 1);
        let cat = engine.catalog(&cfg.id);
        let c = omni_sql::complete("select  from t", 7, Dialect::Sqlite, &cat);
        assert!(c.items.iter().any(|i| i.label == "name"));
        assert_eq!(engine.store().history(Some(&cfg.id), "", 10).unwrap().len(), 3);

        let failing = engine.run(&cfg.id, "tab1", "select * from missing; select 1", Arc::new(|| {}));
        while failing.results.lock().is_empty() || !failing.results.lock()[0].state().is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(failing.results.lock().len(), 1, "stops at the first error");
        assert!(matches!(failing.results.lock()[0].state(), ResultState::Failed(_)));
        std::fs::remove_dir_all(dir).ok();
    }
}
