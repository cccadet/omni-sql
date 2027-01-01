//! Local analysis inside the engine: the DuckDB data engine (`omni-analysis`),
//! the database connections it reads source rows from, and the DuckDB and S3
//! connections the editor tabs use.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

use anyhow::{anyhow, bail, Result};
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use async_trait::async_trait;
use omni_analysis::{
    DataEngine, DuckLakeCatalog, MongoCredentials, MongoSqlSource, S3CatalogQueryRequest, S3CatalogSource, S3Format, S3ListRequest,
    SourceStream, Sources,
};
use omni_core::*;
use parking_lot::{Mutex, RwLock};

use crate::ConnEntry;

/// Datasets of the DuckDB connection; S3 queries see them as `local`.
pub const LOCAL_WORKSPACE: &str = "local-duckdb";
/// Tables imported or linked for S3 joins (kept only for the session).
pub const JOIN_WORKSPACE: &str = "federated";

/// `local.duckdb`: `OMNI_SQL_ANALYSIS_DB`, or `<data>/omni-sql/analysis`.
pub fn default_path() -> PathBuf {
    if let Ok(p) = std::env::var("OMNI_SQL_ANALYSIS_DB") {
        return PathBuf::from(p);
    }
    omni_core::paths::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("omni-sql").join("analysis").join("local.duckdb")
}

/// The previous app's `local.duckdb` (Tauri's app data folder), copied on
/// first use. `OMNI_SQL_LEGACY_ANALYSIS_DB` points elsewhere (tests).
pub fn legacy_path() -> PathBuf {
    if let Ok(p) = std::env::var("OMNI_SQL_LEGACY_ANALYSIS_DB") {
        return PathBuf::from(p);
    }
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("dev.omnisql").join("analysis").join("local.duckdb")
}

/// The delimiter of a CSV file: the one of `;`, tab and `,` its header uses most.
pub fn sniff_delimiter(path: &std::path::Path) -> String {
    use std::io::BufRead;
    let header = std::fs::File::open(path)
        .ok()
        .and_then(|f| std::io::BufReader::new(f).lines().next())
        .and_then(|l| l.ok())
        .unwrap_or_default();
    [';', '\t', ',']
        .into_iter()
        .max_by_key(|d| (header.matches(*d).count(), *d == ','))
        .unwrap_or(',')
        .to_string()
}

pub(crate) fn open(path: &std::path::Path, conns: Arc<RwLock<HashMap<String, Arc<ConnEntry>>>>) -> Result<Arc<DataEngine>> {
    // An installed copy has already taken the previous app's data over; the
    // Store version imports it from there, not a stale copy from here.
    let imports = omni_store::installed::source().is_some_and(|dir| omni_store::installed::analysis_in(&dir).exists());
    let legacy = if imports { path.to_path_buf() } else { legacy_path() };
    Ok(with_sources(DataEngine::open_migrating(path, &legacy).map_err(|e| anyhow!("local analysis: {e}"))?, conns))
}

pub(crate) fn open_at(path: &std::path::Path, conns: Arc<RwLock<HashMap<String, Arc<ConnEntry>>>>) -> Result<Arc<DataEngine>> {
    Ok(with_sources(DataEngine::open_persistent(path).map_err(|e| anyhow!("local analysis: {e}"))?, conns))
}

fn with_sources(data: DataEngine, conns: Arc<RwLock<HashMap<String, Arc<ConnEntry>>>>) -> Arc<DataEngine> {
    data.set_sources(Arc::new(EngineSources { conns, active: Default::default(), next: AtomicU64::new(1) }));
    Arc::new(data)
}

pub(crate) fn operation_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("op-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

// ───────── source connections

enum Message {
    Batch(RecordBatch),
    Done(Option<SchemaRef>),
    Failed(String),
}

/// The running streams: id, operation and how to stop it.
type Active = Arc<Mutex<Vec<(u64, String, CancellationToken)>>>;

/// The app's saved connections as sources of rows for DuckDB. Each stream
/// opens its own connection on a thread of its own and hands batches over
/// a small channel, so a slow DuckDB slows the source down instead of
/// buffering it.
struct EngineSources {
    conns: Arc<RwLock<HashMap<String, Arc<ConnEntry>>>>,
    active: Active,
    next: AtomicU64,
}

impl EngineSources {
    fn entry(&self, id: &str) -> Result<Arc<ConnEntry>, String> {
        self.conns.read().get(id).cloned().ok_or_else(|| format!("unknown connection {id}"))
    }
}

impl Sources for EngineSources {
    fn stream(&self, operation_id: &str, connection_id: &str, sql: &str, read_only: bool) -> Result<SourceStream, String> {
        let entry = self.entry(connection_id)?;
        let mut params = crate::connect_params(&entry).map_err(|e| format!("{e:#}"))?;
        let dialect = params.config.dialect;
        if read_only && (dialect == Dialect::Sqlite || dialect.enforces_read_only()) {
            params.config.options.insert("readOnly".into(), omni_core::OptionValue::Bool(true));
        }
        let driver = omni_drivers::driver_for(dialect).ok_or_else(|| format!("{} connections cannot be read as a source", dialect.label()))?;
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::sync_channel::<Message>(2);
        let (token, sql) = (cancel.clone(), sql.to_string());
        std::thread::Builder::new()
            .name("omni-source".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => return drop(tx.send(Message::Failed(e.to_string()))),
                };
                let sink = tx.clone();
                let result: Result<Option<SchemaRef>> = runtime.block_on(async {
                    let mut conn = driver.connect(&params).await?;
                    // Blocks this thread while DuckDB catches up; false once it stopped reading.
                    let rs = ResultSet::streaming(sql.clone(), Arc::new(move |batch| sink.send(Message::Batch(batch)).is_ok()));
                    tokio::select! {
                        r = conn.execute(&sql, &rs, &token) => r?,
                        _ = token.cancelled() => bail!("source query cancelled"),
                    }
                    Ok(rs.schema())
                });
                let _ = tx.send(match result {
                    Ok(schema) => Message::Done(schema),
                    Err(e) => Message::Failed(format!("{e:#}")),
                });
            })
            .map_err(|e| e.to_string())?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.active.lock().push((id, operation_id.to_string(), cancel.clone()));
        let guard = StreamGuard { id, active: self.active.clone(), cancel };
        let (schema, first) = match rx.recv() {
            Ok(Message::Batch(batch)) => (batch.schema(), Some(batch)),
            Ok(Message::Done(Some(schema))) => (schema, None),
            Ok(Message::Done(None)) => return Err("the statement returns no rows".into()),
            Ok(Message::Failed(e)) => return Err(e),
            Err(_) => return Err("the source query stopped".into()),
        };
        Ok(SourceStream { schema, batches: Box::new(Batches { first, rx: Some(rx), _guard: guard }) })
    }

    fn cancel(&self, operation_id: &str) {
        for (_, id, token) in self.active.lock().iter() {
            if id == operation_id {
                token.cancel();
            }
        }
    }

    fn mongo_source(&self, _connection_id: &str, _sql: &str, _explain: bool) -> Result<Option<MongoSqlSource>, String> {
        // The filtered-documents path is not ported yet: DuckDB's mongo
        // extension reads the collection instead.
        Ok(None)
    }

    fn mongo_credentials(&self, connection_id: &str) -> Result<MongoCredentials, String> {
        let entry = self.entry(connection_id)?;
        let params = crate::connect_params(&entry).map_err(|e| format!("{e:#}"))?;
        if params.config.dialect != Dialect::MongoDb {
            return Err("MongoDB connection required".into());
        }
        Ok(MongoCredentials { endpoint: params.config.endpoint, user: params.config.user, password: params.password })
    }
}

struct StreamGuard {
    id: u64,
    active: Active,
    cancel: CancellationToken,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.active.lock().retain(|(id, ..)| *id != self.id);
    }
}

struct Batches {
    first: Option<RecordBatch>,
    rx: Option<mpsc::Receiver<Message>>,
    _guard: StreamGuard,
}

impl Iterator for Batches {
    type Item = Result<RecordBatch, String>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(batch) = self.first.take() {
            return Some(Ok(batch));
        }
        let message = self.rx.as_ref()?.recv();
        match message {
            Ok(Message::Batch(batch)) => Some(Ok(batch)),
            Ok(Message::Done(_)) => {
                self.rx = None;
                None
            }
            Ok(Message::Failed(e)) => {
                self.rx = None;
                Some(Err(e))
            }
            Err(_) => {
                self.rx = None;
                Some(Err("the source query stopped".into()))
            }
        }
    }
}

// ───────── DuckDB and S3 connections

/// Opens DuckDB (the local datasets) and S3 connections over the shared
/// data engine.
pub(crate) struct AnalysisDriver {
    pub data: Arc<DataEngine>,
    /// Saved connections, for DuckLake catalogs kept in a PostgreSQL one.
    pub conns: Arc<RwLock<HashMap<String, Arc<ConnEntry>>>>,
}

#[async_trait]
impl Driver for AnalysisDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        match params.config.dialect {
            Dialect::DuckDb => Ok(Box::new(LocalConnection { data: self.data.clone() })),
            Dialect::S3 => {
                let conns = self.conns.clone();
                let resolve = move |id: &str| conns.read().get(id).cloned().and_then(|e| crate::connect_params(&e).ok());
                Ok(Box::new(S3Connection { data: self.data.clone(), settings: S3Settings::from(params, resolve)?, tables: Vec::new(), notes: CatalogNotes::default() }))
            }
            d => bail!("{} is not an analysis connection", d.label()),
        }
    }
}

/// Runs a blocking import; `cancel` stops it and its source query.
pub(crate) async fn run_import(
    data: Arc<DataEngine>,
    cancel: &CancellationToken,
    import: impl FnOnce(&DataEngine, String) -> Result<omni_analysis::DatasetRef, String> + Send + 'static,
) -> Result<omni_analysis::DatasetRef> {
    let op = operation_id();
    let canceller = {
        let (data, op, cancel) = (data.clone(), op.clone(), cancel.clone());
        tokio::spawn(async move {
            cancel.cancelled().await;
            // Again and again: the import may not have registered yet.
            loop {
                let _ = data.cancel(&op);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
    };
    let result = tokio::task::spawn_blocking(move || import(&data, op)).await;
    canceller.abort();
    result.map_err(|e| anyhow!("local analysis stopped: {e}"))?.map_err(|e| anyhow!(e))
}

/// Runs a blocking data engine query, streaming into `out`; `cancel`
/// interrupts DuckDB.
pub(crate) async fn run_blocking(
    data: &Arc<DataEngine>,
    out: &ResultSet,
    cancel: &CancellationToken,
    query: impl FnOnce(&DataEngine, &str, &mut dyn FnMut(RecordBatch) -> bool) -> Result<SchemaRef, String> + Send + 'static,
) -> Result<()> {
    let op = operation_id();
    let canceller = {
        let (data, op, cancel) = (data.clone(), op.clone(), cancel.clone());
        tokio::spawn(async move {
            cancel.cancelled().await;
            let _ = data.cancel(&op);
        })
    };
    let (data, rs) = (data.clone(), out.clone());
    let result = tokio::task::spawn_blocking(move || query(&data, &op, &mut |batch| rs.push(batch))).await;
    canceller.abort();
    let schema = result.map_err(|e| anyhow!("local analysis stopped: {e}"))?.map_err(|e| anyhow!(e))?;
    out.set_schema(schema);
    Ok(())
}

fn column(name: &str, data_type: &str) -> ColumnMeta {
    ColumnMeta {
        name: name.to_string(),
        data_type: data_type.to_string(),
        nullable: true,
        is_primary_key: false,
        default_value: None,
        description: None,
        foreign_key_to: None,
        fields: Vec::new(),
    }
}

fn dataset_relations(data: &DataEngine, workspace: &str) -> Result<Vec<RelationMeta>> {
    Ok(data
        .list_datasets(workspace)
        .map_err(|e| anyhow!(e))?
        .into_iter()
        .map(|d| RelationMeta {
            description: Some(dataset_description(&d)),
            name: d.relation_name,
            kind: RelationKind::Table,
            columns: d.columns.iter().map(|c| column(&c.name, &c.data_type)).collect(),
            constraints: Vec::new(),
            stats: None,
        })
        .collect())
}

fn dataset_description(d: &omni_analysis::DatasetRef) -> String {
    let rows = if d.linked { "linked: read from its connection on each query".to_string() } else { format!("{} rows", d.row_count) };
    let kind = match d.coverage {
        omni_analysis::DatasetCoverage::Complete => "",
        omni_analysis::DatasetCoverage::Sampled => ", sampled",
        omni_analysis::DatasetCoverage::Truncated => ", truncated",
    };
    format!("{}: {rows}{kind}", d.name)
}

/// The DuckDB connection: read-only queries over the local datasets.
struct LocalConnection {
    data: Arc<DataEngine>,
}

#[async_trait]
impl Connection for LocalConnection {
    async fn ping(&mut self) -> Result<()> {
        let data = self.data.clone();
        tokio::task::spawn_blocking(move || data.smoke_query()).await?.map_err(|e| anyhow!(e))?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let sql = sql.to_string();
        run_blocking(&self.data, out, cancel, move |data, op, on_batch| data.query_arrow(op, LOCAL_WORKSPACE, &sql, on_batch)).await
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        Ok(vec!["main".into()])
    }

    async fn introspect(&mut self, _schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let data = self.data.clone();
        let relations = tokio::task::spawn_blocking(move || dataset_relations(&data, LOCAL_WORKSPACE)).await??;
        Ok(vec![SchemaMeta { name: "main".into(), relations, functions: Vec::new() }])
    }

    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(Vec::new())
    }

    async fn definition(&mut self, _kind: DefinitionKind, _schema: &str, _name: &str) -> Result<String> {
        bail!("local datasets have no stored definition")
    }

    async fn explain(&mut self, _sql: &str) -> Result<Plan> {
        bail!("explain is not available for local datasets")
    }
}

/// What an S3 connection is configured with.
#[derive(Clone)]
struct S3Settings {
    buckets: Vec<String>,
    region: String,
    endpoint: Option<String>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    /// DuckLake catalogs by S3 prefix.
    ducklake: Vec<(String, DuckLakeCatalog)>,
}

impl S3Settings {
    fn from(params: &ConnectParams, resolve: impl Fn(&str) -> Option<ConnectParams>) -> Result<Self> {
        let c = &params.config;
        let text = |key: &str| match c.options.get(key) {
            Some(OptionValue::Text(t)) => t.trim().to_string(),
            _ => String::new(),
        };
        let mut buckets: Vec<String> = serde_json::from_str(&text("buckets")).unwrap_or_default();
        if buckets.is_empty() {
            buckets = c.endpoint.split([' ', ',', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        }
        if buckets.is_empty() || buckets.iter().any(|b| !b.starts_with("s3://") || b.len() <= 5) {
            bail!("S3 connections need bucket URIs such as s3://bucket");
        }
        let ducklake = serde_json::from_str::<Vec<serde_json::Value>>(&text("ducklakeMappings"))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| {
                let prefix = m.get("prefix")?.as_str()?.trim_end_matches('/').to_string();
                let catalog = match m.get("kind")?.as_str()? {
                    "sqlite" => DuckLakeCatalog::Sqlite { path: m.get("path")?.as_str()?.to_string() },
                    "duckdb" => DuckLakeCatalog::Duckdb { path: m.get("path")?.as_str()?.to_string() },
                    // A PostgreSQL catalog names a saved PostgreSQL connection.
                    "postgres" => {
                        let source = resolve(m.get("connectionId")?.as_str()?)?;
                        if source.config.dialect != Dialect::Postgres {
                            return None;
                        }
                        let endpoint = source.config.endpoint.trim();
                        let bare = endpoint.strip_prefix("postgresql://").or_else(|| endpoint.strip_prefix("postgres://")).unwrap_or(endpoint);
                        let bare = bare.rsplit_once('@').map_or(bare, |(_, rest)| rest);
                        let bare = bare.split('?').next().unwrap_or(bare);
                        let e = omni_drivers::endpoint::parse_host_endpoint(bare);
                        DuckLakeCatalog::Postgres {
                            host: e.host,
                            port: e.port.unwrap_or(5432),
                            database: e.database.unwrap_or_else(|| "postgres".into()),
                            user: source.config.user,
                            password: source.password,
                            metadata_schema: m.get("metadataSchema").and_then(|s| s.as_str()).filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()),
                        }
                    }
                    _ => return None,
                };
                Some((prefix, catalog))
            })
            .collect();
        Ok(Self {
            buckets: buckets.into_iter().map(|b| b.trim_end_matches('/').to_string()).collect(),
            region: Some(text("region")).filter(|r| !r.is_empty()).unwrap_or_else(|| "us-east-1".into()),
            endpoint: Some(text("endpoint")).filter(|e| !e.is_empty()),
            access_key_id: Some(c.user.trim().to_string()).filter(|u| !u.is_empty()),
            secret_access_key: params.password.clone(),
            ducklake,
        })
    }

    fn list_request(&self, uri: &str, prefix: &str, catalog: Option<DuckLakeCatalog>) -> S3ListRequest {
        S3ListRequest {
            uri: uri.to_string(),
            region: self.region.clone(),
            endpoint: self.endpoint.clone(),
            access_key_id: self.access_key_id.clone(),
            secret_access_key: self.secret_access_key.clone(),
            prefix: prefix.to_string(),
            catalog,
        }
    }
}

/// A table found in a bucket.
#[derive(Clone)]
struct S3Table {
    schema: String,
    name: String,
    uri: String,
    format: S3Format,
    table: Option<(String, String)>,
    catalog: Option<usize>,
}

/// Storage metadata of the S3 table `schema.name` (blocking: lists the bucket).
pub(crate) fn s3_table_info(
    data: &DataEngine,
    params: &ConnectParams,
    resolve: impl Fn(&str) -> Option<ConnectParams>,
    schema: &str,
    name: &str,
) -> Result<omni_analysis::S3TableInfo> {
    let settings = S3Settings::from(params, resolve)?;
    let (tables, _) = S3Connection::discover(&settings)?;
    let t = tables
        .iter()
        .find(|t| t.schema == schema && t.name == name)
        .ok_or_else(|| anyhow!("{schema}.{name} is no longer in the bucket; refresh the connection"))?;
    data.s3_table_info(omni_analysis::S3TableInfoRequest {
        operation_id: operation_id(),
        uri: t.uri.clone(),
        format: t.format,
        table_schema: t.table.as_ref().map(|(s, _)| s.clone()),
        table_name: t.table.as_ref().map(|(_, n)| n.clone()),
        catalog: t.catalog.and_then(|i| settings.ducklake.get(i)).map(|(_, c)| c.clone()),
        region: settings.region.clone(),
        endpoint: settings.endpoint.clone(),
        access_key_id: settings.access_key_id.clone(),
        secret_access_key: settings.secret_access_key.clone(),
    })
    .map_err(|e| anyhow!(e))
}

/// The table format's name, for display.
pub fn s3_format_name(f: S3Format) -> &'static str {
    format_name(f)
}

/// An S3 connection: tables found in its buckets (CSV, Parquet, Delta,
/// Iceberg, DuckLake), queried by DuckDB with the datasets imported or
/// linked for joins under `local`.
struct S3Connection {
    data: Arc<DataEngine>,
    settings: S3Settings,
    tables: Vec<S3Table>,
    notes: CatalogNotes,
}

impl S3Connection {
    /// The buckets' tables, and whether a listing was cut short and which
    /// prefixes look like DuckLake data with no catalog configured.
    fn discover(settings: &S3Settings) -> Result<(Vec<S3Table>, CatalogNotes)> {
        let mut tables = Vec::new();
        let mut notes = CatalogNotes::default();
        for bucket in &settings.buckets {
            let schema = bucket.trim_start_matches("s3://").to_string();
            let listing = omni_analysis::list_s3_objects(settings.list_request(bucket, "", None)).map_err(|e| anyhow!(e))?;
            notes.truncated |= listing.truncated;
            notes.ducklake_candidates.extend(ducklake_candidates(&listing.objects, &settings.ducklake));
            let mut lake_files = HashSet::new();
            for (index, (prefix, catalog)) in settings.ducklake.iter().enumerate() {
                if !(prefix == bucket || prefix.starts_with(&format!("{bucket}/"))) {
                    continue;
                }
                let rest = prefix[bucket.len()..].trim_start_matches('/');
                let found = omni_analysis::list_ducklake_tables(settings.list_request(bucket, rest, Some(catalog.clone())))
                    .map_err(|e| anyhow!(e))?;
                for t in found {
                    lake_files.extend(listing.objects.iter().filter(|o| o.starts_with(&format!("{}/", t.uri))).cloned());
                    tables.push(S3Table {
                        schema: schema.clone(),
                        name: format!("{}.{}", t.schema, t.name),
                        uri: t.uri,
                        format: S3Format::Ducklake,
                        table: Some((t.schema, t.name)),
                        catalog: Some(index),
                    });
                }
            }
            let objects: Vec<&str> = listing.objects.iter().filter(|o| !lake_files.contains(*o)).map(String::as_str).collect();
            tables.extend(detect_tables(&objects).into_iter().map(|(uri, name, format)| S3Table {
                schema: schema.clone(),
                name,
                uri,
                format,
                table: None,
                catalog: None,
            }));
        }
        disambiguate(&mut tables);
        notes.ducklake_candidates.sort();
        notes.ducklake_candidates.dedup();
        Ok((tables, notes))
    }

    fn request(&self, op: &str, sql: &str) -> Result<S3CatalogQueryRequest> {
        let referenced = referenced_tables(&self.tables, sql)?;
        Ok(S3CatalogQueryRequest {
            operation_id: op.to_string(),
            workspace_id: "s3".into(),
            sources: referenced
                .into_iter()
                .map(|t| S3CatalogSource {
                    schema: t.schema.clone(),
                    name: t.name.clone(),
                    uri: t.uri.clone(),
                    format: t.format,
                    table_schema: t.table.as_ref().map(|(s, _)| s.clone()),
                    table_name: t.table.as_ref().map(|(_, n)| n.clone()),
                    catalog: t.catalog.and_then(|i| self.settings.ducklake.get(i)).map(|(_, c)| c.clone()),
                })
                .collect(),
            region: self.settings.region.clone(),
            endpoint: self.settings.endpoint.clone(),
            access_key_id: self.settings.access_key_id.clone(),
            secret_access_key: self.settings.secret_access_key.clone(),
            sql: sql.to_string(),
            limit: 10_000,
            refresh_linked: false,
        })
    }
}

#[async_trait]
impl Connection for S3Connection {
    async fn ping(&mut self) -> Result<()> {
        let settings = self.settings.clone();
        let bucket = settings.buckets[0].clone();
        tokio::task::spawn_blocking(move || omni_analysis::list_s3_objects(settings.list_request(&bucket, "", None)))
            .await?
            .map_err(|e| anyhow!(e))?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if self.tables.is_empty() {
            let settings = self.settings.clone();
            (self.tables, self.notes) = tokio::task::spawn_blocking(move || Self::discover(&settings)).await??;
        }
        let request = self.request("pending", sql)?;
        let fetches = Arc::new(Mutex::new(Vec::new()));
        let seen = fetches.clone();
        run_blocking(&self.data, out, cancel, move |data, op, on_batch| {
            let request = S3CatalogQueryRequest { operation_id: op.to_string(), ..request };
            let (schema, linked) = data.query_s3_catalog_arrow(request, on_batch)?;
            *seen.lock() = linked;
            Ok(schema)
        })
        .await?;
        for f in fetches.lock().iter() {
            let cached = f.cached_age_ms.map(|ms| format!(", cached {} s ago", ms / 1000)).unwrap_or_default();
            out.add_message(format!("{}: {} rows read from its connection ({}{cached})", f.relation_name, f.rows, f.strategy));
        }
        Ok(())
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let mut schemas: Vec<String> = self.settings.buckets.iter().map(|b| b.trim_start_matches("s3://").to_string()).collect();
        schemas.push("local".into());
        Ok(schemas)
    }

    async fn introspect(&mut self, _schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let (settings, data) = (self.settings.clone(), self.data.clone());
        let (tables, local) = tokio::task::spawn_blocking(move || -> Result<_> {
            let tables = Self::discover(&settings)?;
            let mut local = dataset_relations(&data, JOIN_WORKSPACE)?;
            local.extend(dataset_relations(&data, LOCAL_WORKSPACE)?);
            Ok((tables, local))
        })
        .await??;
        (self.tables, self.notes) = tables;
        let mut schemas: BTreeMap<String, Vec<RelationMeta>> = BTreeMap::new();
        for t in &self.tables {
            schemas.entry(t.schema.clone()).or_default().push(RelationMeta {
                name: t.name.clone(),
                kind: RelationKind::Table,
                description: Some(format!("{} · {}", format_name(t.format), t.uri)),
                columns: Vec::new(),
                constraints: Vec::new(),
                stats: None,
            });
        }
        let mut out: Vec<SchemaMeta> = schemas.into_iter().map(|(name, relations)| SchemaMeta { name, relations, functions: Vec::new() }).collect();
        if !local.is_empty() {
            out.push(SchemaMeta { name: "local".into(), relations: local, functions: Vec::new() });
        }
        Ok(out)
    }

    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(Vec::new())
    }

    async fn definition(&mut self, _kind: DefinitionKind, _schema: &str, _name: &str) -> Result<String> {
        bail!("S3 tables have no stored definition")
    }

    async fn explain(&mut self, _sql: &str) -> Result<Plan> {
        bail!("explain is not available for S3 connections")
    }

    fn catalog_notes(&self) -> CatalogNotes {
        self.notes.clone()
    }
}

fn format_name(f: S3Format) -> &'static str {
    match f {
        S3Format::Csv => "CSV",
        S3Format::Parquet => "Parquet",
        S3Format::Delta => "Delta",
        S3Format::Iceberg => "Iceberg",
        S3Format::Ducklake => "DuckLake",
    }
}

/// Directories holding DuckLake data files (`ducklake-*.parquet`) that no
/// configured catalog prefix covers: tables the explorer cannot name yet.
fn ducklake_candidates(objects: &[String], mappings: &[(String, DuckLakeCatalog)]) -> Vec<String> {
    let mut found: Vec<String> = objects
        .iter()
        .filter_map(|uri| {
            let (dir, name) = uri.rsplit_once('/')?;
            let lower = name.to_ascii_lowercase();
            (lower.starts_with("ducklake-") && lower.ends_with(".parquet")).then(|| dir.to_string())
        })
        .filter(|dir| !mappings.iter().any(|(prefix, _)| dir == prefix || dir.starts_with(&format!("{prefix}/"))))
        .collect();
    found.sort();
    found.dedup();
    found
}

fn file_name(uri: &str) -> String {
    uri.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(uri).to_string()
}

/// Tables among a bucket's objects: Delta and Iceberg roots, and single CSV
/// or Parquet files outside them (as the previous app's `detectS3Tables`).
fn detect_tables(objects: &[&str]) -> Vec<(String, String, S3Format)> {
    let mut found: BTreeMap<String, (String, String, S3Format)> = BTreeMap::new();
    for uri in objects {
        let lower = uri.to_ascii_lowercase();
        if let Some(i) = lower.find("/_delta_log/") {
            if lower.ends_with(".json") && !lower[i + 12..].contains('/') {
                let root = &uri[..i];
                found.insert(root.to_string(), (root.to_string(), file_name(root), S3Format::Delta));
            }
            continue;
        }
        if let Some(i) = lower.find("/metadata/") {
            if lower.ends_with(".metadata.json") && !lower[i + 10..].contains('/') {
                let root = uri[..i].to_string();
                let better = match found.get(&root) {
                    None => true,
                    Some((previous, ..)) => uri.contains("current.metadata.json") || (!previous.contains("current.metadata.json") && *uri > previous.as_str()),
                };
                if better {
                    found.insert(root.clone(), (uri.to_string(), file_name(&root), S3Format::Iceberg));
                }
            }
            continue;
        }
        if lower.contains(".ducklake.files/") {
            continue;
        }
        let format = if lower.ends_with(".parquet") {
            S3Format::Parquet
        } else if lower.ends_with(".csv") {
            S3Format::Csv
        } else {
            continue;
        };
        found.insert(uri.to_string(), (uri.to_string(), file_name(uri), format));
    }
    let roots: Vec<(String, S3Format)> = found
        .iter()
        .filter(|(_, (_, _, f))| matches!(f, S3Format::Delta | S3Format::Iceberg))
        .map(|(root, (_, _, f))| (root.clone(), *f))
        .collect();
    found
        .into_iter()
        .filter(|(key, (_, _, format))| {
            matches!(format, S3Format::Delta | S3Format::Iceberg) || !roots.iter().any(|(root, _)| key.starts_with(&format!("{root}/")))
        })
        .map(|(_, t)| t)
        .collect()
}

/// Two tables of one bucket with the same name (`csv/orders.csv` is
/// `orders.csv`, but `delta/orders` and `iceberg/orders` are both `orders`)
/// would register the same view and fail every query that loads both. Each
/// colliding name gets its format (`orders_delta`), then a number if needed.
fn disambiguate(tables: &mut [S3Table]) {
    let key = |t: &S3Table| (t.schema.to_lowercase(), t.name.to_lowercase());
    let mut counts: HashMap<(String, String), usize> = HashMap::new();
    for t in tables.iter() {
        *counts.entry(key(t)).or_default() += 1;
    }
    let mut taken: HashSet<(String, String)> = tables.iter().filter(|t| counts[&key(t)] == 1).map(key).collect();
    for t in tables.iter_mut() {
        if counts[&key(t)] == 1 {
            continue;
        }
        let base = format!("{}_{}", t.name, format!("{:?}", t.format).to_lowercase());
        let mut name = base.clone();
        let mut n = 2;
        while !taken.insert((t.schema.to_lowercase(), name.to_lowercase())) {
            name = format!("{base}_{n}");
            n += 1;
        }
        t.name = name;
    }
}

/// The catalog tables a query names (as `selectReferencedS3Sources`): only
/// those get registered as views. A query over `local` alone needs none.
fn referenced_tables<'a>(tables: &'a [S3Table], sql: &str) -> Result<Vec<&'a S3Table>> {
    let mut identifiers = HashSet::new();
    let mut chars = sql.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '"' {
            let mut ident = String::new();
            while let Some((_, c)) = chars.next() {
                if c == '"' {
                    if chars.peek().is_some_and(|(_, n)| *n == '"') {
                        chars.next();
                        ident.push('"');
                    } else {
                        break;
                    }
                } else {
                    ident.push(c);
                }
            }
            identifiers.insert(ident.to_lowercase());
        } else if c.is_ascii_alphabetic() || c == '_' {
            let mut end = i + c.len_utf8();
            while let Some((j, n)) = chars.peek().copied() {
                if n.is_ascii_alphanumeric() || n == '_' || n == '$' {
                    end = j + n.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            identifiers.insert(sql[i..end].to_lowercase());
        }
    }
    let referenced: Vec<&S3Table> = tables.iter().filter(|t| identifiers.contains(&t.name.to_lowercase())).collect();
    if !referenced.is_empty() || identifiers.contains("local") {
        return Ok(referenced);
    }
    if tables.is_empty() {
        bail!("no tables were found in this connection's buckets; refresh the catalog or check the bucket URIs");
    }
    if tables.len() <= 500 {
        return Ok(tables.iter().collect());
    }
    bail!("the query names none of the {} tables of this S3 catalog", tables.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_tables_and_skips_files_inside_table_roots() {
        let objects = [
            "s3://b/csv/orders.csv",
            "s3://b/parquet/orders.parquet",
            "s3://b/delta/orders/_delta_log/00000.json",
            "s3://b/delta/orders/part-0.parquet",
            "s3://b/iceberg/orders/metadata/v1.metadata.json",
            "s3://b/iceberg/orders/metadata/v2.metadata.json",
            "s3://b/iceberg/orders/data/0.parquet",
            "s3://b/readme.txt",
        ];
        let found = detect_tables(&objects);
        let names: Vec<(&str, &str)> = found.iter().map(|(uri, name, _)| (uri.as_str(), name.as_str())).collect();
        assert_eq!(names, [
            ("s3://b/csv/orders.csv", "orders.csv"),
            ("s3://b/delta/orders", "orders"),
            ("s3://b/iceberg/orders/metadata/v2.metadata.json", "orders"),
            ("s3://b/parquet/orders.parquet", "orders.parquet"),
        ]);
    }

    #[test]
    fn tables_of_one_bucket_get_unique_names() {
        let table = |schema: &str, name: &str, format| S3Table { schema: schema.into(), name: name.into(), uri: String::new(), format, table: None, catalog: None };
        let mut tables = vec![
            table("b", "orders.csv", S3Format::Csv),
            table("b", "orders", S3Format::Delta),
            table("b", "Orders", S3Format::Iceberg),
            table("b", "orders_delta", S3Format::Csv),
            table("other", "orders", S3Format::Delta),
        ];
        disambiguate(&mut tables);
        let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
        // `orders_delta` already exists, so the Delta table takes the next number;
        // a name used once per bucket (even if repeated in another) stays.
        assert_eq!(names, ["orders.csv", "orders_delta_2", "Orders_iceberg", "orders_delta", "orders"]);
    }

    #[test]
    fn sends_only_the_tables_a_query_names() {
        let table = |name: &str| S3Table { schema: "b".into(), name: name.into(), uri: format!("s3://b/{name}"), format: S3Format::Csv, table: None, catalog: None };
        let tables = [table("orders.csv"), table("customers.csv")];
        let names = |sql: &str| referenced_tables(&tables, sql).unwrap().iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        assert_eq!(names("SELECT * FROM b.\"orders.csv\""), ["orders.csv"]);
        assert!(names("SELECT * FROM local.fato").is_empty());
        assert_eq!(names("SELECT 1").len(), 2);
    }
}
