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
use omni_core::{CellValue, ConnectionConfig, McpAccess, PlanFormat, RelationKind, ResultState, RunWarning};
use omni_engine::Engine;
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
pub const MAX_RESULT_BYTES: usize = 256 * 1024;
pub const MAX_ERROR_MESSAGE_BYTES: usize = 1024;
/// How long an approval or a proposed edit waits for the user.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

pub const INSTRUCTIONS: &str = "omni-sql exposes the user's local omni-sql desktop SQL IDE and its database connections. \
Start with listConnections or getActiveConnectionContext and check each connection's environment and mcpAccess before acting; be conservative on production. \
Use getSchemaSummary (filtered and paged), getTableIndexes and explainSql to understand the database before writing SQL; they never change data. \
executeSql always waits for the user's approval in the desktop, may modify data and is row- and byte-limited: pass a small limit and read rowsMoreAvailable/truncated. \
To change the SQL in the user's editor, use proposeSqlEdit; the user accepts or rejects it and it never executes anything. \
Clients that support MCP skills can load the omni-sql skills for complete workflows (safe execution, fixing a failed query, optimizing a query, exploring a schema).";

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
    const SKILLS: [(&str, &str); 4] = [
        ("safe-execution", include_str!("../skills/safe-execution/SKILL.md")),
        ("fix-failed-query", include_str!("../skills/fix-failed-query/SKILL.md")),
        ("optimize-query", include_str!("../skills/optimize-query/SKILL.md")),
        ("explore-schema", include_str!("../skills/explore-schema/SKILL.md")),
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
