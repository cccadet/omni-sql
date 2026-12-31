//! Local analysis: DuckDB datasets imported from query results, source
//! connections, files and S3; queries over S3 catalogs with linked source
//! tables; DuckLake; and MongoDB's read-only SQL mode. Moved from the previous
//! app's Tauri shell. Source rows arrive as Arrow batches through [`Sources`],
//! which the app implements over its open connections.

use arrow::{datatypes::SchemaRef, record_batch::RecordBatch};
use duckdb::{types::Value, Connection, InterruptHandle};

mod linked;
mod s3_info;
pub use s3_info::{S3TableInfo, S3TableInfoRequest};
pub use linked::LinkedFetch;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// One source query's rows. Dropping it stops the source query.
pub struct SourceStream {
    pub schema: SchemaRef,
    pub batches: Box<dyn Iterator<Item = Result<RecordBatch, String>> + Send>,
}

/// What the engine needs from the app's database connections. Calls block;
/// the engine already runs on a thread of its own.
pub trait Sources: Send + Sync {
    /// Runs `sql` on a saved connection and yields its rows as they arrive.
    /// With `read_only`, the driver refuses writes too, where it can.
    fn stream(&self, operation_id: &str, connection_id: &str, sql: &str, read_only: bool) -> Result<SourceStream, String>;
    /// Stops the streams an operation is reading (Cancel).
    fn cancel(&self, operation_id: &str);
    /// MongoDB SQL mode: the filtered documents a query reads, when its shape
    /// lets the filter run in MongoDB; `None` otherwise.
    fn mongo_source(&self, connection_id: &str, sql: &str, explain: bool) -> Result<Option<MongoSqlSource>, String>;
    /// MongoDB SQL mode otherwise: what DuckDB's mongo extension connects with.
    fn mongo_credentials(&self, connection_id: &str) -> Result<MongoCredentials, String>;
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoQueryRequest {
    pub operation_id: String,
    pub connection_id: String,
    pub sql: String,
    pub limit: usize,
    #[serde(default)]
    pub explain: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MongoCredentials {
    pub endpoint: String,
    pub user: String,
    pub password: Option<String>,
}

/// Documents of the collection a MongoDB SQL query reads, filtered in
/// MongoDB; DuckDB runs `sql` over them as `__omni_mongo_source`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoSqlSource {
    pub sql: String,
    pub documents: Vec<JsonValue>,
    /// DuckDB `read_json` columns structure.
    pub structure: JsonValue,
    pub row_count: usize,
    pub native_plan: Option<String>,
}

/// DuckDB memory budget per connection; larger sorts, joins and windows spill to disk.
pub const DEFAULT_MEMORY_LIMIT_MB: u32 = 512;
pub const MIN_MEMORY_LIMIT_MB: u32 = 256;
pub const MAX_MEMORY_LIMIT_MB: u32 = 64 * 1024;
const DEFAULT_MEMORY_LIMIT: &str = "512MB";
const DEFAULT_THREADS: u8 = 2;
const MAX_SNAPSHOT_ROWS: usize = 10_000;
const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const MAX_PREVIEW_ROWS: usize = 10_000;
const MAX_PREVIEW_BYTES: usize = 16 * 1024 * 1024;
const MAX_DATASETS: usize = 16;
const MAX_RESULT_HANDLES: usize = 8;
const MAX_SAMPLE_BYTES: usize = MAX_SNAPSHOT_BYTES;
const MAX_DATASET_BYTES: usize = 4 * 1024 * 1024 * 1024;
/// Spill cap for temp storage. JOIN imports land in TEMP tables, which DuckDB keeps uncompressed in
/// the spill directory, so a few million wide rows exceed a 4GB cap well before the dataset budget.
const MAX_TEMP_DIRECTORY_SIZE: &str = "32GB";

/// A result already in memory (the grid's), imported as it is.
pub struct ImportResultRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub name: String,
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
    /// The result was cut short: the dataset is marked truncated.
    pub rows_more_available: bool,
    pub source_connection_id: Option<String>,
    pub source_sql: Option<String>,
    pub selection: ImportSelection,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ImportSelection {
    #[default]
    Full,
    FirstN {
        rows: usize,
    },
    Reservoir {
        rows: usize,
        seed: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatasetRef {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub relation_name: String,
    pub columns: Vec<DatasetColumn>,
    pub row_count: usize,
    pub approximate_bytes: usize,
    pub created_at_ms: u64,
    pub coverage: DatasetCoverage,
    pub selection: ImportSelection,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retained_target: Option<usize>,
    pub scanned_rows: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_total: Option<usize>,
    pub source_connection_id: Option<String>,
    pub source_sql: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_finished_at_ms: Option<u64>,
    /// A linked source table keeps no rows; S3 catalog queries fetch what they need.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub linked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_dialect: Option<String>,
    /// How its file was read, to read it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_options: Option<FileSourceOptions>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSourceOptions {
    pub delimiter: Option<String>,
    #[serde(default)]
    pub excel: ExcelOptions,
}

impl DatasetRef {
    /// The local file it was copied from.
    pub fn source_file(&self) -> Option<&str> {
        self.source_uri.as_deref().filter(|uri| !uri.contains("://"))
    }

    /// Whether its rows can be read again from where they came.
    pub fn refreshable(&self) -> bool {
        !self.linked && matches!(self.selection, ImportSelection::Full) && (self.source_file().is_some() || (self.source_connection_id.is_some() && self.source_sql.is_some()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatasetColumn {
    pub name: String,
    pub original_name: String,
    pub data_type: String,
    pub source_data_type: String,
    pub nullable: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetCoverage {
    Complete,
    Sampled,
    Truncated,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub sql: String,
    pub limit: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryStartRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub sql: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryPageRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub handle_id: String,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultHandleRef {
    pub id: String,
    pub workspace_id: String,
    pub columns: Vec<QueryColumn>,
    pub row_count: usize,
    pub created_at_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceImportRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub name: String,
    pub connection_id: String,
    pub sql: String,
    pub selection: ImportSelection,
    /// Run the source query where the driver refuses writes, if it can.
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceLinkRequest {
    pub operation_id: String,
    pub name: String,
    pub connection_id: String,
    pub sql: String,
    /// Source dialect, for identifier quoting in the SQL sent to it.
    pub dialect: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisQueryResult {
    pub columns: Vec<QueryColumn>,
    pub rows: Vec<Vec<JsonValue>>,
    pub rows_more_available: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub linked_fetches: Vec<LinkedFetch>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Csv,
    Parquet,
    ArrowIpc,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFormat {
    Csv,
    Parquet,
    Json,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileImportRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub format: FileFormat,
    pub delimiter: Option<String>,
    #[serde(default)]
    pub selection: ImportSelection,
}

/// What to read of an Excel workbook. What is left out is chosen by DuckDB's
/// `excel` extension: the first sheet, the cells in use, and column names
/// from the first row when all of it is text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExcelOptions {
    pub sheet: Option<String>,
    /// Cells such as `A3:F200`.
    pub range: Option<String>,
    pub header: Option<bool>,
}

#[derive(Debug)]
pub struct ExcelImportRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub options: ExcelOptions,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3ImportRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub name: String,
    pub uri: String,
    pub format: S3Format,
    pub table_schema: Option<String>,
    pub table_name: Option<String>,
    pub catalog: Option<DuckLakeCatalog>,
    pub region: String,
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    #[serde(default)]
    pub selection: ImportSelection,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum S3Format { Csv, Parquet, Delta, Iceberg, Ducklake }

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3QueryRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub uri: String,
    pub format: S3Format,
    pub table_schema: Option<String>,
    pub table_name: Option<String>,
    pub catalog: Option<DuckLakeCatalog>,
    pub region: String,
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub sql: String,
    pub limit: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3CatalogSource {
    pub schema: String,
    pub name: String,
    pub uri: String,
    pub format: S3Format,
    pub table_schema: Option<String>,
    pub table_name: Option<String>,
    pub catalog: Option<DuckLakeCatalog>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3CatalogQueryRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub sources: Vec<S3CatalogSource>,
    pub region: String,
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub sql: String,
    pub limit: usize,
    /// Ignore cached rows of linked tables and read them again.
    #[serde(default)]
    pub refresh_linked: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3CatalogImportRequest {
    #[serde(flatten)]
    pub query: S3CatalogQueryRequest,
    pub name: String,
    pub selection: ImportSelection,
}

fn s3_scan_function(format: S3Format) -> &'static str {
    match format {
        S3Format::Csv => "read_csv_auto",
        S3Format::Parquet => "read_parquet",
        S3Format::Delta => "delta_scan",
        S3Format::Iceberg => "iceberg_scan",
        S3Format::Ducklake => "",
    }
}

fn validate_s3_uri(uri: &str) -> Result<(), String> {
    if !uri.starts_with("s3://") || uri.len() > 2048
        || uri[5..].split('/').next().is_none_or(|bucket| bucket.is_empty() || bucket.contains('@'))
        || uri.chars().any(char::is_control) {
        return Err("S3 source must be an s3://bucket/path URI".to_string());
    }
    Ok(())
}

fn ducklake_relation(schema: Option<&str>, table: Option<&str>) -> Result<String, String> {
    let (Some(schema), Some(table)) = (schema, table) else { return Err("DuckLake table is required".into()); };
    if schema.is_empty() || table.is_empty() || schema.len() > 128 || table.len() > 256 || schema.chars().any(char::is_control) || table.chars().any(char::is_control) {
        return Err("invalid DuckLake table".into());
    }
    Ok(format!("{}.{}", quote_identifier(schema), quote_identifier(table)))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum DuckLakeCatalog {
    Postgres {
        host: String, port: u16, database: String, user: String, password: Option<String>,
        #[serde(rename = "metadataSchema", default, skip_serializing_if = "Option::is_none")]
        metadata_schema: Option<String>,
    },
    Sqlite { path: String },
    Duckdb { path: String },
}

fn postgres_ducklake_attach(alias: &str, secret_name: &str, metadata_schema: Option<&str>) -> Result<String, String> {
    let metadata_schema = metadata_schema.map(str::trim).filter(|value| !value.is_empty());
    if metadata_schema.is_some_and(|value| value.len() > 128 || value.chars().any(char::is_control)) {
        return Err("invalid DuckLake metadata schema".into());
    }
    let schema = metadata_schema.map_or(String::new(), |value| format!(", METADATA_SCHEMA '{}'", value.replace('\'', "''")));
    Ok(format!("ATTACH 'ducklake:postgres:' AS {} (META_SECRET {secret_name}{schema}, READ_ONLY, CREATE_IF_NOT_EXISTS false)", quote_identifier(alias)))
}

fn attach_ducklake(remote: &Connection, catalog: &DuckLakeCatalog, alias: &str) -> Result<(), String> {
    let quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
    let attach = match catalog {
        DuckLakeCatalog::Postgres { host, port, database, user, password, metadata_schema } => {
            if [host, database, user].iter().any(|value| value.is_empty() || value.len() > 256 || value.chars().any(char::is_control)) {
                return Err("invalid PostgreSQL DuckLake catalog".into());
            }
            let secret_name = format!("omni_pg_{alias}");
            let attach = postgres_ducklake_attach(alias, &secret_name, metadata_schema.as_deref())?;
            remote.execute_batch("INSTALL postgres; LOAD postgres;")
                .map_err(|error| format!("failed to load PostgreSQL support: {error}"))?;
            let secret = format!("CREATE SECRET {secret_name} (TYPE postgres, HOST {}, PORT {}, DATABASE {}, USER {}{})",
                quote(host), port, quote(database), quote(user), password.as_ref().map_or(String::new(), |value| format!(", PASSWORD {}", quote(value))));
            remote.execute_batch(&secret).map_err(|_| "failed to configure PostgreSQL DuckLake credentials".to_string())?;
            attach
        }
        DuckLakeCatalog::Sqlite { path } | DuckLakeCatalog::Duckdb { path } => {
            if path.is_empty() || path.len() > 2048 || path.chars().any(char::is_control) { return Err("invalid DuckLake catalog path".into()); }
            if matches!(catalog, DuckLakeCatalog::Sqlite { .. }) {
                remote.execute_batch("INSTALL sqlite; LOAD sqlite;")
                    .map_err(|error| format!("failed to load SQLite support: {error}"))?;
            }
            let location = if matches!(catalog, DuckLakeCatalog::Sqlite { .. }) { format!("ducklake:sqlite:{path}") } else if path.starts_with("s3://") || path.starts_with("https://") { path.clone() } else { format!("ducklake:{path}") };
            let kind = if matches!(catalog, DuckLakeCatalog::Duckdb { .. }) && (path.starts_with("s3://") || path.starts_with("https://")) { "TYPE ducklake, " } else { "" };
            format!("ATTACH {} AS {} ({kind}READ_ONLY, CREATE_IF_NOT_EXISTS false)", quote(&location), quote_identifier(alias))
        }
    };
    remote.execute_batch(&attach).map_err(|error| format!("failed to attach DuckLake catalog: {error}"))
}

#[derive(Debug, Serialize)]
pub struct DuckLakeTable { pub schema: String, pub name: String, pub uri: String }

pub fn list_ducklake_tables(request: S3ListRequest) -> Result<Vec<DuckLakeTable>, String> {
    if request.prefix.len() > 512 || request.prefix.chars().any(char::is_control) {
        return Err("invalid DuckLake prefix".into());
    }
    let catalog = request.catalog.as_ref().ok_or("DuckLake catalog is required")?;
    let remote = open_s3_reader(&request.uri, S3Format::Ducklake, &request.region, request.endpoint.as_deref(), request.access_key_id.as_deref(), request.secret_access_key.as_deref())?;
    attach_ducklake(&remote, catalog, "omni_lake")?;
    let mut statement = remote.prepare("SELECT table_schema, table_name FROM information_schema.tables WHERE table_catalog = 'omni_lake' AND table_type = 'BASE TABLE' ORDER BY table_schema, table_name LIMIT 500")
        .map_err(|error| format!("failed to inspect DuckLake catalog: {error}"))?;
    let tables = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|error| format!("failed to list DuckLake tables: {error}"))?
        .collect::<Result<Vec<_>, _>>().map_err(|error| format!("failed to read DuckLake tables: {error}"))?;
    let root = request.uri.trim_end_matches('/');
    let relative = request.prefix.trim_matches('/');
    let prefix = if relative.is_empty() { format!("{root}/") } else { format!("{root}/{relative}/") };
    let mut found = Vec::new();
    for (schema, name) in tables {
        let sql = format!("SELECT data_file FROM ducklake_list_files('omni_lake', '{}', schema => '{}') WHERE starts_with(data_file, ?) LIMIT 1", name.replace('\'', "''"), schema.replace('\'', "''"));
        let mut files = remote.prepare(&sql).map_err(|error| format!("failed to inspect DuckLake files: {error}"))?;
        let paths = files.query_map([&prefix], |row| row.get::<_, String>(0))
            .map_err(|error| format!("failed to list DuckLake files: {error}"))?;
        for path in paths {
            let path = path.map_err(|error| format!("failed to read DuckLake file: {error}"))?;
            let uri = path.rsplit_once('/').map_or(path.clone(), |(parent, _)| parent.to_string());
            found.push(DuckLakeTable { schema: schema.clone(), name: name.clone(), uri });
        }
    }
    Ok(found)
}

fn open_s3_reader(uri: &str, format: S3Format, region: &str, endpoint: Option<&str>, access_key_id: Option<&str>, secret_access_key: Option<&str>) -> Result<Connection, String> {
    let uri = uri.trim();
    validate_s3_uri(uri)?;
    if region.len() > 128 || !region.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("invalid S3 region".to_string());
    }
    if let Some(endpoint) = endpoint
        && (endpoint.len() > 255 || endpoint.chars().any(|c| c.is_control() || c == '\'' || c == ';')) {
            return Err("invalid S3 endpoint".to_string());
        }
    let remote = Connection::open_in_memory()
        .map_err(|error| format!("failed to open S3 reader: {error}"))?;
    remote.execute_batch(&format!("SET memory_limit = '{DEFAULT_MEMORY_LIMIT}'; SET threads = {DEFAULT_THREADS};"))
        .map_err(|error| format!("failed to limit S3 reader resources: {error}"))?;
    remote.execute_batch("SET allow_unsigned_extensions = false; INSTALL httpfs; LOAD httpfs; INSTALL aws; LOAD aws;")
        .map_err(|error| format!("failed to load S3 support: {error}"))?;
    // DuckDB cannot interrupt a request to an endpoint that does not answer:
    // a shorter wait frees the engine sooner after a cancel.
    remote.execute_batch("SET http_timeout = 15; SET http_retries = 2;")
        .map_err(|error| format!("failed to configure S3 requests: {error}"))?;
    if matches!(format, S3Format::Delta | S3Format::Iceberg | S3Format::Ducklake) {
        let extension = match format { S3Format::Delta => "delta", S3Format::Iceberg => "iceberg", _ => "ducklake" };
        remote.execute_batch(&format!("INSTALL {extension}; LOAD {extension};"))
            .map_err(|error| format!("failed to load {extension} support: {error}"))?;
    }
    if access_key_id.is_some() != secret_access_key.is_some() {
        return Err("S3 access key and secret key must be provided together".to_string());
    }
    let mut secret = if let (Some(key), Some(value)) = (access_key_id, secret_access_key) {
        if key.is_empty() || value.is_empty() || key.len() > 1024 || value.len() > 1024
            || key.chars().any(char::is_control) || value.chars().any(char::is_control) {
            return Err("invalid S3 credentials".to_string());
        }
        format!("CREATE SECRET (TYPE s3, PROVIDER config, KEY_ID '{}', SECRET '{}'", key.replace('\'', "''"), value.replace('\'', "''"))
    } else {
        String::from("CREATE SECRET (TYPE s3, PROVIDER credential_chain")
    };
    if !region.is_empty() { secret.push_str(&format!(", REGION '{region}'")); }
    if let Some(endpoint) = endpoint.filter(|value| !value.is_empty()) {
        let (endpoint, ssl) = if let Some(value) = endpoint.strip_prefix("http://") {
            (value, false)
        } else if let Some(value) = endpoint.strip_prefix("https://") {
            (value, true)
        } else { (endpoint, true) };
        secret.push_str(&format!(", ENDPOINT '{endpoint}', USE_SSL {}, URL_STYLE 'path'", if ssl { "true" } else { "false" }));
    }
    secret.push_str(");");
    remote.execute_batch(&secret)
        .map_err(|_| "failed to configure S3 credentials".to_string())?;
    Ok(remote)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3ListRequest {
    pub uri: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub prefix: String,
    pub catalog: Option<DuckLakeCatalog>,
}

/// Objects scanned per listing; bounds memory for very large buckets.
const MAX_S3_LISTED_OBJECTS: usize = 1_000_000;
/// Catalog entries returned to the UI after compaction.
const MAX_S3_CATALOG_ENTRIES: usize = 20_000;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct S3Listing {
    pub objects: Vec<String>,
    /// True when objects or catalog entries were dropped because a bound was reached.
    pub truncated: bool,
}

pub fn list_s3_objects(request: S3ListRequest) -> Result<S3Listing, String> {
    if request.prefix.len() > 512 || request.prefix.contains("..") || request.prefix.chars().any(char::is_control)
        || request.prefix.chars().any(|c| matches!(c, '*' | '?' | '[' | ']' | '\'')) {
        return Err("invalid S3 prefix".to_string());
    }
    let root = request.uri.trim().trim_end_matches('/');
    let remote = open_s3_reader(root, S3Format::Parquet, &request.region, request.endpoint.as_deref(), request.access_key_id.as_deref(), request.secret_access_key.as_deref())?;
    let prefix = request.prefix.trim_start_matches('/');
    glob_catalog_listing(&remote, &format!("{root}/{prefix}**"), MAX_S3_LISTED_OBJECTS, MAX_S3_CATALOG_ENTRIES)
}

/// Globs `pattern` with at most `max_objects` scanned and compacts the result for table discovery.
fn glob_catalog_listing(remote: &Connection, pattern: &str, max_objects: usize, max_entries: usize) -> Result<S3Listing, String> {
    let mut statement = remote.prepare(&format!("SELECT file FROM glob(?) LIMIT {}", max_objects + 1))
        .map_err(|error| format!("failed to prepare S3 listing: {error}"))?;
    let rows = statement.query_map([pattern], |row| row.get::<_, String>(0))
        .map_err(|error| format!("failed to list S3 objects: {error}"))?;
    let mut files = rows.collect::<Result<Vec<_>, _>>().map_err(|error| format!("failed to read S3 listing: {error}"))?;
    let scan_truncated = files.len() > max_objects;
    files.truncate(max_objects);
    let mut listing = compact_s3_listing(files, max_entries);
    listing.truncated |= scan_truncated;
    Ok(listing)
}

/// Reduces a raw object listing to what table discovery needs, so a bucket of any size
/// yields every Delta/Iceberg table: one `_delta_log/*.json` per Delta root, one
/// `*.metadata.json` per Iceberg root (current, else the latest), one DuckLake data file
/// per directory, and CSV/Parquet files outside table roots. Table markers are kept
/// ahead of loose files when `max_entries` is reached.
fn compact_s3_listing(files: Vec<String>, max_entries: usize) -> S3Listing {
    use std::collections::{BTreeMap, BTreeSet};
    let mut delta: BTreeMap<String, String> = BTreeMap::new();
    let mut iceberg: BTreeMap<String, String> = BTreeMap::new();
    for file in &files {
        if let Some((root, rest)) = file.split_once("/_delta_log/") {
            if !rest.contains('/') && rest.to_ascii_lowercase().ends_with(".json") {
                delta.entry(root.to_string()).and_modify(|kept| if file < kept { *kept = file.clone() }).or_insert_with(|| file.clone());
            }
        } else if let Some((root, rest)) = file.rsplit_once("/metadata/")
            && !rest.contains('/') && rest.to_ascii_lowercase().ends_with(".metadata.json") {
                let current = |uri: &str| uri.contains("current.metadata.json");
                iceberg.entry(root.to_string())
                    .and_modify(|kept| if current(file) || (!current(kept) && file > kept) { *kept = file.clone() })
                    .or_insert_with(|| file.clone());
            }
    }
    let roots: BTreeSet<&str> = delta.keys().chain(iceberg.keys()).map(String::as_str).collect();
    // Checks each ancestor directory, so cost grows with path depth rather than table count.
    let under_table = |file: &str| file.match_indices('/').any(|(index, _)| roots.contains(&file[..index]));
    let mut ducklake_dirs = BTreeSet::new();
    let mut loose = BTreeSet::new();
    for file in &files {
        let lower = file.to_ascii_lowercase();
        if file.contains("/_delta_log/") || lower.contains(".ducklake.files/") || under_table(file) { continue; }
        let (dir, name) = file.rsplit_once('/').unwrap_or(("", file.as_str()));
        if name.to_ascii_lowercase().starts_with("ducklake-") && lower.ends_with(".parquet") {
            if ducklake_dirs.insert(dir.to_string()) { loose.insert(file.clone()); }
        } else if lower.ends_with(".parquet") || lower.ends_with(".csv") {
            loose.insert(file.clone());
        }
    }
    let mut markers: Vec<String> = delta.into_values().chain(iceberg.into_values()).collect();
    markers.sort();
    let total = markers.len() + loose.len();
    let objects: Vec<String> = markers.into_iter().chain(loose).take(max_entries).collect();
    S3Listing { truncated: total > objects.len(), objects }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub operation_id: String,
    pub workspace_id: String,
    pub sql: String,
    pub path: PathBuf,
    pub format: ExportFormat,
    pub delimiter: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CsvPreviewRequest {
    pub path: PathBuf,
    pub delimiter: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CsvPreview {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub rows_more_available: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub path: PathBuf,
    pub provenance_path: PathBuf,
    pub rows: usize,
    pub bytes: u64,
}

struct EngineInner {
    connection: Connection,
    datasets: HashMap<String, DatasetRef>,
    result_handles: HashMap<String, (ResultHandleRef, String)>,
}

struct TempDirectory(PathBuf);

/// One running operation: what Cancel has to stop. Each has its own, so
/// operations run side by side and cancelling one leaves the others alone.
pub(crate) struct Operation {
    cancel_requested: AtomicBool,
    /// The DuckDB connections it is using now.
    interrupts: Mutex<Vec<Arc<InterruptHandle>>>,
}

impl Operation {
    fn new() -> Self {
        Self { cancel_requested: AtomicBool::new(false), interrupts: Mutex::new(Vec::new()) }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel_requested.load(Ordering::Acquire)
    }

    /// Lets Cancel interrupt `connection` until the guard drops.
    pub(crate) fn interruptible(&self, connection: &Connection) -> InterruptGuard<'_> {
        let handle = connection.interrupt_handle();
        self.handles().push(handle.clone());
        InterruptGuard { operation: self, handle }
    }

    fn interrupt(&self) {
        // Held while interrupting: a connection whose guard dropped is never
        // interrupted afterwards, when another operation may be using it.
        for handle in self.handles().iter() { handle.interrupt(); }
    }

    fn handles(&self) -> std::sync::MutexGuard<'_, Vec<Arc<InterruptHandle>>> {
        self.interrupts.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(crate) struct InterruptGuard<'a> {
    operation: &'a Operation,
    handle: Arc<InterruptHandle>,
}

impl Drop for InterruptGuard<'_> {
    fn drop(&mut self) {
        self.operation.handles().retain(|handle| !Arc::ptr_eq(handle, &self.handle));
    }
}

/// Where a query of the local datasets runs.
struct LocalReader<'a> {
    // Declared first: the interrupt is disarmed before the connection is released.
    _interrupt: InterruptGuard<'a>,
    connection: LocalConnection<'a>,
}

enum LocalConnection<'a> {
    /// Its own connection to the same database.
    Own(Connection),
    /// The engine's connection, the only one that sees its TEMP tables.
    Shared(std::sync::MutexGuard<'a, EngineInner>),
}

impl std::ops::Deref for LocalReader<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        match &self.connection {
            LocalConnection::Own(connection) => connection,
            LocalConnection::Shared(inner) => &inner.connection,
        }
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("failed to clean analytical temporary directory: {error}");
            }
    }
}

/// Why the memory limit cannot change now.
pub const MEMORY_LIMIT_BUSY: &str = "Wait for the running local queries to finish before changing the memory limit";

/// Process-local analytical engine. Queries run side by side, each on its own
/// DuckDB connection; what needs the engine's connection (imports, TEMP
/// tables) takes turns on its mutex.
pub struct DataEngine {
    inner: Mutex<EngineInner>,
    path: Option<PathBuf>,
    memory_limit_mb: AtomicU32,
    operations: Mutex<HashMap<String, Arc<Operation>>>,
    /// Read by every operation; written to reopen the database.
    reopening: RwLock<()>,
    sources: OnceLock<Arc<dyn Sources>>,
    linked_cache: linked::LinkedCache,
    // Declared last so the DuckDB connection is dropped before spill cleanup.
    _temp_directory: TempDirectory,
}

fn persist_dataset(connection: &Connection, dataset: &DatasetRef) -> Result<(), String> {
    let metadata = serde_json::to_string(dataset)
        .map_err(|error| format!("failed to serialize DuckDB dataset: {error}"))?;
    connection.execute("INSERT OR REPLACE INTO omni_local_dataset_registry (id, metadata) VALUES (?, ?)",
        duckdb::params![dataset.id, metadata])
        .map_err(|error| format!("failed to save DuckDB dataset: {error}"))?;
    Ok(())
}

impl DataEngine {
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, String> {
        Self::open_at(None)
    }

    pub fn open_persistent(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            private_data_directory(parent)?;
        }
        if std::fs::symlink_metadata(path).is_ok() { validate_owned_path(path, false)?; }
        let wal = path.with_extension("duckdb.wal");
        if std::fs::symlink_metadata(&wal).is_ok() { validate_owned_path(&wal, false)?; }
        let engine = Self::open_at(Some(path))?;
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|error| error.to_string())?;
        }
        Ok(engine)
    }

    pub fn open_migrating(path: &Path, legacy: &Path) -> Result<Self, String> {
        private_data_directory(path.parent().ok_or("missing data directory")?)?;
        if std::fs::symlink_metadata(path).is_err() && std::fs::symlink_metadata(legacy).is_ok() && path != legacy {
            #[cfg(unix)] {
                use std::os::unix::fs::MetadataExt;
                let metadata = std::fs::symlink_metadata(legacy.parent().ok_or("missing legacy directory")?).map_err(|error| error.to_string())?;
                if metadata.uid() != process_uid() {
                    tracing::warn!("legacy analytical data belongs to another user; left unchanged");
                    return Self::open_persistent(path);
                }
            }
            private_data_directory(legacy.parent().ok_or("missing legacy directory")?)?;
            validate_owned_path(legacy, false)?;
            let wal = legacy.with_extension("duckdb.wal");
            if std::fs::symlink_metadata(&wal).is_ok() { validate_owned_path(&wal, false)?; }
            // Hold DuckDB's process lock and recover/checkpoint any WAL before copying.
            let source = Connection::open(legacy).map_err(|error| format!("close the previous application before analytical migration: {error}"))?;
            source.execute_batch("CHECKPOINT").map_err(|error| format!("failed to checkpoint legacy analytical data: {error}"))?;
            let temporary = path.with_extension(format!("migration-{}", random_id()?));
            let migrate = (|| {
                // DuckDB holds an exclusive file handle on Windows. Copy through
                // its own connection instead of reopening the legacy file.
                let destination = Connection::open(&temporary)
                    .map_err(|error| format!("failed to create migration database: {error}"))?;
                drop(destination);
                let database: String = source.query_row("SELECT current_database()", [], |row| row.get(0))
                    .map_err(|error| format!("failed to identify legacy database: {error}"))?;
                let temporary_sql = temporary.to_str().ok_or("migration path is not UTF-8")?.replace("'", "''");
                source.execute_batch(&format!(
                    "ATTACH '{temporary_sql}' AS omni_migration; COPY FROM DATABASE {} TO omni_migration; DETACH omni_migration",
                    quote_identifier(&database),
                )).map_err(|error| format!("failed to migrate legacy analytical data: {error}"))?;
                // Publishing a hard link fails if another startup already created the destination.
                std::fs::hard_link(&temporary, path).map_err(|error| error.to_string())?;
                std::fs::remove_file(&temporary).map_err(|error| error.to_string())
            })();
            drop(source);
            if migrate.is_err() { let _ = std::fs::remove_file(&temporary); }
            migrate?;
        }
        Self::open_persistent(path)
    }

    fn open_at(path: Option<&Path>) -> Result<Self, String> {
        let temp_directory = TempDirectory(create_temp_directory()?);
        let connection = open_engine_connection(path, &temp_directory.0, DEFAULT_MEMORY_LIMIT_MB)?;
        connection.execute_batch("CREATE TABLE IF NOT EXISTS omni_local_dataset_registry (id VARCHAR PRIMARY KEY, metadata VARCHAR NOT NULL)")
            .map_err(|error| format!("failed to initialize DuckDB dataset registry: {error}"))?;
        let datasets = {
            let mut statement = connection.prepare("SELECT metadata FROM omni_local_dataset_registry")
                .map_err(|error| format!("failed to read DuckDB dataset registry: {error}"))?;
            statement.query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| format!("failed to list DuckDB datasets: {error}"))?
                .map(|row| row.map_err(|error| error.to_string()).and_then(|json| serde_json::from_str::<DatasetRef>(&json).map_err(|error| error.to_string())))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter().map(|dataset| (dataset.id.clone(), dataset)).collect()
        };
        Ok(Self {
            inner: Mutex::new(EngineInner {
                connection,
                datasets,
                result_handles: HashMap::new(),
            }),
            path: path.map(Path::to_path_buf),
            memory_limit_mb: AtomicU32::new(DEFAULT_MEMORY_LIMIT_MB),
            operations: Mutex::new(HashMap::new()),
            reopening: RwLock::new(()),
            sources: OnceLock::new(),
            linked_cache: Mutex::new(HashMap::new()),
            _temp_directory: temp_directory,
        })
    }

    pub fn smoke_query(&self) -> Result<i64, String> {
        let inner = self.lock()?;
        inner
            .connection
            .query_row("SELECT 1", [], |row| row.get(0))
            .map_err(|error| format!("DuckDB smoke query failed: {error}"))
    }

    /// The app's connections, where source rows come from. Set once at startup.
    pub fn set_sources(&self, sources: Arc<dyn Sources>) {
        let _ = self.sources.set(sources);
    }

    fn sources(&self) -> Result<Arc<dyn Sources>, String> {
        self.sources.get().cloned().ok_or_else(|| "source connections are unavailable".to_string())
    }

    /// Runs `sql` on a source connection; Cancel reaches it while `read` runs.
    fn with_source_stream<T>(
        &self,
        operation_id: &str,
        connection_id: &str,
        sql: &str,
        read_only: bool,
        read: impl FnOnce(SourceStream) -> Result<T, String>,
    ) -> Result<T, String> {
        read(self.sources()?.stream(operation_id, connection_id, sql, read_only)?)
    }

    /// Imports a result the app already holds, straight from its Arrow batches.
    pub fn import_result(&self, request: ImportResultRequest) -> Result<DatasetRef, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| {
            validate_workspace_id(&request.workspace_id)?;
            validate_dataset_name(&request.name)?;
            validate_selection(&request.selection)?;
            let (schema, batches) = type_document_text(request.schema, request.batches)?;
            self.import_batches(op, ImportBatches {
                workspace_id: request.workspace_id,
                name: request.name,
                schema,
                batches: Box::new(batches.into_iter().map(Ok)),
                selection: request.selection,
                truncated: request.rows_more_available,
                source_connection_id: request.source_connection_id,
                source_sql: request.source_sql,
                source_uri: None,
                source_started_at_ms: None,
                what: "result",
            })
        })
    }

    /// Registers a linked source table: its columns only, read from an empty
    /// result. A placeholder table keeps rename/drop/clear uniform; queries in
    /// the local DuckDB tab refuse it (see `ensure_workspace_relations`).
    pub fn link_source(&self, request: SourceLinkRequest) -> Result<DatasetRef, String> {
        self.run_operation(request.operation_id.clone(), |op| {
            validate_dataset_name(&request.name)?;
            let source_sql = request.sql.trim().trim_end_matches(';').trim_end();
            if request.connection_id.is_empty() || source_sql.is_empty() {
                return Err("source connection and SQL are required".to_string());
            }
            if request.dialect.is_empty() || request.dialect.len() > 32 || !request.dialect.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                return Err("invalid source dialect".to_string());
            }
            let probe = format!("SELECT * FROM ({source_sql}) omni_src WHERE 1 = 0");
            let schema = self.with_source_stream(&request.operation_id, &request.connection_id, &probe, false, |stream| Ok(stream.schema))
                .map_err(|error| format!("failed to read linked table columns: {error}"))?;
            if schema.fields().is_empty() {
                return Err("linked table returned no columns".to_string());
            }
            let columns = normalize_arrow_columns(schema.fields())?;
            let mut inner = self.lock_for(op)?;
            ensure_dataset_capacity(&inner)?;
            let relation_name = available_relation_name(&inner, &request.name, None);
            inner.connection.execute_batch(&format!(
                "CREATE TEMP TABLE {} ({})",
                quote_identifier(&relation_name),
                columns.iter().map(|column| format!("{} {}", quote_identifier(&column.name), column.data_type)).collect::<Vec<_>>().join(", ")
            )).map_err(|error| format!("failed to register linked table: {error}"))?;
            let now = now_ms()?;
            let dataset = DatasetRef {
                id: random_id()?,
                workspace_id: "federated".to_string(),
                name: request.name,
                relation_name,
                columns,
                row_count: 0,
                approximate_bytes: 0,
                created_at_ms: now,
                coverage: DatasetCoverage::Complete,
                selection: ImportSelection::Full,
                retained_target: None,
                scanned_rows: 0,
                source_total: None,
                source_connection_id: Some(request.connection_id),
                source_sql: Some(source_sql.to_string()),
                source_uri: None,
                source_started_at_ms: Some(now),
                source_finished_at_ms: Some(now),
                linked: true,
                source_dialect: Some(request.dialect),
                source_options: None,
            };
            inner.datasets.insert(dataset.id.clone(), dataset.clone());
            Ok(dataset)
        })
    }

    /// Runs `sql` on a source connection and streams its rows into a dataset,
    /// without holding the whole result anywhere.
    pub fn import_source(&self, request: SourceImportRequest) -> Result<DatasetRef, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id.clone(), |op| {
            validate_workspace_id(&request.workspace_id)?;
            validate_dataset_name(&request.name)?;
            if request.connection_id.is_empty() || request.sql.trim().is_empty() {
                return Err("source connection and SQL are required".to_string());
            }
            validate_selection(&request.selection)?;
            let started_at_ms = now_ms()?;
            self.with_source_stream(&operation_id, &request.connection_id, &request.sql, request.read_only, |stream| {
                self.import_batches(op, ImportBatches {
                    workspace_id: request.workspace_id,
                    name: request.name,
                    schema: stream.schema,
                    batches: stream.batches,
                    selection: request.selection,
                    truncated: false,
                    source_connection_id: Some(request.connection_id.clone()),
                    source_sql: Some(request.sql.clone()),
                    source_uri: None,
                    source_started_at_ms: Some(started_at_ms),
                    what: "source",
                })
            })
        })
    }

    /// Creates a dataset from Arrow batches (a result, a source stream or a
    /// file), keeping all rows, the first N or a repeatable reservoir sample.
    fn import_batches(&self, op: &Operation, mut import: ImportBatches) -> Result<DatasetRef, String> {
        let what = import.what;
        if import.schema.fields().is_empty() || import.schema.fields().len() > 1024 {
            return Err(format!("analytical {what} must contain between 1 and 1024 columns"));
        }
        let columns = normalize_arrow_columns(import.schema.fields())?;
        let id = random_id()?;
        let mut inner = self.lock_for(op)?;
        let _interrupt = op.interruptible(&inner.connection);
        ensure_dataset_capacity(&inner)?;
        let relation_name = available_relation_name(&inner, &import.name, None);
        let create_sql = format!(
            "CREATE {}TABLE {} ({})",
            if import.workspace_id == "federated" { "TEMP " } else { "" },
            quote_identifier(&relation_name),
            columns.iter().map(|column| format!("{} {}", quote_identifier(&column.name), column.data_type)).collect::<Vec<_>>().join(", ")
        );
        let transaction = inner.connection.transaction()
            .map_err(|error| format!("failed to start analytical {what} import: {error}"))?;
        transaction.execute_batch(&create_sql)
            .map_err(|error| format!("failed to create {what} dataset: {error}"))?;
        let mut row_count = 0_usize;
        let mut approximate_bytes = 0_usize;
        let mut scanned_rows = 0_usize;
        {
            let mut appender = transaction.appender(&relation_name)
                .map_err(|error| format!("failed to open {what} dataset appender: {error}"))?;
            let mut reservoir = Vec::new();
            let mut random_state = match &import.selection {
                ImportSelection::Reservoir { seed, .. } => (*seed).max(1),
                _ => 1,
            };
            'batches: for batch_result in import.batches.by_ref() {
                let batch = conform_batch(batch_result?)?;
                if op.cancelled() {
                    return Err(format!("analytical {what} import cancelled"));
                }
                if batch.num_columns() != columns.len() {
                    return Err(format!("analytical {what} schema changed during ingestion"));
                }
                scanned_rows = scanned_rows.saturating_add(batch.num_rows());
                match &import.selection {
                    ImportSelection::Full => {
                        approximate_bytes = approximate_bytes.saturating_add(batch.get_array_memory_size());
                        row_count += batch.num_rows();
                        appender.append_record_batch(batch)
                            .map_err(|error| format!("failed to append analytical {what} batch: {error}"))?;
                    }
                    ImportSelection::FirstN { rows: limit } => {
                        let remaining = limit.saturating_sub(row_count);
                        if remaining == 0 { break 'batches; }
                        let retained = batch.slice(0, remaining.min(batch.num_rows()));
                        // Only the rows taken count as read: the rest of the batch is never looked at.
                        scanned_rows -= batch.num_rows() - retained.num_rows();
                        approximate_bytes = approximate_bytes.saturating_add(retained.get_array_memory_size());
                        row_count += retained.num_rows();
                        appender.append_record_batch(retained)
                            .map_err(|error| format!("failed to append analytical {what} sample: {error}"))?;
                        if row_count == *limit { break 'batches; }
                    }
                    ImportSelection::Reservoir { rows: limit, .. } => {
                        for index in 0..batch.num_rows() {
                            let seen = scanned_rows - batch.num_rows() + index + 1;
                            let selected = if reservoir.len() < *limit {
                                reservoir.len()
                            } else {
                                random_state ^= random_state << 13;
                                random_state ^= random_state >> 7;
                                random_state ^= random_state << 17;
                                (random_state % seen as u64) as usize
                            };
                            if selected < *limit {
                                // Bound the copy and replacement peak before allocating the selected row.
                                sample_bytes(approximate_bytes, 0, arrow_row_copy_bound(&batch, index), MAX_SAMPLE_BYTES)?;
                                let one = compact_arrow_row(&batch, index)?;
                                let removed = reservoir.get(selected).map_or(0, |row: &RecordBatch| row.get_array_memory_size());
                                approximate_bytes = sample_bytes(approximate_bytes, removed, one.get_array_memory_size(), MAX_SAMPLE_BYTES)?;
                                if selected == reservoir.len() { reservoir.push(one); }
                                else { reservoir[selected] = one; }
                            }
                        }
                    }
                }
                if approximate_bytes > MAX_DATASET_BYTES {
                    return Err(format!("analytical {what} exceeds the {MAX_DATASET_BYTES} byte dataset budget"));
                }
            }
            if matches!(&import.selection, ImportSelection::Reservoir { .. }) {
                for row in reservoir {
                    appender.append_record_batch(row)
                        .map_err(|error| format!("failed to append analytical {what} reservoir: {error}"))?;
                    row_count += 1;
                }
            }
            appender.flush().map_err(|error| format!("{what} dataset flush failed: {error}"))?;
        }
        let sampled = !matches!(import.selection, ImportSelection::Full);
        let dataset = DatasetRef {
            id: id.clone(),
            workspace_id: import.workspace_id,
            name: import.name,
            relation_name,
            columns,
            row_count,
            approximate_bytes,
            created_at_ms: now_ms()?,
            coverage: if sampled { DatasetCoverage::Sampled } else if import.truncated { DatasetCoverage::Truncated } else { DatasetCoverage::Complete },
            selection: import.selection.clone(),
            retained_target: selection_target(&import.selection),
            scanned_rows,
            source_total: (!import.truncated && !matches!(import.selection, ImportSelection::FirstN { .. })).then_some(scanned_rows),
            source_connection_id: import.source_connection_id,
            source_sql: import.source_sql,
            source_uri: import.source_uri,
            source_started_at_ms: import.source_started_at_ms,
            source_finished_at_ms: match import.source_started_at_ms { Some(_) => Some(now_ms()?), None => None },
            linked: false,
            source_dialect: None,
            source_options: None,
        };
        if dataset.workspace_id != "federated" { persist_dataset(&transaction, &dataset)?; }
        transaction.commit().map_err(|error| format!("{what} dataset commit failed: {error}"))?;
        inner.datasets.insert(id, dataset.clone());
        Ok(dataset)
    }

    /// Whether any workspace has datasets.
    pub fn has_datasets(&self) -> Result<bool, String> {
        Ok(!self.lock()?.datasets.is_empty())
    }

    pub fn list_datasets(&self, workspace_id: &str) -> Result<Vec<DatasetRef>, String> {
        validate_workspace_id(workspace_id)?;
        let inner = self.lock()?;
        let mut datasets = inner
            .datasets
            .values()
            .filter(|dataset| dataset.workspace_id == workspace_id)
            .cloned()
            .collect::<Vec<_>>();
        datasets.sort_by_key(|dataset| dataset.created_at_ms);
        Ok(datasets)
    }

    pub fn rename_dataset(&self, workspace_id: &str, dataset_id: &str, name: &str) -> Result<DatasetRef, String> {
        validate_workspace_id(workspace_id)?;
        let name = name.trim();
        if name.is_empty() { return Err("dataset name cannot be empty".to_string()); }
        if name.chars().count() > 128 { return Err("dataset name cannot exceed 128 characters".to_string()); }
        let mut inner = self.lock()?;
        let dataset = inner.datasets.get(dataset_id)
            .ok_or_else(|| "analytical dataset was not found".to_string())?;
        if dataset.workspace_id != workspace_id { return Err("dataset does not belong to this workspace".to_string()); }
        let old_relation_name = dataset.relation_name.clone();
        let relation_name = available_relation_name(&inner, name, Some(dataset_id));
        let mut updated = dataset.clone();
        updated.name = name.to_string();
        updated.relation_name = relation_name.clone();
        let transaction = inner.connection.transaction()
            .map_err(|error| format!("failed to start dataset rename: {error}"))?;
        if relation_name != old_relation_name {
            transaction.execute_batch(&format!(
                "ALTER TABLE {} RENAME TO {}", quote_identifier(&old_relation_name), quote_identifier(&relation_name)
            )).map_err(|error| format!("failed to rename analytical dataset: {error}"))?;
        }
        if workspace_id != "federated" { persist_dataset(&transaction, &updated)?; }
        transaction.commit().map_err(|error| format!("failed to commit dataset rename: {error}"))?;
        inner.datasets.insert(dataset_id.to_string(), updated.clone());
        Ok(updated)
    }

    /// Records how a dataset's file was read.
    pub fn set_source_options(&self, dataset_id: &str, options: FileSourceOptions) -> Result<DatasetRef, String> {
        let mut inner = self.lock()?;
        let mut dataset = inner.datasets.get(dataset_id).cloned().ok_or_else(|| "analytical dataset was not found".to_string())?;
        dataset.source_options = Some(options);
        persist_dataset(&inner.connection, &dataset)?;
        inner.datasets.insert(dataset_id.to_string(), dataset.clone());
        Ok(dataset)
    }

    /// Puts the rows of `fresh_id` in the place of `dataset_id`, which keeps its
    /// id, name and table, so the queries over it go on working.
    pub fn replace_dataset(&self, workspace_id: &str, dataset_id: &str, fresh_id: &str) -> Result<DatasetRef, String> {
        validate_workspace_id(workspace_id)?;
        let mut inner = self.lock()?;
        let find = |id: &str| inner.datasets.get(id).filter(|d| d.workspace_id == workspace_id).cloned().ok_or_else(|| "analytical dataset was not found".to_string());
        let (old, fresh) = (find(dataset_id)?, find(fresh_id)?);
        let updated = DatasetRef { id: old.id.clone(), name: old.name.clone(), relation_name: old.relation_name.clone(), ..fresh.clone() };
        let transaction = inner.connection.transaction()
            .map_err(|error| format!("failed to start dataset refresh: {error}"))?;
        transaction.execute_batch(&format!(
            "DROP TABLE {old}; ALTER TABLE {fresh} RENAME TO {old};", old = quote_identifier(&old.relation_name), fresh = quote_identifier(&fresh.relation_name)
        )).map_err(|error| format!("failed to refresh analytical dataset: {error}"))?;
        transaction.execute("DELETE FROM omni_local_dataset_registry WHERE id = ?", [fresh_id])
            .map_err(|error| format!("failed to update DuckDB dataset registry: {error}"))?;
        persist_dataset(&transaction, &updated)?;
        transaction.commit().map_err(|error| format!("failed to commit dataset refresh: {error}"))?;
        inner.datasets.remove(fresh_id);
        inner.datasets.insert(updated.id.clone(), updated.clone());
        Ok(updated)
    }

    pub fn drop_dataset(&self, workspace_id: &str, dataset_id: &str) -> Result<bool, String> {
        validate_workspace_id(workspace_id)?;
        let mut inner = self.lock()?;
        let Some(dataset) = inner.datasets.get(dataset_id) else {
            return Ok(false);
        };
        if dataset.workspace_id != workspace_id {
            return Err("dataset does not belong to this workspace".to_string());
        }
        let relation_name = dataset.relation_name.clone();
        let transaction = inner.connection.transaction()
            .map_err(|error| format!("failed to start dataset deletion: {error}"))?;
        transaction.execute_batch(&format!("DROP TABLE {}", quote_identifier(&relation_name)))
            .map_err(|error| format!("failed to drop analytical dataset: {error}"))?;
        transaction.execute("DELETE FROM omni_local_dataset_registry WHERE id = ?", [dataset_id])
            .map_err(|error| format!("failed to update DuckDB dataset registry: {error}"))?;
        transaction.commit().map_err(|error| format!("failed to commit dataset deletion: {error}"))?;
        inner.datasets.remove(dataset_id);
        Ok(true)
    }

    pub fn clear(&self, workspace_id: &str) -> Result<usize, String> {
        validate_workspace_id(workspace_id)?;
        let mut inner = self.lock()?;
        let datasets = inner.datasets.values()
            .filter(|dataset| dataset.workspace_id == workspace_id)
            .map(|dataset| (dataset.id.clone(), dataset.relation_name.clone()))
            .collect::<Vec<_>>();
        let handles = inner.result_handles.values()
            .filter(|(handle, _)| handle.workspace_id == workspace_id)
            .map(|(_, relation_name)| relation_name.clone())
            .collect::<Vec<_>>();
        let transaction = inner.connection.transaction()
            .map_err(|error| format!("failed to start analytical workspace clear: {error}"))?;
        for (id, relation_name) in &datasets {
            transaction.execute_batch(&format!("DROP TABLE {}", quote_identifier(relation_name)))
                .map_err(|error| format!("failed to clear analytical dataset: {error}"))?;
            transaction.execute("DELETE FROM omni_local_dataset_registry WHERE id = ?", [id])
                .map_err(|error| format!("failed to clear DuckDB dataset registry: {error}"))?;
        }
        for relation_name in &handles {
            transaction.execute_batch(&format!("DROP TABLE {}", quote_identifier(relation_name)))
                .map_err(|error| format!("failed to clear analytical result: {error}"))?;
        }
        transaction.commit().map_err(|error| format!("failed to commit analytical workspace clear: {error}"))?;
        inner.datasets.retain(|_, dataset| dataset.workspace_id != workspace_id);
        inner.result_handles.retain(|_, (handle, _)| handle.workspace_id != workspace_id);
        Ok(datasets.len() + handles.len())
    }

    pub fn query(&self, request: QueryRequest) -> Result<AnalysisQueryResult, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| self.query_inner(op, request))
    }

    pub fn start_query(&self, request: QueryStartRequest) -> Result<ResultHandleRef, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| self.start_query_inner(op, request))
    }

    fn start_query_inner(&self, op: &Operation, request: QueryStartRequest) -> Result<ResultHandleRef, String> {
        validate_workspace_id(&request.workspace_id)?;
        let sql = validate_read_only_sql(&request.sql)?;
        let id = random_id()?;
        let relation_name = format!("result_{}", id.replace('-', ""));
        let mut inner = self.lock_for(op)?;
        let _interrupt = op.interruptible(&inner.connection);
        ensure_workspace_relations(&inner, &request.workspace_id, sql)?;
        if inner.result_handles.len() >= MAX_RESULT_HANDLES {
            return Err(format!("analytical engine reached the {MAX_RESULT_HANDLES} stable result handle limit"));
        }
        let transaction = inner.connection.transaction()
            .map_err(|error| format!("failed to start stable analytical query: {error}"))?;
        transaction.execute_batch(&format!("CREATE TEMP TABLE {} AS {sql}", quote_identifier(&relation_name)))
            .map_err(|error| format!("stable analytical query failed: {error}"))?;
        let row_count: usize = transaction.query_row(
            &format!("SELECT count(*) FROM {}", quote_identifier(&relation_name)), [], |row| row.get::<_, i64>(0)
        ).map_err(|error| format!("failed to count stable analytical result: {error}"))?
            .try_into().map_err(|_| "stable analytical result row count overflowed".to_string())?;
        let columns = relation_query_columns(&transaction, &relation_name)?;
        transaction.commit().map_err(|error| format!("failed to publish stable analytical result: {error}"))?;
        let handle = ResultHandleRef { id: id.clone(), workspace_id: request.workspace_id, columns, row_count, created_at_ms: now_ms()? };
        inner.result_handles.insert(id, (handle.clone(), relation_name));
        Ok(handle)
    }

    pub fn query_page(&self, request: QueryPageRequest) -> Result<AnalysisQueryResult, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| {
            validate_workspace_id(&request.workspace_id)?;
            if request.limit == 0 || request.limit > MAX_PREVIEW_ROWS {
                return Err(format!("page limit must be between 1 and {MAX_PREVIEW_ROWS}"));
            }
            let relation_name = {
                let inner = self.lock_for(op)?;
                let (handle, relation_name) = inner.result_handles.get(&request.handle_id)
                    .ok_or_else(|| "stable analytical result handle was not found".to_string())?;
                if handle.workspace_id != request.workspace_id {
                    return Err("stable analytical result belongs to another workspace".to_string());
                }
                relation_name.clone()
            };
            self.query_inner(op, QueryRequest {
                operation_id: request.operation_id,
                workspace_id: request.workspace_id,
                sql: format!("SELECT * FROM {} LIMIT {} OFFSET {}", quote_identifier(&relation_name), request.limit + 1, request.offset),
                limit: request.limit,
            })
        })
    }

    pub fn drop_result_handle(&self, workspace_id: &str, handle_id: &str) -> Result<bool, String> {
        validate_workspace_id(workspace_id)?;
        let mut inner = self.lock()?;
        let Some((handle, relation_name)) = inner.result_handles.get(handle_id) else { return Ok(false) };
        if handle.workspace_id != workspace_id {
            return Err("stable analytical result belongs to another workspace".to_string());
        }
        let relation_name = relation_name.clone();
        inner.connection.execute_batch(&format!("DROP TABLE {}", quote_identifier(&relation_name)))
            .map_err(|error| format!("failed to drop stable analytical result: {error}"))?;
        inner.result_handles.remove(handle_id);
        Ok(true)
    }

    pub fn export_query(&self, request: ExportRequest) -> Result<ExportResult, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| self.export_query_inner(op, request))
    }

    pub fn import_file(&self, request: FileImportRequest) -> Result<DatasetRef, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| self.import_file_inner(op, request))
    }

    /// Imports a sheet of an `.xlsx` workbook.
    pub fn import_excel(&self, request: ExcelImportRequest) -> Result<DatasetRef, String> {
        self.run_operation(request.operation_id.clone(), |op| {
            validate_workspace_id(&request.workspace_id)?;
            validate_dataset_name(&request.name)?;
            let scan = excel_scan(&request.path, &request.options)?;
            self.import_scan(op, request.operation_id, request.workspace_id, request.name, &request.path, ImportSelection::Full, "Excel", "excel", &scan)
        })
    }

    pub fn import_s3(&self, request: S3ImportRequest) -> Result<DatasetRef, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| self.import_s3_inner(op, request))
    }

    pub fn query_mongo(&self, request: MongoQueryRequest) -> Result<AnalysisQueryResult, String> {
        if request.limit == 0 || request.limit > MAX_PREVIEW_ROWS {
            return Err(format!("preview limit must be between 1 and {MAX_PREVIEW_ROWS}"));
        }
        let (limit, explain) = (request.limit, request.explain);
        self.with_mongo(request, |remote, sql, source| match source {
            Some(source) => query_mongo_snapshot(remote, source, limit, explain),
            None if explain => {
                let mut statement = remote.prepare(&format!("EXPLAIN {sql}")).map_err(|error| mongo_sql_query_error(sql, &error.to_string()))?;
                let rows = statement.query_map([], |row| Ok(vec![JsonValue::String(row.get::<_, String>(0)?), JsonValue::String(row.get::<_, String>(1)?)]))
                    .map_err(|_| "Unable to explain MongoDB SQL query")?;
                Ok(AnalysisQueryResult { columns: vec![QueryColumn { name: "key".into(), data_type: "VARCHAR".into(), nullable: false }, QueryColumn { name: "plan".into(), data_type: "VARCHAR".into(), nullable: false }], rows: rows.collect::<Result<Vec<_>, _>>().map_err(|_| "Unable to read MongoDB SQL plan")?, rows_more_available: false, linked_fetches: Vec::new() })
            }
            // The preview wraps the submitted statement in SELECT and enforces row and byte limits.
            None => Self::query_preview(remote, sql, limit).map_err(|error| mongo_sql_query_error(sql, &error)),
        })
    }

    /// MongoDB SQL mode for the grid: every row, as Arrow batches.
    pub fn query_mongo_arrow(&self, request: MongoQueryRequest, on_batch: &mut dyn FnMut(RecordBatch) -> bool) -> Result<SchemaRef, String> {
        self.with_mongo(request, |remote, sql, source| {
            let sql = match &source {
                Some(source) => load_mongo_snapshot(remote, source)?,
                None => sql,
            };
            stream_query(remote, sql, on_batch).map_err(|error| mongo_sql_query_error(sql, &error))
        })
    }

    /// Runs MongoDB SQL mode's `query` on a DuckDB reader: over the filtered
    /// documents the connection returns, or else over DuckDB's mongo
    /// extension attached read-only.
    fn with_mongo<T>(
        &self,
        request: MongoQueryRequest,
        query: impl FnOnce(&Connection, &str, Option<MongoSqlSource>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.run_operation(request.operation_id.clone(), |op| {
            let sql = validate_mongo_sql(&request.sql)?;
            let sources = self.sources()?;
            if let Some(source) = sources.mongo_source(&request.connection_id, sql, request.explain)? {
                if op.cancelled() { return Err("analytical operation cancelled".into()); }
                let remote = Connection::open_in_memory().map_err(|_| "Unable to open MongoDB SQL engine")?;
                let _guard = op.interruptible(&remote);
                remote.execute_batch(&format!("SET memory_limit = '{}'", self.memory_limit()))
                    .map_err(|_| "Unable to configure MongoDB SQL engine")?;
                return query(&remote, sql, Some(source));
            }
            let credentials = sources.mongo_credentials(&request.connection_id)?;
            let uri = mongo_connection_uri(&credentials)?;
            let remote = Connection::open_in_memory().map_err(|_| "Unable to open MongoDB SQL engine")?;
            let _guard = op.interruptible(&remote);
            remote.execute_batch(&format!("SET memory_limit = '{}'; SET threads = {DEFAULT_THREADS}; SET allow_unsigned_extensions = false; INSTALL json; LOAD json; INSTALL mongo FROM community; LOAD mongo;", self.memory_limit()))
                .map_err(|_| "Unable to load MongoDB SQL extension. Check network access and DuckDB extension compatibility.")?;
            // The catalog itself is read-only, independently of the SQL guard and UI mode.
            remote.execute_batch(&format!("ATTACH '{}' AS {MONGO_SOURCE} (TYPE MONGO, READ_ONLY); USE {MONGO_SOURCE};", uri.replace('\'', "''")))
                .map_err(|_| "Unable to connect MongoDB SQL engine. Check URI, credentials, TLS and database permissions.")?;
            // The text of a failure here may name the URI: never show it.
            create_mongo_views(&remote, sql, &uri).map_err(|_| "Unable to read the collections of the MongoDB SQL query")?;
            remote.execute_batch("SET mongo_enable_direct_scan = false; SET autoload_known_extensions = false; SET autoinstall_known_extensions = false; SET disabled_filesystems = 'LocalFileSystem'; SET lock_configuration = true;")
                .map_err(|_| "Unable to enforce MongoDB SQL read-only restrictions")?;
            query(&remote, sql, None)
        })
    }

    /// A read-only query of a workspace's datasets for the grid: every row,
    /// as Arrow batches; `on_batch` returning false stops it.
    pub fn query_arrow(&self, operation_id: &str, workspace_id: &str, sql: &str, on_batch: &mut dyn FnMut(RecordBatch) -> bool) -> Result<SchemaRef, String> {
        self.run_operation(operation_id.to_string(), |op| {
            validate_workspace_id(workspace_id)?;
            let sql = validate_read_only_sql(sql)?;
            stream_query(&*self.local_reader(op, workspace_id, sql)?, sql, on_batch)
        })
    }

    /// An S3 catalog query for the grid: every row, as Arrow batches.
    pub fn query_s3_catalog_arrow(&self, request: S3CatalogQueryRequest, on_batch: &mut dyn FnMut(RecordBatch) -> bool) -> Result<(SchemaRef, Vec<LinkedFetch>), String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| {
            self.with_s3_catalog(op, &request, |remote, sql, linked_fetches| {
                stream_query(remote, sql, on_batch).map(|schema| (schema, linked_fetches))
            })
        })
    }
    pub fn query_s3(&self, request: S3QueryRequest) -> Result<AnalysisQueryResult, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| {
            validate_workspace_id(&request.workspace_id)?;
            if request.limit == 0 || request.limit > MAX_PREVIEW_ROWS {
                return Err(format!("preview limit must be between 1 and {MAX_PREVIEW_ROWS}"));
            }
            let sql = validate_s3_sql(&request.sql)?;
            // Declared before the reader so DuckDB closes its spill files before the directory is removed.
            let spill = self.remote_spill_directory()?;
            let remote = open_s3_reader(&request.uri, request.format, &request.region, request.endpoint.as_deref(), request.access_key_id.as_deref(), request.secret_access_key.as_deref())?;
            let _remote_guard = op.interruptible(&remote);
            let relation = if matches!(request.format, S3Format::Ducklake) {
                attach_ducklake(&remote, request.catalog.as_ref().ok_or("DuckLake catalog is required")?, "omni_lake")?;
                format!("omni_lake.{}", ducklake_relation(request.table_schema.as_deref(), request.table_name.as_deref())?)
            } else {
                format!("{}('{}')", s3_scan_function(request.format), request.uri.trim().replace('\'', "''"))
            };
            remote.execute_batch(&format!("CREATE VIEW s3_source AS SELECT * FROM {relation}"))
                .map_err(|error| format!("failed to open S3 source: {error}"))?;
            restrict_remote_reader(&remote, Some(&spill.0), &self.memory_limit())?;
            // The editor can refer to the registered view, but cannot invoke file readers.
            Self::query_preview(&remote, sql, request.limit)
        })
    }

    pub fn query_s3_catalog(&self, request: S3CatalogQueryRequest) -> Result<AnalysisQueryResult, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, |op| {
            if request.limit == 0 || request.limit > MAX_PREVIEW_ROWS {
                return Err(format!("preview limit must be between 1 and {MAX_PREVIEW_ROWS}"));
            }
            self.with_s3_catalog(op, &request, |remote, sql, linked_fetches| {
                let mut result = Self::query_preview(remote, sql, request.limit)?;
                result.linked_fetches = linked_fetches;
                Ok(result)
            })
        })
    }

    pub fn import_s3_catalog(&self, request: S3CatalogImportRequest) -> Result<DatasetRef, String> {
        let operation_id = request.query.operation_id.clone();
        self.run_operation(operation_id, |op| {
            validate_selection(&request.selection)?;
            let temporary_path = self._temp_directory.0.join(format!("{}.parquet", random_id()?));
            let staged = self.with_s3_catalog(op, &request.query, |remote, sql, _| {
                let mut statement = remote.prepare(sql).map_err(|error| format!("invalid S3 query: {error}"))?;
                let mut batches = statement.stream_arrow([]).map_err(|error| format!("S3 query failed: {error}"))?;
                let file = File::create_new(&temporary_path).map_err(|error| format!("failed to stage S3 query: {error}"))?;
                let mut writer = parquet::arrow::ArrowWriter::try_new(file, batches.get_schema(), None)
                    .map_err(|error| format!("failed to stage S3 query: {error}"))?;
                let mut rows = 0_usize;
                for batch in batches.by_ref() {
                    if op.cancelled() { return Err("S3 import cancelled".to_string()); }
                    let remaining = match &request.selection { ImportSelection::FirstN { rows: limit } => limit.saturating_sub(rows), _ => usize::MAX };
                    if remaining == 0 { break; }
                    let batch = batch.map_err(|error| format!("S3 query failed: {error}"))?;
                    let retained = batch.slice(0, remaining.min(batch.num_rows()));
                    rows += retained.num_rows();
                    writer.write(&retained).map_err(|error| format!("failed to stage S3 query: {error}"))?;
                    if std::fs::metadata(&temporary_path).map_err(|error| error.to_string())?.len() > MAX_DATASET_BYTES as u64 {
                        return Err(format!("staged S3 query exceeds the {MAX_DATASET_BYTES} byte dataset budget"));
                    }
                }
                writer.close().map_err(|error| format!("failed to finish S3 query staging: {error}"))?;
                if std::fs::metadata(&temporary_path).map_err(|error| error.to_string())?.len() > MAX_DATASET_BYTES as u64 {
                    return Err(format!("staged S3 query exceeds the {MAX_DATASET_BYTES} byte dataset budget"));
                }
                Ok(())
            });
            let imported = staged.and_then(|()| self.import_file_with_origin(op, FileImportRequest { delimiter: None,
                operation_id: request.query.operation_id,
                workspace_id: "local-duckdb".to_string(),
                name: request.name,
                path: temporary_path.clone(),
                format: FileFormat::Parquet,
                selection: request.selection,
            }, None));
            let _ = std::fs::remove_file(&temporary_path);
            imported
        })
    }

    fn with_s3_catalog<T>(
        &self,
        op: &Operation,
        request: &S3CatalogQueryRequest,
        query: impl FnOnce(&Connection, &str, Vec<LinkedFetch>) -> Result<T, String>,
    ) -> Result<T, String> {
            validate_workspace_id(&request.workspace_id)?;
            if request.sources.len() > 500 {
                return Err("S3 catalog must contain at most 500 sources".to_string());
            }
            let sql = validate_s3_sql(&request.sql)?;
            let normalized_sql = sql.to_ascii_lowercase();
            // Imported JOIN tables may be written as local."x" or, as the local DuckDB tab suggests, plain "x".
            let identifiers = sql_tokens_with_identifiers(sql, true)?.into_iter().collect::<HashSet<_>>();
            let local_datasets = {
                let inner = self.lock_for(op)?;
                inner.datasets.values()
                    .filter(|dataset| dataset.workspace_id == "local-duckdb" || dataset.workspace_id == "federated")
                    .filter(|dataset| {
                        let name = dataset.relation_name.to_ascii_lowercase();
                        identifiers.contains(&name) || [
                            format!("local.{name}"),
                            format!("local.{}", quote_identifier(&name)),
                            format!("\"local\".{name}"),
                            format!("\"local\".{}", quote_identifier(&name)),
                        ].iter().any(|reference| normalized_sql.contains(reference))
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
            // A query may read only local datasets (imported for a JOIN), so S3 sources are optional then.
            if request.sources.is_empty() && local_datasets.is_empty() {
                return Err("the query references no S3 catalog table or local dataset".to_string());
            }
            let spill = self.remote_spill_directory()?;
            let remote = match request.sources.first() {
                Some(first) => open_s3_reader(&first.uri, S3Format::Parquet, &request.region, request.endpoint.as_deref(), request.access_key_id.as_deref(), request.secret_access_key.as_deref())?,
                None => open_local_join_reader()?,
            };
            let _remote_guard = op.interruptible(&remote);
            if request.sources.iter().any(|source| matches!(source.format, S3Format::Delta)) {
                remote.execute_batch("INSTALL delta; LOAD delta;").map_err(|error| format!("failed to load Delta support: {error}"))?;
            }
            if request.sources.iter().any(|source| matches!(source.format, S3Format::Iceberg)) {
                remote.execute_batch("INSTALL iceberg; LOAD iceberg;").map_err(|error| format!("failed to load Iceberg support: {error}"))?;
            }
            if request.sources.iter().any(|source| matches!(source.format, S3Format::Ducklake)) {
                remote.execute_batch("INSTALL ducklake; LOAD ducklake;").map_err(|error| format!("failed to load DuckLake support: {error}"))?;
            }
            let mut schemas = HashSet::new();
            let mut attached_catalogs = HashMap::<String, String>::new();
            for source in &request.sources {
                if source.schema.is_empty() || source.name.is_empty() || source.schema.len() > 128 || source.name.len() > 256 {
                    return Err("invalid S3 catalog source".to_string());
                }
                validate_s3_uri(&source.uri)?;
                if schemas.insert(source.schema.clone()) {
                    remote.execute_batch(&format!("CREATE SCHEMA {}", quote_identifier(&source.schema)))
                        .map_err(|error| format!("failed to create S3 schema: {error}"))?;
                }
                let relation = if matches!(source.format, S3Format::Ducklake) {
                    let catalog = source.catalog.as_ref().ok_or("DuckLake catalog is required")?;
                    let key = serde_json::to_string(catalog).map_err(|_| "invalid DuckLake catalog")?;
                    let alias = if let Some(alias) = attached_catalogs.get(&key) { alias.clone() } else {
                        let alias = format!("omni_lake_{}", attached_catalogs.len());
                        attach_ducklake(&remote, catalog, &alias)?;
                        attached_catalogs.insert(key, alias.clone());
                        alias
                    };
                    format!("{}.{}", quote_identifier(&alias), ducklake_relation(source.table_schema.as_deref(), source.table_name.as_deref())?)
                } else {
                    format!("{}('{}')", s3_scan_function(source.format), source.uri.replace('\'', "''"))
                };
                let statement = format!("CREATE VIEW {}.{} AS SELECT * FROM {relation}", quote_identifier(&source.schema), quote_identifier(&source.name));
                remote.execute_batch(&statement)
                    .map_err(|error| format!("failed to register S3 source: {error}"))?;
            }
            // Autocomplete offers bare table names; a name found in exactly one bucket also
            // resolves unqualified through a main alias. Ambiguous names stay bucket-qualified.
            let mut main_aliases = HashSet::new();
            for source in &request.sources {
                let lower = source.name.to_ascii_lowercase();
                let unique = request.sources.iter().filter(|other| other.name.eq_ignore_ascii_case(&source.name)).count() == 1;
                if unique && !source.schema.eq_ignore_ascii_case("main") && main_aliases.insert(lower) {
                    remote.execute_batch(&format!(
                        "CREATE VIEW main.{1} AS SELECT * FROM {0}.{1}",
                        quote_identifier(&source.schema), quote_identifier(&source.name),
                    )).map_err(|error| format!("failed to alias S3 source: {error}"))?;
                }
            }
            let local_datasets_staged = !local_datasets.is_empty();
            if local_datasets_staged {
                // Staging copies whole local tables into this in-memory reader; give it the spill directory first.
                let spill_path = spill.0.to_str()
                    .ok_or_else(|| "analytical temporary path is not valid UTF-8".to_string())?
                    .replace('\'', "''");
                remote.execute_batch(&format!("SET memory_limit = '{}'; SET temp_directory = '{spill_path}'; SET max_temp_directory_size = '{MAX_TEMP_DIRECTORY_SIZE}';", self.memory_limit()))
                    .map_err(|error| format!("failed to prepare local join staging: {error}"))?;
                remote.execute_batch("INSTALL parquet; LOAD parquet;")
                    .map_err(|error| format!("failed to load Parquet for local join: {error}"))?;
                remote.execute_batch("CREATE SCHEMA local")
                    .map_err(|error| format!("failed to create local schema: {error}"))?;
            }
            let mut linked_datasets = Vec::new();
            for dataset in local_datasets {
                let relation_name = dataset.relation_name.clone();
                let workspace_id = dataset.workspace_id.clone();
                // Unqualified names resolve in main only, so this alias never shadows an S3 bucket schema's views.
                let shadows_source = main_aliases.contains(&relation_name.to_ascii_lowercase()) || request.sources.iter().any(|source|
                    source.schema.eq_ignore_ascii_case("main") && source.name.eq_ignore_ascii_case(&relation_name));
                if dataset.linked {
                    // An empty stand-in now; filled with what the query needs once every relation exists.
                    remote.execute_batch(&format!(
                        "CREATE TABLE local.{} ({})",
                        quote_identifier(&relation_name),
                        dataset.columns.iter().map(|column| format!("{} {}", quote_identifier(&column.name), column.data_type)).collect::<Vec<_>>().join(", ")
                    )).map_err(|error| format!("failed to stage linked table: {error}"))?;
                    if !shadows_source {
                        remote.execute_batch(&format!("CREATE VIEW main.{0} AS SELECT * FROM local.{0}", quote_identifier(&relation_name)))
                            .map_err(|error| format!("failed to alias linked table: {error}"))?;
                    }
                    linked_datasets.push(dataset);
                    continue;
                }
                let temporary_path = self._temp_directory.0.join(format!("{}.parquet", random_id()?));
                let escaped_path = temporary_path.to_string_lossy().replace('\'', "''");
                let export_result = self.export_query_inner(op, ExportRequest { delimiter: None,
                    operation_id: request.operation_id.clone(),
                    workspace_id,
                    sql: format!("SELECT * FROM {}", quote_identifier(&relation_name)),
                    path: temporary_path.clone(),
                    format: ExportFormat::Parquet,
                });
                if let Err(error) = export_result {
                    let _ = std::fs::remove_file(&temporary_path);
                    return Err(format!("failed to stage local dataset for S3 join: {error}"));
                }
                let staged_bytes = match std::fs::metadata(&temporary_path) {
                    Ok(metadata) => metadata.len(),
                    Err(error) => {
                        let _ = std::fs::remove_file(&temporary_path);
                        return Err(format!("failed to inspect local join staging: {error}"));
                    }
                };
                if staged_bytes > MAX_DATASET_BYTES as u64 {
                    let _ = std::fs::remove_file(&temporary_path);
                    return Err(format!("local join staging exceeds the {MAX_DATASET_BYTES} byte dataset budget"));
                }
                let stage_result = remote.execute_batch(&format!(
                    "CREATE TABLE local.{} AS SELECT * FROM read_parquet('{}')",
                    quote_identifier(&relation_name), escaped_path
                ));
                let _ = std::fs::remove_file(&temporary_path);
                stage_result.map_err(|error| format!("failed to stage local dataset for S3 join: {error}"))?;
                if !shadows_source {
                    remote.execute_batch(&format!("CREATE VIEW main.{0} AS SELECT * FROM local.{0}", quote_identifier(&relation_name)))
                        .map_err(|error| format!("failed to alias local dataset for S3 join: {error}"))?;
                }
            }
            let linked_fetches = self.materialize_linked(&remote, sql, &linked_datasets, op, &request.operation_id, request.refresh_linked)?;
            // Staging local tables already set the spill directory and may have used it.
            restrict_remote_reader(&remote, (!local_datasets_staged).then_some(spill.0.as_path()), &self.memory_limit())?;
            query(&remote, sql, linked_fetches)
    }

    fn import_s3_inner(&self, op: &Operation, request: S3ImportRequest) -> Result<DatasetRef, String> {
        validate_workspace_id(&request.workspace_id)?;
        validate_selection(&request.selection)?;
        let uri = request.uri.trim();
        let escaped_uri = uri.replace('\'', "''");
        let remote = open_s3_reader(uri, request.format, &request.region, request.endpoint.as_deref(), request.access_key_id.as_deref(), request.secret_access_key.as_deref())?;
        let _remote_guard = op.interruptible(&remote);
        let relation = if matches!(request.format, S3Format::Ducklake) {
            attach_ducklake(&remote, request.catalog.as_ref().ok_or("DuckLake catalog is required")?, "omni_lake")?;
            format!("omni_lake.{}", ducklake_relation(request.table_schema.as_deref(), request.table_name.as_deref())?)
        } else {
            format!("{}('{escaped_uri}')", s3_scan_function(request.format))
        };
        let temporary_path = self._temp_directory.0.join(format!("{}.parquet", random_id()?));
        let escaped_path = temporary_path.to_string_lossy().replace('\'', "''");
        let limit = match &request.selection {
            ImportSelection::FirstN { rows } => format!(" LIMIT {rows}"),
            _ => String::new(),
        };
        let copy = format!("COPY (SELECT * FROM {relation}{limit}) TO '{escaped_path}' (FORMAT PARQUET)");
        let result = remote.execute_batch(&copy)
            .map_err(|error| format!("failed to read S3 source: {error}"));
        if let Err(error) = result { let _ = std::fs::remove_file(&temporary_path); return Err(error); }
        let staged_bytes = match std::fs::metadata(&temporary_path) {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary_path);
                return Err(format!("failed to inspect staged S3 source: {error}"));
            }
        };
        if staged_bytes > MAX_DATASET_BYTES as u64 {
            let _ = std::fs::remove_file(&temporary_path);
            return Err(format!("staged S3 source exceeds the {MAX_DATASET_BYTES} byte dataset budget"));
        }
        drop(_remote_guard);
        drop(remote);
        let imported = self.import_file_with_origin(op, FileImportRequest { delimiter: None,
            operation_id: request.operation_id,
            workspace_id: request.workspace_id,
            name: request.name,
            path: temporary_path.clone(),
            format: FileFormat::Parquet,
            selection: request.selection,
        }, Some(uri.to_string()));
        let _ = std::fs::remove_file(&temporary_path);
        imported
    }

    fn import_file_inner(&self, op: &Operation, request: FileImportRequest) -> Result<DatasetRef, String> {
        let source_uri = Some(request.path.to_string_lossy().into_owned());
        self.import_file_with_origin(op, request, source_uri)
    }

    fn import_file_with_origin(&self, op: &Operation, request: FileImportRequest, source_uri: Option<String>) -> Result<DatasetRef, String> {
        validate_workspace_id(&request.workspace_id)?;
        validate_dataset_name(&request.name)?;
        validate_selection(&request.selection)?;
        validate_import_path(&request.path, request.format)?;
        let delimiter = validate_csv_delimiter(request.delimiter.as_deref(), matches!(request.format, FileFormat::Csv))?;
        if matches!(request.format, FileFormat::Json) {
            return self.import_json_file_inner(op, request);
        }
        let (schema, batches) = open_file_batches(&request.path, request.format, delimiter)?;
        self.import_batches(op, ImportBatches {
            workspace_id: request.workspace_id,
            name: request.name,
            schema,
            batches,
            selection: request.selection,
            truncated: false,
            source_connection_id: None,
            source_sql: None,
            source_uri,
            source_started_at_ms: None,
            what: "file",
        })
    }

    fn import_json_file_inner(&self, op: &Operation, request: FileImportRequest) -> Result<DatasetRef, String> {
        let scan = format!("read_json_auto('{}')", request.path.to_string_lossy().replace('\'', "''"));
        self.import_scan(op, request.operation_id, request.workspace_id, request.name, &request.path, request.selection, "JSON", "json", &scan)
    }

    /// Imports a file that a DuckDB extension reads: `scan` runs on a
    /// connection of its own (the engine's reaches no files) into a Parquet
    /// file, which is then imported.
    #[allow(clippy::too_many_arguments)]
    fn import_scan(&self, op: &Operation, operation_id: String, workspace_id: String, name: String, source: &Path, selection: ImportSelection, what: &str, extension: &str, scan: &str) -> Result<DatasetRef, String> {
        let temporary_path = self._temp_directory.0.join(format!("{}.parquet", random_id()?));
        let escaped_target = temporary_path.to_string_lossy().replace('\'', "''");
        let convert = (|| {
            {
                let reader = open_file_reader(what, extension, &self.memory_limit())?;
                let _interrupt = op.interruptible(&reader);
                reader.execute_batch("INSTALL parquet; LOAD parquet;").map_err(|error| format!("failed to load Parquet support: {error}"))?;
                if op.cancelled() { return Err("analytical file import cancelled".to_string()); }
                reader.execute_batch(&format!("COPY (SELECT * FROM {scan}) TO '{escaped_target}' (FORMAT PARQUET)"))
                    .map_err(|error| format!("failed to read {what} file: {error}"))?;
            }
            self.import_file_with_origin(op, FileImportRequest { delimiter: None,
                operation_id, workspace_id, name, path: temporary_path.clone(), format: FileFormat::Parquet, selection,
            }, Some(source.to_string_lossy().into_owned()))
        })();
        let _ = std::fs::remove_file(&temporary_path);
        convert
    }

    fn export_query_inner(&self, op: &Operation, request: ExportRequest) -> Result<ExportResult, String> {
        validate_workspace_id(&request.workspace_id)?;
        let sql = validate_read_only_sql(&request.sql)?;
        validate_export_path(&request.path, request.format)?;
        let delimiter = validate_csv_delimiter(request.delimiter.as_deref(), matches!(request.format, ExportFormat::Csv))?;
        let temporary_path = temporary_export_path(&request.path)?;
        let export = (|| {
            let reader = self.local_reader(op, &request.workspace_id, sql)?;
            let mut statement = reader.prepare(sql)
                .map_err(|error| format!("invalid analytical export SQL: {error}"))?;
            let mut batches = statement.stream_arrow([])
                .map_err(|error| format!("analytical export query failed: {error}"))?;
            let schema = batches.get_schema();
            let file = File::create_new(&temporary_path)
                .map_err(|error| format!("failed to create analytical export: {error}"))?;
            let mut rows = 0_usize;
            match request.format {
                ExportFormat::Csv => {
                    let mut writer = arrow::csv::WriterBuilder::new().with_header(true).with_delimiter(delimiter).build(file);
                    for batch in batches.by_ref() {
                        if op.cancelled() {
                            return Err("analytical export cancelled".to_string());
                        }
                        let batch = batch.map_err(|error| format!("CSV export failed: {error}"))?;
                        rows += batch.num_rows();
                        writer.write(&spreadsheet_safe_batch(&batch)?).map_err(|error| format!("CSV export failed: {error}"))?;
                    }
                }
                ExportFormat::Parquet => {
                    let mut writer = parquet::arrow::ArrowWriter::try_new(file, schema, None)
                        .map_err(|error| format!("failed to start Parquet export: {error}"))?;
                    for batch in batches.by_ref() {
                        if op.cancelled() {
                            return Err("analytical export cancelled".to_string());
                        }
                        let batch = batch.map_err(|error| format!("Parquet export failed: {error}"))?;
                        rows += batch.num_rows();
                        writer.write(&batch).map_err(|error| format!("Parquet export failed: {error}"))?;
                    }
                    writer.close().map_err(|error| format!("failed to finish Parquet export: {error}"))?;
                }
                ExportFormat::ArrowIpc => {
                    let mut writer = arrow::ipc::writer::FileWriter::try_new(file, &schema)
                        .map_err(|error| format!("failed to start Arrow IPC export: {error}"))?;
                    for batch in batches.by_ref() {
                        if op.cancelled() {
                            return Err("analytical export cancelled".to_string());
                        }
                        let batch = batch.map_err(|error| format!("Arrow IPC export failed: {error}"))?;
                        rows += batch.num_rows();
                        writer.write(&batch).map_err(|error| format!("Arrow IPC export failed: {error}"))?;
                    }
                    writer.finish().map_err(|error| format!("failed to finish Arrow IPC export: {error}"))?;
                }
            }
            Ok(rows)
        })();
        let rows = match export {
            Ok(rows) => rows,
            Err(error) => {
                let _ = std::fs::remove_file(&temporary_path);
                return Err(error);
            }
        };
        let provenance_path = request.path.with_file_name(format!("{}.omni.json",
            request.path.file_name().and_then(|name| name.to_str()).ok_or("invalid export filename")?));
        if provenance_path.exists() && !provenance_path.is_file() {
            let _ = std::fs::remove_file(&temporary_path);
            return Err("analytical provenance destination is not a file".to_string());
        }
        let provenance = {
            let inner = self.lock_for(op)?;
            let datasets = inner.datasets.values()
                .filter(|dataset| dataset.workspace_id == request.workspace_id
                    || request.workspace_id == "local-duckdb" && dataset.workspace_id == "federated")
                .map(|dataset| serde_json::json!({
                    "name": dataset.name,
                    "relationName": dataset.relation_name,
                    "coverage": dataset.coverage,
                    "selection": dataset.selection,
                    "retainedRows": dataset.row_count,
                    "scannedRows": dataset.scanned_rows,
                    "sourceTotal": dataset.source_total,
                    "sourceConnectionId": dataset.source_connection_id,
                    "sourceUri": dataset.source_uri,
                    "sourceStartedAtMs": dataset.source_started_at_ms,
                    "sourceFinishedAtMs": dataset.source_finished_at_ms,
                }))
                .collect::<Vec<_>>();
            serde_json::json!({"workspaceDatasets": datasets,
                "csvDelimiter": matches!(request.format, ExportFormat::Csv).then(|| char::from(delimiter).to_string()),
                "note": "Workspace datasets are listed for context; not all necessarily contributed to this export. Full export cannot restore rows omitted by sampled or truncated inputs. SQL text is omitted to avoid exposing query literals."})
        };
        let temporary_provenance_path = temporary_export_path(&provenance_path)?;
        if let Err(error) = std::fs::write(&temporary_provenance_path, provenance.to_string()) {
            let _ = std::fs::remove_file(&temporary_path);
            return Err(format!("failed to write analytical provenance: {error}"));
        }
        publish_export_bundle(&temporary_path, &request.path, &temporary_provenance_path, &provenance_path)?;
        let bytes = std::fs::metadata(&request.path)
            .map_err(|error| format!("failed to inspect analytical export: {error}"))?
            .len();
        Ok(ExportResult { path: request.path, provenance_path, rows, bytes })
    }

    fn query_inner(&self, op: &Operation, request: QueryRequest) -> Result<AnalysisQueryResult, String> {
        validate_workspace_id(&request.workspace_id)?;
        if request.limit == 0 || request.limit > MAX_PREVIEW_ROWS {
            return Err(format!(
                "preview limit must be between 1 and {MAX_PREVIEW_ROWS}"
            ));
        }
        let sql = validate_read_only_sql(&request.sql)?;
        Self::query_preview(&*self.local_reader(op, &request.workspace_id, sql)?, sql, request.limit)
    }

    fn query_preview(connection: &Connection, sql: &str, limit: usize) -> Result<AnalysisQueryResult, String> {
        let bounded_sql = format!(
            "SELECT * FROM ({sql}) AS __omni_analysis_preview LIMIT {}",
            limit + 1
        );
        let mut statement = connection
            .prepare(&bounded_sql)
            .map_err(|error| format!("invalid analytical SQL: {}", without_preview_wrapper(&error.to_string())))?;
        let mut cursor = statement
            .query([])
            .map_err(|error| format!("analytical query failed: {}", without_preview_wrapper(&error.to_string())))?;
        let executed = cursor
            .as_ref()
            .ok_or_else(|| "analytical query did not expose result metadata".to_string())?;
        let column_count = executed.column_count();
        let columns = (0..column_count)
            .map(|index| QueryColumn {
                name: executed
                    .column_name(index)
                    .cloned()
                    .unwrap_or_else(|_| format!("column_{}", index + 1)),
                data_type: analytical_result_type(&executed.column_logical_type(index)),
                nullable: true,
            })
            .collect::<Vec<_>>();
        let mut rows = Vec::with_capacity(limit.min(1024));
        let mut serialized_bytes = 0_usize;
        let mut byte_limit_reached = false;
        while let Some(row) = cursor
            .next()
            .map_err(|error| format!("failed to read analytical result: {error}"))?
        {
            let values = (0..column_count)
                .map(|index| {
                    row.get_ref(index)
                        .map_err(|error| {
                            format!("failed to read result column {}: {error}", index + 1)
                        })
                        .and_then(value_ref_to_json)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let row_bytes = measure_row(&values)?;
            if serialized_bytes.saturating_add(row_bytes) > MAX_PREVIEW_BYTES {
                byte_limit_reached = true;
                break;
            }
            serialized_bytes += row_bytes;
            rows.push(values);
        }
        let rows_more_available = byte_limit_reached || rows.len() > limit;
        rows.truncate(limit);
        Ok(AnalysisQueryResult {
            columns,
            rows,
            rows_more_available,
            linked_fetches: Vec::new(),
        })
    }

    pub fn cancel(&self, operation_id: &str) -> Result<bool, String> {
        let Some(op) = self.operations()?.get(operation_id).cloned() else { return Ok(false) };
        op.cancel_requested.store(true, Ordering::Release);
        self.stop(operation_id, &op);
        Ok(true)
    }

    fn stop(&self, operation_id: &str, op: &Operation) {
        op.interrupt();
        if let Some(sources) = self.sources.get() { sources.cancel(operation_id); }
    }

    pub fn memory_limit_mb(&self) -> u32 {
        self.memory_limit_mb.load(Ordering::Acquire)
    }

    fn memory_limit(&self) -> String {
        format!("{}MB", self.memory_limit_mb())
    }

    /// Applies a new DuckDB memory limit. Remote readers pick it up on their next query; the
    /// local engine's configuration is locked, so its connection is reopened with the new value.
    pub fn set_memory_limit_mb(&self, memory_limit_mb: u32) -> Result<u32, String> {
        if !(MIN_MEMORY_LIMIT_MB..=MAX_MEMORY_LIMIT_MB).contains(&memory_limit_mb) {
            return Err(format!("memory limit must be between {MIN_MEMORY_LIMIT_MB} MB and {MAX_MEMORY_LIMIT_MB} MB"));
        }
        if memory_limit_mb == self.memory_limit_mb() { return Ok(memory_limit_mb); }
        let path = self.path.clone().ok_or("the in-memory analytical engine cannot be reopened")?;
        // Every connection to the database has to close first.
        let Ok(_exclusive) = self.reopening.try_write() else { return Err(MEMORY_LIMIT_BUSY.to_string()) };
        {
            let mut inner = self.lock()?;
            // DuckDB holds a file lock, so the old connection must close before reopening.
            let placeholder = Connection::open_in_memory()
                .map_err(|error| format!("failed to reopen the DuckDB data engine: {error}"))?;
            drop(std::mem::replace(&mut inner.connection, placeholder));
            // Temporary result tables lived in the closed connection.
            inner.result_handles.clear();
            let (connection, applied) = match open_engine_connection(Some(&path), &self._temp_directory.0, memory_limit_mb) {
                Ok(connection) => (connection, Ok(memory_limit_mb)),
                Err(error) => (
                    open_engine_connection(Some(&path), &self._temp_directory.0, self.memory_limit_mb())?,
                    Err(error),
                ),
            };
            inner.connection = connection;
            if let Ok(value) = applied { self.memory_limit_mb.store(value, Ordering::Release); }
            applied
        }
    }

    /// A private spill directory per remote reader keeps concurrent readers' DuckDB temp files apart.
    fn remote_spill_directory(&self) -> Result<TempDirectory, String> {
        let path = self._temp_directory.0.join(random_id()?);
        private_data_directory(&path)?;
        Ok(TempDirectory(path))
    }

    fn operations(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, Arc<Operation>>>, String> {
        self.operations.lock().map_err(|_| "analytical operation lock is poisoned".to_string())
    }

    fn run_operation<T>(
        &self,
        operation_id: String,
        operation: impl FnOnce(&Operation) -> Result<T, String>,
    ) -> Result<T, String> {
        validate_operation_id(&operation_id)?;
        let _open = self.reopening.read().map_err(|_| "analytical engine lock is poisoned".to_string())?;
        let op = Arc::new(Operation::new());
        match self.operations()?.entry(operation_id.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => return Err("analytical operation identifier is already in use".to_string()),
            std::collections::hash_map::Entry::Vacant(slot) => { slot.insert(op.clone()); }
        }
        let result = std::thread::scope(|scope| {
            let (finished, completion) = std::sync::mpsc::channel::<()>();
            let (op, operation_id) = (&op, &operation_id);
            scope.spawn(move || {
                // DuckDB can reset an interrupt between preparation and execution.
                // Keep cancellation active until this operation actually finishes.
                while matches!(completion.recv_timeout(std::time::Duration::from_millis(10)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                    if op.cancelled() { self.stop(operation_id, op); }
                }
            });
            let result = operation(op);
            drop(finished);
            result
        });
        if let Ok(mut operations) = self.operations() { operations.remove(&operation_id); }
        result
    }

    /// The connection for a read-only query of local datasets: its own, so
    /// queries run side by side, or the engine's when the query may read a
    /// TEMP table (an imported JOIN table, a stable result).
    fn local_reader<'a>(&'a self, op: &'a Operation, workspace_id: &str, sql: &str) -> Result<LocalReader<'a>, String> {
        let inner = self.lock_for(op)?;
        ensure_workspace_relations(&inner, workspace_id, sql)?;
        let lowercase = sql.to_ascii_lowercase();
        let temporary = inner.datasets.values().filter(|dataset| dataset.workspace_id == "federated").map(|dataset| &dataset.relation_name)
            .chain(inner.result_handles.values().map(|(_, relation_name)| relation_name))
            .any(|name| lowercase.contains(&name.to_ascii_lowercase()));
        if temporary {
            return Ok(LocalReader { _interrupt: op.interruptible(&inner.connection), connection: LocalConnection::Shared(inner) });
        }
        let own = inner.connection.try_clone().map_err(|error| format!("failed to open a DuckDB connection: {error}"))?;
        Ok(LocalReader { _interrupt: op.interruptible(&own), connection: LocalConnection::Own(own) })
    }

    /// [`Self::lock`] for an operation: waits its turn, and stops waiting on Cancel.
    fn lock_for(&self, op: &Operation) -> Result<std::sync::MutexGuard<'_, EngineInner>, String> {
        loop {
            if op.cancelled() { return Err("analytical operation cancelled".to_string()); }
            match self.inner.try_lock() {
                Ok(inner) => return Ok(inner),
                Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(5)),
                Err(std::sync::TryLockError::Poisoned(_)) => return Err("DuckDB data engine lock is poisoned".to_string()),
            }
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, EngineInner>, String> {
        self.inner
            .lock()
            .map_err(|_| "DuckDB data engine lock is poisoned".to_string())
    }
}


fn ensure_dataset_capacity(inner: &EngineInner) -> Result<(), String> {
    if inner.datasets.len() >= MAX_DATASETS {
        return Err(format!("analytical workspace reached the {MAX_DATASETS} dataset limit"));
    }
    Ok(())
}

fn validate_export_path(path: &Path, format: ExportFormat) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("analytical export path must be absolute".to_string());
    }
    let parent = path.parent().ok_or_else(|| "analytical export path has no parent".to_string())?;
    if !parent.is_dir() {
        return Err("analytical export directory does not exist".to_string());
    }
    let expected = match format {
        ExportFormat::Csv => "csv",
        ExportFormat::Parquet => "parquet",
        ExportFormat::ArrowIpc => "arrow",
    };
    if path.extension().and_then(|value| value.to_str()).is_none_or(|value| !value.eq_ignore_ascii_case(expected)) {
        return Err(format!("analytical export path must use the .{expected} extension"));
    }
    Ok(())
}

fn validate_import_path(path: &Path, format: FileFormat) -> Result<(), String> {
    validate_import_extension(path, match format {
        FileFormat::Csv => &["csv", "tsv"],
        FileFormat::Parquet => &["parquet"],
        FileFormat::Json => &["json", "jsonl", "ndjson"],
    })
}

fn validate_import_extension(path: &Path, expected: &[&str]) -> Result<(), String> {
    if !path.is_absolute() || !path.is_file() {
        return Err("analytical import path must be an existing absolute file".to_string());
    }
    if path.extension().and_then(|value| value.to_str()).is_none_or(|value| !expected.iter().any(|e| value.eq_ignore_ascii_case(e))) {
        return Err(format!("analytical import path must use the .{} extension", expected.join(" or .")));
    }
    Ok(())
}

/// An in-memory connection that reads local files through `extension`,
/// downloaded on its first use.
fn open_file_reader(what: &str, extension: &str, memory_limit: &str) -> Result<Connection, String> {
    let reader = Connection::open_in_memory().map_err(|error| format!("failed to open {what} reader: {error}"))?;
    reader.execute_batch(&format!("SET memory_limit = '{memory_limit}'; SET threads = {DEFAULT_THREADS}; SET allow_unsigned_extensions = false; INSTALL {extension}; LOAD {extension};"))
        .map_err(|error| format!("failed to load {what} support (its first use needs network access): {error}"))?;
    Ok(reader)
}

/// The table function that reads the workbook.
fn excel_scan(path: &Path, options: &ExcelOptions) -> Result<String, String> {
    validate_import_extension(path, &["xlsx"])?;
    let quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
    let mut scan = format!("read_xlsx({}", quote(&path.to_string_lossy()));
    if let Some(sheet) = &options.sheet {
        scan.push_str(&format!(", sheet = {}", quote(sheet)));
    }
    if let Some(range) = &options.range {
        scan.push_str(&format!(", range = {}", quote(range)));
    }
    if let Some(header) = options.header {
        scan.push_str(&format!(", header = {header}"));
    }
    scan.push(')');
    Ok(scan)
}

/// The first rows of a sheet, as text.
pub fn preview_excel(path: &Path, options: &ExcelOptions) -> Result<CsvPreview, String> {
    const ROWS: usize = 20;
    let scan = excel_scan(path, options)?;
    let reader = open_file_reader("Excel", "excel", DEFAULT_MEMORY_LIMIT)?;
    let failed = |error: duckdb::Error| format!("failed to read Excel file: {error}");
    let columns = reader.prepare(&format!("DESCRIBE SELECT * FROM {scan}")).map_err(failed)?
        .query_map([], |row| row.get::<_, String>(0)).map_err(failed)?
        .collect::<Result<Vec<_>, _>>().map_err(failed)?;
    let mut statement = reader.prepare(&format!("SELECT COLUMNS(*)::VARCHAR FROM {scan} LIMIT {}", ROWS + 1)).map_err(failed)?;
    let mut rows = statement
        .query_map([], |row| (0..columns.len()).map(|i| row.get::<_, Option<String>>(i)).collect::<Result<Vec<_>, _>>())
        .map_err(failed)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(failed)?;
    let rows_more_available = rows.len() > ROWS;
    rows.truncate(ROWS);
    Ok(CsvPreview { columns, rows, rows_more_available })
}

type FileBatchIterator = Box<dyn Iterator<Item = Result<arrow::record_batch::RecordBatch, String>>>;

fn validate_csv_delimiter(value: Option<&str>, csv: bool) -> Result<u8, String> {
    if value.is_some() && !csv {
        return Err("delimiter is only supported for CSV files".into());
    }
    let value = value.unwrap_or(",").as_bytes();
    match value {
        [byte] if *byte == b'\t' || ((b' '..=b'~').contains(byte) && *byte != b'"') => Ok(*byte),
        _ => Err("CSV delimiter must be one printable ASCII character (except double quotes) or a tab".into()),
    }
}

// Bound each preview pass even when a malformed file contains an enormous record.
struct CsvPreviewReader {
    file: File,
    remaining: usize,
}

impl CsvPreviewReader {
    fn open(path: &Path) -> Result<Self, String> {
        Ok(Self {
            file: File::open(path).map_err(|error| format!("failed to open CSV preview: {error}"))?,
            remaining: 1024 * 1024,
        })
    }
}

impl Read for CsvPreviewReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() { return Ok(0); }
        if self.remaining == 0 {
            return if self.file.read(&mut [0])? == 0 { Ok(0) } else {
                Err(std::io::Error::other("CSV preview exceeds 1 MiB; the header or first rows are too large"))
            };
        }
        let limit = buffer.len().min(self.remaining);
        let read = self.file.read(&mut buffer[..limit])?;
        self.remaining -= read;
        Ok(read)
    }
}

pub fn preview_csv(request: CsvPreviewRequest) -> Result<CsvPreview, String> {
    use arrow::array::{Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    const ROWS: usize = 20;
    validate_import_path(&request.path, FileFormat::Csv)?;
    let delimiter = validate_csv_delimiter(request.delimiter.as_deref(), true)?;
    let format = arrow::csv::reader::Format::default().with_header(true).with_delimiter(delimiter);
    let (header, _) = format.infer_schema(CsvPreviewReader::open(&request.path)?, Some(0))
        .map_err(|error| format!("failed to read CSV preview header: {error}"))?;
    if header.fields().is_empty() || header.fields().len() > 1024 {
        return Err("CSV preview must contain between 1 and 1024 columns".into());
    }
    let columns = header.fields().iter().map(|field| field.name().clone()).collect::<Vec<_>>();
    // Show original text; the full import infers column types.
    let schema = Arc::new(Schema::new(columns.iter().map(|name| Field::new(name, DataType::Utf8, true)).collect::<Vec<_>>()));
    let mut reader = arrow::csv::ReaderBuilder::new(schema).with_format(format)
        .with_batch_size(ROWS + 1).with_bounds(0, ROWS + 1)
        .build(CsvPreviewReader::open(&request.path)?)
        .map_err(|error| format!("failed to create CSV preview reader: {error}"))?;
    let mut preview = CsvPreview { columns, rows: Vec::new(), rows_more_available: false };
    if let Some(batch) = reader.next() {
        let batch = batch.map_err(|error| format!("failed to read CSV preview: {error}"))?;
        preview.rows_more_available = batch.num_rows() > ROWS;
        for row in 0..batch.num_rows().min(ROWS) {
            preview.rows.push(batch.columns().iter().map(|column| {
                let values = column.as_any().downcast_ref::<StringArray>().expect("CSV preview uses text columns");
                (!values.is_null(row)).then(|| values.value(row).to_string())
            }).collect());
        }
    }
    Ok(preview)
}

/// Codes such as `01037` look like numbers but would lose their zeros: a
/// numeric column with one of them anywhere in the file is read as text.
fn keep_leading_zeros(path: &Path, format: &arrow::csv::reader::Format, schema: arrow::datatypes::Schema) -> Result<arrow::datatypes::Schema, String> {
    use arrow::array::{Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    let mut numeric: Vec<usize> = (0..schema.fields().len()).filter(|i| schema.field(*i).data_type().is_numeric()).collect();
    if numeric.is_empty() {
        return Ok(schema);
    }
    let text = Schema::new(schema.fields().iter().map(|f| Field::new(f.name(), DataType::Utf8, true)).collect::<Vec<_>>());
    let file = File::open(path).map_err(|error| format!("failed to open CSV file: {error}"))?;
    let reader = arrow::csv::ReaderBuilder::new(Arc::new(text))
        .with_format(format.clone())
        .with_batch_size(8_192)
        .build(file)
        .map_err(|error| format!("failed to create CSV reader: {error}"))?;
    let coded = |value: &str| {
        let digits = value.trim().trim_start_matches(['-', '+']).as_bytes();
        digits.len() > 1 && digits[0] == b'0' && digits[1].is_ascii_digit()
    };
    let mut codes = std::collections::HashSet::new();
    for batch in reader {
        // A malformed row is reported by the import itself.
        let Ok(batch) = batch else { break };
        numeric.retain(|i| {
            let values = batch.column(*i).as_any().downcast_ref::<StringArray>().expect("text schema");
            let found = values.iter().flatten().any(coded);
            if found {
                codes.insert(*i);
            }
            !found
        });
        if numeric.is_empty() {
            break;
        }
    }
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(i, f)| if codes.contains(&i) { Field::new(f.name(), DataType::Utf8, true) } else { f.as_ref().clone() })
        .collect();
    Ok(Schema::new(fields))
}

fn open_file_batches(
    path: &Path,
    format: FileFormat,
    delimiter: u8,
) -> Result<(arrow::datatypes::SchemaRef, FileBatchIterator), String> {
    match format {
        FileFormat::Csv => {
            let mut file = File::open(path).map_err(|error| format!("failed to open CSV file: {error}"))?;
            let format = arrow::csv::reader::Format::default().with_header(true).with_delimiter(delimiter);
            let (schema, _) = format.infer_schema(&mut file, Some(10_000))
                .map_err(|error| format!("failed to infer CSV schema: {error}"))?;
            file.rewind().map_err(|error| format!("failed to rewind CSV file: {error}"))?;
            let schema = Arc::new(keep_leading_zeros(path, &format, schema)?);
            let reader = arrow::csv::ReaderBuilder::new(schema.clone())
                .with_format(format)
                .with_batch_size(1_000)
                .build(file)
                .map_err(|error| format!("failed to create CSV reader: {error}"))?;
            Ok((schema, Box::new(reader.map(|batch| batch.map_err(|error| format!("failed to read CSV batch: {error}"))))))
        }
        FileFormat::Parquet => {
            let file = File::open(path).map_err(|error| format!("failed to open Parquet file: {error}"))?;
            let builder = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file)
                .map_err(|error| format!("failed to inspect Parquet file: {error}"))?;
            let schema = builder.schema().clone();
            let reader = builder.with_batch_size(1_000).build()
                .map_err(|error| format!("failed to create Parquet reader: {error}"))?;
            Ok((schema, Box::new(reader.map(|batch| batch.map_err(|error| format!("failed to read Parquet batch: {error}"))))))
        }
        FileFormat::Json => Err("JSON is imported through DuckDB's JSON reader".to_string()),
    }
}

#[cfg(unix)]
fn process_uid() -> u32 {
    unsafe extern "C" { fn getuid() -> u32; }
    // getuid has no arguments or memory access and returns this process's owner.
    unsafe { getuid() }
}

fn validate_owned_path(path: &Path, directory: bool) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() || (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err("analytical data path must be a regular owned file or directory".into());
    }
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != process_uid() || metadata.mode() & 0o022 != 0 {
            return Err("analytical data path is owned by another user or writable by others".into());
        }
    }
    Ok(())
}

fn private_data_directory(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)] {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|error| error.to_string())?;
    validate_owned_path(path, true)?;
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn spreadsheet_text(value: &str) -> String {
    if value.trim_start_matches(['\t', '\r', ' ']).starts_with(['=', '+', '-', '@']) {
        format!("'{value}")
    } else { value.to_owned() }
}

fn spreadsheet_safe_batch(batch: &arrow::record_batch::RecordBatch) -> Result<arrow::record_batch::RecordBatch, String> {
    use arrow::{array::{ArrayRef, StringArray, LargeStringArray, StringViewArray}, datatypes::{DataType, Schema}};
    let columns = batch.columns().iter().map(|source| -> Result<ArrayRef, String> {
        let decoded;
        let column = if let DataType::Dictionary(_, value_type) = source.data_type() {
            decoded = arrow::compute::cast(source, value_type).map_err(|error| format!("failed to decode CSV dictionary: {error}"))?;
            &decoded
        } else { source };
        macro_rules! protect {
            ($kind:ty) => {
                if let Some(strings) = column.as_any().downcast_ref::<$kind>() {
                    let values = strings.iter().map(|value| value.map(spreadsheet_text)).collect::<Vec<_>>();
                    return Ok(Arc::new(<$kind>::from(values)) as ArrayRef);
                }
            };
        }
        protect!(StringArray); protect!(LargeStringArray); protect!(StringViewArray);
        Ok(column.clone())
    }).collect::<Result<Vec<_>, _>>()?;
    let fields = batch.schema().fields().iter().zip(&columns).map(|(field, column)| {
        field.as_ref().clone().with_name(spreadsheet_text(field.name())).with_data_type(column.data_type().clone())
    }).collect::<Vec<_>>();
    arrow::record_batch::RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
        .map_err(|error| format!("failed to protect spreadsheet CSV: {error}"))
}

fn sample_bytes(retained: usize, removed: usize, incoming: usize, budget: usize) -> Result<usize, String> {
    if retained.checked_add(incoming).is_none_or(|peak| peak > budget) {
        return Err(format!("analytical sample exceeds the {budget} byte memory budget"));
    }
    Ok(retained - removed + incoming)
}

fn arrow_row_copy_bound(batch: &arrow::record_batch::RecordBatch, index: usize) -> usize {
    use arrow::array::{StringArray, LargeStringArray, BinaryArray, LargeBinaryArray};
    batch.columns().iter().map(|column| {
        macro_rules! variable {
            ($kind:ty) => {
                if let Some(values) = column.as_any().downcast_ref::<$kind>() {
                    return values.value(index).len().saturating_mul(2).saturating_add(256);
                }
            };
        }
        variable!(StringArray); variable!(LargeStringArray);
        variable!(BinaryArray); variable!(LargeBinaryArray);
        if column.data_type().is_primitive() || matches!(column.data_type(), arrow::datatypes::DataType::Boolean | arrow::datatypes::DataType::Null) {
            256
        } else {
            // Views and nested arrays can retain source buffers after take.
            column.slice(index, 1).get_array_memory_size()
        }
    }).fold(0_usize, usize::saturating_add)
}

fn compact_arrow_row(
    batch: &arrow::record_batch::RecordBatch,
    index: usize,
) -> Result<arrow::record_batch::RecordBatch, String> {
    let indices = arrow::array::UInt32Array::from(vec![index as u32]);
    let columns = batch.columns().iter().map(|column| {
        arrow::compute::take(column.as_ref(), &indices, None)
            .map_err(|error| format!("failed to sample analytical file row: {error}"))
    }).collect::<Result<Vec<_>, _>>()?;
    arrow::record_batch::RecordBatch::try_new(batch.schema(), columns)
        .map_err(|error| format!("failed to build analytical file sample: {error}"))
}

fn normalize_arrow_columns(fields: &arrow::datatypes::Fields) -> Result<Vec<DatasetColumn>, String> {
    let mut used = HashSet::new();
    fields.iter().enumerate().map(|(index, field)| {
        let original_name = field.name().clone();
        let base = if original_name.trim().is_empty() { format!("column_{}", index + 1) } else { original_name.trim().to_string() };
        let mut name = base.clone();
        let mut suffix = 1; // DuckDB names a repeated column id_1; match it.
        while !used.insert(name.to_lowercase()) {
            name = format!("{base}_{suffix}");
            suffix += 1;
        }
        let data_type = arrow_type_to_sql(&exact_decimal_target(field).unwrap_or_else(|| field.data_type().clone()))?;
        Ok(DatasetColumn {
            name,
            original_name,
            data_type,
            // The connection's own type name (drivers set db_type), else the Arrow type.
            source_data_type: field.metadata().get("db_type").filter(|t| !t.is_empty()).cloned().unwrap_or_else(|| field.data_type().to_string()),
            nullable: field.is_nullable(),
        })
    }).collect()
}

/// Exact decimals that drivers send as text, when the connection's type
/// gives precision and scale (`NUMBER(10,2)`, `numeric(12,2)`): DECIMAL in
/// DuckDB, as the previous app did. Without them the text is kept.
fn exact_decimal_target(field: &arrow::datatypes::Field) -> Option<arrow::datatypes::DataType> {
    use arrow::datatypes::DataType;
    if !matches!(field.data_type(), DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View) {
        return None;
    }
    let source = field.metadata().get("db_type")?.to_ascii_lowercase();
    let start = ["decimal(", "numeric(", "number("].iter().find_map(|word| source.find(word))?;
    let parameters = source[start..].split_once('(')?.1.split_once(')')?.0;
    let (precision, scale) = parameters.split_once(',')?;
    let precision = precision.trim().parse::<u8>().ok()?;
    let scale = scale.trim().parse::<i8>().ok()?;
    (precision > 0 && precision <= 38 && (0..=precision as i8).contains(&scale)).then_some(DataType::Decimal128(precision, scale))
}

/// MongoDB sends Decimal128 and dates as text: the type says nothing about
/// their digits, so all values are read. Columns whose every value fits become
/// `DECIMAL(p, s)` and `TIMESTAMP` (UTC); the others stay text.
fn type_document_text(schema: arrow::datatypes::SchemaRef, batches: Vec<RecordBatch>) -> Result<(arrow::datatypes::SchemaRef, Vec<RecordBatch>), String> {
    use arrow::array::AsArray;
    use arrow::datatypes::{DataType, TimeUnit};
    let is_text = |t: &DataType| matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View);
    let mut fields: Vec<arrow::datatypes::Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    let mut dates = Vec::new();
    let mut changed = false;
    for (i, field) in fields.iter_mut().enumerate() {
        let db_type = field.metadata().get("db_type").cloned().unwrap_or_default();
        if !is_text(field.data_type()) || !matches!(db_type.as_str(), "DECIMAL128" | "TIMESTAMP") {
            continue;
        }
        let (mut integer, mut scale, mut seen, mut fits) = (0usize, 0usize, false, true);
        for batch in &batches {
            let text = arrow::compute::cast(batch.column(i), &DataType::LargeUtf8).map_err(|error| error.to_string())?;
            for value in text.as_string::<i64>().iter().flatten() {
                seen = true;
                if db_type == "TIMESTAMP" {
                    fits &= value.ends_with('Z');
                } else {
                    let digits = value.strip_prefix('-').unwrap_or(value);
                    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
                    fits &= !whole.is_empty() && whole.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit());
                    integer = integer.max(whole.trim_start_matches('0').len());
                    scale = scale.max(fraction.len());
                }
            }
        }
        if !seen || !fits || integer + scale > 38 {
            continue;
        }
        if db_type == "TIMESTAMP" {
            dates.push(i);
        } else {
            // `conform_batch` casts it; room to spare for what is computed from it.
            let precision = (integer + scale).max(18);
            let mut metadata = field.metadata().clone();
            metadata.insert("db_type".to_string(), format!("DECIMAL({precision},{scale})"));
            field.set_metadata(metadata);
        }
        changed = true;
    }
    if !changed {
        return Ok((schema, batches));
    }
    let mut columns: Vec<Vec<arrow::array::ArrayRef>> = batches.iter().map(|b| b.columns().to_vec()).collect();
    let timestamp = DataType::Timestamp(TimeUnit::Microsecond, None);
    let options = arrow::compute::CastOptions { safe: false, ..Default::default() };
    for i in dates {
        // A date out of range keeps the whole column as text.
        let Ok(cast) = columns.iter().map(|c| arrow::compute::cast_with_options(&c[i], &timestamp, &options)).collect::<Result<Vec<_>, _>>() else { continue };
        for (batch, column) in columns.iter_mut().zip(cast) {
            batch[i] = column;
        }
        fields[i].set_data_type(timestamp.clone());
    }
    let schema = Arc::new(arrow::datatypes::Schema::new(fields));
    let batches = columns.into_iter().map(|c| RecordBatch::try_new(schema.clone(), c)).collect::<Result<_, _>>().map_err(|error| error.to_string())?;
    Ok((schema, batches))
}

/// Casts the columns `exact_decimal_target` retypes; other columns are kept.
pub(crate) fn conform_batch(batch: RecordBatch) -> Result<RecordBatch, String> {
    let schema = batch.schema();
    if !schema.fields().iter().any(|field| exact_decimal_target(field).is_some()) {
        return Ok(batch);
    }
    let mut fields = Vec::with_capacity(schema.fields().len());
    let mut columns = Vec::with_capacity(schema.fields().len());
    for (field, column) in schema.fields().iter().zip(batch.columns()) {
        match exact_decimal_target(field) {
            Some(target) => {
                let options = arrow::compute::CastOptions { safe: false, ..Default::default() };
                let cast = arrow::compute::cast_with_options(column, &target, &options)
                    .map_err(|error| format!("column {} is not an exact decimal: {error}", field.name()))?;
                fields.push(field.as_ref().clone().with_data_type(target));
                columns.push(cast);
            }
            None => {
                fields.push(field.as_ref().clone());
                columns.push(column.clone());
            }
        }
    }
    RecordBatch::try_new(Arc::new(arrow::datatypes::Schema::new(fields)), columns).map_err(|error| error.to_string())
}

fn arrow_type_to_sql(data_type: &arrow::datatypes::DataType) -> Result<String, String> {
    use arrow::datatypes::{DataType, TimeUnit};
    let value = match data_type {
        DataType::Null => "VARCHAR".to_string(),
        DataType::Boolean => "BOOLEAN".to_string(),
        DataType::Int8 => "TINYINT".to_string(),
        DataType::Int16 => "SMALLINT".to_string(),
        DataType::Int32 => "INTEGER".to_string(),
        DataType::Int64 => "BIGINT".to_string(),
        DataType::UInt8 => "UTINYINT".to_string(),
        DataType::UInt16 => "USMALLINT".to_string(),
        DataType::UInt32 => "UINTEGER".to_string(),
        DataType::UInt64 => "UBIGINT".to_string(),
        DataType::Float16 | DataType::Float32 => "FLOAT".to_string(),
        DataType::Float64 => "DOUBLE".to_string(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR".to_string(),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView | DataType::FixedSizeBinary(_) => "BLOB".to_string(),
        DataType::Date32 => "DATE".to_string(),
        DataType::Date64 => "TIMESTAMP_MS".to_string(),
        DataType::Timestamp(unit, timezone) => {
            if timezone.is_some() { "TIMESTAMPTZ".to_string() } else { match unit {
                TimeUnit::Second => "TIMESTAMP_S",
                TimeUnit::Millisecond => "TIMESTAMP_MS",
                TimeUnit::Microsecond => "TIMESTAMP",
                TimeUnit::Nanosecond => "TIMESTAMP_NS",
            }.to_string() }
        }
        DataType::Time32(TimeUnit::Second) => "TIME_S".to_string(),
        DataType::Time32(TimeUnit::Millisecond) => "TIME_MS".to_string(),
        DataType::Time64(TimeUnit::Microsecond) => "TIME".to_string(),
        DataType::Time64(TimeUnit::Nanosecond) => "TIME_NS".to_string(),
        DataType::Decimal128(precision, scale) if *precision <= 38 => format!("DECIMAL({precision},{scale})"),
        DataType::Struct(fields) => format!("STRUCT({})", fields.iter().map(|field| {
            Ok(format!("{} {}", quote_identifier(field.name()), arrow_type_to_sql(field.data_type())?))
        }).collect::<Result<Vec<_>, String>>()?.join(", ")),
        DataType::List(item) | DataType::LargeList(item) | DataType::FixedSizeList(item, _) => format!("{}[]", arrow_type_to_sql(item.data_type())?),
        other => return Err(format!("analytical file contains unsupported Arrow type: {other}")),
    };
    Ok(value)
}

fn temporary_export_path(path: &Path) -> Result<PathBuf, String> {
    let id = random_id()?;
    let file_name = path.file_name().and_then(|value| value.to_str())
        .ok_or_else(|| "analytical export filename is not valid UTF-8".to_string())?;
    Ok(path.with_file_name(format!(".{file_name}.{id}.part")))
}

/// Runs `sql` and hands every batch to `on_batch` until it returns false.
fn stream_query(connection: &Connection, sql: &str, on_batch: &mut dyn FnMut(RecordBatch) -> bool) -> Result<SchemaRef, String> {
    let mut statement = connection.prepare(sql)
        .map_err(|error| format!("invalid analytical SQL: {error}"))?;
    let batches = statement.stream_arrow([])
        .map_err(|error| format!("analytical query failed: {error}"))?;
    let schema = batches.get_schema();
    for batch in batches {
        let batch = batch.map_err(|error| format!("analytical query failed: {error}"))?;
        if !on_batch(batch) { break; }
    }
    Ok(schema)
}

/// What one Arrow import is: rows, where they came from and how to keep them.
struct ImportBatches {
    workspace_id: String,
    name: String,
    schema: SchemaRef,
    batches: FileBatchIterator,
    selection: ImportSelection,
    /// The rows are a cut of a larger result.
    truncated: bool,
    source_connection_id: Option<String>,
    source_sql: Option<String>,
    source_uri: Option<String>,
    source_started_at_ms: Option<u64>,
    /// "result", "source" or "file", for messages.
    what: &'static str,
}

fn validate_dataset_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.len() > 128 {
        return Err("dataset name must contain between 1 and 128 characters".to_string());
    }
    Ok(())
}

fn measure_row(row: &[JsonValue]) -> Result<usize, String> {
    serde_json::to_vec(row)
        .map(|encoded| encoded.len())
        .map_err(|error| format!("failed to measure source row: {error}"))
}
/// Reader for S3-dialect queries that only touch staged local datasets: no httpfs or credentials.
fn open_local_join_reader() -> Result<Connection, String> {
    let remote = Connection::open_in_memory()
        .map_err(|error| format!("failed to open local join reader: {error}"))?;
    remote.execute_batch(&format!("SET memory_limit = '{DEFAULT_MEMORY_LIMIT}'; SET threads = {DEFAULT_THREADS};"))
        .map_err(|error| format!("failed to limit local join reader resources: {error}"))?;
    Ok(remote)
}

fn open_engine_connection(path: Option<&Path>, temp_directory: &Path, memory_limit_mb: u32) -> Result<Connection, String> {
    let connection = match path { Some(path) => Connection::open(path), None => Connection::open_in_memory() }
        .map_err(|error| format!("failed to open the DuckDB data engine: {error}"))?;
    initialize_connection(&connection, temp_directory, memory_limit_mb)?;
    Ok(connection)
}

fn initialize_connection(connection: &Connection, temp_directory: &Path, memory_limit_mb: u32) -> Result<(), String> {
    let temp_directory = temp_directory.to_str()
        .ok_or_else(|| "analytical temporary path is not valid UTF-8".to_string())?
        .replace('\'', "''");
    connection
        .execute_batch(&format!(
            "SET temp_directory = '{temp_directory}';\
             SET max_temp_directory_size = '{MAX_TEMP_DIRECTORY_SIZE}';\
             SET enable_external_access = false;\
             SET autoinstall_known_extensions = false;\
             SET autoload_known_extensions = false;\
             SET allow_unsigned_extensions = false;\
             SET memory_limit = '{memory_limit_mb}MB';\
             SET threads = {DEFAULT_THREADS};\
             SET lock_configuration = true;"
        ))
        .map_err(|error| format!("failed to secure the DuckDB data engine: {error}"))
}

/// Object-store schemes remote readers may reach; local paths stay blocked (validated SQL also
/// rejects URI literals, so user SQL only reaches the registered sources).
const REMOTE_READER_PREFIXES: &[&str] = &[
    "s3://", "s3a://", "s3n://", "r2://", "gcs://", "gs://", "http://", "https://", "az://", "azure://", "abfss://",
];

/// Locks a remote reader down to object stores plus its own spill directory, so large sorts,
/// joins and window functions can spill past `memory_limit` instead of failing.
/// `spill_directory` is None when staging already set it: DuckDB refuses to
/// set it again once it has been used.
fn restrict_remote_reader(remote: &Connection, spill_directory: Option<&Path>, memory_limit: &str) -> Result<(), String> {
    let temp_directory = match spill_directory {
        Some(path) => format!("SET temp_directory = '{}';", path.to_str()
            .ok_or_else(|| "analytical temporary path is not valid UTF-8".to_string())?
            .replace('\'', "''")),
        None => String::new(),
    };
    let prefixes = REMOTE_READER_PREFIXES.iter().map(|prefix| format!("'{prefix}'")).collect::<Vec<_>>().join(", ");
    remote.execute_batch(&format!(
        "SET memory_limit = '{memory_limit}';\
         {temp_directory}\
         SET max_temp_directory_size = '{MAX_TEMP_DIRECTORY_SIZE}';\
         SET allowed_directories = [{prefixes}];\
         SET enable_external_access = false;\
         SET autoload_known_extensions = false;\
         SET autoinstall_known_extensions = false;\
         SET lock_configuration = true;"
    )).map_err(|error| format!("failed to restrict remote reader: {error}"))
}

fn create_temp_directory() -> Result<PathBuf, String> {
    #[cfg(unix)]
    let root = std::env::temp_dir().join(format!("omni-sql-analysis-{}", process_uid()));
    #[cfg(not(unix))]
    let root = std::env::temp_dir().join("omni-sql-analysis");
    private_data_directory(&root)?;
    cleanup_abandoned_temp_directories(&root);
    let path = root.join(random_id()?);
    private_data_directory(&path)?;
    Ok(path)
}

fn cleanup_abandoned_temp_directories(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() != 32 || !name.chars().all(|value| value.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else { continue };
        let old_enough = metadata.modified().ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age.as_secs() > 7 * 24 * 60 * 60);
        if metadata.is_dir() && old_enough {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn validate_selection(selection: &ImportSelection) -> Result<(), String> {
    match selection {
        ImportSelection::Full => Ok(()),
        ImportSelection::FirstN { rows } | ImportSelection::Reservoir { rows, .. }
            if *rows == 0 || *rows > MAX_SNAPSHOT_ROWS =>
        {
            Err(format!("sample size must be between 1 and {MAX_SNAPSHOT_ROWS}"))
        }
        ImportSelection::FirstN { .. } | ImportSelection::Reservoir { .. } => Ok(()),
    }
}

fn selection_target(selection: &ImportSelection) -> Option<usize> {
    match selection {
        ImportSelection::Full => None,
        ImportSelection::FirstN { rows } | ImportSelection::Reservoir { rows, .. } => Some(*rows),
    }
}

fn validate_workspace_id(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    {
        return Err("invalid analytical workspace identifier".to_string());
    }
    Ok(())
}

fn validate_operation_id(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    {
        return Err("invalid analytical operation identifier".to_string());
    }
    Ok(())
}

fn value_ref_to_json(value: duckdb::types::ValueRef<'_>) -> Result<JsonValue, String> {
    value_to_json(&value.to_owned())
}

fn publish_export_file(temporary: &Path, destination: &Path) -> Result<(), String> {
    if destination.exists() && !destination.is_file() {
        let _ = std::fs::remove_file(temporary);
        return Err("analytical export destination is not a file".to_string());
    }
    if !destination.exists() {
        return std::fs::rename(temporary, destination).map_err(|error| {
            let _ = std::fs::remove_file(temporary);
            format!("failed to publish analytical export: {error}")
        });
    }
    let backup = temporary_export_path(destination)?.with_extension("backup");
    std::fs::rename(destination, &backup).map_err(|error| {
        let _ = std::fs::remove_file(temporary);
        format!("failed to preserve previous analytical export: {error}")
    })?;
    if let Err(error) = std::fs::rename(temporary, destination) {
        let restored = std::fs::rename(&backup, destination);
        let _ = std::fs::remove_file(temporary);
        return Err(match restored {
            Ok(()) => format!("failed to publish analytical export: {error}; previous export restored"),
            Err(restore_error) => format!("failed to publish analytical export: {error}; previous export remains at {}: {restore_error}", backup.display()),
        });
    }
    let _ = std::fs::remove_file(backup);
    Ok(())
}

fn publish_export_bundle(data_temp: &Path, data: &Path, provenance_temp: &Path, provenance: &Path) -> Result<(), String> {
    let data_backup = temporary_export_path(data)?.with_extension("backup");
    let provenance_backup = temporary_export_path(provenance)?.with_extension("backup");
    let backup = |path: &Path, saved: &Path| -> Result<bool, String> {
        if !path.exists() { return Ok(false); }
        std::fs::rename(path, saved).map_err(|error| format!("failed to preserve previous export {}: {error}", path.display()))?;
        Ok(true)
    };
    let had_data = match backup(data, &data_backup) {
        Ok(value) => value,
        Err(error) => {
            let _ = std::fs::remove_file(data_temp);
            let _ = std::fs::remove_file(provenance_temp);
            return Err(error);
        }
    };
    let had_provenance = match backup(provenance, &provenance_backup) {
        Ok(value) => value,
        Err(error) => {
            let restored = !had_data || std::fs::rename(&data_backup, data).is_ok();
            let _ = std::fs::remove_file(data_temp);
            let _ = std::fs::remove_file(provenance_temp);
            return Err(if restored { error } else {
                format!("{error}; previous export remains at {}", data_backup.display())
            });
        }
    };
    let published = publish_export_file(data_temp, data)
        .and_then(|()| publish_export_file(provenance_temp, provenance));
    if let Err(error) = published {
        let _ = std::fs::remove_file(data);
        let _ = std::fs::remove_file(provenance);
        let _ = std::fs::remove_file(data_temp);
        let _ = std::fs::remove_file(provenance_temp);
        let restored_data = !had_data || std::fs::rename(&data_backup, data).is_ok();
        let restored_provenance = !had_provenance || std::fs::rename(&provenance_backup, provenance).is_ok();
        return Err(if restored_data && restored_provenance { error } else {
            format!("{error}; previous export backup remains at {} or {}", data_backup.display(), provenance_backup.display())
        });
    }
    if had_data { let _ = std::fs::remove_file(data_backup); }
    if had_provenance { let _ = std::fs::remove_file(provenance_backup); }
    Ok(())
}

fn value_to_json(value: &Value) -> Result<JsonValue, String> {
    match value {
        Value::Null => Ok(JsonValue::Null),
        Value::Boolean(value) => Ok(JsonValue::Bool(*value)),
        Value::TinyInt(value) => Ok((*value).into()),
        Value::SmallInt(value) => Ok((*value).into()),
        Value::Int(value) => Ok((*value).into()),
        Value::BigInt(value) if value.unsigned_abs() <= 9_007_199_254_740_991 => {
            Ok((*value).into())
        }
        Value::BigInt(value) => Ok(JsonValue::String(value.to_string())),
        Value::HugeInt(value) => Ok(JsonValue::String(value.to_string())),
        Value::UHugeInt(value) => Ok(JsonValue::String(value.to_string())),
        Value::UTinyInt(value) => Ok((*value).into()),
        Value::USmallInt(value) => Ok((*value).into()),
        Value::UInt(value) => Ok((*value).into()),
        Value::UBigInt(value) if *value <= 9_007_199_254_740_991 => Ok((*value).into()),
        Value::UBigInt(value) => Ok(JsonValue::String(value.to_string())),
        Value::Float(value) => serde_json::Number::from_f64((*value).into())
            .map(JsonValue::Number)
            .ok_or_else(|| "non-finite FLOAT result is not JSON-compatible".to_string()),
        Value::Double(value) => serde_json::Number::from_f64(*value)
            .map(JsonValue::Number)
            .ok_or_else(|| "non-finite DOUBLE result is not JSON-compatible".to_string()),
        Value::Decimal(value) => Ok(JsonValue::String(value.to_string())),
        Value::Text(value) | Value::Enum(value) => Ok(JsonValue::String(value.clone())),
        Value::Blob(value) | Value::Geometry(value) => Ok(JsonValue::Array(
            value.iter().map(|byte| JsonValue::from(*byte)).collect(),
        )),
        Value::Date32(value) => {
            let seconds = i64::from(*value) * 86_400;
            let date = chrono::DateTime::from_timestamp(seconds, 0)
                .ok_or_else(|| "date is outside the supported range".to_string())?;
            Ok(JsonValue::String(date.date_naive().to_string()))
        }
        Value::Timestamp(unit, value) => {
            let nanos_per_unit = match unit {
                duckdb::types::TimeUnit::Second => 1_000_000_000,
                duckdb::types::TimeUnit::Millisecond => 1_000_000,
                duckdb::types::TimeUnit::Microsecond => 1_000,
                duckdb::types::TimeUnit::Nanosecond => 1,
            };
            let units_per_second = 1_000_000_000 / nanos_per_unit;
            let seconds = value.div_euclid(units_per_second);
            let nanos = (value.rem_euclid(units_per_second) * nanos_per_unit) as u32;
            let timestamp = chrono::DateTime::from_timestamp(seconds, nanos)
                .ok_or_else(|| "timestamp is outside the supported range".to_string())?;
            Ok(JsonValue::String(timestamp.naive_utc().to_string()))
        }
        Value::Time64(unit, value) => {
            let nanos_per_unit = match unit {
                duckdb::types::TimeUnit::Second => 1_000_000_000,
                duckdb::types::TimeUnit::Millisecond => 1_000_000,
                duckdb::types::TimeUnit::Microsecond => 1_000,
                duckdb::types::TimeUnit::Nanosecond => 1,
            };
            let nanos = value.checked_mul(nanos_per_unit)
                .ok_or_else(|| "time is outside the supported range".to_string())?;
            let seconds = nanos.div_euclid(1_000_000_000);
            let time = chrono::NaiveTime::from_num_seconds_from_midnight_opt(seconds as u32, nanos.rem_euclid(1_000_000_000) as u32)
                .ok_or_else(|| "time is outside the supported range".to_string())?;
            Ok(JsonValue::String(time.to_string()))
        }
        Value::Interval { months, days, nanos } => Ok(JsonValue::String(format!(
            "{months} months {days} days {nanos} nanoseconds"
        ))),
        Value::List(values) | Value::Array(values) => values.iter()
            .map(value_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(JsonValue::Array),
        Value::Struct(fields) => fields.iter()
            .map(|(name, value)| value_to_json(value).map(|converted| (name.clone(), converted)))
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(JsonValue::Object),
        // JSON object keys must be strings; pairs preserve non-string DuckDB map keys.
        Value::Map(entries) => entries.iter()
            .map(|(key, value)| Ok(JsonValue::Array(vec![value_to_json(key)?, value_to_json(value)?])))
            .collect::<Result<Vec<_>, String>>()
            .map(JsonValue::Array),
        Value::Union(value) => value_to_json(value),
        other => Err(format!("unsupported analytical result type: {other:?}")),
    }
}

fn validate_read_only_sql(sql: &str) -> Result<&str, String> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() || trimmed.len() > 1024 * 1024 {
        return Err("analytical SQL must contain between 1 byte and 1 MiB".to_string());
    }
    let tokens = sql_tokens(trimmed)?;
    if tokens
        .first()
        .is_none_or(|token| token != "select" && token != "with")
    {
        return Err("only SELECT or WITH analytical statements are allowed".to_string());
    }
    let denied = [
        "attach",
        "call",
        "copy",
        "create",
        "delete",
        "detach",
        "drop",
        "export",
        "import",
        "insert",
        "install",
        "load",
        "pragma",
        "set",
        "update",
        "vacuum",
        "read_csv",
        "read_csv_auto",
        "read_json",
        "read_json_auto",
        "read_ndjson",
        "read_parquet",
        "parquet_scan",
        "delta_scan",
        "iceberg_scan",
        "glob",
        "read_text",
        "read_blob",
        "read_xlsx",
        "read_csv_strict",
        "sqlite_scan",
        "postgres_scan",
    ];
    if let Some(token) = tokens.iter().find(|token| denied.contains(&token.as_str())) {
        return Err(format!("analytical SQL operation is not allowed: {token}"));
    }
    Ok(trimmed)
}

fn mongo_sql_query_error(sql: &str, error: &str) -> String {
    let message = "MongoDB SQL query failed. Check SQL syntax, collection names and inferred field types.";
    if error.contains("Catalog Error:") && error.contains("does not exist") {
        return "MongoDB SQL collection or database was not found. Check database.collection, collection listing permissions and the database in the connection URI: SQL only exposes that database when the URI specifies one; authSource is a separate authentication setting.".to_string();
    }
    if error.contains("Binder Error:") && error.contains("Referenced column") && error.contains("not found") {
        let message = "MongoDB SQL field was not found in the inferred schema. Check the field name and sampled documents.";
        return if sql.contains('"') {
            format!("{message} Tip: double quotes identify field names in SQL. If you intended a text value, use single quotes, for example WHERE field = 'value'.")
        } else { message.to_string() };
    }
    if error.contains("Conversion Error:") || error.contains("Type Mismatch Error:") {
        if let Some((source, target)) = mongo_sql_conversion_types(error) {
            let tip = if target.ends_with("[]") && !source.ends_with("[]") {
                " To filter by an array element, use list_contains(field, value) with a value of the array element type."
            } else { " Check that filter values match the inferred field type." };
            return format!("MongoDB SQL type mismatch: supplied type {source}, target type {target}.{tip}");
        }
        if error.contains("[]") && (error.contains("destination type") || error.contains("Unimplemented type for cast")) {
            return "MongoDB SQL cannot convert a scalar value to an array. To filter by an array element, use list_contains(field, 'value') instead of field = 'value'.".to_string();
        }
        return "MongoDB SQL encountered incompatible field types. Check mixed types across documents and the types used in filters. SQL infers collection types from sampled documents.".to_string();
    }
    for (kind, hint) in [
        ("Binder Error:", "The query could not be bound to the inferred collection schema."),
        ("Catalog Error:", "The collection catalog could not be resolved."),
        ("Parser Error:", "The SQL syntax is invalid."),
        ("Invalid Input Error:", "The MongoDB extension rejected input while preparing or reading the collection."),
        ("IO Error:", "The MongoDB extension could not read the collection. Check connection and read permissions."),
        ("Not implemented Error:", "The MongoDB extension does not support this query or field type."),
        ("Internal Error:", "The MongoDB extension encountered an internal error."),
    ] {
        if error.contains(kind) {
            return format!("{message} Diagnostic: {}. {hint}", kind.trim_end_matches(':'));
        }
    }
    message.to_string()
}

fn mongo_sql_conversion_types(error: &str) -> Option<(String, String)> {
    let (source, target) = if let Some((_, tail)) = error.split_once("Conversion Error: Type ") {
        let source = tail.split_once(" with value ")?.0;
        let target = tail.rsplit_once("can't be cast to the destination type ")?.1.lines().next()?;
        (source, target)
    } else {
        let tail = error.split_once("Conversion Error: Unimplemented type for cast (")?.1;
        tail.split_once(')')?.0.split_once(" -> ")?
    };
    let safe_type = |value: &str| {
        let value = value.trim();
        let base = value.trim_end_matches("[]");
        (value.len() <= 64 && matches!(base, "BOOLEAN" | "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" | "HUGEINT" | "UTINYINT" | "USMALLINT" | "UINTEGER" | "UBIGINT" | "UHUGEINT" | "FLOAT" | "DOUBLE" | "VARCHAR" | "BLOB" | "DATE" | "TIME" | "TIMESTAMP" | "TIMESTAMP WITH TIME ZONE" | "INTERVAL" | "UUID" | "JSON")).then(|| value.to_string())
    };
    Some((safe_type(source)?, safe_type(target)?))
}

fn analytical_result_type(logical_type: &duckdb::core::LogicalTypeHandle) -> String {
    if logical_type.id() == duckdb::core::LogicalTypeId::List {
        format!("{}[]", analytical_result_type(&logical_type.child(0)))
    } else {
        format!("{:?}", logical_type.id())
    }
}

fn validate_mongo_sql(sql: &str) -> Result<&str, String> {
    let sql = validate_read_only_sql(sql)?;
    let tokens = sql_tokens_with_identifiers(sql, true)?;
    if tokens.iter().any(|token| matches!(token.as_str(), "query" | "query_table" | "mongo_scan" | "mongo_clear_cache" | "duckdb_secrets" | "duckdb_views"
        // These show the connection URI, password included.
        | "duckdb_databases" | "pragma_database_list" | "information_schema" | "pg_catalog" | "pg_views" | "pg_get_viewdef"
        | "sqlite_master" | "sqlite_schema" | "sqlite_temp_master" | "sqlite_temp_schema")) {
        return Err("MongoDB SQL must query registered collections using SELECT or WITH".to_string());
    }
    Ok(sql)
}

/// The attached MongoDB; queries see `mongo`, an in-memory catalog with one
/// view for each collection they read.
const MONGO_SOURCE: &str = "__omni_mongo";

/// Creates the views a MongoDB SQL query reads. The extension returns 0 for a
/// Decimal128 inside a list, so lists with numbers are read as VARIANT, which
/// keeps the value, and converted here to the type the extension inferred.
fn create_mongo_views(remote: &Connection, sql: &str, uri: &str) -> duckdb::Result<()> {
    let text = |value: &str| format!("'{}'", value.replace('\'', "''"));
    let ident = |value: &str| format!("\"{}\"", value.replace('"', "\"\""));
    let default_schema: String = remote.query_row("SELECT current_schema()", [], |row| row.get(0))?;
    remote.execute_batch(&format!("ATTACH ':memory:' AS mongo; CREATE SCHEMA IF NOT EXISTS mongo.{0}; USE mongo.{0};", ident(&default_schema)))?;
    // Tables named in the statement, CTE names included; the parser's own tree.
    let tree: String = remote.query_row("SELECT json_serialize_sql(?)::VARCHAR", [sql], |row| row.get(0))?;
    let mut tables = std::collections::BTreeSet::new();
    collect_base_tables(&serde_json::from_str(&tree).unwrap_or_default(), &mut tables);
    for (schema, table) in tables {
        let schema = if schema.is_empty() { default_schema.clone() } else { schema };
        let source = format!("{MONGO_SOURCE}.{}.{}", ident(&schema), ident(&table));
        // Not a collection: a CTE, or a name the query itself will report.
        let Ok(mut described) = remote.prepare(&format!("DESCRIBE {source}")) else { continue };
        let Ok(rows) = described.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))) else { continue };
        let Ok(columns) = rows.collect::<duckdb::Result<Vec<_>>>() else { continue };
        let lossy = |data_type: &str| data_type.ends_with("[]") && data_type.contains("DOUBLE");
        let body = if columns.iter().any(|(_, data_type)| lossy(data_type)) {
            let scan = format!("mongo_scan({}, {}, {}", text(uri), text(&schema), text(&table));
            // The extension names nested fields `parent_child`; documents give the path back.
            let mut paths = HashMap::new();
            let mut sample = remote.prepare(&format!("SELECT CAST(doc AS JSON)::VARCHAR FROM {scan}, raw := true) LIMIT 1000"))?;
            for document in sample.query_map([], |row| row.get::<_, String>(0))? {
                collect_document_paths(&serde_json::from_str(&document?).unwrap_or_default(), "", "", &mut paths);
            }
            let specs: Vec<String> = columns.iter().map(|(name, data_type)| {
                let read = if lossy(data_type) { "VARIANT" } else { data_type };
                format!("{}: {{'type': {}, 'path': {}}}", text(name), text(read), text(paths.get(name).unwrap_or(name)))
            }).collect();
            let fields: Vec<String> = columns.iter().map(|(name, data_type)| {
                let name = ident(name);
                if lossy(data_type) { format!("TRY_CAST(CAST({name} AS JSON) AS {data_type}) AS {name}") } else { name }
            }).collect();
            format!("SELECT {} FROM {scan}, columns := {{{}}})", fields.join(", "), specs.join(", "))
        } else {
            format!("SELECT * FROM {source}")
        };
        remote.execute_batch(&format!("CREATE SCHEMA IF NOT EXISTS mongo.{0}; CREATE VIEW mongo.{0}.{1} AS {body};", ident(&schema), ident(&table)))?;
    }
    Ok(())
}

fn collect_base_tables(node: &JsonValue, out: &mut std::collections::BTreeSet<(String, String)>) {
    match node {
        JsonValue::Object(fields) => {
            if fields.get("type").and_then(JsonValue::as_str) == Some("BASE_TABLE") {
                let name = |key: &str| fields.get(key).and_then(JsonValue::as_str).unwrap_or_default().to_string();
                out.insert((name("schema_name"), name("table_name")));
            }
            fields.values().for_each(|child| collect_base_tables(child, out));
        }
        JsonValue::Array(items) => items.iter().for_each(|child| collect_base_tables(child, out)),
        _ => {}
    }
}

/// `a_b` → `a.b` for every field of a document outside its lists.
fn collect_document_paths(node: &JsonValue, name: &str, path: &str, out: &mut HashMap<String, String>) {
    let JsonValue::Object(fields) = node else { return };
    for (key, child) in fields {
        let (name, path) = if name.is_empty() { (key.clone(), key.clone()) } else { (format!("{name}_{key}"), format!("{path}.{key}")) };
        collect_document_paths(child, &name, &path, out);
        // A top-level field wins over a nested one with the same joined name.
        if !path.contains('.') { out.insert(name, path); } else { out.entry(name).or_insert(path); }
    }
}

fn query_mongo_snapshot(connection: &Connection, source: MongoSqlSource, limit: usize, explain: bool) -> Result<AnalysisQueryResult, String> {
    let sql = load_mongo_snapshot(connection, &source)?.to_string();
    if explain {
        let mut statement = connection.prepare(&format!("EXPLAIN {sql}")).map_err(|error| error.to_string())?;
        let mapped = statement.query_map([], |row| Ok(vec![JsonValue::String(row.get::<_, String>(0)?), JsonValue::String(row.get::<_, String>(1)?)]))
            .map_err(|error| error.to_string())?;
        let mut rows = vec![vec![JsonValue::String("mongo_source_documents".into()), JsonValue::String(source.row_count.to_string())]];
        if let Some(native) = source.native_plan { rows.push(vec![JsonValue::String("mongo_native".into()), JsonValue::String(native)]); }
        rows.extend(mapped.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?);
        return Ok(AnalysisQueryResult { columns: vec![QueryColumn { name: "key".into(), data_type: "VARCHAR".into(), nullable: false }, QueryColumn { name: "plan".into(), data_type: "VARCHAR".into(), nullable: false }], rows, rows_more_available: false, linked_fetches: Vec::new() });
    }
    DataEngine::query_preview(connection, &sql, limit)
}

/// Loads the documents as `__omni_mongo_source` and locks the reader down;
/// returns the SQL to run over them.
fn load_mongo_snapshot<'a>(connection: &Connection, source: &'a MongoSqlSource) -> Result<&'a str, String> {
    let sql = validate_mongo_sql(&source.sql)?;
    if source.row_count != source.documents.len() { return Err("MongoDB SQL source row count mismatch".into()); }
    // The caller sets memory_limit, which follows the user's analysis setting.
    connection.execute_batch(&format!("SET threads = {DEFAULT_THREADS};"))
        .map_err(|error| format!("failed to configure MongoDB SQL engine: {error}"))?;
    // Bound parameters plus an explicit recursive schema avoid sampling arrays as VARCHAR.
    connection.execute(
        "CREATE TABLE __omni_mongo_source AS SELECT document.* FROM (SELECT UNNEST(from_json_strict(?::JSON, ?::JSON)) AS document)",
        duckdb::params![serde_json::to_string(&source.documents).map_err(|_| "Invalid MongoDB SQL documents")?,
            serde_json::to_string(&source.structure).map_err(|_| "Invalid MongoDB SQL structure")?],
    ).map_err(|error| format!("failed to import typed MongoDB SQL source: {error}"))?;
    connection.execute_batch("SET autoload_known_extensions = false; SET autoinstall_known_extensions = false; SET disabled_filesystems = 'LocalFileSystem'; SET lock_configuration = true;")
        .map_err(|_| "Unable to enforce MongoDB SQL read-only restrictions")?;
    Ok(sql)
}

fn mongo_connection_uri(credentials: &MongoCredentials) -> Result<String, String> {
    let (scheme, rest) = credentials.endpoint.split_once("://").ok_or("Invalid MongoDB URI")?;
    if !matches!(scheme, "mongodb" | "mongodb+srv") || rest.split(['/', '?']).next().unwrap_or("").contains('@') {
        return Err("MongoDB URI cannot contain embedded credentials".to_string());
    }
    if credentials.user.is_empty() { return Ok(credentials.endpoint.clone()); }
    let encode = |value: &str| value.bytes().map(|byte| {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') { (byte as char).to_string() }
        else { format!("%{byte:02X}") }
    }).collect::<String>();
    Ok(format!("{scheme}://{}:{}@{rest}", encode(&credentials.user), encode(credentials.password.as_deref().unwrap_or(""))))
}

fn validate_s3_sql(sql: &str) -> Result<&str, String> {
    let sql = validate_read_only_sql(sql)?;
    // ponytail: direct URI literals are blocked; use a SQL parser if indirect readers become reachable.
    let lower = sql.to_ascii_lowercase();
    if ["s3://", "http://", "https://"].iter().any(|scheme| lower.contains(scheme)) {
        return Err("S3 analytical SQL must use registered sources".to_string());
    }
    Ok(sql)
}

fn sql_tokens(sql: &str) -> Result<Vec<String>, String> {
    sql_tokens_with_identifiers(sql, false)
}

fn sql_tokens_with_identifiers(sql: &str, include_identifiers: bool) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut chars = sql.chars().peekable();
    let mut quote = None;
    while let Some(character) = chars.next() {
        if let Some(delimiter) = quote {
            if character == delimiter {
                if chars.peek() == Some(&delimiter) {
                    chars.next();
                    if include_identifiers && delimiter == '"' { token.push(character); }
                } else {
                    quote = None;
                    if include_identifiers && delimiter == '"' { tokens.push(std::mem::take(&mut token)); }
                }
            } else if include_identifiers && delimiter == '"' { token.push(character.to_ascii_lowercase()); }
            continue;
        }
        match character {
            '\'' | '"' => {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
                quote = Some(character);
            }
            ';' => return Err("only one analytical SQL statement is allowed".to_string()),
            '-' if chars.peek() == Some(&'-') => {
                chars.next();
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut closed = false;
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return Err("unterminated SQL comment".to_string());
                }
            }
            character if character.is_ascii_alphanumeric() || character == '_' => {
                token.push(character.to_ascii_lowercase())
            }
            _ => {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated SQL string or identifier".to_string());
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    Ok(tokens)
}

fn ensure_workspace_relations(
    inner: &EngineInner,
    workspace_id: &str,
    sql: &str,
) -> Result<(), String> {
    let lowercase = sql.to_ascii_lowercase();
    let identifiers = sql_tokens_with_identifiers(sql, true)?.into_iter().collect::<HashSet<_>>();
    if let Some(dataset) = inner.datasets.values().find(|dataset| dataset.linked && identifiers.contains(&dataset.relation_name.to_ascii_lowercase())) {
        return Err(format!("{} is a linked table; query it from an S3 connection tab", dataset.relation_name));
    }
    for dataset in inner.datasets.values() {
        if dataset.workspace_id != workspace_id
            && !(workspace_id == "local-duckdb" && dataset.workspace_id == "federated")
            && lowercase.contains(&dataset.relation_name.to_ascii_lowercase())
        {
            return Err("analytical query references a dataset from another workspace".to_string());
        }
    }
    for (handle, relation_name) in inner.result_handles.values() {
        if handle.workspace_id != workspace_id && lowercase.contains(&relation_name.to_ascii_lowercase()) {
            return Err("analytical query references a stable result from another workspace".to_string());
        }
    }
    Ok(())
}

fn relation_query_columns(connection: &Connection, relation_name: &str) -> Result<Vec<QueryColumn>, String> {
    let mut statement = connection.prepare(&format!(
        "SELECT * FROM {} LIMIT 0", quote_identifier(relation_name)
    )).map_err(|error| format!("failed to inspect stable analytical result: {error}"))?;
    let cursor = statement.query([])
        .map_err(|error| format!("failed to inspect stable analytical result: {error}"))?;
    let executed = cursor.as_ref().ok_or_else(|| "stable analytical result has no metadata".to_string())?;
    Ok((0..executed.column_count()).map(|index| QueryColumn {
        name: executed.column_name(index).cloned().unwrap_or_else(|_| format!("column_{}", index + 1)),
        data_type: analytical_result_type(&executed.column_logical_type(index)),
        nullable: true,
    }).collect())
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn readable_relation_name(name: &str) -> String {
    let mut relation = String::with_capacity(name.len().min(64));
    let mut previous_was_separator = false;
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            relation.push(character.to_ascii_lowercase());
            previous_was_separator = false;
        } else if !relation.is_empty() && !previous_was_separator {
            relation.push('_');
            previous_was_separator = true;
        }
        if relation.len() >= 56 { break; }
    }
    while relation.ends_with('_') { relation.pop(); }
    if relation.is_empty() { relation.push_str("dataset"); }
    else if relation.as_bytes()[0].is_ascii_digit() { relation.insert_str(0, "dataset_"); }
    relation
}

fn available_relation_name(inner: &EngineInner, name: &str, excluded_dataset_id: Option<&str>) -> String {
    let base = readable_relation_name(name);
    let occupied = inner.datasets.iter()
        .filter(|(id, _)| excluded_dataset_id != Some(id.as_str()))
        .map(|(_, dataset)| dataset.relation_name.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let mut candidate = base.clone();
    let mut suffix = 2usize;
    while occupied.contains(&candidate.to_ascii_lowercase()) {
        candidate = format!("{base}_{suffix}");
        suffix += 1;
    }
    candidate
}

fn random_id() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("failed to generate dataset ID: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn now_ms() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .map_err(|error| format!("system clock is before the Unix epoch: {error}"))
}

/// DuckDB echoes the failing statement ("LINE 1: SELECT * FROM (…) AS __omni_analysis_preview…")
/// with a caret line. That is our wrapper, not the user's SQL, so keep only the message.
fn without_preview_wrapper(message: &str) -> String {
    let kept = message
        .lines()
        .take_while(|line| !line.trim_start().starts_with("LINE "))
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = kept.trim_end();
    if trimmed.is_empty() { message.to_string() } else { trimmed.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_ducklake_attach_passes_an_optional_quoted_metadata_schema() {
        let base = "ATTACH 'ducklake:postgres:' AS \"omni_lake\" (META_SECRET omni_pg_omni_lake";
        assert_eq!(postgres_ducklake_attach("omni_lake", "omni_pg_omni_lake", None).unwrap(),
            format!("{base}, READ_ONLY, CREATE_IF_NOT_EXISTS false)"));
        assert_eq!(postgres_ducklake_attach("omni_lake", "omni_pg_omni_lake", Some("  ")).unwrap(),
            format!("{base}, READ_ONLY, CREATE_IF_NOT_EXISTS false)"));
        assert_eq!(postgres_ducklake_attach("omni_lake", "omni_pg_omni_lake", Some(" lake's meta ")).unwrap(),
            format!("{base}, METADATA_SCHEMA 'lake''s meta', READ_ONLY, CREATE_IF_NOT_EXISTS false)"));
        assert!(postgres_ducklake_attach("omni_lake", "omni_pg_omni_lake", Some("bad\nschema")).is_err());
        assert!(postgres_ducklake_attach("omni_lake", "omni_pg_omni_lake", Some(&"s".repeat(129))).is_err());
    }

    #[test]
    fn s3_listing_keeps_every_table_root_in_large_buckets() {
        let bucket = "s3://lakehouse";
        let mut files = Vec::new();
        // 150 Delta tables with many data files each: far more than the old 500-object cut.
        for table in 0..150 {
            let root = format!("{bucket}/curated/t{table:03}");
            for version in 0..3 { files.push(format!("{root}/_delta_log/{version:020}.json")); }
            files.push(format!("{root}/_delta_log/_last_checkpoint"));
            for part in 0..20 { files.push(format!("{root}/ano=2024/part-{part:05}.snappy.parquet")); }
        }
        files.push(format!("{bucket}/materialized/vw_fato_custo/_delta_log/00000000000000000001.json"));
        files.push(format!("{bucket}/materialized/vw_fato_custo/_delta_log/00000000000000000000.json"));
        files.push(format!("{bucket}/materialized/vw_fato_custo/part-00000.parquet"));
        files.push(format!("{bucket}/iceberg/orders/metadata/v1.metadata.json"));
        files.push(format!("{bucket}/iceberg/orders/metadata/current.metadata.json"));
        files.push(format!("{bucket}/iceberg/orders/metadata/v2.metadata.json"));
        files.push(format!("{bucket}/iceberg/orders/data/00000.parquet"));
        files.push(format!("{bucket}/lake/main/t/ducklake-a.parquet"));
        files.push(format!("{bucket}/lake/main/t/ducklake-b.parquet"));
        files.push(format!("{bucket}/raw/orders.csv"));
        files.push(format!("{bucket}/raw/_SUCCESS"));
        assert!(files.len() > 3_000);

        let listing = compact_s3_listing(files.clone(), MAX_S3_CATALOG_ENTRIES);
        assert!(!listing.truncated);
        assert_eq!(listing.objects.iter().filter(|uri| uri.contains("/_delta_log/")).count(), 151);
        assert!(listing.objects.contains(&format!("{bucket}/materialized/vw_fato_custo/_delta_log/00000000000000000000.json")));
        assert!(listing.objects.contains(&format!("{bucket}/iceberg/orders/metadata/current.metadata.json")));
        assert!(!listing.objects.iter().any(|uri| uri.contains("part-") || uri.contains("/data/") || uri.ends_with("_SUCCESS")));
        assert_eq!(listing.objects.iter().filter(|uri| uri.contains("ducklake-")).count(), 1);
        assert!(listing.objects.contains(&format!("{bucket}/raw/orders.csv")));
        assert_eq!(listing.objects.len(), 154);

        // When the entry bound is hit, table roots are kept ahead of loose files and the cut is reported.
        let bounded = compact_s3_listing(files, 152);
        assert!(bounded.truncated);
        assert_eq!(bounded.objects.len(), 152);
        assert!(bounded.objects.iter().all(|uri| uri.contains("/_delta_log/") || uri.contains("/metadata/")));
        assert!(bounded.objects.contains(&format!("{bucket}/materialized/vw_fato_custo/_delta_log/00000000000000000000.json")));
    }

    #[test]
    fn glob_catalog_listing_reports_when_the_object_scan_is_capped() {
        let directory = TempDirectory(create_temp_directory().unwrap());
        for name in ["a.csv", "b.csv", "c.csv", "notes.txt"] { std::fs::write(directory.0.join(name), "id\n1\n").unwrap(); }
        let connection = Connection::open_in_memory().unwrap();
        let pattern = format!("{}/*", directory.0.to_string_lossy().replace('\\', "/"));

        let full = glob_catalog_listing(&connection, &pattern, 10, 10).unwrap();
        assert!(!full.truncated);
        assert_eq!(full.objects.len(), 3, "only CSV/Parquet files are catalog entries: {:?}", full.objects);

        let capped = glob_catalog_listing(&connection, &pattern, 2, 10).unwrap();
        assert!(capped.truncated);
        assert!(capped.objects.len() <= 2);
    }

    #[test]
    fn queries_s3_csv_parquet_delta_and_iceberg_without_snapshot() {
        if std::env::var("OMNI_SQL_RUN_S3_INTEGRATION").as_deref() != Ok("1") { return; }
        let engine = DataEngine::open_in_memory().unwrap();
        let endpoint = std::env::var("OMNI_SQL_TEST_S3_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:9000".to_string());
        let access_key_id = std::env::var("AWS_ACCESS_KEY_ID").unwrap_or_else(|_| "omni_test".into());
        let secret_access_key = std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_else(|_| "omni_test_secret".into());
        let objects = list_s3_objects(S3ListRequest {
            uri: "s3://omni-test".into(), region: "us-east-1".into(),
            endpoint: Some(endpoint.clone()), prefix: "csv/".into(),
            catalog: None,
            access_key_id: Some(access_key_id.clone()), secret_access_key: Some(secret_access_key.clone()),
        }).unwrap();
        assert!(objects.objects.iter().any(|uri| uri == "s3://omni-test/csv/orders.csv"));
        let cases = [
            (S3Format::Csv, "s3://omni-test/csv/orders.csv"),
            (S3Format::Parquet, "s3://omni-test/parquet/orders.parquet"),
            (S3Format::Delta, "s3://omni-test/delta/orders"),
            (S3Format::Iceberg, "s3://omni-test/iceberg/orders/metadata/current.metadata.json"),
        ];
        for (index, (format, uri)) in cases.into_iter().enumerate() {
            let result = engine.query_s3(S3QueryRequest {
                operation_id: format!("s3-test-{index}"),
                workspace_id: "s3-integration".into(),
                uri: uri.into(),
                format,
                table_schema: None, table_name: None, catalog: None,
                region: "us-east-1".into(),
                endpoint: Some(endpoint.clone()),
                access_key_id: Some(access_key_id.clone()), secret_access_key: Some(secret_access_key.clone()),
                sql: "SELECT id, amount FROM s3_source WHERE id = 2".into(),
                limit: 1000,
            }).unwrap_or_else(|error| panic!("{uri}: {error}"));
            assert_eq!(result.rows, vec![vec![JsonValue::from(2), JsonValue::from(20)]], "{uri}");
            assert!(!result.rows_more_available);
            assert!(engine.list_datasets("s3-integration").unwrap().is_empty());
        }
        let nested = engine.query_s3(S3QueryRequest {
            operation_id: "s3-struct-preview".into(), workspace_id: "s3-integration".into(),
            uri: "s3://omni-test/csv/orders.csv".into(), format: S3Format::Csv,
            table_schema: None, table_name: None, catalog: None,
            region: "us-east-1".into(), endpoint: Some(endpoint),
            access_key_id: Some(access_key_id), secret_access_key: Some(secret_access_key),
            sql: "SELECT {'estado': 'SP', 'quantidade': 12.34::DECIMAL(10,2)} AS dados FROM s3_source LIMIT 1".into(),
            limit: 10,
        }).unwrap();
        assert_eq!(nested.rows[0][0], serde_json::json!({"estado": "SP", "quantidade": "12.34"}));
    }

    #[test]
    fn s3_reader_rejects_local_files_and_redacts_bad_credentials() {
        if std::env::var("OMNI_SQL_RUN_S3_INTEGRATION").as_deref() != Ok("1") { return; }
        let engine = DataEngine::open_in_memory().unwrap();
        let endpoint = std::env::var("OMNI_SQL_TEST_S3_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:9000".into());
        let directory = create_temp_directory().unwrap();
        let local = directory.join("private.csv");
        std::fs::write(&local, "id\n1\n").unwrap();
        let request = |operation_id: &str, sql: String, secret: &str| S3QueryRequest {
            operation_id: operation_id.into(), workspace_id: "s3-boundary".into(),
            uri: "s3://omni-test/csv/orders.csv".into(), format: S3Format::Csv,
            table_schema: None, table_name: None, catalog: None,
            region: "us-east-1".into(), endpoint: Some(endpoint.clone()),
            access_key_id: Some("omni_test".into()), secret_access_key: Some(secret.into()),
            sql, limit: 10,
        };
        let local_sql = format!("SELECT * FROM '{}'", local.to_string_lossy().replace('\\', "/"));
        assert!(engine.query_s3(request("s3-local-blocked", local_sql, "omni_test_secret")).is_err());
        let secret = "invalid_secret_marker";
        // Moto accepts arbitrary credentials; a server that rejects them must not expose the secret.
        if let Err(error) = engine.query_s3(request("s3-bad-credentials", "SELECT * FROM s3_source".into(), secret)) {
            assert!(!error.contains(secret));
        }
        assert!(engine.query_s3(request("s3-after-error", "SELECT count(*) FROM s3_source".into(), "omni_test_secret")).is_ok());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn joins_two_s3_buckets_with_a_local_duckdb_table() {
        if std::env::var("OMNI_SQL_RUN_S3_INTEGRATION").as_deref() != Ok("1") { return; }
        let engine = DataEngine::open_in_memory().unwrap();
        engine.import_result(ids("federated", "thresholds", &[2])).unwrap();
        let result = engine.query_s3_catalog(S3CatalogQueryRequest {
            operation_id: "s3-cross-bucket-join".into(), workspace_id: "s3-integration".into(),
            sources: vec![
                S3CatalogSource { schema: "omni-test".into(), name: "orders".into(), uri: "s3://omni-test/csv/orders.csv".into(), format: S3Format::Csv, table_schema: None, table_name: None, catalog: None },
                S3CatalogSource { schema: "omni-test".into(), name: "parquet_orders".into(), uri: "s3://omni-test/parquet/orders.parquet".into(), format: S3Format::Parquet, table_schema: None, table_name: None, catalog: None },
                S3CatalogSource { schema: "omni-test".into(), name: "delta_orders".into(), uri: "s3://omni-test/delta/orders".into(), format: S3Format::Delta, table_schema: None, table_name: None, catalog: None },
                S3CatalogSource { schema: "omni-test".into(), name: "iceberg_orders".into(), uri: "s3://omni-test/iceberg/orders/metadata/current.metadata.json".into(), format: S3Format::Iceberg, table_schema: None, table_name: None, catalog: None },
                S3CatalogSource { schema: "omni-extra".into(), name: "customers".into(), uri: "s3://omni-extra/csv/customers.csv".into(), format: S3Format::Csv, table_schema: None, table_name: None, catalog: None },
            ],
            region: "us-east-1".into(),
            endpoint: Some(std::env::var("OMNI_SQL_TEST_S3_ENDPOINT").unwrap_or_else(|_| "http://127.0.0.1:9000".into())),
            access_key_id: Some(std::env::var("AWS_ACCESS_KEY_ID").unwrap_or_else(|_| "omni_test".into())),
            secret_access_key: Some(std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_else(|_| "omni_test_secret".into())),
            sql: "SELECT c.name, o.amount FROM \"omni-test\".orders o JOIN \"omni-extra\".customers c ON c.id = o.id JOIN \"omni-test\".parquet_orders p ON p.id = o.id JOIN \"omni-test\".delta_orders d ON d.id = o.id JOIN \"omni-test\".iceberg_orders i ON i.id = o.id JOIN \"local\".\"thresholds\" t ON t.id = o.id".into(),
            limit: 1000, refresh_linked: false,
        }).unwrap();
        assert_eq!(result.rows, vec![vec![JsonValue::from("Lin"), JsonValue::from(20)]]);
    }

    #[test]
    fn s3_catalog_query_reads_an_imported_join_table_without_s3_sources() {
        let engine = DataEngine::open_in_memory().unwrap();
        engine.import_result(ids("federated", "dim_documento", &[7])).unwrap();
        let request = |sql: &str| S3CatalogQueryRequest {
            operation_id: "s3-local-only".into(), workspace_id: "s3-local-only".into(), sources: vec![],
            region: String::new(), endpoint: None, access_key_id: None, secret_access_key: None,
            sql: sql.into(), limit: 1000, refresh_linked: false,
        };
        let result = engine.query_s3_catalog(request("SELECT * from \"local\".\"dim_documento\"")).unwrap();
        assert_eq!(result.rows, vec![vec![JsonValue::from(7)]]);
        // The local DuckDB tab writes the imported table without the local schema; the S3 query must accept that too.
        let unqualified = engine.query_s3_catalog(request(
            "WITH dim_Documento AS (select * from \"dim_documento\") SELECT d.id FROM (SELECT 7 AS id) m LEFT JOIN dim_Documento d ON d.id = m.id",
        )).unwrap();
        assert_eq!(unqualified.rows, vec![vec![JsonValue::from(7)]]);
        let error = engine.query_s3_catalog(request("SELECT 1")).unwrap_err();
        assert!(error.contains("no S3 catalog table or local dataset"), "{error}");
    }

    #[test]
    fn imports_s3_formats_with_bounded_local_selections() {
        if std::env::var("OMNI_SQL_RUN_S3_INTEGRATION").as_deref() != Ok("1") { return; }
        let engine = DataEngine::open_in_memory().unwrap();
        let endpoint = std::env::var("OMNI_SQL_TEST_S3_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:9000".into());
        for (index, (format, uri)) in [
            (S3Format::Csv, "s3://omni-test/csv/orders.csv"),
            (S3Format::Parquet, "s3://omni-test/parquet/orders.parquet"),
            (S3Format::Delta, "s3://omni-test/delta/orders"),
            (S3Format::Iceberg, "s3://omni-test/iceberg/orders/metadata/current.metadata.json"),
        ].into_iter().enumerate() {
            let dataset = engine.import_s3(S3ImportRequest {
                operation_id: format!("s3-import-{index}"), workspace_id: "s3-imports".into(),
                name: format!("orders_{index}"), uri: uri.into(), format, region: "us-east-1".into(),
                table_schema: None, table_name: None, catalog: None,
                endpoint: Some(endpoint.clone()), access_key_id: Some("omni_test".into()),
                secret_access_key: Some("omni_test_secret".into()),
                selection: ImportSelection::FirstN { rows: 2 },
            }).unwrap_or_else(|error| panic!("{uri}: {error}"));
            assert_eq!(dataset.row_count, 2, "{uri}");
            assert!(matches!(dataset.coverage, DatasetCoverage::Sampled));
            assert_eq!(dataset.source_uri.as_deref(), Some(uri));
        }
        let sampled = engine.import_s3(S3ImportRequest {
            operation_id: "s3-reservoir".into(), workspace_id: "s3-imports".into(),
            name: "reservoir_orders".into(), uri: "s3://omni-test/parquet/orders.parquet".into(),
            format: S3Format::Parquet, region: "us-east-1".into(), endpoint: Some(endpoint),
            table_schema: None, table_name: None, catalog: None,
            access_key_id: Some("omni_test".into()), secret_access_key: Some("omni_test_secret".into()),
            selection: ImportSelection::Reservoir { rows: 2, seed: 42 },
        }).unwrap();
        assert_eq!(sampled.row_count, 2);
        assert!(matches!(sampled.coverage, DatasetCoverage::Sampled));
    }

    #[test]
    fn imports_s3_catalog_query_with_bounded_selection_and_cleans_staging() {
        if std::env::var("OMNI_SQL_RUN_S3_INTEGRATION").as_deref() != Ok("1") { return; }
        let engine = DataEngine::open_in_memory().unwrap();
        for (index, selection) in [ImportSelection::Full, ImportSelection::FirstN { rows: 1 },
            ImportSelection::Reservoir { rows: 1, seed: 42 }].into_iter().enumerate() {
            let dataset = engine.import_s3_catalog(S3CatalogImportRequest {
                query: S3CatalogQueryRequest {
                    operation_id: format!("catalog-import-{index}"), workspace_id: "s3-integration".into(),
                    sources: vec![S3CatalogSource {
                        schema: "orders".into(), name: "sales".into(), uri: "s3://omni-test/csv/orders.csv".into(),
                        format: S3Format::Csv, table_schema: None, table_name: None, catalog: None,
                    }],
                    region: "us-east-1".into(),
                    endpoint: Some(std::env::var("OMNI_SQL_TEST_S3_ENDPOINT").unwrap_or_else(|_| "http://127.0.0.1:9000".into())),
                    access_key_id: Some("omni_test".into()), secret_access_key: Some("omni_test_secret".into()),
                    sql: "SELECT id, amount FROM orders.sales WHERE id >= 2 ORDER BY id".into(), limit: 1000, refresh_linked: false,
                },
                name: format!("catalog_orders_{index}"), selection,
            }).unwrap();
            assert_eq!(dataset.workspace_id, "local-duckdb");
            assert_eq!(dataset.row_count, if index == 0 { 2 } else { 1 });
            let result = engine.query(QueryRequest {
                operation_id: format!("catalog-check-{index}"), workspace_id: "local-duckdb".into(),
                sql: format!("SELECT id, amount FROM {} ORDER BY id", quote_identifier(&dataset.relation_name)), limit: 10,
            }).unwrap();
            assert_eq!(result.rows.len(), dataset.row_count);
            assert!(result.rows.iter().all(|row| row == &vec![JsonValue::from(2), JsonValue::from(20)]
                || row == &vec![JsonValue::from(3), JsonValue::from(30)]));
            if index != 2 { assert_eq!(result.rows[0], vec![JsonValue::from(2), JsonValue::from(20)]); }
            assert!(!std::fs::read_dir(&engine._temp_directory.0).unwrap()
                .any(|entry| entry.unwrap().path().extension().is_some_and(|extension| extension == "parquet")));
        }
    }

    #[test]
    fn local_duckdb_import_survives_restart() {
        let directory = create_temp_directory().unwrap();
        let path = directory.join("local.duckdb");
        {
            let engine = DataEngine::open_persistent(&path).unwrap();
            engine.import_result(ids("local-duckdb", "customers", &[7])).unwrap();
        }
        let reopened = DataEngine::open_persistent(&path).unwrap();
        assert_eq!(reopened.list_datasets("local-duckdb").unwrap().len(), 1);
        let result = reopened.query(QueryRequest {
            operation_id: "persistent-query".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT id FROM customers".into(), limit: 10,
        }).unwrap();
        assert_eq!(result.rows, vec![vec![JsonValue::from(7)]]);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn changing_the_memory_limit_reopens_the_local_engine_without_losing_datasets() {
        let directory = create_temp_directory().unwrap();
        let path = directory.join("local.duckdb");
        let engine = DataEngine::open_persistent(&path).unwrap();
        engine.import_result(ids("local-duckdb", "customers", &[7])).unwrap();
        assert_eq!(engine.memory_limit_mb(), DEFAULT_MEMORY_LIMIT_MB);
        assert!(engine.set_memory_limit_mb(MIN_MEMORY_LIMIT_MB - 1).is_err());
        assert!(engine.set_memory_limit_mb(MAX_MEMORY_LIMIT_MB + 1).is_err());
        assert_eq!(engine.set_memory_limit_mb(2048).unwrap(), 2048);
        assert_eq!(engine.memory_limit_mb(), 2048);
        let applied = engine.query(QueryRequest {
            operation_id: "memory-setting".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT current_setting('memory_limit') AS memory_limit".into(), limit: 1,
        }).unwrap();
        // DuckDB reports the limit in binary units (2048 MB = 1.9 GiB).
        assert_eq!(applied.rows, vec![vec![JsonValue::from("1.9 GiB")]]);
        let result = engine.query(QueryRequest {
            operation_id: "memory-query".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT id FROM customers".into(), limit: 10,
        }).unwrap();
        assert_eq!(result.rows, vec![vec![JsonValue::from(7)]]);
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn persistent_registry_tracks_rename_drop_and_temporary_datasets() {
        let directory = create_temp_directory().unwrap();
        let path = directory.join("local.duckdb");
        {
            let engine = DataEngine::open_persistent(&path).unwrap();
            let mut durable = request("local-duckdb");
            durable.name = "original".into();
            let durable = engine.import_result(durable).unwrap();
            engine.rename_dataset("local-duckdb", &durable.id, "renamed").unwrap();
            let mut temporary = request("federated");
            temporary.name = "temporary".into();
            let temporary = engine.import_result(temporary).unwrap();
            engine.rename_dataset("federated", &temporary.id, "changed_temp").unwrap();
            let csv_path = directory.join("temporary.csv");
            std::fs::write(&csv_path, "id\n1\n").unwrap();
            engine.import_file(FileImportRequest { delimiter: None,
                operation_id: "temporary-file-import".into(), workspace_id: "federated".into(),
                name: "csv_temp".into(), path: csv_path, format: FileFormat::Csv,
                selection: ImportSelection::Full,
            }).unwrap();
            assert_eq!(engine.list_datasets("federated").unwrap().len(), 2);
        }
        {
            let engine = DataEngine::open_persistent(&path).unwrap();
            let durable = engine.list_datasets("local-duckdb").unwrap();
            assert_eq!(durable.len(), 1);
            assert_eq!(durable[0].relation_name, "renamed");
            assert!(engine.list_datasets("federated").unwrap().is_empty());
            assert!(engine.drop_dataset("local-duckdb", &durable[0].id).unwrap());
        }
        let engine = DataEngine::open_persistent(&path).unwrap();
        assert!(engine.list_datasets("local-duckdb").unwrap().is_empty());
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn document_decimals_and_dates_get_their_types() {
        use arrow::array::StringArray;
        use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
        let field = |name: &str, db_type: &str| Field::new(name, DataType::Utf8, true).with_metadata(std::collections::HashMap::from([("db_type".to_string(), db_type.to_string())]));
        let schema = Arc::new(Schema::new(vec![field("v", "DECIMAL128"), field("d", "TIMESTAMP"), field("odd", "DECIMAL128"), field("when", "TIMESTAMP")]));
        let batch = |v: [Option<&str>; 2], d: [Option<&str>; 2], odd: [Option<&str>; 2], when: [Option<&str>; 2]| {
            RecordBatch::try_new(schema.clone(), vec![Arc::new(StringArray::from(v.to_vec())), Arc::new(StringArray::from(d.to_vec())), Arc::new(StringArray::from(odd.to_vec())), Arc::new(StringArray::from(when.to_vec()))]).unwrap()
        };
        let batches = vec![
            batch([Some("29.90"), None], [Some("2024-01-02T03:04:05Z"), None], [Some("1"), Some("NaN")], [Some("2024-01-02"), None]),
            batch([Some("-5.125"), Some("7")], [Some("2024-01-02T03:04:05.250Z"), None], [None, None], [None, None]),
        ];
        let (typed, batches) = type_document_text(schema.clone(), batches).unwrap();
        assert_eq!(exact_decimal_target(typed.field(0)), Some(DataType::Decimal128(18, 3)));
        assert_eq!(typed.field(1).data_type(), &DataType::Timestamp(TimeUnit::Microsecond, None));
        // A value that is not a plain number or a UTC date keeps the column as text.
        assert_eq!(exact_decimal_target(typed.field(2)), None);
        assert_eq!(typed.field(3).data_type(), &DataType::Utf8);
        for b in batches {
            conform_batch(b).unwrap();
        }
    }

    #[test]
    fn clear_removes_only_the_requested_workspace_after_restart() {
        let directory = create_temp_directory().unwrap();
        let path = directory.join("local.duckdb");
        {
            let engine = DataEngine::open_persistent(&path).unwrap();
            engine.import_result(request("workspace-a")).unwrap();
            engine.import_result(request("workspace-b")).unwrap();
            let handle = engine.start_query(QueryStartRequest {
                operation_id: "clear-result".into(), workspace_id: "workspace-a".into(),
                sql: "SELECT * FROM orders".into(),
            }).unwrap();
            assert_eq!(engine.clear("workspace-a").unwrap(), 2);
            assert!(engine.list_datasets("workspace-a").unwrap().is_empty());
            assert!(!engine.drop_result_handle("workspace-a", &handle.id).unwrap());
            assert_eq!(engine.list_datasets("workspace-b").unwrap().len(), 1);
        }
        let engine = DataEngine::open_persistent(&path).unwrap();
        assert!(engine.list_datasets("workspace-a").unwrap().is_empty());
        assert_eq!(engine.list_datasets("workspace-b").unwrap().len(), 1);
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn text_decimals_with_a_typed_precision_become_decimal_columns() {
        use arrow::array::StringArray;
        use arrow::datatypes::{DataType, Field, Schema};
        let typed = |name: &str, db_type: &str| Field::new(name, DataType::Utf8, true)
            .with_metadata(HashMap::from([("db_type".to_string(), db_type.to_string())]));
        let schema = Arc::new(Schema::new(vec![typed("price", "NUMBER(10,2)"), typed("plain", "numeric")]));
        let batch = RecordBatch::try_new(schema.clone(), vec![
            Arc::new(StringArray::from(vec![Some("12.50"), Some("99999999.99"), None])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("1.5"), Some("2"), None])),
        ]).unwrap();
        let engine = DataEngine::open_in_memory().unwrap();
        let mut request = result_request("local-duckdb", "prices", vec![("x", Arc::new(StringArray::from(vec!["x"])) as ArrayRef)]);
        request.schema = schema;
        request.batches = vec![batch];
        let dataset = engine.import_result(request).unwrap();
        assert_eq!(dataset.columns.iter().map(|c| c.data_type.as_str()).collect::<Vec<_>>(), ["DECIMAL(10,2)", "VARCHAR"]);
        let result = engine.query(QueryRequest {
            operation_id: "decimal-sum".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT sum(price)::VARCHAR, max(plain) FROM prices".into(), limit: 10,
        }).unwrap();
        assert_eq!(result.rows[0], vec![JsonValue::from("100000012.49"), JsonValue::from("2")]);
    }

    #[test]
    fn preserves_exact_values_across_snapshot_import_and_query() {
        let engine = DataEngine::open_in_memory().unwrap();
        use arrow::array::{BinaryArray, Decimal128Array, Int64Array, StringArray, TimestampMicrosecondArray};
        // 2026-09-25T12:34:56.123456+03:00
        let occurred = chrono::DateTime::parse_from_rfc3339("2026-09-25T12:34:56.123456+03:00").unwrap().timestamp_micros();
        engine.import_result(result_request("local-duckdb", "exact_values", vec![
            ("amount", Arc::new(Decimal128Array::from(vec![Some(1_234_567_890_123_456_789_012_345_678_i128)]).with_precision_and_scale(30, 8).unwrap()) as ArrayRef),
            ("identifier", Arc::new(Int64Array::from(vec![9_007_199_254_740_993_i64]))),
            ("payload", Arc::new(BinaryArray::from(vec![&[0_u8, 127, 255][..]]))),
            ("occurred_at", Arc::new(TimestampMicrosecondArray::from(vec![occurred]).with_timezone("+03:00"))),
            ("optional", Arc::new(StringArray::from(vec![None::<&str>]))),
        ])).unwrap();
        let result = engine.query(QueryRequest {
            operation_id: "exact-values-query".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT * FROM exact_values".into(), limit: 10,
        }).unwrap();
        assert_eq!(result.rows[0], vec![
            JsonValue::from("12345678901234567890.12345678"),
            JsonValue::from("9007199254740993"),
            serde_json::json!([0, 127, 255]),
            // The same instant, kept as TIMESTAMPTZ and shown in UTC.
            JsonValue::from("2026-09-25 09:34:56.123456"),
            JsonValue::Null,
        ]);
    }

    #[test]
    fn duckdb_can_sample_each_local_input_with_a_repeatable_seed() {
        let engine = DataEngine::open_in_memory().unwrap();
        engine.import_result(ids("local-duckdb", "orders", &(0..20).collect::<Vec<_>>())).unwrap();
        let sql = "SELECT id FROM orders USING SAMPLE reservoir(3 ROWS) REPEATABLE (42) ORDER BY id";
        let first = engine.query(QueryRequest {
            operation_id: "sample-query-1".into(), workspace_id: "local-duckdb".into(),
            sql: sql.into(), limit: 10,
        }).unwrap();
        let second = engine.query(QueryRequest {
            operation_id: "sample-query-2".into(), workspace_id: "local-duckdb".into(),
            sql: sql.into(), limit: 10,
        }).unwrap();
        assert_eq!(first.rows.len(), 3);
        assert_eq!(first.rows, second.rows);
    }

    #[test]
    fn previews_nested_struct_and_list_without_losing_decimal_precision() {
        let engine = DataEngine::open_in_memory().unwrap();
        let result = engine.query(QueryRequest {
            operation_id: "nested-preview".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT {'estado': 'SP', 'quantidade': 12.34::DECIMAL(10,2), 'detalhes': {'codigo': 'ABC'}, 'itens': [1, 2]} AS dados".into(),
            limit: 10,
        }).unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!({
            "estado": "SP", "quantidade": "12.34", "detalhes": {"codigo": "ABC"}, "itens": [1, 2]
        }));
        assert_eq!(result.columns[0].data_type, "Struct");
    }

    #[test]
    fn previews_timestamp_and_logical_column_types() {
        let engine = DataEngine::open_in_memory().unwrap();
        let result = engine.query(QueryRequest {
            operation_id: "typed-preview".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT TIMESTAMP '2024-12-23 12:00:00.123456' AS data_evento, '550e8400-e29b-41d4-a716-446655440000'::UUID AS id, DATE '2024-12-23' AS dia, TIME '12:00:00.123456' AS hora".into(),
            limit: 10,
        }).unwrap();
        assert_eq!(result.columns[0].data_type, "Timestamp");
        assert_eq!(result.columns[1].data_type, "Uuid");
        assert_eq!(result.rows[0][0], "2024-12-23 12:00:00.123456");
        assert_eq!(result.rows[0][2], "2024-12-23");
        assert_eq!(result.rows[0][3], "12:00:00.123456");
    }

    #[test]
    fn maps_arrow_struct_with_decimal_to_duckdb() {
        use arrow::datatypes::{DataType, Field};
        let data_type = DataType::Struct(vec![
            Arc::new(Field::new("estado", DataType::Utf8, true)),
            Arc::new(Field::new("quantidade", DataType::Decimal128(10, 4), true)),
            Arc::new(Field::new("id_origem", DataType::Int32, true)),
        ].into());
        let sql_type = arrow_type_to_sql(&data_type).unwrap();
        assert_eq!(sql_type, "STRUCT(\"estado\" VARCHAR, \"quantidade\" DECIMAL(10,4), \"id_origem\" INTEGER)");
        let engine = DataEngine::open_in_memory().unwrap();
        engine.lock().unwrap().connection.execute_batch(&format!("CREATE TABLE nested (dados {sql_type})")).unwrap();
    }

    /// Downloads DuckDB's `excel` extension on its first run.
    #[test]
    fn imports_and_previews_excel_sheets() {
        let directory = create_temp_directory().unwrap();
        // Browsers name a second download like this; `[1]` is also a glob.
        let path = directory.join("sales[1].xlsx");
        let writer = open_file_reader("Excel", "excel", DEFAULT_MEMORY_LIMIT).unwrap();
        writer.execute_batch(&format!(
            "COPY (SELECT * FROM (VALUES ('007', 1.5, DATE '2026-01-31'), ('O''Hara', NULL, NULL)) t(code, amount, day)) TO '{}' (FORMAT xlsx, HEADER true, SHEET 'Q1 ''26')",
            path.to_string_lossy().replace('\'', "''")
        )).unwrap();
        let preview = preview_excel(&path, &ExcelOptions::default()).unwrap();
        assert_eq!(preview.columns, ["code", "amount", "day"]);
        assert_eq!(preview.rows[0], [Some("007".into()), Some("1.5".into()), Some("2026-01-31".into())]);
        assert_eq!(preview.rows[1], [Some("O'Hara".into()), None, None]);
        assert!(!preview.rows_more_available);

        let engine = DataEngine::open_in_memory().unwrap();
        let import = |options: ExcelOptions| engine.import_excel(ExcelImportRequest {
            operation_id: "excel".into(), workspace_id: "local-duckdb".into(), name: "sales".into(), path: path.clone(), options,
        });
        let dataset = import(ExcelOptions { sheet: Some("Q1 '26".into()), ..Default::default() }).unwrap();
        assert_eq!(dataset.columns.iter().map(|c| c.data_type.as_str()).collect::<Vec<_>>(), ["VARCHAR", "DOUBLE", "DATE"]);
        assert_eq!((dataset.row_count, dataset.source_uri.as_deref()), (2, Some(path.to_string_lossy().as_ref())));
        let part = import(ExcelOptions { range: Some("A2:B3".into()), header: Some(false), ..Default::default() }).unwrap();
        assert_eq!((part.columns.len(), part.row_count, part.relation_name.as_str()), (2, 2, "sales_2"));
        // The error names the sheets there are.
        let missing = import(ExcelOptions { sheet: Some("Q2".into()), ..Default::default() }).unwrap_err();
        assert!(missing.contains("Q1 '26"), "{missing}");
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn imports_tab_separated_and_json_lines_files() {
        let directory = create_temp_directory().unwrap();
        let engine = DataEngine::open_in_memory().unwrap();
        for (file, text, format, delimiter) in [
            ("a.tsv", "id\tname\n1\tAda\n", FileFormat::Csv, Some("\t")),
            ("a.jsonl", "{\"id\":1,\"name\":\"Ada\"}\n", FileFormat::Json, None),
            ("a.ndjson", "{\"id\":1,\"name\":\"Ada\"}\n", FileFormat::Json, None),
        ] {
            let path = directory.join(file);
            std::fs::write(&path, text).unwrap();
            let dataset = engine.import_file(FileImportRequest { delimiter: delimiter.map(str::to_string),
                operation_id: "lines".into(), workspace_id: "local-duckdb".into(), name: file.into(), path, format, selection: ImportSelection::Full,
            }).unwrap();
            assert_eq!((dataset.columns.len(), dataset.row_count), (2, 1), "{file}");
        }
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn imports_json_into_local_duckdb() {
        let directory = create_temp_directory().unwrap();
        let path = directory.join("customers.json");
        std::fs::write(&path, "[{\"id\":1,\"name\":\"Ada\"},{\"id\":2,\"name\":\"Lin\"}]").unwrap();
        let engine = DataEngine::open_in_memory().unwrap();
        let dataset = engine.import_file(FileImportRequest { delimiter: None,
            operation_id: "json-import".into(), workspace_id: "local-duckdb".into(), name: "customers".into(),
            path: path.clone(), format: FileFormat::Json, selection: ImportSelection::Full,
        }).unwrap();
        assert_eq!(dataset.row_count, 2);
        assert_eq!(dataset.source_uri.as_deref(), Some(path.to_string_lossy().as_ref()));
        let result = engine.query(QueryRequest {
            operation_id: "json-query".into(), workspace_id: "local-duckdb".into(),
            sql: "SELECT name FROM customers WHERE id = 2".into(), limit: 10,
        }).unwrap();
        assert_eq!(result.rows, vec![vec![JsonValue::from("Lin")]]);
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }
    use arrow::array::ArrayRef;
    use std::{sync::Arc, time::Duration};

    pub(crate) fn result_request(workspace_id: &str, name: &str, columns: Vec<(&str, ArrayRef)>) -> ImportResultRequest {
        let batch = RecordBatch::try_from_iter(columns.into_iter().map(|(name, array)| (name.to_string(), array))).unwrap();
        ImportResultRequest {
            operation_id: format!("import-{name}"),
            workspace_id: workspace_id.to_string(),
            name: name.to_string(),
            schema: batch.schema(),
            batches: vec![batch],
            rows_more_available: false,
            source_connection_id: None,
            source_sql: None,
            selection: ImportSelection::Full,
        }
    }

    /// One INTEGER column `id`.
    pub(crate) fn ids(workspace_id: &str, name: &str, values: &[i32]) -> ImportResultRequest {
        result_request(workspace_id, name, vec![("id", Arc::new(arrow::array::Int32Array::from(values.to_vec())) as ArrayRef)])
    }

    /// A truncated grid result: `id` BIGINT and `amount` DECIMAL(18,2).
    fn request(workspace_id: &str) -> ImportResultRequest {
        let mut request = result_request(workspace_id, "Orders", vec![
            ("id", Arc::new(arrow::array::Int64Array::from(vec![1_i64])) as ArrayRef),
            ("amount", Arc::new(arrow::array::Decimal128Array::from(vec![1025_i128]).with_precision_and_scale(18, 2).unwrap())),
        ]);
        request.operation_id = "import-1".into();
        request.rows_more_available = true;
        request.source_connection_id = Some("connection-1".into());
        request.source_sql = Some("SELECT id, amount FROM orders".into());
        request
    }

    fn source_request(selection: ImportSelection) -> SourceImportRequest {
        SourceImportRequest {
            operation_id: "source-import-1".into(),
            workspace_id: "workspace-stream".into(),
            name: "Streamed rows".into(),
            connection_id: "connection-1".into(),
            sql: "SELECT id FROM generated_rows".into(),
            selection,
            read_only: false,
        }
    }

    /// Source connections backed by a DuckDB database: each stream runs the
    /// SQL there and yields its Arrow batches. `fail_after` cuts streams
    /// short with an error, like a dropped connection.
    pub(crate) struct DuckSources {
        pub source: Mutex<Connection>,
        pub received: Mutex<Vec<String>>,
        pub fail_after: Mutex<Option<usize>>,
        /// Type names reported as the connection's own (`db_type`), by column.
        pub db_types: Mutex<HashMap<String, String>>,
    }

    impl DuckSources {
        pub(crate) fn new(setup: &str) -> Arc<Self> {
            let source = Connection::open_in_memory().unwrap();
            source.execute_batch(setup).unwrap();
            Arc::new(Self { source: Mutex::new(source), received: Mutex::new(Vec::new()), fail_after: Mutex::new(None), db_types: Mutex::new(HashMap::new()) })
        }
    }

    impl Sources for DuckSources {
        fn stream(&self, _operation_id: &str, _connection_id: &str, sql: &str, _read_only: bool) -> Result<SourceStream, String> {
            self.received.lock().unwrap().push(sql.to_string());
            let source = self.source.lock().unwrap();
            let mut statement = source.prepare(sql).map_err(|error| error.to_string())?;
            let arrow = statement.query_arrow([]).map_err(|error| error.to_string())?;
            let db_types = self.db_types.lock().unwrap();
            let schema = arrow.get_schema();
            let schema = Arc::new(arrow::datatypes::Schema::new(schema.fields().iter().map(|field| {
                let field = field.as_ref().clone();
                match db_types.get(&field.name().to_ascii_uppercase()) {
                    Some(db_type) => field.with_metadata(HashMap::from([("db_type".to_string(), db_type.clone())])),
                    None => field,
                }
            }).collect::<Vec<_>>()));
            let mut batches = arrow.map(Ok).collect::<Vec<Result<RecordBatch, String>>>();
            if let Some(count) = *self.fail_after.lock().unwrap() {
                batches.truncate(count);
                batches.push(Err("connection closed".into()));
            }
            Ok(SourceStream { schema, batches: Box::new(batches.into_iter()) })
        }
        fn cancel(&self, _operation_id: &str) {}
        fn mongo_source(&self, _connection_id: &str, _sql: &str, _explain: bool) -> Result<Option<MongoSqlSource>, String> {
            Err("not a MongoDB connection".into())
        }
        fn mongo_credentials(&self, _connection_id: &str) -> Result<MongoCredentials, String> {
            Err("not a MongoDB connection".into())
        }
    }

    /// `generated_rows(id BIGINT)` with `rows` rows.
    fn rows_source(rows: usize) -> Arc<DuckSources> {
        DuckSources::new(&format!("CREATE TABLE generated_rows AS SELECT range::BIGINT AS id FROM range({rows})"))
    }

    fn engine_with(sources: Arc<DuckSources>) -> DataEngine {
        let engine = DataEngine::open_in_memory().unwrap();
        engine.set_sources(sources);
        engine
    }

    #[test]
    fn opens_an_in_memory_database_and_runs_a_query() {
        let engine = DataEngine::open_in_memory().unwrap();
        assert_eq!(engine.smoke_query().unwrap(), 1);
    }

    #[test]
    fn streams_a_full_source_larger_than_the_grid_limit_directly_into_duckdb() {
        let engine = engine_with(rows_source(MAX_SNAPSHOT_ROWS + 25));
        let dataset = engine.import_source(source_request(ImportSelection::Full)).unwrap();
        assert_eq!(dataset.row_count, MAX_SNAPSHOT_ROWS + 25);
        assert!(matches!(dataset.coverage, DatasetCoverage::Complete));
        assert!(dataset.source_started_at_ms.unwrap() <= dataset.source_finished_at_ms.unwrap());
        let result = engine.query(QueryRequest {
            operation_id: "source-count".into(),
            workspace_id: "workspace-stream".into(),
            sql: format!("SELECT count(*) FROM {}", dataset.relation_name),
            limit: 1,
        }).unwrap();
        assert_eq!(result.rows, vec![vec![JsonValue::from((MAX_SNAPSHOT_ROWS + 25) as i64)]]);
    }

    #[test]
    fn streamed_source_provenance_survives_restart() {
        let directory = create_temp_directory().unwrap();
        let path = directory.join("source.duckdb");
        let engine = DataEngine::open_persistent(&path).unwrap();
        engine.set_sources(rows_source(2));
        let imported = engine.import_source(source_request(ImportSelection::Full)).unwrap();
        drop(engine);
        let reopened = DataEngine::open_persistent(&path).unwrap();
        let saved = reopened.list_datasets("workspace-stream").unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].source_connection_id, imported.source_connection_id);
        assert_eq!(saved[0].source_sql, imported.source_sql);
        assert_eq!(saved[0].source_started_at_ms, imported.source_started_at_ms);
        assert_eq!(saved[0].source_finished_at_ms, imported.source_finished_at_ms);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_failed_source_stream_publishes_nothing_and_allows_another_import() {
        let sources = rows_source(5_000);
        *sources.fail_after.lock().unwrap() = Some(1);
        let engine = engine_with(sources.clone());
        let error = engine.import_source(source_request(ImportSelection::Full)).unwrap_err();
        assert!(error.contains("connection closed"), "{error}");
        assert!(engine.list_datasets("workspace-stream").unwrap().is_empty());

        *sources.fail_after.lock().unwrap() = None;
        let dataset = engine.import_source(source_request(ImportSelection::Full)).unwrap();
        assert_eq!(dataset.row_count, 5_000);
        assert_eq!(engine.list_datasets("workspace-stream").unwrap().len(), 1);
    }

    #[test]
    fn imports_typed_source_stream_without_losing_exact_or_structured_values() {
        let engine = engine_with(DuckSources::new("CREATE TABLE generated_rows AS SELECT
            12345678901234567890.12345678::DECIMAL(30,8) AS exact,
            9007199254740993::BIGINT AS large,
            TIMESTAMPTZ '2026-09-25 14:03:12.123456-03:00' AS event_time,
            '\\x00\\x7F\\xFF'::BLOB AS payload,
            '{\"estado\": \"SP\", \"ativo\": true}' AS details,
            NULL::VARCHAR AS missing"));
        let mut request = source_request(ImportSelection::Full);
        request.sql = "SELECT * FROM generated_rows".into();
        let dataset = engine.import_source(request).unwrap();
        assert!(matches!(dataset.coverage, DatasetCoverage::Complete));
        let result = engine.query(QueryRequest {
            operation_id: "typed-source-read".into(), workspace_id: "workspace-stream".into(),
            sql: format!("SELECT exact::VARCHAR, large::VARCHAR, event_time = TIMESTAMPTZ '2026-09-25 17:03:12.123456+00',
                payload = '\\x00\\x7F\\xFF'::BLOB, details, missing IS NULL FROM {}", dataset.relation_name), limit: 10,
        }).unwrap();
        assert_eq!(result.rows[0], vec![
            JsonValue::from("12345678901234567890.12345678"),
            JsonValue::from("9007199254740993"),
            JsonValue::Bool(true),
            JsonValue::Bool(true),
            JsonValue::from("{\"estado\": \"SP\", \"ativo\": true}"),
            JsonValue::Bool(true),
        ]);
    }

    #[test]
    fn failed_export_publish_restores_the_previous_file() {
        let directory = create_temp_directory().unwrap();
        let destination = directory.join("result.csv");
        std::fs::write(&destination, "original\n").unwrap();
        assert!(publish_export_file(&directory.join("missing.part"), &destination).is_err());
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "original\n");
        let old_provenance = directory.join("result.csv.omni.json");
        std::fs::write(&old_provenance, "old metadata").unwrap();
        let new_data = directory.join("new.part");
        std::fs::write(&new_data, "new data").unwrap();
        assert!(publish_export_bundle(&new_data, &destination, &directory.join("missing-metadata.part"), &old_provenance).is_err());
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "original\n");
        assert_eq!(std::fs::read_to_string(&old_provenance).unwrap(), "old metadata");
        std::fs::remove_file(&old_provenance).unwrap();
        let engine = DataEngine::open_in_memory().unwrap();
        engine.import_result(request("workspace-files")).unwrap();
        std::fs::create_dir(&old_provenance).unwrap();
        assert!(engine.export_query(ExportRequest { delimiter: None,
            operation_id: "export-blocked-provenance".into(), workspace_id: "workspace-files".into(),
            sql: "SELECT 1".into(), path: destination.clone(), format: ExportFormat::Csv,
        }).is_err());
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "original\n");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn imports_only_the_requested_first_rows_from_a_source_stream() {
        let engine = engine_with(rows_source(100));
        let dataset = engine
            .import_source(source_request(ImportSelection::FirstN { rows: 3 }))
            .unwrap();

        assert_eq!(dataset.row_count, 3);
        assert_eq!(dataset.scanned_rows, 3);
        assert!(matches!(dataset.coverage, DatasetCoverage::Sampled));
        assert_eq!(dataset.source_total, None);
        let result = engine.query(QueryRequest {
            operation_id: "first-rows".into(),
            workspace_id: "workspace-stream".into(),
            sql: format!("SELECT id FROM {} ORDER BY id", dataset.relation_name),
            limit: 10,
        }).unwrap();
        assert_eq!(result.rows, vec![
            vec![JsonValue::from(0)],
            vec![JsonValue::from(1)],
            vec![JsonValue::from(2)],
        ]);
    }

    #[test]
    fn imports_a_repeatable_reservoir_sample_from_a_source_stream() {
        let engine = engine_with(rows_source(100));
        let selection = ImportSelection::Reservoir { rows: 10, seed: 42 };
        let dataset = engine
            .import_source(source_request(selection.clone()))
            .unwrap();

        assert_eq!(dataset.row_count, 10);
        assert_eq!(dataset.scanned_rows, 100);
        assert_eq!(dataset.source_total, Some(100));
        assert!(matches!(dataset.coverage, DatasetCoverage::Sampled));
        let result = engine.query(QueryRequest {
            operation_id: "reservoir-rows".into(),
            workspace_id: "workspace-stream".into(),
            sql: format!("SELECT id FROM {}", dataset.relation_name),
            limit: 20,
        }).unwrap();
        let ids = result.rows.iter().map(|row| row[0].as_i64().unwrap()).collect::<HashSet<_>>();
        assert_eq!(ids.len(), 10);
        assert!(ids.iter().all(|id| (0..100).contains(id)));
        // The same seed picks the same rows; another seed, others.
        let again = engine.import_source(source_request(selection)).unwrap();
        let other = engine.import_source(source_request(ImportSelection::Reservoir { rows: 10, seed: 7 })).unwrap();
        let read = |name: &str| engine.query(QueryRequest {
            operation_id: format!("reservoir-{name}"), workspace_id: "workspace-stream".into(),
            sql: format!("SELECT id FROM {name}"), limit: 20,
        }).unwrap().rows.iter().map(|row| row[0].as_i64().unwrap()).collect::<HashSet<_>>();
        assert_eq!(read(&again.relation_name), ids);
        assert_ne!(read(&other.relation_name), ids);
    }

    #[test]
    #[ignore = "five-million-row throughput benchmark; run explicitly on release candidates"]
    fn benchmarks_five_million_streamed_rows_without_grid_materialization() {
        let rows = 5_000_000;
        let engine = engine_with(rows_source(rows));
        let started = std::time::Instant::now();
        let dataset = engine.import_source(source_request(ImportSelection::Full)).unwrap();
        assert_eq!(dataset.row_count, rows);
        eprintln!("five-million-row import: {:?}, {} bytes", started.elapsed(), dataset.approximate_bytes);
    }

    #[test]
    #[ignore = "wide-row resource benchmark; run explicitly on release candidates"]
    fn benchmarks_wide_rows_in_a_persistent_database() {
        let directory = create_temp_directory().unwrap();
        let path = directory.join("wide.duckdb");
        let engine = DataEngine::open_persistent(&path).unwrap();
        engine.set_sources(DuckSources::new("CREATE TABLE generated_rows AS SELECT range AS id, repeat(md5(range::VARCHAR), 256) AS payload FROM range(20000)"));
        let started = std::time::Instant::now();
        let dataset = engine.import_source(source_request(ImportSelection::Full)).unwrap();
        assert_eq!(dataset.row_count, 20_000);
        drop(engine);
        let disk_bytes = std::fs::metadata(&path).unwrap().len();
        eprintln!("wide-row import: {:?}, {} encoded bytes, {} DuckDB bytes", started.elapsed(), dataset.approximate_bytes, disk_bytes);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn exports_and_reimports_complete_csv_and_parquet_files() {
        let engine = DataEngine::open_in_memory().unwrap();
        let dataset = engine.import_result(request("workspace-files")).unwrap();
        let base = std::env::temp_dir().join(format!("omni-sql-test-{}", random_id().unwrap()));
        let csv_path = base.with_extension("csv");
        let parquet_path = base.with_extension("parquet");
        let sql = format!("SELECT id, amount FROM {}", dataset.relation_name);
        for (operation_id, path, format) in [
            ("export-csv", csv_path.clone(), ExportFormat::Csv),
            ("export-parquet", parquet_path.clone(), ExportFormat::Parquet),
        ] {
            let exported = engine.export_query(ExportRequest { delimiter: None,
                operation_id: operation_id.into(),
                workspace_id: "workspace-files".into(),
                sql: sql.clone(),
                path,
                format,
            }).unwrap();
            assert_eq!(exported.rows, 1);
            assert!(exported.bytes > 0);
            let provenance: JsonValue = serde_json::from_slice(&std::fs::read(&exported.provenance_path).unwrap()).unwrap();
            assert_eq!(provenance["workspaceDatasets"][0]["coverage"], "truncated");
            assert!(provenance.get("sql").is_none());
        }

        let imported_csv = engine.import_file(FileImportRequest { delimiter: None,
            operation_id: "import-csv".into(),
            workspace_id: "workspace-files".into(),
            name: "CSV copy".into(),
            path: csv_path.clone(),
            format: FileFormat::Csv,
            selection: ImportSelection::Full,
        }).unwrap();
        let imported_parquet = engine.import_file(FileImportRequest { delimiter: None,
            operation_id: "import-parquet".into(),
            workspace_id: "workspace-files".into(),
            name: "Parquet copy".into(),
            path: parquet_path.clone(),
            format: FileFormat::Parquet,
            selection: ImportSelection::Full,
        }).unwrap();
        assert_eq!(imported_csv.row_count, 1);
        assert_eq!(imported_parquet.row_count, 1);
        let _ = std::fs::remove_file(csv_path);
        let _ = std::fs::remove_file(parquet_path);
        let _ = std::fs::remove_file(base.with_extension("csv.omni.json"));
        let _ = std::fs::remove_file(base.with_extension("parquet.omni.json"));
    }

    #[test]
    fn csv_delimiters_preview_export_and_import_real_files() {
        let engine = DataEngine::open_in_memory().unwrap();
        let directory = std::env::temp_dir().join(format!("omni-csv-{}", random_id().unwrap()));
        std::fs::create_dir(&directory).unwrap();
        let header = "text;|,\t\"quoted";
        let value = "a;|,\t\"quoted\"\nline\rnext";
        for (index, delimiter) in [",", ";", "\t", "|"].into_iter().enumerate() {
            let path = directory.join(format!("{index}.csv"));
            let exported = engine.export_query(ExportRequest {
                operation_id: format!("csv-export-{index}"), workspace_id: "csv-files".into(),
                sql: format!("SELECT i AS id, '{value}' AS {}, '=1+1' AS {} FROM range(25) AS r(i)", quote_identifier(header), quote_identifier("=formula")),
                path: path.clone(), format: ExportFormat::Csv, delimiter: Some(delimiter.into()),
            }).unwrap();
            assert_eq!(exported.rows, 25);
            let provenance: JsonValue = serde_json::from_slice(&std::fs::read(&exported.provenance_path).unwrap()).unwrap();
            assert_eq!(provenance["csvDelimiter"], delimiter);
            let preview = preview_csv(CsvPreviewRequest { path: path.clone(), delimiter: Some(delimiter.into()) }).unwrap();
            assert_eq!(preview.columns, vec!["id", header, "'=formula"]);
            assert_eq!(preview.rows.len(), 20);
            assert!(preview.rows_more_available);
            assert_eq!(preview.rows[0], vec![Some("0".into()), Some(value.into()), Some("'=1+1".into())]);
            for (sample, selection) in [(false, ImportSelection::Full), (true, ImportSelection::FirstN { rows: 3 })] {
                let dataset = engine.import_file(FileImportRequest {
                    operation_id: format!("csv-import-{index}-{sample}"), workspace_id: "csv-files".into(),
                    name: format!("csv-{index}-{sample}"), path: path.clone(), format: FileFormat::Csv,
                    delimiter: Some(delimiter.into()), selection,
                }).unwrap();
                assert_eq!(dataset.row_count, if sample { 3 } else { 25 });
                let result = engine.query(QueryRequest {
                    operation_id: format!("csv-check-{index}-{sample}"), workspace_id: "csv-files".into(),
                    sql: format!("SELECT * FROM {} ORDER BY id", quote_identifier(&dataset.relation_name)), limit: 30,
                }).unwrap();
                assert_eq!(result.rows[0], vec![serde_json::json!(0), serde_json::json!(value), serde_json::json!("'=1+1")]);
                assert_eq!(result.columns[1].name, header);
                assert!(!result.rows_more_available);
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn csv_import_keeps_leading_zeros() {
        let engine = DataEngine::open_in_memory().unwrap();
        let path = std::env::temp_dir().join(format!("omni-csv-zeros-{}.csv", random_id().unwrap()));
        // The first code with a zero comes after the rows the type is inferred from.
        let rows: String = (0..10_050).map(|n| format!("{},{n},0.5\n", 20_000 + n)).collect();
        std::fs::write(&path, format!("zip,n,ratio\n{rows}01037,0,-0.25\n")).unwrap();
        let dataset = engine.import_file(FileImportRequest { delimiter: None,
            operation_id: "zeros".into(),
            workspace_id: "zeros".into(),
            name: "zeros".into(),
            path: path.clone(),
            format: FileFormat::Csv,
            selection: ImportSelection::Full,
        }).unwrap();
        std::fs::remove_file(path).unwrap();
        let types: Vec<&str> = dataset.columns.iter().map(|c| c.data_type.as_str()).collect();
        assert_eq!(types, ["VARCHAR", "BIGINT", "DOUBLE"]);
        assert_eq!(dataset.row_count, 10_051);
    }

    #[test]
    fn csv_preview_preserves_text_and_bounds_reads_without_creating_datasets() {
        let directory = std::env::temp_dir().join(format!("omni-csv-preview-{}", random_id().unwrap()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("sample.csv");
        std::fs::write(&path, "id;name;empty\r\n001;\"Ada;\"\"Lovelace\"\"\nnext\";\r\n").unwrap();
        let preview = preview_csv(CsvPreviewRequest { path: path.clone(), delimiter: Some(";".into()) }).unwrap();
        assert_eq!(preview.columns, vec!["id", "name", "empty"]);
        assert_eq!(preview.rows, vec![vec![Some("001".into()), Some("Ada;\"Lovelace\"\nnext".into()), None]]);
        assert!(!preview.rows_more_available);
        std::fs::write(&path, "id,name\n").unwrap();
        let preview = preview_csv(CsvPreviewRequest { path: path.clone(), delimiter: None }).unwrap();
        assert!(preview.rows.is_empty());
        assert_eq!(preview.columns, vec!["id", "name"]);
        std::fs::write(&path, "id,name\n1,Ada,extra\n").unwrap();
        assert!(preview_csv(CsvPreviewRequest { path: path.clone(), delimiter: None }).is_err());
        std::fs::write(&path, format!("id,name\n1,{}\n", "x".repeat(1024 * 1024))).unwrap();
        let error = preview_csv(CsvPreviewRequest { path: path.clone(), delimiter: None }).unwrap_err();
        assert!(error.contains("1 MiB"), "{error}");
        std::fs::write(&path, format!("id,name\n{}2,{}\n", "1,Ada\n".repeat(21), "x".repeat(1024 * 1024))).unwrap();
        let preview = preview_csv(CsvPreviewRequest { path, delimiter: None }).unwrap();
        assert_eq!(preview.rows.len(), 20);
        assert!(preview.rows_more_available);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn csv_delimiter_validation_preserves_existing_data_and_legacy_defaults() {
        let engine = DataEngine::open_in_memory().unwrap();
        let directory = std::env::temp_dir().join(format!("omni-csv-invalid-{}", random_id().unwrap()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("original.csv");
        std::fs::write(&path, "id,name\n1,Ada\n").unwrap();
        let legacy: FileImportRequest = serde_json::from_value(serde_json::json!({
            "operationId": "legacy-csv", "workspaceId": "csv-invalid", "name": "legacy",
            "path": path, "format": "csv", "selection": { "mode": "full" },
        })).unwrap();
        assert_eq!(engine.import_file(legacy).unwrap().columns.len(), 2);
        let legacy_export: ExportRequest = serde_json::from_value(serde_json::json!({
            "operationId": "legacy-export", "workspaceId": "csv-invalid", "sql": "SELECT 1",
            "path": path, "format": "csv",
        })).unwrap();
        assert!(legacy_export.delimiter.is_none());
        for delimiter in ["", "||", "\"", "é", "😀", "\0", "\r", "\n", "\x7f"] {
            assert!(engine.import_file(FileImportRequest {
                operation_id: "invalid-import".into(), workspace_id: "csv-invalid".into(), name: "invalid".into(),
                path: path.clone(), format: FileFormat::Csv, delimiter: Some(delimiter.into()), selection: ImportSelection::Full,
            }).unwrap_err().contains("delimiter"));
            assert!(engine.export_query(ExportRequest {
                operation_id: "invalid-export".into(), workspace_id: "csv-invalid".into(), sql: "SELECT 2".into(),
                path: path.clone(), format: ExportFormat::Csv, delimiter: Some(delimiter.into()),
            }).unwrap_err().contains("delimiter"));
            assert!(preview_csv(CsvPreviewRequest { path: path.clone(), delimiter: Some(delimiter.into()) }).unwrap_err().contains("delimiter"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "id,name\n1,Ada\n");
            assert_eq!(engine.list_datasets("csv-invalid").unwrap().len(), 1);
        }
        assert!(validate_csv_delimiter(Some(";"), false).unwrap_err().contains("only supported for CSV"));
        assert_eq!(validate_csv_delimiter(Some(" "), true).unwrap(), b' ');
        assert_eq!(validate_csv_delimiter(Some("'"), true).unwrap(), b'\'');
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn restricts_a_reader_whose_spill_directory_staging_already_used() {
        let engine = DataEngine::open_in_memory().unwrap();
        let spill = engine.remote_spill_directory().unwrap();
        let path = spill.0.to_str().unwrap().replace('\'', "''");
        let remote = Connection::open_in_memory().unwrap();
        // Staging a large linked or local table spills before the reader is restricted.
        remote.execute_batch(&format!("SET threads = 2; SET memory_limit = '64MB'; SET temp_directory = '{path}';\
            CREATE TABLE staged AS SELECT i, repeat('x', 100) AS pad FROM range(2000000) t(i);")).unwrap();
        let rows: i64 = remote.query_row("SELECT count(*) FROM (SELECT * FROM staged ORDER BY pad, i DESC)", [], |row| row.get(0)).unwrap();
        assert_eq!(rows, 2_000_000);
        let error = restrict_remote_reader(&remote, Some(&spill.0), "64MB").unwrap_err();
        assert!(error.contains("temporary directory"), "{error}");
        restrict_remote_reader(&remote, None, "64MB").unwrap();
        assert!(remote.execute_batch("SET enable_external_access = true").is_err());
    }

    #[test]
    fn restricted_remote_reader_spills_windows_but_blocks_local_files() {
        let engine = DataEngine::open_in_memory().unwrap();
        let spill = engine.remote_spill_directory().unwrap();
        let remote = Connection::open_in_memory().unwrap();
        remote.execute_batch("SET threads = 2;").unwrap();
        restrict_remote_reader(&remote, Some(&spill.0), "128MB").unwrap();
        // Same shape as the reported DuckLake query: per-key MIN/MAX windows plus a global ORDER BY.
        let rows: i64 = remote.query_row(
            "SELECT count(*) FROM (SELECT k, v, MIN(v) OVER (PARTITION BY k) AS mn, MAX(v) OVER (PARTITION BY k) AS mx \
             FROM (SELECT (i % 500000)::VARCHAR || repeat('x', 40) AS k, i AS v FROM range(3000000) t(i)) ORDER BY k, v) WHERE mn <> mx",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(rows, 3_000_000);
        let local = engine._temp_directory.0.join("secret.csv");
        std::fs::write(&local, "a\n1\n").unwrap();
        let error = remote.query_row(&format!("SELECT count(*) FROM read_csv('{}')", local.to_string_lossy().replace('\'', "''")), [], |row| row.get::<_, i64>(0))
            .unwrap_err().to_string();
        assert!(error.contains("Permission Error"), "{error}");
        assert!(remote.execute_batch("SET enable_external_access = true").is_err());
    }

    #[test]
    fn disables_external_access_and_locks_the_configuration() {
        let engine = DataEngine::open_in_memory().unwrap();
        let inner = engine.inner.lock().unwrap();
        let external_access: bool = inner
            .connection
            .query_row(
                "SELECT current_setting('enable_external_access')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!external_access);
        assert!(inner
            .connection
            .execute_batch("SET enable_external_access = true")
            .is_err());
    }

    #[test]
    fn imports_queries_lists_and_drops_a_partial_snapshot() {
        let engine = DataEngine::open_in_memory().unwrap();
        let dataset = engine.import_result(request("workspace-a")).unwrap();
        assert_eq!(dataset.relation_name, "orders");
        assert!(matches!(dataset.coverage, DatasetCoverage::Truncated));
        assert_eq!(dataset.columns[1].data_type, "DECIMAL(18,2)");
        let result = engine
            .query(QueryRequest {
                operation_id: "query-1".into(),
                workspace_id: "workspace-a".into(),
                sql: format!("SELECT id, amount FROM {}", dataset.relation_name),
                limit: 10,
            })
            .unwrap();
        assert_eq!(
            result.rows,
            vec![vec![JsonValue::from(1), JsonValue::String("10.25".into())]]
        );
        assert_eq!(engine.list_datasets("workspace-a").unwrap().len(), 1);
        assert!(engine.drop_dataset("workspace-a", &dataset.id).unwrap());
        assert!(engine.list_datasets("workspace-a").unwrap().is_empty());
    }

    #[test]
    fn gives_imported_datasets_readable_unique_relation_names() {
        let engine = DataEngine::open_in_memory().unwrap();
        let first = engine.import_result(request("workspace-names")).unwrap();
        let second = engine.import_result(request("workspace-names")).unwrap();
        assert_eq!(first.relation_name, "orders");
        assert_eq!(second.relation_name, "orders_2");
    }

    #[test]
    fn renames_dataset_and_its_sql_relation_without_losing_rows() {
        let engine = DataEngine::open_in_memory().unwrap();
        let dataset = engine.import_result(request("workspace-rename")).unwrap();
        let renamed = engine.rename_dataset("workspace-rename", &dataset.id, "Quarterly Orders").unwrap();
        assert_eq!(renamed.name, "Quarterly Orders");
        assert_eq!(renamed.relation_name, "quarterly_orders");
        let result = engine.query(QueryRequest {
            operation_id: "query-renamed".into(), workspace_id: "workspace-rename".into(),
            sql: "SELECT count(*) AS total FROM quarterly_orders".into(), limit: 10,
        }).unwrap();
        assert_eq!(result.rows, vec![vec![JsonValue::from(1)]]);
    }

    #[test]
    fn materializes_stable_result_handles_and_pages_them_with_workspace_ownership() {
        let engine = DataEngine::open_in_memory().unwrap();
        let dataset = engine.import_result(request("workspace-pages")).unwrap();
        let handle = engine.start_query(QueryStartRequest {
            operation_id: "stable-start".into(),
            workspace_id: "workspace-pages".into(),
            sql: format!("SELECT id FROM {} UNION ALL SELECT 2 UNION ALL SELECT 3", dataset.relation_name),
        }).unwrap();
        assert_eq!(handle.row_count, 3);
        let page = engine.query_page(QueryPageRequest {
            operation_id: "stable-page".into(),
            workspace_id: "workspace-pages".into(),
            handle_id: handle.id.clone(),
            offset: 1,
            limit: 1,
        }).unwrap();
        assert_eq!(page.rows, vec![vec![JsonValue::from(2)]]);
        assert!(page.rows_more_available);
        assert!(engine.query_page(QueryPageRequest {
            operation_id: "stable-wrong-workspace".into(),
            workspace_id: "workspace-other".into(),
            handle_id: handle.id.clone(),
            offset: 0,
            limit: 1,
        }).is_err());
        assert!(engine.drop_result_handle("workspace-pages", &handle.id).unwrap());
    }

    #[test]
    fn enforces_workspace_ownership() {
        let engine = DataEngine::open_in_memory().unwrap();
        let dataset = engine.import_result(request("workspace-a")).unwrap();
        assert!(engine.drop_dataset("workspace-b", &dataset.id).is_err());
        assert!(engine
            .query(QueryRequest {
                operation_id: "query-2".into(),
                workspace_id: "workspace-b".into(),
                sql: format!("SELECT * FROM {}", dataset.relation_name),
                limit: 10,
            })
            .is_err());
    }

    #[test]
    fn rejects_multiple_or_unsafe_statements_before_preparing() {
        for sql in [
            "SELECT 1; DROP TABLE anything",
            "COPY (SELECT 1) TO 'result.csv'",
            "SELECT * FROM read_csv_auto('secret.csv')",
            "SELECT * FROM delta_scan('s3://other-bucket/data')",
            "SELECT * FROM glob('s3://other-bucket/*')",
            "PRAGMA enable_external_access=true",
        ] {
            assert!(validate_read_only_sql(sql).is_err(), "accepted {sql}");
        }
        assert!(validate_read_only_sql("WITH x AS (SELECT 1) SELECT * FROM x").is_ok());
        assert!(validate_s3_sql("SELECT * FROM 's3://unregistered/private.parquet'").is_err());
        assert!(validate_s3_sql("SELECT * FROM 'https://unregistered/private.parquet'").is_err());
        assert!(validate_s3_sql("SELECT * FROM registered_orders").is_ok());
        assert!(validate_s3_uri("s3://bucket/path.parquet").is_ok());
        assert!(validate_s3_uri("s3://bucket@host/path.parquet").is_err());
        assert!(validate_s3_uri("s3://bucket/path\n.parquet").is_err());
    }

    #[test]
    fn rolls_back_failed_imports_and_disambiguates_duplicate_columns() {
        let engine = DataEngine::open_in_memory().unwrap();
        // A batch whose columns differ from the schema fails the whole import.
        let mut import = ids("workspace-a", "orders", &[1]);
        import.batches.push(request("workspace-a").batches.remove(0));
        assert!(engine.import_result(import).is_err());
        assert!(engine.list_datasets("workspace-a").unwrap().is_empty());

        let import = result_request("workspace-a", "orders", vec![
            ("id", Arc::new(arrow::array::Int32Array::from(vec![1])) as ArrayRef),
            ("id", Arc::new(arrow::array::Int32Array::from(vec![2]))),
        ]);
        let dataset = engine.import_result(import).unwrap();
        assert_eq!(dataset.columns[0].name, "id");
        assert_eq!(dataset.columns[1].name, "id_1");
    }

    #[test]
    fn interrupts_only_the_matching_active_operation() {
        let engine = Arc::new(DataEngine::open_in_memory().unwrap());
        // Hold execution until cancellation has arrived, reproducing the startup race.
        let paused_connection = engine.inner.lock().unwrap();
        let worker = Arc::clone(&engine);
        let query = std::thread::spawn(move || {
            worker.query(QueryRequest {
                operation_id: "long-query".into(),
                workspace_id: "workspace-a".into(),
                sql: "SELECT sum(i) FROM range(100000000000) AS values(i)".into(),
                limit: 10,
            })
        });

        for _ in 0..100 {
            if engine.operations().unwrap().contains_key("long-query") {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!engine.cancel("different-query").unwrap());
        assert!(engine.cancel("long-query").unwrap());
        drop(paused_connection);
        assert!(query.join().unwrap().is_err());
        assert!(engine.operations().unwrap().is_empty());
        assert_eq!(engine.query(QueryRequest {
            operation_id: "after-cancel".into(), workspace_id: "workspace-a".into(),
            sql: "SELECT 1".into(), limit: 10,
        }).unwrap().rows, vec![vec![JsonValue::from(1)]]);
    }

    /// Waits until the operation is reading with a connection of its own.
    fn wait_running(engine: &DataEngine, id: &str) {
        for _ in 0..1000 {
            if engine.operations().unwrap().get(id).is_some_and(|op| !op.handles().is_empty()) { return; }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{id} did not start");
    }

    #[test]
    fn queries_run_side_by_side_and_cancel_alone() {
        let root = create_temp_directory().unwrap();
        let engine = Arc::new(DataEngine::open_persistent(&root.join("local.duckdb")).unwrap());
        engine.import_result(ids("local-duckdb", "orders", &[1, 2, 3])).unwrap();
        engine.import_result(ids("federated", "joined", &[7])).unwrap();
        let query = |engine: &DataEngine, id: &str, sql: &str| engine.query(QueryRequest {
            operation_id: id.into(), workspace_id: "local-duckdb".into(), sql: sql.into(), limit: 10,
        });
        let long = |id: &'static str| {
            let worker = Arc::clone(&engine);
            let running = std::thread::spawn(move || query(&worker, id, "SELECT sum(a.i * b.i) FROM range(1000000) a(i), range(1000000) b(i)"));
            wait_running(&engine, id);
            running
        };
        let (first, second) = (long("first"), long("second"));

        // Reads of a table, of a TEMP table and an import, with both running.
        assert_eq!(query(&engine, "short", "SELECT count(*) FROM orders").unwrap().rows, vec![vec![JsonValue::from(3)]]);
        assert_eq!(query(&engine, "temp", "SELECT count(*) FROM joined").unwrap().rows, vec![vec![JsonValue::from(1)]]);
        engine.import_result(ids("local-duckdb", "later", &[1])).unwrap();
        assert_eq!(query(&engine, "new", "SELECT count(*) FROM later").unwrap().rows, vec![vec![JsonValue::from(1)]]);
        // Reopening the database would close the connections in use.
        assert_eq!(engine.set_memory_limit_mb(1024).unwrap_err(), MEMORY_LIMIT_BUSY);

        assert!(engine.cancel("first").unwrap());
        assert!(first.join().unwrap().is_err());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!second.is_finished(), "cancelling one query stopped another");
        assert!(engine.cancel("second").unwrap());
        assert!(second.join().unwrap().is_err());
        assert_eq!(engine.set_memory_limit_mb(1024).unwrap(), 1024);
        assert_eq!(query(&engine, "reopened", "SELECT count(*) FROM orders").unwrap().rows, vec![vec![JsonValue::from(3)]]);
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sample_budget_bounds_insert_replacement_and_peak() {
        assert_eq!(sample_bytes(4, 0, 3, 10).unwrap(), 7);
        assert_eq!(sample_bytes(7, 4, 2, 10).unwrap(), 5);
        assert!(sample_bytes(7, 4, 4, 10).is_err());
        assert!(sample_bytes(usize::MAX, 0, 1, usize::MAX).is_err());
    }

    #[test]
    fn csv_protects_strings_and_headers_preserving_numbers_and_quoting() {
        use arrow::{array::{StringArray, Int64Array}, datatypes::{Schema, Field, DataType}, record_batch::RecordBatch};
        let batch = RecordBatch::try_new(Arc::new(Schema::new(vec![
            Field::new("=header", DataType::Utf8, true), Field::new("number", DataType::Int64, false),
        ])), vec![Arc::new(StringArray::from(vec![Some(" =1+1"), Some("a,\"b\n"), None])), Arc::new(Int64Array::from(vec![-2, 3, 4]))]).unwrap();
        let safe = spreadsheet_safe_batch(&batch).unwrap();
        let mut output = Vec::new();
        let mut writer = arrow::csv::WriterBuilder::new().with_header(true).build(&mut output);
        writer.write(&safe).unwrap();
        drop(writer);
        let csv = String::from_utf8(output).unwrap();
        assert!(csv.starts_with("'=header,number\n' =1+1,-2\n"), "{csv}");
        assert!(csv.contains("\"a,\"\"b\n\",3"), "{csv}");
        assert_eq!(batch.schema().field(0).name(), "=header");
    }
    #[test]
    fn persistent_data_is_private_and_migration_preserves_legacy() {
        #[cfg(unix)]
        use std::os::unix::{fs::{MetadataExt, PermissionsExt}, fs::symlink};
        let root = create_temp_directory().unwrap();
        let legacy_dir = root.join("legacy");
        std::fs::create_dir(&legacy_dir).unwrap();
        let legacy = legacy_dir.join("local.duckdb");
        {
            let connection = Connection::open(&legacy).unwrap();
            connection.execute_batch("CREATE TABLE sentinel AS SELECT 42 AS value; CREATE SCHEMA extra; CREATE TABLE extra.kept AS SELECT 7 AS value; CREATE VIEW kept_view AS SELECT * FROM extra.kept; CHECKPOINT").unwrap();
        }
        #[cfg(unix)]
        eprintln!("original DuckDB mode: {:o}", std::fs::metadata(&legacy).unwrap().mode() & 0o777);
        let path = root.join("private/local.duckdb");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let abandoned = path.with_extension("migration");
        std::fs::write(&abandoned, "previous interrupted migration").unwrap();
        let engine = DataEngine::open_migrating(&path, &legacy).unwrap();
        #[cfg(unix)]
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        #[cfg(unix)]
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(engine.lock().unwrap().connection.query_row("SELECT value FROM sentinel", [], |row| row.get::<_, i32>(0)).unwrap(), 42);
        assert_eq!(engine.lock().unwrap().connection.query_row("SELECT value FROM kept_view", [], |row| row.get::<_, i32>(0)).unwrap(), 7);
        assert!(legacy.exists());
        assert_eq!(std::fs::read_to_string(&abandoned).unwrap(), "previous interrupted migration");
        drop(engine);
        {
            let source = Connection::open(&legacy).unwrap();
            source.execute_batch("UPDATE sentinel SET value=99; CHECKPOINT").unwrap();
        }
        let engine = DataEngine::open_migrating(&path, &legacy).unwrap();
        assert_eq!(engine.lock().unwrap().connection.query_row("SELECT value FROM sentinel", [], |row| row.get::<_, i32>(0)).unwrap(), 42);
        drop(engine);
        #[cfg(unix)] {
        let link = root.join("link");
        symlink(&legacy_dir, &link).unwrap();
        assert!(DataEngine::open_migrating(&root.join("other/local.duckdb"), &link.join("local.duckdb")).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn wide_reservoir_stream_and_file_fail_without_publishing_and_recover() {
        use arrow::{array::StringArray, datatypes::{DataType, Field, Schema}, record_batch::RecordBatch};
        let wide = "x".repeat(4 * 1024 * 1024);
        let engine = engine_with(DuckSources::new(&format!("CREATE TABLE generated_rows AS SELECT '{wide}' AS id FROM range(10)")));
        let error = engine.import_source(source_request(ImportSelection::Reservoir { rows: 10, seed: 42 })).unwrap_err();
        assert!(error.contains("memory budget"), "{error}");
        assert!(engine.list_datasets("workspace-stream").unwrap().is_empty());
        let mut small = source_request(ImportSelection::Reservoir { rows: 2, seed: 42 });
        small.sql = "SELECT 1 AS id UNION ALL SELECT 2 UNION ALL SELECT 3".into();
        assert!(engine.import_source(small).is_ok());
        let directory = create_temp_directory().unwrap();
        let path = directory.join("wide.parquet");
        {
            let batch = RecordBatch::try_new(Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, false)])),
                vec![Arc::new(StringArray::from(vec![wide.as_str(); 10]))]).unwrap();
            let mut writer = parquet::arrow::ArrowWriter::try_new(File::create(&path).unwrap(), batch.schema(), None).unwrap();
            writer.write(&batch).unwrap(); writer.close().unwrap();
        }
        let error = engine.import_file(FileImportRequest { delimiter: None, operation_id: "wide-file".into(), workspace_id: "wide-file".into(), name: "wide".into(), path, format: FileFormat::Parquet, selection: ImportSelection::Reservoir { rows: 10, seed: 42 } }).unwrap_err();
        assert!(error.contains("memory budget"), "{error}");
        assert!(engine.list_datasets("wide-file").unwrap().is_empty());
        assert!(engine.import_result(request("wide-file")).is_ok());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn full_csv_export_neutralizes_formula_fields() {
        let engine = DataEngine::open_in_memory().unwrap();
        let directory = create_temp_directory().unwrap();
        let path = directory.join("safe.csv");
        engine.export_query(ExportRequest { delimiter: None, operation_id: "safe-csv".into(), workspace_id: "safe-csv".into(), sql: "SELECT '=1+1' AS \"=header\", -2 AS number, '@enum'::ENUM('@enum') AS enum_text".into(), path: path.clone(), format: ExportFormat::Csv }).unwrap();
        let csv = std::fs::read_to_string(&path).unwrap();
        assert_eq!(csv, "'=header,number,enum_text\n'=1+1,-2,'@enum\n");
        assert!(path.with_extension("csv.omni.json").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod mongo_tests {
    use super::*;

    fn exam_source(documents: JsonValue) -> MongoSqlSource {
        MongoSqlSource {
            sql: "WITH itens AS (SELECT _id, data_evento, unnest(exames) AS exame FROM __omni_mongo_source) SELECT _id, data_evento, exame.codigos[1] AS codigo, exame.nome_padronizado AS descricao FROM itens ORDER BY codigo".into(),
            row_count: documents.as_array().unwrap().len(),
            documents: serde_json::from_value(documents).unwrap(),
            structure: serde_json::json!([{ "_id": "VARCHAR", "data_evento": "TIMESTAMP", "exames": [{ "codigos": ["VARCHAR"], "nome_padronizado": "VARCHAR" }] }]),
            native_plan: Some("IXSCAN".into()),
        }
    }

    #[test]
    fn native_mongo_snapshot_expands_typed_codes_and_limits_only_the_final_result() {
        let documents = serde_json::json!([{ "_id": "0123456789abcdef01234567", "data_evento": "2026-10-08T12:34:56.123Z", "exames": [
            { "codigos": ["40302040", "extra"], "nome_padronizado": "glicose" },
            { "codigos": ["40301605"], "nome_padronizado": "colesterol" }
        ] }]);
        let connection = Connection::open_in_memory().unwrap();
        let result = query_mongo_snapshot(&connection, exam_source(documents.clone()), 1, false).unwrap();
        assert_eq!(result.rows.len(), 1);
        assert!(result.rows_more_available);
        assert_eq!(result.rows[0][2], "40301605");
        assert_eq!(result.rows[0][3], "colesterol");
        assert!(result.rows[0][1].as_str().unwrap().contains("12:34:56.123"));
        assert_eq!(result.columns[1].data_type, "Timestamp");
        let connection = Connection::open_in_memory().unwrap();
        let empty = query_mongo_snapshot(&connection, exam_source(serde_json::json!([])), 10, false).unwrap();
        assert!(empty.rows.is_empty());
        assert_eq!(empty.columns.len(), 4);
        let connection = Connection::open_in_memory().unwrap();
        let explained = query_mongo_snapshot(&connection, exam_source(documents), 10, true).unwrap();
        assert!(explained.rows.iter().any(|row| row[0] == "mongo_native" && row[1] == "IXSCAN"));
    }

    #[test]
    fn native_mongo_snapshot_preserves_int64_and_all_codes() {
        let connection = Connection::open_in_memory().unwrap();
        let source = MongoSqlSource { sql: "SELECT inteiro, unnest(exames[1].codigos) AS codigo FROM __omni_mongo_source".into(),
            documents: vec![serde_json::json!({ "inteiro": "9223372036854775807", "exames": [{ "codigos": ["40302040", "40301605"] }] })],
            structure: serde_json::json!([{ "inteiro": "BIGINT", "exames": [{ "codigos": ["VARCHAR"] }] }]), row_count: 1, native_plan: None };
        let result = query_mongo_snapshot(&connection, source, 10, false).unwrap();
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], "9223372036854775807");
        assert_eq!(result.columns[0].data_type, "Bigint");
        assert_eq!(result.rows[0][1], "40302040");
        assert_eq!(result.rows[1][1], "40301605");
    }

    #[test]
    fn mongo_sql_array_filters_explain_membership() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE items (id_guia VARCHAR[]); INSERT INTO items VALUES (['123', '456']), (['789']), ([]), (NULL);").unwrap();
        for value in ["'123'", "123"] {
            let sql = format!("SELECT * FROM items WHERE id_guia = {value}");
            let error = DataEngine::query_preview(&connection, &sql, 10).unwrap_err();
            let message = mongo_sql_query_error(&sql, &error);
            assert!(message.contains("list_contains(field, value)"), "{message}");
            assert!(message.contains("target type VARCHAR[]"), "{message}");
            assert!(message.contains(if value.starts_with('\'') { "supplied type VARCHAR," } else { "supplied type INTEGER," }), "{message}");
            assert!(!message.contains("123"));
        }
        let sql = "SELECT * FROM items WHERE list_contains(id_guia, '456')";
        assert!(validate_mongo_sql(sql).is_ok());
        let result = DataEngine::query_preview(&connection, sql, 10).unwrap();
        assert_eq!(result.columns[0].data_type, "Varchar[]");
        assert_eq!(result.rows, vec![vec![serde_json::json!(["123", "456"])]]);
        assert_eq!(relation_query_columns(&connection, "items").unwrap()[0].data_type, "Varchar[]");
        let nested = DataEngine::query_preview(&connection, "SELECT [['text']] AS nested, [1] AS numbers", 10).unwrap();
        assert_eq!(nested.columns[0].data_type, "Varchar[][]");
        assert_eq!(nested.columns[1].data_type, "Integer[]");
        assert!(mongo_sql_conversion_types("Conversion Error: Unimplemented type for cast (private-type -> VARCHAR[])").is_none());
        assert!(DataEngine::query_preview(&connection, "SELECT * FROM items WHERE list_contains(id_guia, 'missing')", 10).unwrap().rows.is_empty());
    }

    #[test]
    fn mongo_sql_missing_quoted_field_suggests_single_quoted_values() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE items (id_guia VARCHAR); INSERT INTO items VALUES ('123');").unwrap();
        let sql = "SELECT * FROM items WHERE id_guia = \"123\"";
        let error = DataEngine::query_preview(&connection, sql, 10).unwrap_err();
        let message = mongo_sql_query_error(sql, &error);
        assert!(message.contains("use single quotes"), "{message}");
        assert!(!message.contains("123"));
        assert_eq!(DataEngine::query_preview(&connection, "SELECT * FROM items WHERE \"id_guia\" = '123'", 10).unwrap().rows.len(), 1);
        for sql in ["SELECT missing FROM items", "SELECT * FROM \"missing_table\""] {
            let error = DataEngine::query_preview(&connection, sql, 10).unwrap_err();
            let message = mongo_sql_query_error(sql, &error);
            assert!(!message.contains("Tip:"));
            assert!(message.contains(if sql.contains("missing_table") { "connection URI" } else { "inferred schema" }));
        }
        let sql = "SELECT CAST('private-value' AS INTEGER)";
        let error = DataEngine::query_preview(&connection, sql, 10).unwrap_err();
        let message = mongo_sql_query_error(sql, &error);
        assert!(message.contains("incompatible field types"));
        assert!(!message.contains("private-value"));
        assert!(!mongo_sql_query_error("SELECT 1", "unknown driver failure with private-value").contains("private-value"));
        let sql = "SELECT FROM items";
        let error = DataEngine::query_preview(&connection, sql, 10).unwrap_err();
        assert!(mongo_sql_query_error(sql, &error).contains("SQL syntax is invalid"));
        let message = mongo_sql_query_error("SELECT 1", "IO Error: private-value");
        assert!(message.contains("Diagnostic: IO Error"));
        assert!(!message.contains("private-value"));
    }

    #[test]
    fn mongo_sql_rejects_writes_and_indirect_queries_before_credentials() {
        let engine = DataEngine::open_in_memory().unwrap();
        for sql in ["INSERT INTO mongo.test.items VALUES (1)", "DELETE FROM mongo.test.items", "UPDATE mongo.test.items SET n=1", "DROP TABLE mongo.test.items", "COPY mongo.test.items TO 'x.json'", "ATTACH 'mongodb://localhost' AS other (TYPE MONGO)", "SELECT 1; DELETE FROM items", "WITH x AS (DELETE FROM items) SELECT * FROM x", "SELECT * FROM query('DELETE FROM items')", "SELECT * FROM \"query\"('DELETE FROM items')", "SELECT * FROM mongo_scan('mongodb://elsewhere', 'test', 'items')"] {
            let error = engine.query_mongo(MongoQueryRequest { operation_id: format!("guard-{}", sql.len()), connection_id: "absent".into(), sql: sql.into(), limit: 100, explain: false }).unwrap_err();
            assert!(!error.contains("source connections"), "reached the connection for {sql}: {error}");
        }
        assert!(validate_mongo_sql("WITH x AS (SELECT * FROM \"test\".\"items\") SELECT * FROM x").is_ok());
        let uri = mongo_connection_uri(&MongoCredentials { endpoint: "mongodb://localhost/test?authSource=admin".into(), user: "u@ser".into(), password: Some("p:'/?".into()) }).unwrap();
        // Checked in parts, so no credential-bearing URI sits in the source.
        let (userinfo, rest) = uri.strip_prefix("mongodb://").unwrap().split_once('@').unwrap();
        assert_eq!(userinfo.split_once(':').unwrap(), ("u%40ser", "p%3A%27%2F%3F"));
        assert_eq!(rest, "localhost/test?authSource=admin");
    }
}
