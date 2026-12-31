//! SAP HANA through `hdbconnect_async` (pure Rust, SAP's SQL command network
//! protocol).
//!
//! The crate cannot cancel, and a request whose future is dropped leaves its
//! answer in the socket for the next one to read. So the connection is taken
//! out of [`HanaConnection`] while a request runs and put back only when its
//! answer was read; anything else opens a new session on the next use. A
//! cancel asks the server from a second connection.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use hdbconnect_async::{
    Connection as Hdb, ConnectionConfiguration, ConnectParams as HdbParams, ExecutionResult, FieldMetadata, HdbError, HdbReturnValue, HdbValue,
    ResultSet as HdbResultSet, ServerCerts, ServerError, TypeId,
};
use omni_core::{
    CancellationToken, ColumnMeta, ColumnRef, ConnectParams, Connection, ConstraintKind, DefinitionKind, Dialect, Driver, FunctionKind, FunctionMeta,
    IndexMeta, Plan, PlanFormat, RelationKind, ResultSet, SchemaMeta,
};

use crate::batch::{BATCH_ROWS, BatchWriter, ColSpec, Kind, Val};
use crate::endpoint::parse_host_endpoint;

use shared::{Catalog, Control, Row, Tx, cell, literal};

const DEFAULT_PORT: u16 = 39017;
/// For opening the connection and signing in. Statements have no limit.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a cancelled statement may take to stop; under the engine's grace.
const CANCEL_TIMEOUT: Duration = Duration::from_millis(2400);
/// A LOB longer than this is cut: one value must not fill the memory.
const MAX_LOB_BYTES: usize = 16 << 20;

/// An error of the server or the protocol, with what the session must know about it.
#[derive(Debug)]
struct HanaError {
    text: String,
    code: Option<i32>,
}

impl std::fmt::Display for HanaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for HanaError {}

impl HanaError {
    /// Whether the server ended the transaction, not only the statement:
    /// internal error, lock timeout, deadlock, serialization failure, cancel.
    fn rolled_back(&self) -> bool {
        matches!(self.code, Some(129 | 131 | 133 | 138 | 139)) || self.text.contains("transaction rolled back")
    }
}

/// The server's error inside the crate's, whose own text leaves it out.
fn server_error(e: &HdbError) -> Option<&ServerError> {
    match e {
        HdbError::DbError { source } => Some(source),
        HdbError::Authentication { source } => server_error(source),
        HdbError::ConnectionBroken { source: Some(source) } => server_error(source),
        HdbError::ErrorAfterReconnect { second, .. } => server_error(second),
        HdbError::ExecutionResults(results) => results[..].iter().find_map(|r| match r {
            ExecutionResult::Failure(Some(e)) | ExecutionResult::ExtraFailure(e) => Some(e),
            _ => None,
        }),
        _ => None,
    }
}

fn hana_error(e: HdbError) -> HanaError {
    if let Some(server) = server_error(&e) {
        return HanaError { text: format!("{} (error {})", server.text().trim(), server.code()), code: Some(server.code()) };
    }
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause.source();
    }
    HanaError { text, code: None }
}

fn hdb_err(e: HdbError) -> anyhow::Error {
    hana_error(e).into()
}

fn login_error(e: HdbError, address: &str) -> anyhow::Error {
    // 10 is the refused login; the crate wraps other refusals (locked user,
    // expired password), but also a connection lost while signing in.
    let refused = server_error(&e).is_some_and(|s| s.code() == 10 || matches!(e, HdbError::Authentication { .. }));
    let text = hana_error(e).text;
    match refused {
        true if text.contains("authentication failed") => anyhow!(text),
        true => anyhow!("authentication failed: {text}"),
        false => anyhow!("cannot connect to {address}: {text}"),
    }
}

/// What opens a session, again after one is lost.
struct Target {
    params: HdbParams,
    address: String,
    schema: Option<String>,
    read_only: bool,
}

impl Target {
    fn new(params: &ConnectParams) -> Result<Self> {
        let config = &params.config;
        let endpoint = parse_host_endpoint(&config.endpoint);
        let port = endpoint.port.unwrap_or(DEFAULT_PORT);
        let password = params.password.as_deref().unwrap_or_default();
        if config.user.is_empty() || password.is_empty() {
            bail!("authentication failed: SAP HANA needs a user and a password");
        }
        let host = if endpoint.host.contains(':') { format!("[{}]", endpoint.host) } else { endpoint.host };
        let mut builder = HdbParams::builder();
        builder.hostname(&host).port(port).dbuser(&config.user).password(password);
        if let Some(tenant) = &endpoint.database {
            builder.dbname(tenant);
        }
        // HANA Cloud, always on 443, only accepts TLS.
        if config.option_bool("tls").unwrap_or(port == 443) {
            if config.option_bool("trustServerCertificate").unwrap_or(false) {
                builder.tls_without_server_verification();
            } else {
                builder.tls_with(ServerCerts::RootCertificates);
            }
        }
        Ok(Self {
            params: builder.build().map_err(hdb_err)?,
            address: format!("{host}:{port}"),
            schema: config.option_str("schema").map(str::to_string),
            read_only: config.option_bool("readOnly").unwrap_or(false),
        })
    }

    async fn connect(&self) -> Result<Hdb> {
        // Two rustls providers are compiled in, and hdbconnect takes the
        // process's default, which nobody chose: rustls panics without this.
        // Deprecated only for its lack of post-quantum key exchange.
        #[expect(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let configuration = ConnectionConfiguration::default().with_fetch_size(BATCH_ROWS as u32).with_auto_commit(true);
        Hdb::with_configuration(self.params.clone(), &configuration).await.map_err(|e| login_error(e, &self.address))
    }

    /// A session in the connection's schema, and its id on the server.
    async fn open(&self, schema: Option<&str>, read_only: bool) -> Result<(Hdb, u32)> {
        let open = async {
            let conn = self.connect().await?;
            conn.set_application("omni-sql").await;
            if let Some(schema) = schema {
                conn.statement(format!("SET SCHEMA {}", Dialect::Hana.quote_ident(schema))).await.map_err(hdb_err)?;
            }
            if read_only {
                conn.statement("SET TRANSACTION READ ONLY").await.map_err(hdb_err)?;
            }
            conn.statement("SELECT 1 FROM DUMMY").await.map_err(hdb_err)?;
            let id = conn.id().await;
            Ok((conn, id))
        };
        tokio::time::timeout(CONNECT_TIMEOUT, open)
            .await
            .map_err(|_| anyhow!("cannot connect to {}: no answer in {} s", self.address, CONNECT_TIMEOUT.as_secs()))?
    }
}

pub struct HanaDriver;

#[async_trait]
impl Driver for HanaDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let target = Target::new(params)?;
        let (conn, id) = target.open(target.schema.as_deref(), target.read_only).await?;
        Ok(Box::new(HanaConnection { target, conn: Some(conn), id, tx: Tx::None, stateful: false, lost: false, runtime: tokio::runtime::Handle::current() }))
    }
}

pub struct HanaConnection {
    target: Target,
    /// None while a request runs, and after one whose answer was not read.
    conn: Option<Hdb>,
    /// The session's id on the server. Kept: asking for it waits for the running statement.
    id: u32,
    tx: Tx,
    /// A statement may have left something in the session (settings, temporary tables).
    stateful: bool,
    /// A session with a transaction or state was replaced; the next statement must say so.
    lost: bool,
    runtime: tokio::runtime::Handle,
}

impl Drop for HanaConnection {
    fn drop(&mut self) {
        // hdbconnect spawns its goodbye, which panics outside a runtime.
        let _guard = self.runtime.enter();
        self.conn = None;
    }
}

impl HanaConnection {
    /// The session, or a new one when it was lost. The caller puts it back
    /// after reading every answer.
    async fn checkout(&mut self) -> Result<Hdb> {
        if let Some(conn) = self.conn.take()
            && !conn.is_broken().await
        {
            return Ok(conn);
        }
        self.lost |= self.stateful || self.tx != Tx::None;
        (self.stateful, self.tx) = (false, Tx::None);
        let (conn, id) = self.target.open(self.target.schema.as_deref(), self.target.read_only).await?;
        self.id = id;
        Ok(conn)
    }

    /// Runs a statement of the user. The connection comes back only when it
    /// is in step with the server; true when the server's transaction may be
    /// gone because of a cancel.
    async fn run_guarded(&self, conn: Hdb, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> (Option<Hdb>, bool, Result<()>) {
        let (result, in_step, asked) = {
            let work = run(&conn, sql, out, cancel);
            tokio::pin!(work);
            tokio::select! {
                biased;
                r = &mut work => (Some(r), true, false),
                _ = cancel.cancelled() => {
                    let (finished, sent) = (AtomicBool::new(false), AtomicBool::new(false));
                    let kill = async {
                        let killer = self.target.connect().await?;
                        // Late: it would stop the session's next statement.
                        if !finished.load(Ordering::Acquire) {
                            sent.store(true, Ordering::Release);
                            killer.statement(format!("ALTER SYSTEM CANCEL SESSION '{}'", self.id)).await.map_err(hdb_err)?;
                        }
                        Ok::<_, anyhow::Error>(())
                    };
                    tokio::pin!(kill);
                    let deadline = tokio::time::sleep(CANCEL_TIMEOUT);
                    tokio::pin!(deadline);
                    let (mut result, mut killed) = (None, false);
                    loop {
                        if result.is_some() && (killed || !sent.load(Ordering::Acquire)) {
                            break (result, true, sent.load(Ordering::Acquire));
                        }
                        tokio::select! {
                            r = &mut work, if result.is_none() => {
                                finished.store(true, Ordering::Release);
                                result = Some(r);
                            }
                            r = &mut kill, if !killed => {
                                killed = true;
                                // Usually no SESSION ADMIN: the session is dropped instead.
                                if let Err(e) = r {
                                    tracing::debug!("SAP HANA cancel refused: {e}");
                                }
                            }
                            _ = &mut deadline => break (result, false, true),
                        }
                    }
                }
            }
        };
        let result = match result {
            Some(Err(e)) if cancel.is_cancelled() && e.downcast_ref::<HanaError>().is_some_and(|e| e.code == Some(139)) => Err(anyhow!("query cancelled")),
            Some(r) => r,
            None => Err(anyhow!("query cancelled (the server did not confirm it; the session was closed)")),
        };
        (in_step.then_some(conn), asked, result)
    }

    /// BEGIN, COMMIT and ROLLBACK: HANA has no BEGIN, only the client's autocommit flag.
    async fn control(&mut self, conn: &Hdb, control: Control, out: &ResultSet) -> Result<()> {
        match (control, self.tx) {
            (Control::Begin, Tx::None) => {
                conn.set_auto_commit(false).await;
                self.tx = Tx::Open;
                Ok(())
            }
            (Control::Begin, Tx::Open) => {
                out.add_message("a transaction is already open");
                Ok(())
            }
            (Control::Begin, Tx::RolledBack) => bail!(shared::ROLLED_BACK),
            (Control::Commit | Control::Rollback, Tx::None) => {
                out.add_message("no transaction is open");
                Ok(())
            }
            (Control::Commit, Tx::Open) => {
                let committed = conn.commit().await;
                if committed.is_err() {
                    let _ = conn.rollback().await;
                }
                self.tx = Tx::None;
                conn.set_auto_commit(true).await;
                committed.map_err(hdb_err)
            }
            (Control::Commit | Control::Rollback, _) => {
                let was = self.tx;
                let rolled_back = conn.rollback().await;
                self.tx = Tx::None;
                conn.set_auto_commit(true).await;
                rolled_back.map_err(hdb_err)?;
                match (control, was) {
                    (Control::Commit, Tx::RolledBack) => bail!("nothing was committed: the server had already rolled the transaction back"),
                    _ => Ok(()),
                }
            }
        }
    }

    /// Rows of a catalog query, as text.
    async fn rows(&mut self, sql: &str) -> Result<Vec<Row>> {
        let conn = self.checkout().await?;
        let result = rows(&conn, sql).await;
        self.conn = Some(conn);
        result
    }
}

/// The value of an Arrow-bound cell; `cut` is set when a LOB was too long.
async fn value(v: HdbValue<'static>, cut: &mut bool) -> Result<Val> {
    Ok(match v {
        HdbValue::ASYNC_CLOB(lob) if lob.total_byte_length() <= MAX_LOB_BYTES as u64 => Val::Text(lob.into_string().await.map_err(hdb_err)?),
        HdbValue::ASYNC_NCLOB(lob) if lob.total_byte_length() <= MAX_LOB_BYTES as u64 => Val::Text(lob.into_string().await.map_err(hdb_err)?),
        HdbValue::ASYNC_BLOB(lob) if lob.total_byte_length() <= MAX_LOB_BYTES as u64 => Val::Bytes(lob.into_bytes().await.map_err(hdb_err)?),
        HdbValue::ASYNC_CLOB(lob) => {
            let mut head = Head::default();
            let written = lob.write_into(&mut head).await;
            head.text(written, cut)?
        }
        HdbValue::ASYNC_NCLOB(lob) => {
            let mut head = Head::default();
            let written = lob.write_into(&mut head).await;
            head.text(written, cut)?
        }
        HdbValue::ASYNC_BLOB(lob) => {
            let mut head = Head::default();
            let written = lob.write_into(&mut head).await;
            Val::Bytes(head.bytes(written, cut)?)
        }
        other => plain_value(other),
    })
}

/// Keeps the first bytes of a LOB and stops its download.
#[derive(Default)]
struct Head {
    data: Vec<u8>,
    full: bool,
}

impl Head {
    fn bytes(self, written: std::result::Result<(), HdbError>, cut: &mut bool) -> Result<Vec<u8>> {
        if !self.full {
            written.map_err(hdb_err)?;
        }
        *cut |= self.full;
        Ok(self.data)
    }

    fn text(self, written: std::result::Result<(), HdbError>, cut: &mut bool) -> Result<Val> {
        let mut data = self.bytes(written, cut)?;
        if let Err(e) = std::str::from_utf8(&data) {
            // The end of the piece may split a character.
            data.truncate(e.valid_up_to());
        }
        Ok(Val::Text(String::from_utf8(data)?))
    }
}

impl tokio::io::AsyncWrite for Head {
    fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let n = buf.len().min(MAX_LOB_BYTES - self.data.len());
        if n == 0 && !buf.is_empty() {
            self.full = true;
            return Poll::Ready(Err(std::io::Error::other("the value is too long")));
        }
        self.data.extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// `2024-01-02T03:04:05.1000000` as `2024-01-02 03:04:05.1`.
fn timestamp(text: &str) -> String {
    let text = text.replacen('T', " ", 1);
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_string() } else { text }
}

fn plain_value(v: HdbValue<'_>) -> Val {
    match v {
        HdbValue::NULL => Val::Null,
        HdbValue::TINYINT(i) => Val::Int(i.into()),
        HdbValue::SMALLINT(i) => Val::Int(i.into()),
        HdbValue::INT(i) => Val::Int(i.into()),
        HdbValue::BIGINT(i) => Val::Int(i),
        HdbValue::DECIMAL(d) => Val::Text(d.to_plain_string()),
        // Through its text: 0.1 stays 0.1.
        HdbValue::REAL(f) => Val::Float(f.to_string().parse().unwrap_or(f.into())),
        HdbValue::DOUBLE(f) => Val::Float(f),
        HdbValue::BOOLEAN(b) => Val::Bool(b),
        HdbValue::STRING(s) => Val::Text(s),
        HdbValue::STR(s) => Val::Text(s.to_string()),
        HdbValue::DBSTRING(b) => Val::Text(String::from_utf8_lossy(&b).into_owned()),
        HdbValue::BINARY(b) | HdbValue::GEOMETRY(b) | HdbValue::POINT(b) => Val::Bytes(b),
        HdbValue::LONGDATE(d) => Val::Text(timestamp(&d.to_string())),
        HdbValue::SECONDDATE(d) => Val::Text(timestamp(&d.to_string())),
        HdbValue::DAYDATE(d) => Val::Text(d.to_string()),
        HdbValue::SECONDTIME(t) => Val::Text(t.to_string()),
        HdbValue::ARRAY(items) => {
            let items: Vec<String> = items.into_iter().map(|v| shared::val_text(plain_value(v)).unwrap_or_else(|| "NULL".into())).collect();
            Val::Text(format!("[{}]", items.join(", ")))
        }
        other => Val::Text(other.to_string()),
    }
}

/// The type's name in SQL, and the Arrow storage.
fn column_type(id: TypeId, precision: i16, scale: i16) -> (String, Kind) {
    let (name, kind) = match id {
        TypeId::TINYINT => ("TINYINT", Kind::Int),
        TypeId::SMALLINT => ("SMALLINT", Kind::Int),
        TypeId::INT => ("INTEGER", Kind::Int),
        TypeId::BIGINT => ("BIGINT", Kind::Int),
        TypeId::DECIMAL | TypeId::FIXED8 | TypeId::FIXED12 | TypeId::FIXED16 => {
            // Without a scale of its own (floating DECIMAL) it is reported as 32767.
            let fixed = precision > 0 && (0..=precision).contains(&scale);
            return (if fixed { format!("DECIMAL({precision},{scale})") } else { "DECIMAL".into() }, Kind::Text);
        }
        TypeId::REAL => ("REAL", Kind::Float),
        TypeId::DOUBLE => ("DOUBLE", Kind::Float),
        TypeId::BOOLEAN => ("BOOLEAN", Kind::Bool),
        TypeId::CHAR => ("CHAR", Kind::Text),
        TypeId::VARCHAR | TypeId::STRING => ("VARCHAR", Kind::Text),
        TypeId::NCHAR => ("NCHAR", Kind::Text),
        TypeId::NVARCHAR | TypeId::NSTRING => ("NVARCHAR", Kind::Text),
        TypeId::SHORTTEXT => ("SHORTTEXT", Kind::Text),
        TypeId::ALPHANUM => ("ALPHANUM", Kind::Text),
        TypeId::CLOB => ("CLOB", Kind::Text),
        TypeId::NCLOB => ("NCLOB", Kind::Text),
        TypeId::TEXT => ("TEXT", Kind::Text),
        TypeId::BINTEXT => ("BINTEXT", Kind::Text),
        TypeId::BINARY => ("BINARY", Kind::Bytes),
        TypeId::VARBINARY | TypeId::BSTRING => ("VARBINARY", Kind::Bytes),
        TypeId::BLOB | TypeId::BLOCATOR => ("BLOB", Kind::Bytes),
        TypeId::GEOMETRY => ("ST_GEOMETRY", Kind::Bytes),
        TypeId::POINT => ("ST_POINT", Kind::Bytes),
        TypeId::LONGDATE => ("TIMESTAMP", Kind::Text),
        TypeId::SECONDDATE => ("SECONDDATE", Kind::Text),
        TypeId::DAYDATE => ("DATE", Kind::Text),
        TypeId::SECONDTIME => ("TIME", Kind::Text),
    };
    (name.to_string(), kind)
}

fn column_spec(i: usize, field: &FieldMetadata) -> ColSpec {
    let name = if field.displayname().is_empty() { format!("column_{}", i + 1) } else { field.displayname().to_string() };
    let (db_type, kind) = column_type(field.type_id(), field.precision(), field.scale());
    match field.is_array_type() {
        true => ColSpec { name, db_type: format!("{db_type} ARRAY"), kind: Kind::Text },
        false => ColSpec { name, db_type, kind },
    }
}

/// Runs one statement. Between requests it stops by itself when `cancel`
/// fires, so it always ends in step with the server.
async fn run(conn: &Hdb, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
    let response = match conn.statement(sql).await {
        Ok(response) => Some(response),
        // CREATE TABLE AS answers with the rows it copied; the crate takes any
        // count in a DDL reply for an error, after the server has finished.
        Err(HdbError::Impl(text)) if text.contains("affected-row-count > 0") => None,
        Err(e) => return Err(hdb_err(e)),
    };
    let (mut shown, mut affected) = (false, None);
    for part in response.into_iter().flatten() {
        match part {
            HdbReturnValue::ResultSet(rows) if !shown => {
                shown = true;
                stream(rows, out, cancel).await?;
            }
            HdbReturnValue::ResultSet(_) => out.add_message("the statement returned more results; only the first is shown"),
            HdbReturnValue::AffectedRows(counts) => affected = Some(affected.unwrap_or(0) + counts.iter().sum::<usize>() as u64),
            HdbReturnValue::OutputParameters(parameters) => {
                let (descriptors, values) = parameters.into_descriptors_and_values();
                for (d, v) in descriptors.iter().zip(values) {
                    let text = shared::val_text(value(v, &mut false).await?).unwrap_or_else(|| "NULL".into());
                    out.add_message(format!("{} = {text}", d.name().unwrap_or("?")));
                }
            }
            HdbReturnValue::Success => {}
        }
    }
    // Statements without a count (SET, CALL) report 0 like an UPDATE that found nothing.
    if !shown && let Some(n) = affected.filter(|n| *n > 0 || shared::changes_rows(sql)) {
        out.set_rows_affected(n);
    }
    for warning in conn.pop_warnings().await.unwrap_or_default() {
        out.add_message(warning.text().trim());
    }
    Ok(())
}

async fn stream(mut rows: HdbResultSet, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
    let metadata = rows.metadata();
    let specs: Vec<ColSpec> = metadata.iter().enumerate().map(|(i, f)| column_spec(i, f)).collect();
    let mut writer = BatchWriter::new(out, &specs);
    let mut cut = false;
    loop {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let Some(mut row) = rows.next_row().await.map_err(hdb_err)? else { break };
        let mut values = Vec::with_capacity(specs.len());
        while let Some(v) = row.next_value() {
            values.push(value(v, &mut cut).await?);
        }
        // Dropping `rows` closes the cursor on the server.
        if !writer.push_row(values) {
            break;
        }
    }
    if cut {
        out.add_message(format!("values longer than {} MB were cut", MAX_LOB_BYTES >> 20));
    }
    Ok(())
}

async fn rows(conn: &Hdb, sql: &str) -> Result<Vec<Row>> {
    let mut found = conn.query(sql).await.map_err(hdb_err)?;
    let mut out = vec![];
    while let Some(mut row) = found.next_row().await.map_err(hdb_err)? {
        let mut values = Vec::with_capacity(row.len());
        while let Some(v) = row.next_value() {
            values.push(shared::val_text(value(v, &mut false).await?));
        }
        out.push(values);
    }
    Ok(out)
}

/// `VARCHAR(20)`, `DECIMAL(10,2)`, `INTEGER`: the catalog gives a length for every type.
fn catalog_type(name: &str, length: &str, scale: &str) -> String {
    match name {
        "CHAR" | "VARCHAR" | "NCHAR" | "NVARCHAR" | "ALPHANUM" | "SHORTTEXT" | "BINARY" | "VARBINARY" if !length.is_empty() => format!("{name}({length})"),
        "DECIMAL" if !scale.is_empty() => format!("{name}({length},{scale})"),
        _ => name.to_string(),
    }
}

fn index_of(row: &mut Row) -> (String, bool, bool, String) {
    // PRIMARY KEY, UNIQUE, NOT NULL UNIQUE, or nothing.
    let constraint = cell(row, 1).to_uppercase();
    let primary = constraint.starts_with("PRIMARY");
    (cell(row, 0), primary || constraint.contains("UNIQUE"), primary, cell(row, 2))
}

const EXPLAINABLE: &[&str] = &["SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "REPLACE", "UPSERT", "MERGE"];

/// Explains `sql` in `conn`, which must have no transaction open: the plan is
/// written to a table and rolled back. False when the rollback failed and the
/// session cannot be used again.
async fn plan(conn: &Hdb, sql: &str) -> (bool, Result<String>) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let name = format!("omni_{}_{}", uuid::Uuid::new_v4().simple(), NEXT.fetch_add(1, Ordering::Relaxed));
    conn.set_auto_commit(false).await;
    let text = async {
        conn.statement(format!("EXPLAIN PLAN SET STATEMENT_NAME = '{name}' FOR {sql}")).await.map_err(hdb_err)?;
        let operators = rows(
            conn,
            &format!(
                "SELECT \"LEVEL\", OPERATOR_NAME, OPERATOR_DETAILS, EXECUTION_ENGINE, SCHEMA_NAME, TABLE_NAME, TO_VARCHAR(OUTPUT_SIZE), \
                 TO_VARCHAR(SUBTREE_COST) FROM SYS.EXPLAIN_PLAN_TABLE WHERE STATEMENT_NAME = '{name}' ORDER BY OPERATOR_ID"
            ),
        )
        .await?;
        if operators.is_empty() {
            bail!("the server returned no plan");
        }
        Ok(operators.into_iter().map(plan_line).collect::<Vec<_>>().join("\n"))
    }
    .await;
    let clean = conn.rollback().await.is_ok();
    conn.set_auto_commit(true).await;
    (clean, text)
}

fn plan_line(mut row: Row) -> String {
    let level: usize = cell(&mut row, 0).trim().parse().unwrap_or(1);
    let mut line = format!("{}{}", "  ".repeat(level.saturating_sub(1).min(100)), cell(&mut row, 1).trim());
    let (details, engine, schema, table, size, cost) =
        (cell(&mut row, 2), cell(&mut row, 3), cell(&mut row, 4), cell(&mut row, 5), cell(&mut row, 6), cell(&mut row, 7));
    if !table.is_empty() {
        line.push_str(&format!(" on {}{table}", if schema.is_empty() { String::new() } else { format!("{schema}.") }));
    }
    let numbers: Vec<String> =
        [("engine", engine), ("rows", size), ("cost", cost)].into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={}", v.trim())).collect();
    if !numbers.is_empty() {
        line.push_str(&format!("  ({})", numbers.join(" ")));
    }
    if !details.trim().is_empty() {
        line.push_str(&format!("  {}", details.trim()));
    }
    line
}

#[async_trait]
impl Connection for HanaConnection {
    async fn ping(&mut self) -> Result<()> {
        self.rows("SELECT 1 FROM DUMMY").await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let control = shared::control(sql);
        if self.target.read_only && control.is_none() {
            shared::check_read_only(sql, &["SELECT", "WITH"])?;
        }
        let conn = tokio::select! {
            conn = self.checkout() => conn?,
            _ = cancel.cancelled() => bail!("query cancelled"),
        };
        if std::mem::take(&mut self.lost) {
            self.conn = Some(conn);
            bail!(shared::SESSION_LOST);
        }
        if let Some(control) = control {
            let result = self.control(&conn, control, out).await;
            self.conn = Some(conn);
            return result;
        }
        if self.tx == Tx::RolledBack {
            self.conn = Some(conn);
            bail!(shared::ROLLED_BACK);
        }
        self.stateful |= shared::leaves_state(sql);
        let (conn, asked, result) = self.run_guarded(conn, shared::statement_or_block(sql), out, cancel).await;
        self.conn = conn;
        let rolled_back = asked || result.as_ref().err().and_then(|e| e.downcast_ref::<HanaError>()).is_some_and(HanaError::rolled_back);
        if rolled_back && self.tx == Tx::Open {
            self.tx = Tx::RolledBack;
        }
        result
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self.rows("SELECT SCHEMA_NAME FROM SYS.SCHEMAS ORDER BY SCHEMA_NAME").await?;
        Ok(rows.into_iter().map(|mut r| cell(&mut r, 0)).collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let filter = if schemas.is_empty() {
            "SCHEMA_NAME <> 'SYS' AND SCHEMA_NAME NOT LIKE '\\_SYS\\_%' ESCAPE '\\'".to_string()
        } else {
            format!("SCHEMA_NAME IN ({})", schemas.iter().map(|s| literal(s)).collect::<Vec<_>>().join(", "))
        };
        let mut catalog = Catalog::default();
        for mut r in self.rows(&format!("SELECT SCHEMA_NAME, TABLE_NAME, COMMENTS FROM SYS.TABLES WHERE {filter} AND IS_USER_DEFINED_TYPE = 'FALSE'")).await? {
            catalog.relation(cell(&mut r, 0), cell(&mut r, 1), RelationKind::Table, cell(&mut r, 2));
        }
        for mut r in self.rows(&format!("SELECT SCHEMA_NAME, VIEW_NAME, COMMENTS FROM SYS.VIEWS WHERE {filter}")).await? {
            catalog.relation(cell(&mut r, 0), cell(&mut r, 1), RelationKind::View, cell(&mut r, 2));
        }
        for (source, name, default) in [("TABLE_COLUMNS", "TABLE_NAME", "DEFAULT_VALUE"), ("VIEW_COLUMNS", "VIEW_NAME", "CAST(NULL AS NVARCHAR(1))")] {
            let sql = format!(
                "SELECT SCHEMA_NAME, {name}, COLUMN_NAME, DATA_TYPE_NAME, LENGTH, SCALE, IS_NULLABLE, {default}, COMMENTS FROM SYS.{source} \
                 WHERE {filter} ORDER BY SCHEMA_NAME, {name}, \"POSITION\""
            );
            for mut r in self.rows(&sql).await? {
                let column = ColumnMeta {
                    name: cell(&mut r, 2),
                    data_type: catalog_type(&cell(&mut r, 3), &cell(&mut r, 4), &cell(&mut r, 5)),
                    nullable: cell(&mut r, 6) != "FALSE",
                    is_primary_key: false,
                    default_value: r[7].take(),
                    description: r[8].take().filter(|d| !d.is_empty()),
                    foreign_key_to: None,
                    fields: vec![],
                };
                catalog.column(&cell(&mut r, 0), &cell(&mut r, 1), column);
            }
        }
        let keys = format!(
            "SELECT SCHEMA_NAME, TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME, IS_PRIMARY_KEY FROM SYS.CONSTRAINTS WHERE {filter} \
             AND (IS_PRIMARY_KEY = 'TRUE' OR IS_UNIQUE_KEY = 'TRUE') ORDER BY SCHEMA_NAME, TABLE_NAME, CONSTRAINT_NAME, \"POSITION\""
        );
        for mut r in self.rows(&keys).await? {
            let kind = if cell(&mut r, 4) == "TRUE" { ConstraintKind::Primary } else { ConstraintKind::Unique };
            catalog.key(&cell(&mut r, 0), &cell(&mut r, 1), cell(&mut r, 2), kind, cell(&mut r, 3), None);
        }
        let foreign = format!(
            "SELECT SCHEMA_NAME, TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_SCHEMA_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
             FROM SYS.REFERENTIAL_CONSTRAINTS WHERE {filter} ORDER BY SCHEMA_NAME, TABLE_NAME, CONSTRAINT_NAME, \"POSITION\""
        );
        for mut r in self.rows(&foreign).await? {
            let target = ColumnRef { schema: cell(&mut r, 4), table: cell(&mut r, 5), column: cell(&mut r, 6) };
            catalog.key(&cell(&mut r, 0), &cell(&mut r, 1), cell(&mut r, 2), ConstraintKind::Foreign, cell(&mut r, 3), Some(target));
        }
        for (source, parameters, name, kind) in [
            ("FUNCTIONS", "FUNCTION_PARAMETERS", "FUNCTION_NAME", FunctionKind::Function),
            ("PROCEDURES", "PROCEDURE_PARAMETERS", "PROCEDURE_NAME", FunctionKind::Procedure),
        ] {
            let listed = self.rows(&format!("SELECT SCHEMA_NAME, {name} FROM SYS.{source} WHERE {filter} ORDER BY SCHEMA_NAME, {name}")).await?;
            let sql = format!(
                "SELECT SCHEMA_NAME, {name}, PARAMETER_NAME, DATA_TYPE_NAME, LENGTH, SCALE, PARAMETER_TYPE FROM SYS.{parameters} \
                 WHERE {filter} ORDER BY SCHEMA_NAME, {name}, \"POSITION\""
            );
            // Only the signatures depend on it.
            let mut arguments = std::collections::HashMap::<(String, String), (Vec<String>, Vec<String>)>::new();
            for mut r in self.rows(&sql).await.unwrap_or_else(|e| {
                tracing::warn!("SAP HANA parameters not read: {e:#}");
                vec![]
            }) {
                let (parameter, data_type) = (cell(&mut r, 2), catalog_type(&cell(&mut r, 3), &cell(&mut r, 4), &cell(&mut r, 5)));
                let entry = arguments.entry((cell(&mut r, 0), cell(&mut r, 1))).or_default();
                match cell(&mut r, 6).as_str() {
                    "RETURN" | "OUT" if kind == FunctionKind::Function => entry.1.push(data_type),
                    mode @ ("OUT" | "INOUT") => entry.0.push(format!("{mode} {parameter} {data_type}")),
                    _ => entry.0.push(format!("{parameter} {data_type}")),
                }
            }
            for mut r in listed {
                let key = (cell(&mut r, 0), cell(&mut r, 1));
                let (arguments, mut returned) = arguments.remove(&key).unwrap_or_default();
                let return_type = if returned.len() > 1 { Some("TABLE".to_string()) } else { returned.pop() };
                catalog.function(key.0, FunctionMeta { name: key.1, signature: format!("({})", arguments.join(", ")), return_type, kind });
            }
        }
        Ok(catalog.finish())
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let sql = format!(
            "SELECT I.INDEX_NAME, I.\"CONSTRAINT\", C.COLUMN_NAME FROM SYS.INDEXES I JOIN SYS.INDEX_COLUMNS C ON C.SCHEMA_NAME = I.SCHEMA_NAME \
             AND C.TABLE_NAME = I.TABLE_NAME AND C.INDEX_NAME = I.INDEX_NAME WHERE I.SCHEMA_NAME = {} AND I.TABLE_NAME = {} \
             ORDER BY I.INDEX_NAME, C.\"POSITION\"",
            literal(schema),
            literal(table)
        );
        Ok(shared::group_indexes(self.rows(&sql).await?.iter_mut().map(index_of)))
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let source = match kind {
            DefinitionKind::Function => Some(("FUNCTIONS", "FUNCTION_NAME")),
            DefinitionKind::Procedure => Some(("PROCEDURES", "PROCEDURE_NAME")),
            DefinitionKind::View => Some(("VIEWS", "VIEW_NAME")),
            DefinitionKind::Table => None,
        };
        if matches!(kind, DefinitionKind::Table | DefinitionKind::View) {
            // Not every user may call it, and it knows nothing about system objects.
            match self.object_definition(schema, name).await {
                Ok(Some(text)) => return Ok(text),
                Ok(None) => {}
                Err(e) => tracing::debug!("GET_OBJECT_DEFINITION: {e:#}"),
            }
        }
        if let Some((view, column)) = source {
            let sql = format!("SELECT DEFINITION FROM SYS.{view} WHERE SCHEMA_NAME = {} AND {column} = {}", literal(schema), literal(name));
            let mut rows = self.rows(&sql).await?;
            let Some(row) = rows.first_mut() else { bail!("{schema}.{name} was not found") };
            let text = cell(row, 0);
            if text.trim().is_empty() {
                bail!("the server does not show the definition of {schema}.{name}");
            }
            if kind == DefinitionKind::View && !matches!(shared::first_word(&text).as_deref(), Some("CREATE")) {
                let q = |s: &str| Dialect::Hana.quote_ident(s);
                return Ok(format!("CREATE VIEW {}.{} AS {text}", q(schema), q(name)));
            }
            return Ok(text);
        }
        let found = self.introspect(&[schema.to_string()]).await?.into_iter().flat_map(|s| s.relations).find(|r| r.name == name);
        let relation = found.ok_or_else(|| anyhow!("{schema}.{name} was not found"))?;
        Ok(crate::ddl::create_table(Dialect::Hana, schema, &relation))
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let sql = shared::explainable(sql, EXPLAINABLE)?;
        let conn = self.checkout().await?;
        // Its rollback would undo an open transaction, and a read-only
        // session may not write the plan: those get a session of their own.
        let text = if self.target.read_only || self.tx != Tx::None {
            let schema = rows(&conn, "SELECT CURRENT_SCHEMA FROM DUMMY").await;
            self.conn = Some(conn);
            let schema = schema?.first_mut().map(|r| cell(r, 0));
            let (own, _) = self.target.open(schema.as_deref(), false).await?;
            plan(&own, sql).await.1?
        } else {
            let (clean, text) = plan(&conn, sql).await;
            self.conn = clean.then_some(conn);
            text?
        };
        Ok(Plan { format: PlanFormat::Text, text })
    }
}

impl HanaConnection {
    async fn object_definition(&mut self, schema: &str, name: &str) -> Result<Option<String>> {
        let conn = self.checkout().await?;
        let result = async {
            let response = conn.statement(format!("CALL SYS.GET_OBJECT_DEFINITION({}, {})", literal(schema), literal(name))).await.map_err(hdb_err)?;
            let Some(mut found) = response.into_iter().find_map(|v| match v {
                HdbReturnValue::ResultSet(rs) => Some(rs),
                _ => None,
            }) else {
                return Ok(None);
            };
            let Some(column) = found.metadata().iter().position(|f| f.displayname() == "OBJECT_CREATION_STATEMENT") else { return Ok(None) };
            let mut statements = vec![];
            while let Some(mut row) = found.next_row().await.map_err(hdb_err)? {
                let mut i = 0;
                while let Some(v) = row.next_value() {
                    if i == column && let Some(text) = shared::val_text(value(v, &mut false).await?).filter(|t| !t.trim().is_empty()) {
                        statements.push(text.trim().to_string());
                    }
                    i += 1;
                }
            }
            Ok((!statements.is_empty()).then(|| statements.join(";\n\n")))
        }
        .await;
        self.conn = Some(conn);
        result
    }
}

/// What the drivers with client-side transactions share (SAP HANA and Db2):
/// a small lexer behind the read-only check, and the assembly of the catalog.
pub(crate) mod shared {
    use std::collections::BTreeMap;

    use anyhow::{Result, bail};
    use omni_core::{ColumnMeta, ColumnRef, ConstraintKind, ConstraintMeta, FunctionMeta, IndexMeta, RelationKind, RelationMeta, SchemaMeta};

    use crate::batch::Val;

    pub const SESSION_LOST: &str = "the previous session was lost, with its open transaction, settings and temporary tables. \
                                    This statement was not run; run it again to continue in a new session";
    pub const ROLLED_BACK: &str = "the server rolled the transaction back. This statement was not run; run ROLLBACK to leave the transaction";

    /// The session's transaction: these servers have no BEGIN, only autocommit.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Tx {
        None,
        Open,
        /// Ended by the server; nothing runs until the user leaves it, or
        /// the rest of the work would be committed without its beginning.
        RolledBack,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Control {
        Begin,
        Commit,
        Rollback,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Token {
        /// Unquoted word, in upper case.
        Word(String),
        Symbol(char),
        /// String, quoted name or number.
        Other,
    }

    /// The tokens with their start. Fails where two lexers could disagree
    /// about what is a comment, so a server never sees more than this did.
    fn tokens(sql: &str) -> Result<Vec<(Token, usize)>> {
        let mut out = vec![];
        let mut chars = sql.char_indices().peekable();
        let word_start = |c: char| c.is_alphabetic() || matches!(c, '_' | '$' | '#' | '@');
        while let Some((start, c)) = chars.next() {
            let next = chars.peek().map(|(_, c)| *c);
            match c {
                '\0' => bail!("the statement has a NUL character"),
                '-' if next == Some('-') => {
                    while let Some((_, c)) = chars.next_if(|(_, c)| *c != '\n') {
                        if c == '\r' && chars.peek().is_some_and(|(_, c)| *c != '\n') {
                            bail!("the statement has a carriage return inside a comment");
                        }
                    }
                }
                '/' if next == Some('*') => {
                    chars.next();
                    loop {
                        match chars.next() {
                            None => bail!("the statement has an unterminated comment"),
                            Some((_, '*')) if chars.next_if(|(_, c)| *c == '/').is_some() => break,
                            Some((_, '/')) if chars.peek().is_some_and(|(_, c)| *c == '*') => bail!("the statement has nested comments"),
                            _ => {}
                        }
                    }
                }
                '\'' | '"' => {
                    loop {
                        match chars.next() {
                            None => bail!("the statement has an unterminated string or name"),
                            Some((_, q)) if q == c && chars.next_if(|(_, q)| *q == c).is_none() => break,
                            _ => {}
                        }
                    }
                    out.push((Token::Other, start));
                }
                c if word_start(c) => {
                    let mut end = start + c.len_utf8();
                    while let Some((i, c)) = chars.next_if(|(_, c)| word_start(*c) || c.is_numeric()) {
                        end = i + c.len_utf8();
                    }
                    out.push((Token::Word(sql[start..end].to_uppercase()), start));
                }
                c if c.is_numeric() => {
                    while chars.next_if(|(_, c)| c.is_numeric()).is_some() {}
                    out.push((Token::Other, start));
                }
                c if c.is_whitespace() => {}
                c => out.push((Token::Symbol(c), start)),
            }
        }
        Ok(out)
    }

    fn word(t: Option<&(Token, usize)>) -> Option<&str> {
        match t {
            Some((Token::Word(w), _)) => Some(w),
            _ => None,
        }
    }

    pub fn first_word(sql: &str) -> Option<String> {
        let tokens = tokens(sql).ok()?;
        word(tokens.iter().find(|(t, _)| *t != Token::Symbol('('))).map(str::to_string)
    }

    /// The text without its final `;`, which is not part of a statement.
    pub fn statement(sql: &str) -> &str {
        without_semicolon(sql, false)
    }

    /// [`statement`] for HANA, whose routines and blocks may end in `END;`.
    pub fn statement_or_block(sql: &str) -> &str {
        without_semicolon(sql, true)
    }

    fn without_semicolon(sql: &str, keep_block: bool) -> &str {
        let Ok(tokens) = tokens(sql) else { return sql.trim() };
        let mut end = tokens.len();
        while end > 0 && tokens[end - 1].0 == Token::Symbol(';') {
            end -= 1;
        }
        let block = keep_block && matches!(word(tokens.first()), Some("DO" | "BEGIN" | "CREATE" | "ALTER")) && end > 0 && word(tokens.get(end - 1)) == Some("END");
        match tokens.get(end) {
            Some((_, start)) if !block => sql[..*start].trim(),
            _ => sql.trim(),
        }
    }

    /// The tokens of a text that holds a single statement.
    fn single(sql: &str) -> Result<Vec<(Token, usize)>> {
        let mut tokens = tokens(sql)?;
        while tokens.last().is_some_and(|(t, _)| *t == Token::Symbol(';')) {
            tokens.pop();
        }
        if tokens.iter().any(|(t, _)| *t == Token::Symbol(';')) {
            bail!("only one statement can run at a time here");
        }
        Ok(tokens)
    }

    pub fn control(sql: &str) -> Option<Control> {
        let tokens = single(sql).ok()?;
        let words: Vec<&str> = tokens.iter().map(|t| word(Some(t))).collect::<Option<_>>()?;
        match words[..] {
            ["BEGIN"] | ["BEGIN" | "START", "TRANSACTION"] | ["BEGIN", "WORK"] => Some(Control::Begin),
            ["COMMIT"] | ["COMMIT", "WORK" | "TRANSACTION"] => Some(Control::Commit),
            ["ROLLBACK"] | ["ROLLBACK", "WORK" | "TRANSACTION"] => Some(Control::Rollback),
            _ => None,
        }
    }

    /// Whether the statement may leave something in the session that a new one would not have.
    pub fn leaves_state(sql: &str) -> bool {
        !matches!(first_word(sql).as_deref(), Some("SELECT" | "WITH" | "VALUES"))
    }

    pub fn changes_rows(sql: &str) -> bool {
        matches!(first_word(sql).as_deref(), Some("INSERT" | "UPDATE" | "DELETE" | "UPSERT" | "REPLACE" | "MERGE" | "WITH"))
    }

    /// Refuses what is not certainly a query: `starts` are the first words
    /// allowed. Fails closed, so an unquoted column named like a data-changing
    /// keyword is refused too.
    pub fn check_read_only(sql: &str, starts: &[&str]) -> Result<()> {
        let tokens = single(sql).map_err(|e| e.context("this connection is read-only"))?;
        let first = tokens.iter().find(|(t, _)| *t != Token::Symbol('('));
        if !word(first).is_some_and(|w| starts.contains(&w)) {
            bail!("this connection is read-only: only queries can run");
        }
        for (i, token) in tokens.iter().enumerate() {
            let Some(w) = word(Some(token)) else { continue };
            let next = tokens.get(i + 1);
            let refused = match w {
                "UPDATE" | "DELETE" | "MERGE" | "UPSERT" | "INTO" | "NEXTVAL" | "CALL" | "EXEC" | "EXECUTE" => true,
                // Db2 has a function with this name.
                "INSERT" => next.is_none_or(|(t, _)| *t != Token::Symbol('(')),
                // SELECT … FROM FINAL TABLE (INSERT …) and NEXT VALUE FOR a sequence.
                "FINAL" | "OLD" | "NEW" => word(next) == Some("TABLE"),
                "NEXT" => word(next) == Some("VALUE"),
                _ => false,
            };
            if refused {
                bail!("this connection is read-only: {w} is not allowed (quote it if it is a name)");
            }
        }
        Ok(())
    }

    /// The one statement to explain; nothing that follows it may run.
    pub fn explainable<'a>(sql: &'a str, starts: &[&str]) -> Result<&'a str> {
        let tokens = single(sql)?;
        let first = tokens.iter().find(|(t, _)| *t != Token::Symbol('('));
        if !word(first).is_some_and(|w| starts.contains(&w)) {
            bail!("the server only explains {}", starts.join(", "));
        }
        Ok(statement(sql))
    }

    pub fn literal(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }

    pub type Row = Vec<Option<String>>;

    /// Takes a cell; empty when NULL.
    pub fn cell(row: &mut Row, i: usize) -> String {
        row.get_mut(i).and_then(Option::take).unwrap_or_default()
    }

    pub fn val_text(v: Val) -> Option<String> {
        match v {
            Val::Null => None,
            Val::Bool(b) => Some(b.to_string()),
            Val::Int(i) => Some(i.to_string()),
            Val::Float(f) => Some(f.to_string()),
            Val::Text(s) => Some(s),
            Val::Bytes(b) => Some(b.iter().map(|x| format!("{x:02X}")).collect()),
        }
    }

    /// Indexes from rows of (name, unique, primary, column) in order.
    pub fn group_indexes(rows: impl Iterator<Item = (String, bool, bool, String)>) -> Vec<IndexMeta> {
        let mut out: Vec<IndexMeta> = vec![];
        for (name, unique, primary, column) in rows {
            match out.last_mut() {
                Some(last) if last.name == name => last.columns.push(column),
                _ => out.push(IndexMeta { name, unique, primary, columns: vec![column] }),
            }
        }
        out
    }

    /// Schemas put together from the rows of a few catalog queries.
    #[derive(Default)]
    pub struct Catalog {
        relations: BTreeMap<String, BTreeMap<String, RelationMeta>>,
        functions: BTreeMap<String, Vec<FunctionMeta>>,
    }

    impl Catalog {
        pub fn relation(&mut self, schema: String, name: String, kind: RelationKind, description: String) {
            let relation = RelationMeta { name: name.clone(), kind, description: Some(description).filter(|d| !d.is_empty()), columns: vec![], constraints: vec![], stats: None };
            self.relations.entry(schema).or_default().insert(name, relation);
        }

        fn get(&mut self, schema: &str, name: &str) -> Option<&mut RelationMeta> {
            self.relations.get_mut(schema)?.get_mut(name)
        }

        pub fn column(&mut self, schema: &str, table: &str, column: ColumnMeta) {
            if let Some(r) = self.get(schema, table) {
                r.columns.push(column);
            }
        }

        /// One column of a constraint; the rows of a constraint come together, in order.
        pub fn key(&mut self, schema: &str, table: &str, constraint: String, kind: ConstraintKind, column: String, target: Option<ColumnRef>) {
            let Some(r) = self.get(schema, table) else { return };
            if let Some(c) = r.columns.iter_mut().find(|c| c.name == column) {
                c.is_primary_key |= kind == ConstraintKind::Primary;
                if c.foreign_key_to.is_none() {
                    c.foreign_key_to = target;
                }
            }
            match r.constraints.last_mut() {
                Some(last) if last.name == constraint && last.kind == kind => last.columns.push(column),
                _ => r.constraints.push(ConstraintMeta { name: constraint, kind, columns: vec![column] }),
            }
        }

        pub fn function(&mut self, schema: String, function: FunctionMeta) {
            self.functions.entry(schema).or_default().push(function);
        }

        pub fn finish(mut self) -> Vec<SchemaMeta> {
            for schema in self.functions.keys() {
                self.relations.entry(schema.clone()).or_default();
            }
            self.relations
                .into_iter()
                .map(|(name, relations)| {
                    let functions = self.functions.remove(&name).unwrap_or_default();
                    SchemaMeta { name, relations: relations.into_values().collect(), functions }
                })
                .collect()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn read_only_accepts_queries() {
            for sql in [
                "select 1 from dummy;",
                "-- note; delete\n/* drop */ (select 'insert into t' from \"UPDATE\") union select 2 from dummy ; ",
                "with a as (select 1 x from dummy) select * from a",
                "select replace(insert('abc', 1, 1, 'x'), 'a', 'b'), updated_at, t.new from t",
            ] {
                check_read_only(sql, &["SELECT", "WITH"]).unwrap_or_else(|e| panic!("{sql}: {e:#}"));
            }
        }

        #[test]
        fn read_only_refuses_everything_else() {
            for sql in [
                "",
                "insert into t values (1)",
                "/**/ delete from t",
                "select 1 from dummy; delete from t",
                "with a as (select 1 from dummy) delete from t",
                "select * from final table (insert into t values (1))",
                "select * from old table (update t set a = 1)",
                "select * from final table (update (select * from t) set a = 1)",
                "select a into b from t",
                "select seq.nextval from dummy",
                "values next value for seq",
                "values 1",
                "set transaction read write",
                "do begin delete from t; end",
                "explain plan for select 1 from dummy",
                // What one lexer calls a comment, another may run.
                "/* /* */ select 1 from dummy -- */",
                "select 1 from dummy --\r, (delete from t)",
                "select 'open",
                "select 1 /* open",
                "select 1delete from t",
            ] {
                assert!(check_read_only(sql, &["SELECT", "WITH"]).is_err(), "{sql}");
            }
        }

        #[test]
        fn explain_takes_one_statement() {
            assert_eq!(explainable("select ';' from t; -- end", &["SELECT"]).unwrap(), "select ';' from t");
            assert!(explainable("select 1 from t; delete from t", &["SELECT", "DELETE"]).is_err());
            assert!(explainable("drop table t", &["SELECT"]).is_err());
        }

        #[test]
        fn final_semicolon_stays_only_after_a_block() {
            assert_eq!(statement(" delete from t ;; "), "delete from t");
            assert_eq!(statement("begin delete from t; end;"), "begin delete from t; end");
            assert_eq!(statement_or_block("do begin delete from t; end;"), "do begin delete from t; end;");
            assert_eq!(statement_or_block("select case when 1=1 then 1 end;"), "select case when 1=1 then 1 end");
        }

        #[test]
        fn transactions_are_recognised_whole() {
            assert_eq!(control("begin;"), Some(Control::Begin));
            assert_eq!(control(" /* x */ Commit Work "), Some(Control::Commit));
            assert_eq!(control("ROLLBACK"), Some(Control::Rollback));
            assert_eq!(control("rollback to savepoint a"), None);
            assert_eq!(control("begin delete from t; end"), None);
        }

        #[test]
        fn catalog_groups_keys() {
            let column = |name: &str| ColumnMeta {
                name: name.into(),
                data_type: "INTEGER".into(),
                nullable: false,
                is_primary_key: false,
                default_value: None,
                description: None,
                foreign_key_to: None,
                fields: vec![],
            };
            let mut c = Catalog::default();
            c.relation("S".into(), "T".into(), RelationKind::Table, String::new());
            c.column("S", "T", column("A"));
            c.column("S", "T", column("B"));
            c.key("S", "T", "PK".into(), ConstraintKind::Primary, "A".into(), None);
            c.key("S", "T", "PK".into(), ConstraintKind::Primary, "B".into(), None);
            let target = ColumnRef { schema: "S".into(), table: "U".into(), column: "ID".into() };
            c.key("S", "T", "FK".into(), ConstraintKind::Foreign, "B".into(), Some(target.clone()));
            let schemas = c.finish();
            let t = &schemas[0].relations[0];
            assert_eq!(t.primary_key(), ["A", "B"]);
            assert_eq!(t.constraints.len(), 2);
            assert_eq!(t.columns[1].foreign_key_to, Some(target));
            assert!(t.columns.iter().all(|c| c.is_primary_key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core::{ConnectionConfig, OptionValue};

    #[test]
    fn types_keep_the_database_names() {
        assert_eq!(column_type(TypeId::FIXED12, 10, 2), ("DECIMAL(10,2)".to_string(), Kind::Text));
        assert_eq!(column_type(TypeId::DECIMAL, 34, i16::MAX), ("DECIMAL".to_string(), Kind::Text));
        assert_eq!(column_type(TypeId::LONGDATE, 27, 7).0, "TIMESTAMP");
        assert_eq!(catalog_type("NVARCHAR", "50", ""), "NVARCHAR(50)");
        assert_eq!(catalog_type("DECIMAL", "34", ""), "DECIMAL");
        assert_eq!(catalog_type("INTEGER", "10", "0"), "INTEGER");
    }

    #[test]
    fn values_keep_their_digits() {
        assert_eq!(plain_value(HdbValue::REAL(0.1)), Val::Float(0.1));
        assert_eq!(plain_value(HdbValue::TINYINT(255)), Val::Int(255));
        assert_eq!(plain_value(HdbValue::ARRAY(vec![HdbValue::INT(1), HdbValue::NULL])), Val::Text("[1, NULL]".into()));
        assert_eq!(timestamp("2024-01-02T03:04:05.1200000"), "2024-01-02 03:04:05.12");
        assert_eq!(timestamp("2024-01-02T03:04:00.0000000"), "2024-01-02 03:04:00");
        assert_eq!(timestamp("2024-01-02T03:04:00"), "2024-01-02 03:04:00");
    }

    #[test]
    fn only_some_errors_end_the_transaction() {
        let error = |code| HanaError { text: "x".into(), code: Some(code) };
        assert!(error(139).rolled_back() && error(133).rolled_back());
        assert!(!error(259).rolled_back());
    }

    #[test]
    fn a_missing_password_is_a_refused_login() {
        let mut config = ConnectionConfig::new(Dialect::Hana);
        config.endpoint = "h:39041/HXE".into();
        config.user = "U".into();
        config.options.insert("readOnly".into(), OptionValue::Bool(true));
        let e = Target::new(&ConnectParams { config: config.clone(), password: None }).err().unwrap();
        assert!(e.to_string().contains("authentication failed"));
        let target = Target::new(&ConnectParams { config, password: Some("secret".into()) }).unwrap();
        assert!(target.read_only);
        assert_eq!((target.params.dbname(), target.address.as_str()), (Some("HXE"), "h:39041"));
    }
}
