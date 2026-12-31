//! The omni-sql MCP server (`rmcp`). Tools call the engine directly; what
//! only the window knows (the active tab, approvals, proposed edits) goes
//! through [`Host`], which the app implements. Served over Streamable HTTP
//! inside the app and over a local pipe that `omni-sql mcp` bridges to stdio
//! (see [`transport`]).

pub mod transport;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use omni_core::{CellValue, ConnectionConfig, Dialect, McpAccess, PlanFormat, RelationKind, ResultState, RunWarning};
use omni_engine::omni_analysis::{DatasetCoverage, DatasetRef, ExcelOptions};
use omni_engine::omni_store::analyses::{Analysis, AnalysisQuery, NewQuery};
use omni_engine::{Engine, FileOptions};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::skill_catalog::SkillCatalog;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::service::RequestContext;
use rmcp::{ErrorData, Json, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_QUERY_LIMIT: u32 = 100;
pub const MAX_QUERY_LIMIT: u32 = 1_000;
pub const MAX_SQL_BYTES: usize = 32 * 1024;
pub const MAX_RATIONALE_BYTES: usize = 8 * 1024;
pub const MAX_NAME_BYTES: usize = 256;
pub const MAX_PATH_BYTES: usize = 4 * 1024;
/// Limit of a dataset's name in the local analysis.
pub const MAX_DATASET_NAME_BYTES: usize = 128;
/// First rows an import returns.
pub const IMPORT_SAMPLE_ROWS: usize = 5;
/// Analyses listAnalyses returns.
pub const MAX_ANALYSES_LISTED: usize = 50;
pub const MAX_RESULT_BYTES: usize = 256 * 1024;
pub const MAX_ERROR_MESSAGE_BYTES: usize = 1024;
/// How long an approval or a proposed edit waits for the user.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

pub const INSTRUCTIONS: &str = "omni-sql exposes the user's local omni-sql desktop SQL IDE and its database connections. \
Start with listConnections or getActiveConnectionContext and check each connection's environment and mcpAccess before acting; be conservative on production. \
Use getSchemaSummary (filtered and paged), getTableIndexes and explainSql to understand the database before writing SQL; they never change data. \
executeSql always waits for the user's approval in the desktop, may modify data and is row- and byte-limited: pass a small limit and read rowsMoreAvailable/truncated. \
To analyze files (CSV, Excel, Parquet, JSON) or to join data of different connections, copy them into the app's local DuckDB with importFile and importQueryResult, then query the returned relation with executeSql on the returned connectionId. \
An analysis groups the queries and datasets behind a question, and the user sees it in the app: look for one with listAnalyses before starting, create it with saveAnalysis, pass its analysisId to the imports and keep each useful query with saveAnalysisQuery. \
To change the SQL in the user's editor, use proposeSqlEdit; the user accepts or rejects it and it never executes anything. \
Clients that support MCP skills can load the omni-sql skills for complete workflows (safe execution, fixing a failed query, optimizing a query, exploring a schema, analyzing files and query results locally).";

// ───────── what the window provides

/// The active editor tab.
#[derive(Debug, Clone, Default)]
pub struct ActiveTab {
    pub sql: String,
    pub connection_id: Option<String>,
    pub error: Option<ExecutionError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionError {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Character offsets into the SQL returned by getActiveSql.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<ErrorPosition>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ErrorPosition {
    pub start: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<usize>,
}

/// SQL an agent wants to run, waiting for the user.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub sql: String,
    /// The connection the agent suggested (or the active one).
    pub connection_id: String,
    /// The agent named that connection, rather than leaving the active one.
    pub suggested: bool,
    pub limit: u32,
    /// What the check before running found on that connection (a missing
    /// index, many billed reads). The host checks again if the user picks
    /// another connection.
    pub warnings: Vec<RunWarning>,
    /// Fires when the client gives up; the dialog should close.
    pub cancel: CancellationToken,
}

/// A replacement for the active tab's SQL.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub sql: String,
    pub rationale: String,
    pub cancel: CancellationToken,
}

/// What a client wants to copy into the local analysis.
#[derive(Debug, Clone)]
pub enum ImportSource {
    /// `path` is the file itself, with links resolved.
    File { path: PathBuf, bytes: u64, options: FileOptions },
    /// A read-only query; `warnings` as in [`ApprovalRequest`].
    Query { connection_id: String, sql: String, warnings: Vec<RunWarning> },
}

/// An import waiting for the user.
#[derive(Debug, Clone)]
pub struct ImportRequest {
    pub source: ImportSource,
    pub name: String,
    /// Title of the analysis the dataset goes into.
    pub analysis: Option<String>,
    pub cancel: CancellationToken,
}

/// One tool call, for the MCP history (never the rows returned).
#[derive(Debug, Clone)]
pub struct CallRecord {
    pub tool: &'static str,
    pub connection_id: Option<String>,
    pub at_ms: i64,
    pub elapsed: Duration,
    /// `ok`, or the error code.
    pub outcome: String,
    pub auto_approved: bool,
}

#[async_trait]
pub trait Host: Send + Sync + 'static {
    /// The active tab; fails with `unavailable` when no window answers.
    async fn active_tab(&self) -> Result<ActiveTab, ToolError>;
    /// Shows the SQL for approval. `Ok(Some(id))`: run on connection `id`
    /// (the user may pick another one); `Ok(None)`: rejected.
    async fn approve(&self, request: ApprovalRequest) -> Result<Option<String>, ToolError>;
    /// Shows a before/after of the active tab. `Ok(true)` once applied.
    async fn propose(&self, proposal: Proposal) -> Result<bool, ToolError>;
    /// Shows what would be copied into the local analysis. `Ok(true)`: approved.
    async fn approve_import(&self, request: ImportRequest) -> Result<bool, ToolError>;
    /// The local datasets changed.
    fn datasets_changed(&self);
    /// An analysis was created or got a query.
    fn analyses_changed(&self);
    fn record(&self, call: CallRecord);
}

// ───────── errors

/// A failed tool call: `isError` with `{"code", "message"}` as its text,
/// as the previous server answered.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        let mut message = message.into();
        if message.len() > MAX_ERROR_MESSAGE_BYTES {
            let mut end = MAX_ERROR_MESSAGE_BYTES;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        Self { code, message }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid", message)
    }
    pub fn rejected(message: impl Into<String>) -> Self {
        Self::new("rejected", message)
    }
    /// The connection allows only reads and the SQL is something else; not a
    /// decision the user took in the dialog.
    pub fn read_only(message: impl Into<String>) -> Self {
        Self::new("read_only", message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new("unavailable", message)
    }
    fn backend(err: impl std::fmt::Display) -> Self {
        Self::new("backend_error", err.to_string())
    }
}

impl IntoCallToolResult for ToolError {
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        let text = serde_json::json!({ "code": self.code, "message": self.message }).to_string();
        Ok(CallToolResult::error(vec![ContentBlock::text(text)]).into())
    }
}

pub const ACCESS_OFF_MESSAGE: &str = "MCP access is off for this connection";

// ───────── tool inputs

fn check_text(value: &str, name: &str, max: usize) -> Result<(), ToolError> {
    if value.is_empty() {
        return Err(ToolError::invalid(format!("{name} must not be empty")));
    }
    if value.len() > max {
        return Err(ToolError::invalid(format!("{name} is too large")));
    }
    Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SchemaSummaryArgs {
    /// Connection id from listConnections. Omit to use the active connection.
    pub connection_id: Option<String>,
    pub schema: Option<String>,
    pub table: Option<String>,
    #[schemars(range(min = 0))]
    pub offset: Option<u32>,
    /// Relations per page (default 50, at most 100).
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TableIndexesArgs {
    /// Connection id from listConnections. Omit to use the active connection.
    pub connection_id: Option<String>,
    pub schema: String,
    pub table: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExplainArgs {
    /// Connection id from listConnections. Omit to use the active connection.
    pub connection_id: Option<String>,
    pub sql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProposeArgs {
    pub sql: String,
    pub rationale: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecuteArgs {
    /// Suggested connection id from listConnections. Omit to use the active connection; the user may pick another one when approving.
    pub connection_id: Option<String>,
    pub sql: String,
    /// Rows to return (default 100, at most 1000).
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportFileArgs {
    /// Absolute path of a .csv, .tsv, .xlsx, .parquet, .json, .jsonl or .ndjson file on the user's computer. Network paths are refused.
    pub path: String,
    /// Name of the dataset (default: the file's name).
    pub name: Option<String>,
    /// CSV only: a single character, or a tab. Detected when omitted.
    pub delimiter: Option<String>,
    /// Excel only: sheet name (default: the first). An unknown name fails with the names that exist.
    pub sheet: Option<String>,
    /// Excel only: cells to read, such as A3:F200, when the table does not start at the top.
    pub range: Option<String>,
    /// Excel only: whether the first row holds the column names. Detected when omitted.
    pub header: Option<bool>,
    /// Analysis the dataset goes into (from saveAnalysis or listAnalyses).
    pub analysis_id: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportQueryArgs {
    /// Connection id from listConnections. Omit to use the active connection.
    pub connection_id: Option<String>,
    /// One read-only statement, in the connection's dialect.
    pub sql: String,
    /// Name of the dataset.
    pub name: String,
    /// Analysis the dataset goes into (from saveAnalysis or listAnalyses).
    pub analysis_id: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListAnalysesArgs {
    /// Text to look for in titles, notes and saved queries. Omit to list all.
    pub search: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetAnalysisArgs {
    pub analysis_id: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveAnalysisArgs {
    /// Short name the user will recognize, such as "Sales 2026".
    pub title: String,
    /// The question it answers, and assumptions worth keeping.
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveAnalysisQueryArgs {
    pub analysis_id: i64,
    /// What the query answers, such as "Target vs. actual by region".
    pub title: String,
    pub sql: String,
    /// Findings, assumptions and checks made.
    pub notes: Option<String>,
    /// Connection the SQL runs on (default: the local analysis connection).
    pub connection_id: Option<String>,
}

// ───────── tool outputs

#[derive(Debug, Serialize, JsonSchema)]
pub struct ActiveSql {
    pub sql: String,
    /// Dialect of the active tab's connection; null when it has no connection.
    pub dialect: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Environment {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSummary {
    pub connection_id: String,
    pub label: String,
    pub dialect: String,
    /// `read` or `write`.
    pub mcp_access: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<Environment>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionList {
    pub active_connection_id: Option<String>,
    pub connections: Vec<ConnectionSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ColumnSummary {
    pub name: String,
    pub data_type: String,
    /// Catalog comment of the column.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RelationSummary {
    pub name: String,
    /// `table` or `view`.
    pub kind: String,
    /// Catalog comment of the table or view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Primary key columns, in key order; empty when there is none.
    #[serde(rename = "primaryKey")]
    pub primary_key: Vec<String>,
    pub columns: Vec<ColumnSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SchemaSummary {
    pub name: String,
    pub relations: Vec<RelationSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SchemaSummaryResult {
    pub connection_id: String,
    pub schemas: Vec<SchemaSummary>,
    /// Pass as offset to read the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct IndexSummary {
    pub name: String,
    pub unique: bool,
    pub primary: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TableIndexesResult {
    pub connection_id: String,
    pub indexes: Vec<IndexSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExplainResult {
    pub connection_id: String,
    pub textual: String,
    /// `text`, `json` or `xml`.
    pub format: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct LatestError {
    pub error: Option<ExecutionError>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ProposeResult {
    pub approved: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResultColumnSummary {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteResult {
    /// The connection the SQL actually ran on.
    pub connection_id: String,
    pub columns: Vec<ResultColumnSummary>,
    pub rows: Vec<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_affected: Option<u64>,
    pub rows_more_available: bool,
    pub elapsed_ms: u64,
    pub truncated: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    /// The local analysis connection: pass it to executeSql.
    pub connection_id: String,
    /// The table to query, in DuckDB SQL. Existing datasets are never replaced, so it may differ from the name asked for.
    pub relation: String,
    pub row_count: u64,
    /// `complete`, or `truncated` when the source had more rows than were copied.
    pub coverage: String,
    pub columns: Vec<ResultColumnSummary>,
    /// The first rows, in the order of columns.
    pub sample: Vec<Vec<Value>>,
    /// The analysis the dataset is in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analysis_id: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisSummary {
    pub analysis_id: i64,
    pub title: String,
    pub notes: String,
    pub queries: u32,
    pub datasets: u32,
    /// RFC 3339, UTC.
    pub updated_at: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AnalysisList {
    /// The last one changed first.
    pub analyses: Vec<AnalysisSummary>,
    /// There are more than were returned: use search.
    pub truncated: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SavedQuerySummary {
    pub title: String,
    pub notes: String,
    pub sql: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// `agent` or `user`.
    pub saved_by: String,
    /// RFC 3339, UTC.
    pub saved_at: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DatasetSummary {
    /// The table to query on the local analysis connection.
    pub relation: String,
    pub row_count: u64,
    /// `complete`, `sampled` or `truncated`.
    pub coverage: String,
    /// Name of the file it was copied from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    /// Connection its rows were copied from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_connection_id: Option<String>,
    /// When its rows were copied (RFC 3339, UTC): the source may have changed since.
    pub copied_at: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisDetails {
    pub analysis_id: i64,
    pub title: String,
    pub notes: String,
    /// The local analysis connection, where the datasets are.
    pub connection_id: String,
    pub datasets: Vec<DatasetSummary>,
    /// The last one saved first.
    pub queries: Vec<SavedQuerySummary>,
    /// Older queries were left out because of their size.
    pub truncated: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SavedAnalysis {
    pub analysis_id: i64,
    /// False when an analysis with this title already existed; it was left as it was.
    pub created: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SavedAnalysisQuery {
    pub analysis_id: i64,
    pub title: String,
}

// ───────── files

/// The file a client may import: local, of a known type, with links resolved
/// so that the user approves the file that is read.
fn import_path(path: &str) -> Result<PathBuf, ToolError> {
    check_text(path, "path", MAX_PATH_BYTES)?;
    // Before touching it: opening a network path sends the user's Windows
    // credentials to that server.
    let network = |p: &str| p.starts_with(['/', '\\']) && p[1..].starts_with(['/', '\\']);
    if network(path) {
        return Err(ToolError::invalid("Network and device paths are not allowed; use a file on this computer"));
    }
    let known = |p: &Path| {
        let extension = p.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
        match extension.as_str() {
            "csv" | "tsv" | "xlsx" | "parquet" | "json" | "jsonl" | "ndjson" => Ok(()),
            "xls" | "xlsm" | "xlsb" => Err(ToolError::invalid("Only .xlsx workbooks can be read; save it as .xlsx first")),
            _ => Err(ToolError::invalid("Only .csv, .tsv, .xlsx, .parquet, .json, .jsonl and .ndjson files can be imported")),
        }
    };
    if !Path::new(path).is_absolute() {
        return Err(ToolError::invalid("path must be absolute"));
    }
    known(Path::new(path))?;
    let missing = || ToolError::invalid("The file does not exist or cannot be read");
    let full = std::fs::canonicalize(path).map_err(|_| missing())?;
    let shown = full.to_str().ok_or_else(missing)?;
    // Windows answers \\?\C:\… for local files and \\?\UNC\… for a share.
    let shown = shown.strip_prefix(r"\\?\").filter(|p| p.as_bytes().get(1) == Some(&b':')).unwrap_or(shown);
    if network(shown) {
        return Err(ToolError::invalid("Network and device paths are not allowed; use a file on this computer"));
    }
    let full = PathBuf::from(shown);
    known(&full)?;
    if !full.is_file() {
        return Err(missing());
    }
    Ok(full)
}

// ───────── access rules

/// `options.mcpApproval`: when SQL may run without the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Ask,
    AutoRead,
    Auto,
}

pub fn approval_mode(c: &ConnectionConfig) -> Approval {
    match c.option_str("mcpApproval") {
        Some("autoRead") => Approval::AutoRead,
        // Full permission needs write access; with read access it behaves as autoRead.
        Some("auto") if c.mcp_access() == McpAccess::Write => Approval::Auto,
        Some("auto") => Approval::AutoRead,
        _ => Approval::Ask,
    }
}

pub fn environment_of(c: &ConnectionConfig) -> Option<Environment> {
    let id = c.environment()?.trim().to_string();
    let name = match id.as_str() {
        "development" => "Development".into(),
        "staging" => "Staging".into(),
        "production" => "Production".into(),
        other => other.to_string(),
    };
    Some(Environment { id, name })
}

pub fn is_production(c: &ConnectionConfig) -> bool {
    c.environment().is_some_and(|e| e.trim().eq_ignore_ascii_case("production"))
}

fn summary(c: &ConnectionConfig) -> ConnectionSummary {
    ConnectionSummary {
        connection_id: c.id.clone(),
        label: c.label.clone(),
        dialect: c.dialect.id().to_string(),
        mcp_access: if c.mcp_access() == McpAccess::Write { "write" } else { "read" }.into(),
        environment: environment_of(c),
    }
}

/// Why `sql` may not run on `c` at all (before any dialog): read access
/// and SQL that is not read-only.
pub fn access_refusal(c: &ConnectionConfig, sql: &str) -> Option<String> {
    match c.mcp_access() {
        McpAccess::Off => Some(ACCESS_OFF_MESSAGE.into()),
        McpAccess::Read => omni_sql::check_read_only(sql, c.dialect)
            .err()
            .map(|reason| format!("This connection allows read-only MCP access. {reason}")),
        McpAccess::Write => None,
    }
}

/// Whether `sql` runs without the dialog on `c`, and if so, read-only.
fn auto_run(c: &ConnectionConfig, sql: &str) -> Option<bool> {
    let destructive = omni_sql::analyze_risk(sql, c.dialect).level() != omni_sql::RiskLevel::None;
    if destructive {
        return None;
    }
    let read_only = omni_sql::check_read_only(sql, c.dialect).is_ok();
    match approval_mode(c) {
        Approval::Ask => None,
        Approval::AutoRead => read_only.then_some(true),
        Approval::Auto => Some(read_only || c.mcp_access() != McpAccess::Write),
    }
}

/// Why the user was warned, for the client that wrote the SQL.
fn warning_text(w: &RunWarning) -> String {
    match w {
        RunWarning::MissingIndex { message, .. } => format!(". It was warned that the query needs an index: {message}"),
        RunWarning::ManyReads { at_least } => format!(". It was warned that the query can read {at_least} billed documents or more"),
    }
}

// ───────── results

fn json_cell(v: CellValue) -> Value {
    const SAFE: i64 = 9_007_199_254_740_991;
    match v {
        CellValue::Null => Value::Null,
        CellValue::Bool(b) => Value::Bool(b),
        CellValue::Int(i) if (-SAFE..=SAFE).contains(&i) => Value::from(i),
        CellValue::Int(i) => Value::String(i.to_string()),
        CellValue::Float(f) => serde_json::Number::from_f64(f).map_or_else(|| Value::String(f.to_string()), Value::Number),
        CellValue::Text(s) => Value::String(s),
        CellValue::Bytes(b) => Value::String(format!("0x{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())),
    }
}

/// Rows up to `limit` and [`MAX_RESULT_BYTES`] of JSON.
pub fn bound_result(connection_id: &str, rs: &omni_core::ResultSet, limit: usize) -> Result<ExecuteResult, ToolError> {
    let columns: Vec<ResultColumnSummary> = match rs.schema() {
        Some(schema) => rs
            .columns()
            .into_iter()
            .zip(schema.fields().iter())
            .map(|(c, f)| ResultColumnSummary { name: c.name, data_type: c.data_type, nullable: f.is_nullable() })
            .collect(),
        None => vec![],
    };
    let more_in_source = rs.row_count() > limit || rs.state() == ResultState::Truncated;
    let mut out = ExecuteResult {
        connection_id: connection_id.to_string(),
        columns,
        rows: vec![],
        rows_affected: rs.rows_affected(),
        rows_more_available: more_in_source,
        elapsed_ms: rs.elapsed().as_millis() as u64,
        truncated: more_in_source,
    };
    let mut bytes = serde_json::to_vec(&out).map_or(0, |v| v.len());
    if bytes > MAX_RESULT_BYTES {
        return Err(ToolError::invalid("SQL columns exceed the MCP response limit"));
    }
    for row in 0..rs.row_count().min(limit) {
        let values: Vec<Value> = (0..out.columns.len()).map(|col| json_cell(rs.cell_value(row, col))).collect();
        let size = serde_json::to_vec(&values).map_or(0, |v| v.len()) + 1;
        if bytes + size > MAX_RESULT_BYTES - 32 {
            out.rows_more_available = true;
            out.truncated = true;
            break;
        }
        bytes += size;
        out.rows.push(values);
    }
    Ok(out)
}

// ───────── server

/// Writes the bundled skills to `dir` (replacing what is there) and loads them.
pub fn install_skills(dir: &Path) -> anyhow::Result<SkillCatalog> {
    const SKILLS: [(&str, &str); 5] = [
        ("safe-execution", include_str!("../skills/safe-execution/SKILL.md")),
        ("fix-failed-query", include_str!("../skills/fix-failed-query/SKILL.md")),
        ("optimize-query", include_str!("../skills/optimize-query/SKILL.md")),
        ("explore-schema", include_str!("../skills/explore-schema/SKILL.md")),
        ("local-analysis", include_str!("../skills/local-analysis/SKILL.md")),
    ];
    for (name, body) in SKILLS {
        let folder = dir.join(name);
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join("SKILL.md"), body)?;
    }
    Ok(SkillCatalog::from_dir(dir)?)
}

/// `<data>/omni-sql/mcp-skills`, or `OMNI_SQL_MCP_SKILLS`.
pub fn default_skills_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("OMNI_SQL_MCP_SKILLS") {
        return PathBuf::from(dir);
    }
    omni_core::paths::data_dir().unwrap_or_else(std::env::temp_dir).join("omni-sql").join("mcp-skills")
}

#[derive(Clone)]
pub struct OmniSqlMcp {
    engine: Engine,
    host: Arc<dyn Host>,
    skills: Option<Arc<SkillCatalog>>,
    version: &'static str,
    tool_router: ToolRouter<Self>,
}

impl OmniSqlMcp {
    pub fn new(engine: Engine, host: Arc<dyn Host>, skills: Option<Arc<SkillCatalog>>, version: &'static str) -> Self {
        Self { engine, host, skills, version, tool_router: Self::tool_router() }
    }

    fn connection(&self, id: &str) -> Result<ConnectionConfig, ToolError> {
        check_text(id, "connectionId", MAX_NAME_BYTES)?;
        let c = self.engine.connection(id).ok_or_else(|| ToolError::invalid(format!("Unknown connection {id}")))?;
        if c.mcp_access() == McpAccess::Off {
            return Err(ToolError::rejected(ACCESS_OFF_MESSAGE));
        }
        Ok(c)
    }

    /// The connection a tool works on: the one given, or the active tab's.
    async fn target(&self, id: Option<&str>) -> Result<ConnectionConfig, ToolError> {
        match id {
            Some(id) => self.connection(id),
            None => {
                let tab = self.host.active_tab().await?;
                let id = tab.connection_id.ok_or_else(|| ToolError::unavailable("The active tab has no connection"))?;
                self.connection(&id)
            }
        }
    }

    /// The active tab, refused when its connection has MCP access off.
    async fn active(&self) -> Result<(ActiveTab, Option<ConnectionConfig>), ToolError> {
        let tab = self.host.active_tab().await?;
        let conn = match &tab.connection_id {
            Some(id) => Some(self.connection(id)?),
            None => None,
        };
        Ok((tab, conn))
    }

    async fn timed<T>(&self, tool: &'static str, f: impl Future<Output = Result<(T, Option<String>, bool), ToolError>>) -> Result<Json<T>, ToolError> {
        let started = Instant::now();
        let at_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let result = f.await;
        let (outcome, connection_id, auto_approved) = match &result {
            Ok((_, c, auto)) => ("ok".to_string(), c.clone(), *auto),
            Err(e) => (e.code.to_string(), None, false),
        };
        self.host.record(CallRecord { tool, connection_id, at_ms, elapsed: started.elapsed(), outcome, auto_approved });
        result.map(|(v, _, _)| Json(v))
    }

    /// The connection to the local datasets, refused when MCP access is off.
    fn local_analysis(&self) -> Result<ConnectionConfig, ToolError> {
        let mut local: Vec<ConnectionConfig> = self.engine.connections().into_iter().filter(|c| c.dialect == Dialect::DuckDb).collect();
        if local.is_empty() {
            return Err(ToolError::unavailable("There is no local analysis connection"));
        }
        local.retain(|c| c.mcp_access() != McpAccess::Off);
        local.into_iter().next().ok_or_else(|| ToolError::rejected("MCP access is off for the local analysis connection"))
    }

    /// Imports always ask, whatever the approval mode: they read a whole file
    /// or table and leave a copy.
    async fn ask_import(&self, source: ImportSource, name: &str, analysis: Option<&Analysis>, cancel: &CancellationToken) -> Result<(), ToolError> {
        let reasons: String = match &source {
            ImportSource::Query { warnings, .. } => warnings.iter().map(warning_text).collect(),
            ImportSource::File { .. } => String::new(),
        };
        let request = ImportRequest { source, name: name.to_string(), analysis: analysis.map(|a| a.title.clone()), cancel: cancel.clone() };
        match tokio::time::timeout(APPROVAL_TIMEOUT, self.host.approve_import(request)).await {
            Ok(Ok(true)) if cancel.is_cancelled() => Err(ToolError::new("cancelled", "The request was cancelled")),
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(ToolError::rejected(format!("The user rejected the import{reasons}"))),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                cancel.cancel();
                Err(ToolError::new("timeout", "The import was not approved in time"))
            }
        }
    }

    fn analysis(&self, id: i64) -> Result<Analysis, ToolError> {
        self.engine.store().analysis(id).map_err(ToolError::backend)?.ok_or_else(|| ToolError::invalid(format!("Unknown analysis {id}")))
    }

    /// The saved queries a client may read: those of a connection it cannot
    /// use, or that is gone, stay in the app.
    fn visible_queries(&self, a: Analysis) -> Vec<AnalysisQuery> {
        a.queries.into_iter().filter(|q| q.connection_id.as_deref().is_none_or(|id| self.connection(id).is_ok())).collect()
    }

    /// Shows the new dataset in the app and describes it to the client.
    async fn imported(&self, local: ConnectionConfig, d: DatasetRef, analysis: Option<Analysis>) -> Result<ImportResult, ToolError> {
        // The analysis may have been deleted meanwhile; the dataset stays.
        let analysis_id = analysis.map(|a| a.id).filter(|id| {
            self.engine.store().link_dataset(*id, &d.id).inspect_err(|e| tracing::warn!("adding an MCP import to its analysis: {e:#}")).is_ok()
        });
        // The next getSchemaSummary must list it; the dataset exists either way.
        if let Ok(Err(e)) = self.engine.refresh_metadata(&local.id).await {
            tracing::warn!("local analysis metadata after an MCP import: {e:#}");
        }
        self.host.datasets_changed();
        let sample = self
            .engine
            .dataset_sample(&d.relation_name, IMPORT_SAMPLE_ROWS)
            .await
            .map_err(|_| ToolError::unavailable("cancelled"))?
            .map_err(ToolError::backend)?;
        let mut out = ImportResult {
            connection_id: local.id,
            relation: d.relation_name,
            row_count: d.row_count as u64,
            coverage: if matches!(d.coverage, DatasetCoverage::Complete) { "complete" } else { "truncated" }.into(),
            columns: sample.columns.into_iter().map(|c| ResultColumnSummary { name: c.name, data_type: c.data_type, nullable: c.nullable }).collect(),
            sample: vec![],
            analysis_id,
        };
        let mut bytes = 0;
        for row in sample.rows {
            bytes += serde_json::to_vec(&row).map_or(0, |v| v.len());
            if bytes > MAX_RESULT_BYTES / 2 {
                break;
            }
            out.sample.push(row);
        }
        Ok(out)
    }

    async fn ensure_metadata(&self, c: &ConnectionConfig) -> Result<(), ToolError> {
        if self.engine.synced_at(&c.id).is_none() && self.engine.catalog(&c.id).schemas.is_empty() {
            self.engine.refresh_metadata(&c.id).await.map_err(|_| ToolError::unavailable("cancelled"))?.map_err(ToolError::backend)?;
        }
        Ok(())
    }
}

#[tool_router(router = tool_router)]
impl OmniSqlMcp {
    /// Read SQL from active Omni SQL tab.
    #[tool(name = "getActiveSql", title = "Read active SQL", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn get_active_sql(&self) -> Result<Json<ActiveSql>, ToolError> {
        self.timed("getActiveSql", async {
            let (tab, conn) = self.active().await?;
            let id = conn.as_ref().map(|c| c.id.clone());
            Ok((ActiveSql { sql: tab.sql, dialect: conn.map(|c| c.dialect.id().to_string()) }, id, false))
        })
        .await
    }

    /// Read safe context for the active Omni SQL connection: id, label, dialect, MCP access level and environment (e.g. development, staging, production).
    #[tool(name = "getActiveConnectionContext", title = "Read active connection", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn get_active_connection_context(&self) -> Result<Json<ConnectionSummary>, ToolError> {
        self.timed("getActiveConnectionContext", async {
            let c = self.target(None).await?;
            Ok((summary(&c), Some(c.id), false))
        })
        .await
    }

    /// List Omni SQL connections available to MCP with id, label, dialect, MCP access level and environment, plus the active connection id. Pass a connectionId to the other tools to work on a connection other than the active one; check the environment before targeting production.
    #[tool(name = "listConnections", title = "List connections", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn list_connections(&self) -> Result<Json<ConnectionList>, ToolError> {
        self.timed("listConnections", async {
            let connections: Vec<ConnectionSummary> =
                self.engine.connections().iter().filter(|c| c.mcp_access() != McpAccess::Off).map(summary).collect();
            let active = self.host.active_tab().await.ok().and_then(|t| t.connection_id).filter(|id| connections.iter().any(|c| &c.connection_id == id));
            Ok((ConnectionList { active_connection_id: active, connections }, None, false))
        })
        .await
    }

    /// Read schema summary for a connection (the active one unless connectionId is given): tables and views with primary key, column names, types and catalog comments when the database has them. Use schema/table filters and offset/limit to page large databases.
    #[tool(name = "getSchemaSummary", title = "Read schema summary", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn get_schema_summary(&self, Parameters(args): Parameters<SchemaSummaryArgs>) -> Result<Json<SchemaSummaryResult>, ToolError> {
        self.timed("getSchemaSummary", async {
            for (value, name) in [(&args.schema, "schema"), (&args.table, "table")] {
                if let Some(v) = value {
                    check_text(v, name, MAX_SQL_BYTES)?;
                }
            }
            let limit = args.limit.unwrap_or(50);
            if !(1..=100).contains(&limit) {
                return Err(ToolError::invalid("invalid schema limit"));
            }
            let c = self.target(args.connection_id.as_deref()).await?;
            self.ensure_metadata(&c).await?;
            let catalog = self.engine.catalog(&c.id);
            let matches = |want: &Option<String>, name: &str| want.as_ref().is_none_or(|w| w.eq_ignore_ascii_case(name));
            let all: Vec<(&str, &omni_core::RelationMeta)> = catalog
                .schemas
                .iter()
                .filter(|s| matches(&args.schema, &s.name))
                .flat_map(|s| s.relations.iter().filter(|r| matches(&args.table, &r.name)).map(move |r| (s.name.as_str(), r)))
                .collect();
            let offset = args.offset.unwrap_or(0) as usize;
            let mut schemas: Vec<SchemaSummary> = vec![];
            for (schema, r) in all.iter().skip(offset).take(limit as usize) {
                let relation = RelationSummary {
                    name: r.name.clone(),
                    kind: if r.kind == RelationKind::View { "view" } else { "table" }.into(),
                    description: r.description.clone(),
                    primary_key: r.primary_key().into_iter().map(str::to_string).collect(),
                    columns: r
                        .columns
                        .iter()
                        .map(|col| ColumnSummary { name: col.name.clone(), data_type: col.data_type.clone(), description: col.description.clone() })
                        .collect(),
                };
                match schemas.last_mut() {
                    Some(s) if s.name == *schema => s.relations.push(relation),
                    _ => schemas.push(SchemaSummary { name: schema.to_string(), relations: vec![relation] }),
                }
            }
            let end = offset + limit as usize;
            let next_offset = (end < all.len()).then_some(end as u32);
            Ok((SchemaSummaryResult { connection_id: c.id.clone(), schemas, next_offset }, Some(c.id), false))
        })
        .await
    }

    /// Read indexes for a table in an Omni SQL connection (the active one unless connectionId is given). Both schema and table are required; use getSchemaSummary to find them. A table without indexes returns an empty list.
    #[tool(name = "getTableIndexes", title = "Read table indexes", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn get_table_indexes(&self, Parameters(args): Parameters<TableIndexesArgs>) -> Result<Json<TableIndexesResult>, ToolError> {
        self.timed("getTableIndexes", async {
            check_text(&args.schema, "schema", MAX_SQL_BYTES)?;
            check_text(&args.table, "table", MAX_SQL_BYTES)?;
            let c = self.target(args.connection_id.as_deref()).await?;
            let indexes = self
                .engine
                .indexes(&c.id, &args.schema, &args.table)
                .await
                .map_err(|_| ToolError::unavailable("cancelled"))?
                .map_err(ToolError::backend)?;
            let indexes = indexes.into_iter().map(|i| IndexSummary { name: i.name, unique: i.unique, primary: i.primary, columns: i.columns }).collect();
            Ok((TableIndexesResult { connection_id: c.id.clone(), indexes }, Some(c.id), false))
        })
        .await
    }

    /// Generate a non-executing query plan on an Omni SQL connection (the active one unless connectionId is given).
    #[tool(name = "explainSql", title = "Explain SQL", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn explain_sql(&self, Parameters(args): Parameters<ExplainArgs>) -> Result<Json<ExplainResult>, ToolError> {
        self.timed("explainSql", async {
            check_text(&args.sql, "sql", MAX_SQL_BYTES)?;
            let c = self.target(args.connection_id.as_deref()).await?;
            let plan = self
                .engine
                .explain(&c.id, "__omni_mcp__", &args.sql)
                .await
                .map_err(|_| ToolError::unavailable("cancelled"))?
                .map_err(ToolError::backend)?;
            let format = match plan.format {
                PlanFormat::Text => "text",
                PlanFormat::Json => "json",
                PlanFormat::Xml => "xml",
            };
            Ok((ExplainResult { connection_id: c.id.clone(), textual: plan.text, format: format.into() }, Some(c.id), false))
        })
        .await
    }

    /// Read latest failed SQL execution error from active Omni SQL tab.
    #[tool(name = "getLatestSqlExecutionError", title = "Read latest SQL error", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn get_latest_sql_execution_error(&self) -> Result<Json<LatestError>, ToolError> {
        self.timed("getLatestSqlExecutionError", async {
            let (tab, conn) = self.active().await?;
            Ok((LatestError { error: tab.error }, conn.map(|c| c.id), false))
        })
        .await
    }

    /// Propose SQL edit for explicit UI approval; never applies it automatically.
    #[tool(name = "proposeSqlEdit", title = "Propose SQL edit", annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false))]
    async fn propose_sql_edit(&self, Parameters(args): Parameters<ProposeArgs>, ctx: RequestContext<RoleServer>) -> Result<Json<ProposeResult>, ToolError> {
        self.timed("proposeSqlEdit", async {
            check_text(&args.sql, "sql", MAX_SQL_BYTES)?;
            check_text(&args.rationale, "rationale", MAX_RATIONALE_BYTES)?;
            let (_, conn) = self.active().await?;
            let cancel = ctx.ct.child_token();
            let proposal = Proposal { sql: args.sql, rationale: args.rationale, cancel: cancel.clone() };
            let approved = match tokio::time::timeout(APPROVAL_TIMEOUT, self.host.propose(proposal)).await {
                Ok(r) => r?,
                Err(_) => {
                    cancel.cancel();
                    return Err(ToolError::new("timeout", "The proposal was not answered in time"));
                }
            };
            Ok((ProposeResult { approved }, conn.map(|c| c.id), false))
        })
        .await
    }

    /// Execute SQL after explicit approval in the desktop. Runs on the active connection unless connectionId suggests another one; the user can change the connection when approving, and the result's connectionId is the one actually used. Defaults to 100 rows, at most 1000. Results are also byte-limited. May modify data or schema only where the connection's mcpAccess is write; with mcpAccess read, SQL that is not read-only is refused with code read_only, without asking the user. Firestore bills every document read: a query that lacks its index or may read many documents always asks, so filter and use a small LIMIT.
    #[tool(name = "executeSql", title = "Execute SQL (requires approval)", annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = false))]
    async fn execute_sql(&self, Parameters(args): Parameters<ExecuteArgs>, ctx: RequestContext<RoleServer>) -> Result<Json<ExecuteResult>, ToolError> {
        self.timed("executeSql", async {
            check_text(&args.sql, "sql", MAX_SQL_BYTES)?;
            let limit = args.limit.unwrap_or(DEFAULT_QUERY_LIMIT);
            if !(1..=MAX_QUERY_LIMIT).contains(&limit) {
                return Err(ToolError::invalid("invalid SQL row limit"));
            }
            let suggested = self.target(args.connection_id.as_deref()).await?;
            if let Some(reason) = access_refusal(&suggested, &args.sql) {
                return Err(ToolError::read_only(reason));
            }
            let cancel = ctx.ct.child_token();
            let warnings = tokio::select! {
                w = self.engine.preflight(&suggested.id, &args.sql, limit as usize) => w.ok().and_then(Result::ok).unwrap_or_default(),
                () = cancel.cancelled() => return Err(ToolError::new("cancelled", "The request was cancelled")),
            };
            // What the window would warn about always asks, whatever the mode.
            let (conn, read_only, auto) = match auto_run(&suggested, &args.sql).filter(|_| warnings.is_empty()) {
                Some(read_only) => (suggested, read_only, true),
                None => {
                    let reasons: String = warnings.iter().map(warning_text).collect();
                    let request = ApprovalRequest { sql: args.sql.clone(), connection_id: suggested.id.clone(), suggested: args.connection_id.is_some(), limit, warnings, cancel: cancel.clone() };
                    let chosen = match tokio::time::timeout(APPROVAL_TIMEOUT, self.host.approve(request)).await {
                        Ok(r) => r?,
                        Err(_) => {
                            cancel.cancel();
                            return Err(ToolError::new("timeout", "The SQL was not approved in time"));
                        }
                    };
                    let Some(id) = chosen else {
                        return Err(ToolError::rejected(format!("The user rejected the SQL{reasons}")));
                    };
                    // The approval never widens the chosen connection's permission:
                    // re-read it, it may have changed while the dialog was open.
                    let conn = self.connection(&id)?;
                    if let Some(reason) = access_refusal(&conn, &args.sql) {
                        return Err(ToolError::read_only(reason));
                    }
                    let read_only = conn.mcp_access() == McpAccess::Read;
                    (conn, read_only, false)
                }
            };
            if cancel.is_cancelled() {
                return Err(ToolError::new("cancelled", "The request was cancelled"));
            }
            let rs = self
                .engine
                .run_bounded(&conn.id, &args.sql, limit as usize, read_only, cancel)
                .await
                .map_err(|_| ToolError::unavailable("cancelled"))?
                .map_err(ToolError::backend)?;
            Ok((bound_result(&conn.id, &rs, limit as usize)?, Some(conn.id), auto))
        })
        .await
    }

    /// Copy a local file (CSV, TSV, Excel .xlsx, Parquet, JSON) into the app's local DuckDB, after the user approves the path in the desktop. Returns the table to query with executeSql, its columns, row count and first rows: aggregate there instead of reading the file into the conversation. Never changes the file or an existing dataset.
    #[tool(name = "importFile", title = "Import a file into local analysis (requires approval)", annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false))]
    async fn import_file(&self, Parameters(args): Parameters<ImportFileArgs>, ctx: RequestContext<RoleServer>) -> Result<Json<ImportResult>, ToolError> {
        self.timed("importFile", async {
            let local = self.local_analysis()?;
            let analysis = args.analysis_id.map(|id| self.analysis(id)).transpose()?;
            let path = import_path(&args.path)?;
            let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
            if args.delimiter.is_some() && !matches!(extension.as_str(), "csv" | "tsv") {
                return Err(ToolError::invalid("delimiter is only for CSV files"));
            }
            if extension != "xlsx" && (args.sheet.is_some() || args.range.is_some() || args.header.is_some()) {
                return Err(ToolError::invalid("sheet, range and header are only for Excel files"));
            }
            for (value, name) in [(&args.sheet, "sheet"), (&args.range, "range"), (&args.delimiter, "delimiter")] {
                if let Some(v) = value {
                    check_text(v, name, MAX_NAME_BYTES)?;
                }
            }
            let name = match args.name {
                Some(name) => name,
                None => path.file_stem().and_then(|s| s.to_str()).unwrap_or("dataset").chars().take(MAX_DATASET_NAME_BYTES / 4).collect(),
            };
            check_text(&name, "name", MAX_DATASET_NAME_BYTES)?;
            let options = FileOptions { delimiter: args.delimiter, excel: ExcelOptions { sheet: args.sheet, range: args.range, header: args.header } };
            let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
            let cancel = ctx.ct.child_token();
            self.ask_import(ImportSource::File { path: path.clone(), bytes, options: options.clone() }, &name, analysis.as_ref(), &cancel).await?;
            // It may have changed while the dialog was open.
            let local = self.connection(&local.id)?;
            let dataset = self.engine.import_file(path, &name, options, cancel).await.map_err(|_| ToolError::unavailable("cancelled"))?.map_err(ToolError::backend)?;
            let id = local.id.clone();
            Ok((self.imported(local, dataset, analysis).await?, Some(id), false))
        })
        .await
    }

    /// Run one read-only query on a connection and copy all its rows into the app's local DuckDB, after the user approves it in the desktop. Use it to join data of different databases or files, or to analyze a result larger than executeSql returns. Filter and aggregate in the source SQL first: every row it returns is copied. Returns the table to query with executeSql, its columns, row count and first rows.
    #[tool(name = "importQueryResult", title = "Import a query result into local analysis (requires approval)", annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false))]
    async fn import_query_result(&self, Parameters(args): Parameters<ImportQueryArgs>, ctx: RequestContext<RoleServer>) -> Result<Json<ImportResult>, ToolError> {
        self.timed("importQueryResult", async {
            check_text(&args.sql, "sql", MAX_SQL_BYTES)?;
            check_text(&args.name, "name", MAX_DATASET_NAME_BYTES)?;
            let local = self.local_analysis()?;
            let analysis = args.analysis_id.map(|id| self.analysis(id)).transpose()?;
            let source = self.target(args.connection_id.as_deref()).await?;
            // A single read-only statement, even where the connection allows writes.
            omni_sql::check_read_only(&args.sql, source.dialect).map_err(|reason| ToolError::read_only(format!("Only read-only queries can be imported. {reason}")))?;
            let cancel = ctx.ct.child_token();
            let warnings = tokio::select! {
                w = self.engine.preflight(&source.id, &args.sql, omni_engine::IMPORT_ROWS) => w.ok().and_then(Result::ok).unwrap_or_default(),
                () = cancel.cancelled() => return Err(ToolError::new("cancelled", "The request was cancelled")),
            };
            self.ask_import(ImportSource::Query { connection_id: source.id.clone(), sql: args.sql.clone(), warnings }, &args.name, analysis.as_ref(), &cancel).await?;
            // Access may have changed while the dialog was open.
            let (source, local) = (self.connection(&source.id)?, self.connection(&local.id)?);
            let dataset = self
                .engine
                .import_query(&source.id, &args.sql, &args.name, cancel)
                .await
                .map_err(|_| ToolError::unavailable("cancelled"))?
                .map_err(ToolError::backend)?;
            Ok((self.imported(local, dataset, analysis).await?, Some(source.id), false))
        })
        .await
    }

    /// List the analyses kept in the app: each groups the queries and local datasets behind a question, such as "Sales 2026". Search before starting an analysis, to continue an earlier one.
    #[tool(name = "listAnalyses", title = "List analyses", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn list_analyses(&self, Parameters(args): Parameters<ListAnalysesArgs>) -> Result<Json<AnalysisList>, ToolError> {
        self.timed("listAnalyses", async {
            let local = self.local_analysis()?;
            let search = args.search.unwrap_or_default();
            if search.len() > MAX_NAME_BYTES {
                return Err(ToolError::invalid("search is too large"));
            }
            let search = search.trim().to_lowercase();
            let has = |text: &str| text.to_lowercase().contains(&search);
            let mut analyses = vec![];
            let mut truncated = false;
            for a in self.engine.store().analyses().map_err(ToolError::backend)? {
                let mut out = AnalysisSummary {
                    analysis_id: a.id,
                    title: a.title.clone(),
                    notes: a.notes.clone(),
                    queries: 0,
                    datasets: a.datasets.len() as u32,
                    updated_at: utc(a.updated_at),
                };
                let queries = self.visible_queries(a);
                out.queries = queries.len() as u32;
                if !has(&out.title) && !has(&out.notes) && !queries.iter().any(|q| has(&q.title) || has(&q.notes) || has(&q.sql)) {
                    continue;
                }
                if analyses.len() == MAX_ANALYSES_LISTED {
                    truncated = true;
                    break;
                }
                analyses.push(out);
            }
            Ok((AnalysisList { analyses, truncated }, Some(local.id), false))
        })
        .await
    }

    /// Read an analysis: its notes, its datasets (tables of the local analysis connection) and its saved SQL. Queries of connections without MCP access are left out.
    #[tool(name = "getAnalysis", title = "Read an analysis", annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn get_analysis(&self, Parameters(args): Parameters<GetAnalysisArgs>) -> Result<Json<AnalysisDetails>, ToolError> {
        self.timed("getAnalysis", async {
            let local = self.local_analysis()?;
            let a = self.analysis(args.analysis_id)?;
            let known = self.engine.datasets(omni_engine::LOCAL_WORKSPACE).map_err(ToolError::backend)?;
            let datasets = known
                .into_iter()
                .filter(|d| a.datasets.contains(&d.id))
                .map(|d| DatasetSummary {
                    source_file: d.source_file().and_then(|p| Path::new(p).file_name()).map(|n| n.to_string_lossy().into_owned()),
                    source_connection_id: d.source_connection_id.filter(|id| self.connection(id).is_ok()),
                    relation: d.relation_name,
                    row_count: d.row_count as u64,
                    coverage: match d.coverage {
                        DatasetCoverage::Complete => "complete",
                        DatasetCoverage::Sampled => "sampled",
                        DatasetCoverage::Truncated => "truncated",
                    }
                    .into(),
                    copied_at: utc(d.created_at_ms as i64),
                })
                .collect();
            let mut out = AnalysisDetails { analysis_id: a.id, title: a.title.clone(), notes: a.notes.clone(), connection_id: local.id.clone(), datasets, queries: vec![], truncated: false };
            let mut bytes = serde_json::to_vec(&out).map_or(0, |v| v.len());
            for q in self.visible_queries(a).into_iter().rev() {
                let q = SavedQuerySummary { title: q.title, notes: q.notes, sql: q.sql, connection_id: q.connection_id, saved_by: if q.by_agent { "agent" } else { "user" }.into(), saved_at: utc(q.created_at) };
                bytes += serde_json::to_vec(&q).map_or(0, |v| v.len()) + 1;
                if bytes > MAX_RESULT_BYTES {
                    out.truncated = true;
                    break;
                }
                out.queries.push(q);
            }
            Ok((out, Some(local.id), false))
        })
        .await
    }

    /// Create an analysis in the app to group the datasets and queries of a question; the user sees it in the sidebar. With the title of an existing one, returns that one unchanged. Needs no approval: it only adds a group to the app and runs nothing.
    #[tool(name = "saveAnalysis", title = "Create an analysis", annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    async fn save_analysis(&self, Parameters(args): Parameters<SaveAnalysisArgs>) -> Result<Json<SavedAnalysis>, ToolError> {
        self.timed("saveAnalysis", async {
            let local = self.local_analysis()?;
            let notes = args.notes.unwrap_or_default();
            check_text(args.title.trim(), "title", MAX_NAME_BYTES)?;
            if notes.len() > MAX_RATIONALE_BYTES {
                return Err(ToolError::invalid("notes is too large"));
            }
            let store = self.engine.store();
            if let Some(a) = store.analysis_titled(&args.title).map_err(ToolError::backend)? {
                return Ok((SavedAnalysis { analysis_id: a.id, created: false }, Some(local.id), false));
            }
            let analysis_id = store.create_analysis(&args.title, &notes).map_err(ToolError::backend)?;
            self.host.analyses_changed();
            Ok((SavedAnalysis { analysis_id, created: true }, Some(local.id), false))
        })
        .await
    }

    /// Keep the SQL of an answer in an analysis, for the user and for later sessions. Save the final query, not each attempt. Never runs it and never replaces a saved one, so it needs no approval.
    #[tool(name = "saveAnalysisQuery", title = "Save a query in an analysis", annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false))]
    async fn save_analysis_query(&self, Parameters(args): Parameters<SaveAnalysisQueryArgs>) -> Result<Json<SavedAnalysisQuery>, ToolError> {
        self.timed("saveAnalysisQuery", async {
            let local = self.local_analysis()?;
            check_text(args.title.trim(), "title", MAX_NAME_BYTES)?;
            check_text(args.sql.trim(), "sql", MAX_SQL_BYTES)?;
            let notes = args.notes.unwrap_or_default();
            if notes.len() > MAX_RATIONALE_BYTES {
                return Err(ToolError::invalid("notes is too large"));
            }
            let conn = match args.connection_id.as_deref() {
                Some(id) => self.connection(id)?.id,
                None => local.id,
            };
            let analysis = self.analysis(args.analysis_id)?;
            let query = NewQuery { title: args.title.trim().into(), notes, sql: args.sql, connection_id: Some(conn.clone()), by_agent: true };
            self.engine.store().save_analysis_query(analysis.id, &query).map_err(ToolError::backend)?;
            self.host.analyses_changed();
            Ok((SavedAnalysisQuery { analysis_id: analysis.id, title: query.title }, Some(conn), false))
        })
        .await
    }
}

fn utc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default()
}

fn server_config(version: &'static str, skills: bool) -> ServerConfig {
    let capabilities = ServerCapabilities::builder().enable_tools();
    let capabilities = if skills { capabilities.enable_resources().enable_skills_with_directory_read().build() } else { capabilities.build() };
    ServerConfig::new(capabilities)
        .with_server_info(
            Implementation::new("omni-sql", version)
                .with_title("omni-sql")
                .with_description("Local omni-sql desktop SQL IDE: schema, plans and approved SQL execution."),
        )
        .with_instructions(INSTRUCTIONS)
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OmniSqlMcp {
    fn get_info(&self) -> ServerConfig {
        server_config(self.version, self.skills.is_some())
    }

    async fn list_skills(&self, _r: Option<PaginatedRequestParams>, _c: RequestContext<RoleServer>) -> Result<ListSkillsResult, ErrorData> {
        Ok(self.skills.as_ref().map(|s| s.list_skills()).unwrap_or_default())
    }

    async fn get_skill(&self, r: GetSkillRequestParams, _c: RequestContext<RoleServer>) -> Result<GetSkillResult, ErrorData> {
        match &self.skills {
            Some(s) => s.get_skill(&r.uri),
            None => Err(ErrorData::resource_not_found(r.uri, None)),
        }
    }

    async fn read_resource_directory(&self, r: ReadResourceDirectoryRequestParams, _c: RequestContext<RoleServer>) -> Result<ReadResourceDirectoryResult, ErrorData> {
        match &self.skills {
            Some(s) => s.read_resource_directory(&r.uri),
            None => Err(ErrorData::resource_not_found(r.uri, None)),
        }
    }

    async fn list_resources(&self, _r: Option<PaginatedRequestParams>, _c: RequestContext<RoleServer>) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(self.skills.as_ref().map(|s| s.resources()).unwrap_or_default()))
    }

    async fn read_resource(&self, r: ReadResourceRequestParams, _c: RequestContext<RoleServer>) -> Result<ReadResourceResponse, ErrorData> {
        self.skills
            .as_ref()
            .and_then(|s| s.read_resource(&r.uri))
            .map(Into::into)
            .ok_or_else(|| ErrorData::resource_not_found(r.uri, None))
    }
}

// ───────── introspection only

pub const STANDALONE_MESSAGE: &str = "omni-sql desktop is not running";

/// For registries such as Glama, which build the server and run
/// `initialize` and `tools/list` without the app: the same tools, schemas,
/// annotations and instructions as [`OmniSqlMcp`], but no engine, window,
/// endpoint or database. Every call fails with `unavailable`.
#[derive(Clone)]
pub struct StandaloneMcp {
    version: &'static str,
    tools: Arc<ToolRouter<OmniSqlMcp>>,
}

impl StandaloneMcp {
    pub fn new(version: &'static str) -> Self {
        Self { version, tools: Arc::new(OmniSqlMcp::tool_router()) }
    }
}

impl ServerHandler for StandaloneMcp {
    fn get_info(&self) -> ServerConfig {
        server_config(self.version, false)
    }

    async fn list_tools(&self, _r: Option<PaginatedRequestParams>, _c: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.list_all()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.get(name).cloned()
    }

    async fn call_tool(&self, r: CallToolRequestParams, _c: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        if !self.tools.has_route(&r.name) {
            return Err(ErrorData::invalid_params("tool not found", None));
        }
        ToolError::unavailable(STANDALONE_MESSAGE).into_call_tool_result()
    }
}

#[cfg(test)]
mod tests;
