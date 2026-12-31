//! MySQL, MariaDB and the databases that speak their protocol (TiDB,
//! SingleStore) through mysql_async. Cancel (and stopping a result at the
//! budget) sends `KILL QUERY` on a second connection.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use async_trait::async_trait;
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::*;
use mysql_async::{Opts, OptsBuilder, SslOpts, Value};
use omni_core::*;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::endpoint::parse_host_endpoint;
use crate::postgres::{lead, percent_decode, split_url_params, statements, tokens, Syntax, Tok};

/// Connect, TLS and login together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a cancelled statement may take to stop; under the engine's 3 s grace.
const CANCEL_WAIT: Duration = Duration::from_secs(2);
/// How long the server may keep sending rows of a full result after the kill.
const DRAIN_WAIT: Duration = Duration::from_secs(10);

pub struct MySqlDriver;

/// URL parameters mysql_async reads; any other makes it fail.
const URL_KEYS: &[&str] = &[
    "pool_min", "pool_max", "inactive_connection_ttl", "ttl_check_interval", "conn_ttl", "abs_conn_ttl", "abs_conn_ttl_jitter", "tcp_keepalive",
    "max_allowed_packet", "wait_timeout", "enable_cleartext_plugin", "reset_connection", "tcp_nodelay", "stmt_cache_size", "prefer_socket", "secure_auth",
    "client_found_rows", "socket", "compression", "require_ssl", "verify_ca", "verify_identity", "built_in_roots",
];

/// What an encrypted connection checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Checks {
    certificate: bool,
    host: bool,
}

/// The encryption other clients' URL parameters ask for (`ssl-mode=REQUIRED`,
/// `tls=true`, `sslaccept=strict`…); `None` when they ask for none.
fn url_tls(params: &[(String, String)]) -> Result<Option<Checks>> {
    let mut found = None;
    for (key, value) in params {
        let key = key.to_ascii_lowercase().replace(['-', '_'], "");
        let value = value.to_ascii_lowercase().replace('-', "_");
        let checks = match (key.as_str(), value.as_str()) {
            ("sslmode", "required" | "require") | ("ssl" | "usessl" | "requiressl", "true" | "1") | ("tls", "skip_verify") => (false, false),
            ("sslmode", "verify_ca") => (true, false),
            ("sslmode", "verify_identity" | "verify_full") | ("sslaccept", "strict") => (true, true),
            ("sslaccept", "accept_invalid_certs") => (false, false),
            ("sslmode", "disabled" | "disable" | "preferred" | "prefer") | ("ssl" | "usessl" | "requiressl" | "tls", "false" | "0" | "preferred" | "") => continue,
            // The options of Node's clients.
            ("ssl", json) if json.starts_with('{') => {
                let verify = !json.split_whitespace().collect::<String>().contains("\"rejectunauthorized\":false");
                (verify, verify)
            }
            // true, or the name of a configuration in the other program.
            ("tls", _) => (true, true),
            ("sslmode" | "ssl" | "usessl" | "requiressl" | "sslaccept", _) => bail!("unknown value in the connection URL: {key}={value}"),
            _ => continue,
        };
        let old = found.unwrap_or(Checks { certificate: false, host: false });
        found = Some(Checks { certificate: old.certificate || checks.0, host: old.host || checks.1 });
    }
    Ok(found)
}

/// `None` connects in plain text. The options win over the URL, except that
/// `tls` and a product that needs TLS always encrypt.
fn tls_policy(c: &ConnectionConfig, url: Option<Checks>) -> Option<Checks> {
    let verified = !c.option_bool("trustServerCertificate").unwrap_or(false);
    let asked = Checks { certificate: verified, host: verified };
    if c.option_bool("tls") == Some(true) {
        return Some(asked);
    }
    if c.option_bool("ssl") == Some(true) {
        let verify = c.option_bool("rejectUnauthorized").unwrap_or(false);
        return Some(Checks { certificate: verify, host: verify });
    }
    url.or_else(|| c.product().is_some_and(|p| p.requires_tls).then_some(asked))
}

fn opts(p: &ConnectParams) -> Result<Opts> {
    let c = &p.config;
    let endpoint = c.endpoint.trim();
    let default_port = c.product().map_or(3306, |p| p.default_port);
    let mut others = Vec::new();
    let mut b = if endpoint.starts_with("mysql://") || endpoint.starts_with("mariadb://") {
        let (url, extra) = split_url_params(&endpoint.replacen("mariadb://", "mysql://", 1), URL_KEYS);
        others = extra;
        let b = OptsBuilder::from_opts(Opts::from_url(&url).context("invalid MySQL URL")?);
        let authority = url.trim_start_matches("mysql://").split(['/', '?']).next().unwrap_or_default();
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if parse_host_endpoint(host).port.is_none() { b.tcp_port(default_port) } else { b }
    } else {
        let (address, query) = endpoint.split_once('?').unwrap_or((endpoint, ""));
        others.extend(query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), percent_decode(v))));
        let e = parse_host_endpoint(address);
        OptsBuilder::default().ip_or_hostname(e.host).tcp_port(e.port.unwrap_or(default_port)).db_name(e.database)
    };
    if !c.user.is_empty() {
        b = b.user(Some(c.user.clone()));
    }
    if let Some(pw) = p.password.as_deref() {
        b = b.pass(Some(pw.to_string()));
    }
    if let Some(checks) = tls_policy(c, url_tls(&others)?) {
        let ca = c.option_str("sslrootcert").map(str::to_string).or_else(|| {
            others.iter().find(|(k, v)| matches!(k.to_ascii_lowercase().replace(['-', '_'], "").as_str(), "sslca" | "sslrootcert") && !v.is_empty()).map(|(_, v)| v.clone())
        });
        b = b.ssl_opts(Some(
            SslOpts::default()
                .with_root_certs(ca.into_iter().map(|path| PathBuf::from(path).into()).collect())
                .with_danger_accept_invalid_certs(!checks.certificate)
                .with_danger_skip_domain_validation(!checks.host),
        ));
    }
    // Report matched rows, like the previous app (mysql2's FOUND_ROWS):
    // grid edits check that exactly one row matched its key.
    Ok(b.prefer_socket(false).client_found_rows(true).into())
}

#[async_trait]
impl Driver for MySqlDriver {
    async fn connect(&self, p: &ConnectParams) -> Result<Box<dyn Connection>> {
        let opts = opts(p)?;
        let read_only = p.config.option_bool("readOnly").unwrap_or(false);
        let session = Session::open(&opts).await?;
        Ok(Box::new(MySqlConnection { session, opts, read_only, stale: false }))
    }
}

/// Databases whose catalog or SQL differs from MySQL's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    MySql,
    TiDb,
    SingleStore,
}

/// Which server statement to kill.
#[derive(Debug, Clone, Copy)]
struct Target {
    flavor: Flavor,
    /// From `CONNECTION_ID()`: the handshake's field has only 32 bits.
    id: u64,
    /// SingleStore's aggregator: ids are only unique within one.
    aggregator: Option<u64>,
}

struct Session {
    conn: mysql_async::Conn,
    target: Target,
}

async fn open(opts: &Opts) -> Result<mysql_async::Conn> {
    match tokio::time::timeout(CONNECT_TIMEOUT, mysql_async::Conn::new(opts.clone())).await {
        Ok(r) => r.map_err(|e| connect_error(e, opts)),
        Err(_) => bail!("the server did not answer within {} s", CONNECT_TIMEOUT.as_secs()),
    }
}

async fn aggregator(conn: &mut mysql_async::Conn) -> Option<u64> {
    conn.query_first::<Option<String>, _>("SELECT @@aggregator_id").await.ok()??.and_then(|v| v.parse().ok())
}

impl Session {
    async fn open(opts: &Opts) -> Result<Self> {
        let mut conn = open(opts).await?;
        conn.query_drop("SET NAMES utf8mb4").await.map_err(|e| server_error(e.into()))?;
        let fallback = conn.id() as u64;
        let first: Option<(Option<String>, Option<u64>)> = conn.query_first("SELECT VERSION(), CONNECTION_ID()").await.map_err(|e| server_error(e.into()))?;
        let (version, id) = first.unwrap_or_default();
        let version = version.unwrap_or_default();
        let flavor = if version.contains("TiDB") {
            Flavor::TiDb
        } else if version.contains("MariaDB") {
            Flavor::MySql
        } else {
            // SingleStore calls itself MySQL; the variable is only its own.
            let rows: Vec<mysql_async::Row> = conn.query("SHOW VARIABLES LIKE 'memsql_version'").await.unwrap_or_default();
            if rows.is_empty() { Flavor::MySql } else { Flavor::SingleStore }
        };
        let aggregator = if flavor == Flavor::SingleStore { aggregator(&mut conn).await } else { None };
        Ok(Self { conn, target: Target { flavor, id: id.unwrap_or(fallback), aggregator } })
    }
}

pub struct MySqlConnection {
    session: Session,
    opts: Opts,
    read_only: bool,
    /// The last statement was left running: the session is reopened before
    /// the next one.
    stale: bool,
}

fn kind_of(col: &mysql_async::Column) -> Kind {
    use ColumnType::*;
    let binary = col.flags().contains(ColumnFlags::BINARY_FLAG) && col.character_set() == 63;
    match col.column_type() {
        MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_LONG | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_INT24 | MYSQL_TYPE_YEAR => {
            if col.column_type() == MYSQL_TYPE_LONGLONG && col.flags().contains(ColumnFlags::UNSIGNED_FLAG) {
                Kind::Text // u64 does not fit i64
            } else {
                Kind::Int
            }
        }
        MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => Kind::Float,
        MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR | MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_BIT
            if binary || col.column_type() == MYSQL_TYPE_GEOMETRY || col.column_type() == MYSQL_TYPE_BIT =>
        {
            Kind::Bytes
        }
        _ => Kind::Text,
    }
}

fn type_name(col: &mysql_async::Column) -> String {
    format!("{:?}", col.column_type()).trim_start_matches("MYSQL_TYPE_").trim_start_matches("NEW").to_ascii_lowercase()
}

fn val(v: Value) -> Val {
    match v {
        Value::NULL => Val::Null,
        Value::Int(i) => Val::Int(i),
        Value::UInt(u) => i64::try_from(u).map(Val::Int).unwrap_or_else(|_| Val::Text(u.to_string())),
        Value::Float(f) => Val::Float(f as f64),
        Value::Double(f) => Val::Float(f),
        Value::Bytes(b) => match String::from_utf8(b) {
            Ok(s) => Val::Text(s),
            Err(e) => Val::Bytes(e.into_bytes()),
        },
        Value::Date(y, mo, d, h, mi, s, us) => Val::Text(if (h, mi, s, us) == (0, 0, 0, 0) {
            format!("{y:04}-{mo:02}-{d:02}")
        } else if us == 0 {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
        } else {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}")
        }),
        Value::Time(neg, d, h, mi, s, us) => {
            let h = d * 24 + h as u32;
            let sign = if neg { "-" } else { "" };
            Val::Text(if us == 0 {
                format!("{sign}{h:02}:{mi:02}:{s:02}")
            } else {
                format!("{sign}{h:02}:{mi:02}:{s:02}.{us:06}")
            })
        }
    }
}

/// MySQL sends a VECTOR as little-endian floats, TiDB as its text.
fn vector_text(v: Value) -> Val {
    match v {
        Value::Bytes(b) if b.starts_with(b"[") && b.ends_with(b"]") && b.is_ascii() => Val::Text(String::from_utf8_lossy(&b).into_owned()),
        Value::Bytes(b) if b.len() % 4 == 0 => {
            let items: Vec<String> = b.as_chunks().0.iter().map(|c| f32::from_le_bytes(*c).to_string()).collect();
            Val::Text(format!("[{}]", items.join(",")))
        }
        Value::Bytes(b) => Val::Bytes(b),
        v => val(v),
    }
}

/// Stops what `target` is running, from a connection of its own.
async fn kill_query(opts: Opts, target: Target) {
    let Ok(mut c) = open(&opts).await else { return };
    let id = target.id;
    let sql = match target.flavor {
        Flavor::MySql => format!("KILL QUERY {id}"),
        // The form that also works without the global kill.
        Flavor::TiDb => format!("KILL TIDB QUERY {id}"),
        // A load balancer may answer with another aggregator, where the same
        // id is someone else's.
        Flavor::SingleStore => match (target.aggregator, aggregator(&mut c).await) {
            (Some(own), Some(here)) if own != here => format!("KILL QUERY {id} {own}"),
            _ => format!("KILL QUERY {id}"),
        },
    };
    let _ = c.query_drop(sql).await;
    let _ = c.disconnect().await;
}

/// The message once: mysql_async repeats it for each of its own layers.
fn server_error(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<mysql_async::Error>() {
        Some(mysql_async::Error::Server(s)) => anyhow::anyhow!("{s}"),
        Some(mysql_async::Error::Io(_)) => anyhow::anyhow!("connection error: {}", e.root_cause()),
        _ => e,
    }
}

fn connect_error(e: mysql_async::Error, opts: &Opts) -> anyhow::Error {
    let refused = matches!(&e, mysql_async::Error::Server(s) if matches!(s.code, 1045 | 1698));
    let verified = opts.ssl_opts().is_some_and(|s| !s.accept_invalid_certs());
    let text = format!("{:#}", server_error(e.into()));
    if refused {
        anyhow::anyhow!("authentication failed: {text}")
    } else if verified && text.to_lowercase().contains("certificate") {
        anyhow::anyhow!("{text}\nHINT: a server with its own certificate authority needs its CA file (ssl-ca) in the connection URL, or its certificate trusted in the connection's options")
    } else {
        anyhow::anyhow!(text)
    }
}

fn q(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

// ───────── SQL text

/// Every way the server may read the quotes: backslashes escape or not by
/// `sql_mode`, which the text does not show. Checks must hold for all.
fn readings(sql: &str) -> impl Iterator<Item = Vec<Tok>> {
    [(true, true), (true, false), (false, true), (false, false)]
        .into_iter()
        .map(move |(single_escapes, double_escapes)| tokens(sql, Syntax { mysql: true, single_escapes, double_escapes }))
}

/// Words that write, lock or leave the database, wherever they appear. The
/// ones that are also functions count only without a parenthesis.
const WRITES: &[&str] = &[
    "INSERT", "REPLACE", "TRUNCATE", "UPDATE", "DELETE", "MERGE", "LOAD", "CALL", "CREATE", "ALTER", "DROP", "RENAME", "GRANT", "REVOKE", "LOCK",
];

/// Text checks of a read-only connection. MySQL and MariaDB also run the
/// statement in a read-only transaction; TiDB accepts that only as a no-op and
/// SingleStore has none, so there this is the whole protection.
fn check_read_only(sql: &str) -> Result<()> {
    for t in readings(sql) {
        if t.contains(&Tok::Executable) {
            bail!("read-only connection: /*! */ comments are not allowed");
        }
        if statements(&t) != 1 {
            bail!("read-only connection: run one statement at a time");
        }
        let first = lead(&t);
        if !matches!(first, "SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN") {
            bail!("read-only connection: {} is not allowed", if first.is_empty() { "this statement" } else { first });
        }
        for (i, tok) in t.iter().enumerate() {
            let (Tok::Word(name) | Tok::Quoted(name)) = tok else { continue };
            let upper = name.to_uppercase();
            let next = t.get(i + 1);
            let call = next == Some(&Tok::Punct('('));
            // t.update is a column; in "1.into" the number ends at the point.
            let column = i > 1
                && t[i - 1] == Tok::Punct('.')
                && match &t[i - 2] {
                    Tok::Quoted(_) => true,
                    Tok::Word(w) => !w.starts_with(|c: char| c.is_ascii_digit()),
                    _ => false,
                };
            let word = matches!(tok, Tok::Word(_)) && !column;
            let write = word
                && (upper == "INTO"
                    || upper == "NEXT" && next == Some(&Tok::Word("VALUE".into()))
                    || first != "SHOW" && WRITES.contains(&upper.as_str()) && !(call && matches!(upper.as_str(), "INSERT" | "REPLACE" | "TRUNCATE")));
            // Sequences move even when the transaction is undone.
            if write || call && matches!(upper.as_str(), "NEXTVAL" | "SETVAL") {
                bail!("read-only connection: {upper} is not allowed");
            }
        }
    }
    Ok(())
}

/// The text protocol runs every statement in `sql`; EXPLAIN would cover only
/// the first.
fn check_explainable(sql: &str) -> Result<()> {
    for t in readings(sql) {
        if statements(&t) > 1 || t.contains(&Tok::Executable) {
            bail!("only one statement can be explained");
        }
        if matches!(lead(&t), "ANALYZE" | "EXPLAIN" | "PROFILE") {
            bail!("{} statements have no plan", lead(&t));
        }
    }
    Ok(())
}

/// Rows of an EXPLAIN table as tab-separated text under its column names.
fn table_text(rows: Vec<mysql_async::Row>) -> String {
    let mut lines = Vec::new();
    if let Some(first) = rows.first() {
        lines.push(first.columns_ref().iter().map(|c| c.name_str().into_owned()).collect::<Vec<_>>().join("\t"));
    }
    lines.extend(rows.into_iter().map(|r| r.unwrap().into_iter().map(|v| CellValue::from(val(v)).to_display()).collect::<Vec<_>>().join("\t")));
    lines.join("\n")
}

/// Runs `sql` on `conn`; `stop` fires when `out` is full.
async fn run(conn: &mut mysql_async::Conn, sql: &str, out: &ResultSet, stop: &CancellationToken) -> Result<()> {
    let mut result = conn.query_iter(sql).await?;
    let mut writer: Option<BatchWriter> = None;
    let mut affected = 0u64;
    loop {
        let cols = result.columns();
        match cols {
            Some(cols) if !cols.is_empty() && writer.is_none() => {
                let specs: Vec<ColSpec> = cols
                    .iter()
                    .map(|c| ColSpec { name: c.name_str().into_owned(), db_type: type_name(c), kind: kind_of(c) })
                    .collect();
                let kinds: Vec<(Kind, bool)> = specs.iter().zip(cols.iter()).map(|(s, c)| (s.kind, c.column_type().is_vector_type())).collect();
                let mut w = BatchWriter::new(out, &specs);
                while let Some(row) = result.next().await? {
                    let vals = row.unwrap().into_iter().zip(&kinds).map(|(v, (k, vector))| {
                        if *vector {
                            return vector_text(v);
                        }
                        match (val(v), k) {
                            (Val::Text(s), Kind::Bytes) => Val::Bytes(s.into_bytes()),
                            (v, _) => v,
                        }
                    });
                    if !w.push_row(vals) {
                        stop.cancel();
                        break;
                    }
                }
                writer = Some(w);
            }
            _ => {
                affected += result.affected_rows();
            }
        }
        // Drain the rest of this result set and move to the next one.
        while !result.is_empty() {
            if result.next().await?.is_none() {
                break;
            }
        }
        if result.is_empty() {
            break;
        }
    }
    drop(result);
    if writer.is_none() {
        out.set_rows_affected(affected);
    }
    Ok(())
}

impl MySqlConnection {
    async fn conn(&mut self) -> Result<&mut mysql_async::Conn> {
        if self.stale {
            self.session = Session::open(&self.opts).await?;
            self.stale = false;
        }
        Ok(&mut self.session.conn)
    }

    /// Runs `sql`, killing it on the server when `cancel` fires or the result
    /// is full.
    async fn stream(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        self.conn().await?;
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let (target, opts) = (self.session.target, self.opts.clone());
        let stop = CancellationToken::new();
        let watcher = {
            let (cancel, stop) = (cancel.clone(), stop.clone());
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = stop.cancelled() => {}
                }
                kill_query(opts, target).await;
            })
        };
        // Until the statement ends, its half-read answer is on the connection.
        self.stale = true;
        let result = tokio::select! {
            biased;
            r = run(&mut self.session.conn, sql, out, &stop) => Some(r),
            _ = async { cancel.cancelled().await; tokio::time::sleep(CANCEL_WAIT).await } => None,
            _ = async { stop.cancelled().await; tokio::time::sleep(DRAIN_WAIT).await } => None,
        };
        if result.is_some() {
            self.stale = false;
        }
        if cancel.is_cancelled() || stop.is_cancelled() {
            // Sent late, the kill would stop the next statement.
            let _ = tokio::time::timeout(Duration::from_millis(400), watcher).await;
        } else {
            watcher.abort();
        }
        match result {
            None if cancel.is_cancelled() => bail!("query cancelled (the server did not stop in time; the session was reset)"),
            None => Ok(()),
            Some(Err(_)) if cancel.is_cancelled() => bail!("query cancelled"),
            Some(Err(_)) if stop.is_cancelled() => Ok(()),
            Some(r) => r.map_err(server_error),
        }
    }
}

#[async_trait]
impl Connection for MySqlConnection {
    async fn ping(&mut self) -> Result<()> {
        self.conn().await?.ping().await?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if !self.read_only {
            return self.stream(sql, out, cancel).await;
        }
        check_read_only(sql)?;
        self.conn().await?;
        if self.session.target.flavor != Flavor::MySql {
            return self.stream(sql, out, cancel).await;
        }
        self.session.conn.query_drop("START TRANSACTION READ ONLY").await.map_err(|e| server_error(e.into()))?;
        let result = self.stream(sql, out, cancel).await;
        // A session left stale is reopened, which also ends its transaction.
        if !self.stale {
            let undone = tokio::time::timeout(Duration::from_millis(300), self.session.conn.query_drop("ROLLBACK")).await;
            self.stale = !matches!(undone, Ok(Ok(())));
        }
        result
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        // TiDB spells its own in upper case and compares by case.
        let own = if self.session.target.flavor == Flavor::SingleStore {
            "AND LOWER(schema_name) NOT IN ('cluster','memsql') AND schema_name NOT REGEXP '^cluster_[0-9]+$'"
        } else {
            ""
        };
        Ok(self
            .conn()
            .await?
            .query(format!(
                "SELECT schema_name FROM information_schema.schemata
                 WHERE LOWER(schema_name) NOT IN ('information_schema','performance_schema','metrics_schema','mysql','sys') {own} ORDER BY schema_name"
            ))
            .await
            .map_err(|e| server_error(e.into()))?)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let schemas = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        if schemas.is_empty() {
            return Ok(vec![]);
        }
        let list = schemas.iter().map(|s| q(s)).collect::<Vec<_>>().join(",");
        let conn = self.conn().await?;
        let cols: Vec<(String, String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, String)> = conn
            .query(format!(
                "SELECT t.table_schema, t.table_name, t.table_type, NULLIF(t.table_comment, ''),
                        c.column_name, c.column_type, c.is_nullable, c.column_default, NULLIF(c.column_comment, ''), COALESCE(c.column_key, '')
                 FROM information_schema.tables t
                 LEFT JOIN information_schema.columns c ON c.table_schema = t.table_schema AND c.table_name = t.table_name
                 WHERE t.table_schema IN ({list}) AND t.table_type <> 'SEQUENCE'
                 ORDER BY t.table_schema, t.table_name, c.ordinal_position"
            ))
            .await
            .map_err(|e| server_error(e.into()))?;
        let keys: Vec<(String, String, String, String, Option<String>, Option<String>, Option<String>)> = conn
            .query(format!(
                "SELECT k.table_schema, k.table_name, k.constraint_name, k.column_name,
                        k.referenced_table_schema, k.referenced_table_name, k.referenced_column_name
                 FROM information_schema.key_column_usage k
                 WHERE k.table_schema IN ({list}) ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position"
            ))
            .await
            .map_err(|e| server_error(e.into()))?;
        let uniques: Vec<(String, String, String, String)> = conn
            .query(format!(
                "SELECT table_schema, table_name, constraint_name, constraint_type FROM information_schema.table_constraints
                 WHERE table_schema IN ({list})"
            ))
            .await
            .map_err(|e| server_error(e.into()))?;
        let funcs: Vec<(String, String, String, Option<String>)> = conn
            .query(format!(
                "SELECT routine_schema, routine_name, routine_type, NULLIF(dtd_identifier, '') FROM information_schema.routines
                 WHERE routine_schema IN ({list}) ORDER BY routine_schema, routine_name"
            ))
            .await
            .map_err(|e| server_error(e.into()))?;

        let mut out: Vec<SchemaMeta> =
            schemas.iter().map(|s| SchemaMeta { name: s.clone(), relations: vec![], functions: vec![] }).collect();
        for (schema, table, ttype, tcomment, col, ctype, nullable, default, comment, key) in cols {
            let Some(s) = out.iter_mut().find(|s| s.name == schema) else { continue };
            if s.relations.last().is_none_or(|r| r.name != table) {
                s.relations.push(RelationMeta {
                    name: table,
                    kind: if ttype.contains("VIEW") { RelationKind::View } else { RelationKind::Table },
                    description: tcomment,
                    columns: vec![],
                    constraints: vec![],
                    stats: None,
                });
            }
            if let Some(name) = col {
                s.relations.last_mut().unwrap().columns.push(ColumnMeta {
                    name,
                    data_type: ctype.unwrap_or_default(),
                    nullable: nullable.is_none_or(|n| n.eq_ignore_ascii_case("YES")),
                    is_primary_key: key.eq_ignore_ascii_case("PRI"),
                    default_value: default,
                    description: comment,
                    foreign_key_to: None,
                    fields: vec![],
                });
            }
        }
        for (schema, table, cname, ctype) in uniques {
            let kind = match ctype.to_uppercase().as_str() {
                "PRIMARY KEY" => ConstraintKind::Primary,
                "FOREIGN KEY" => ConstraintKind::Foreign,
                "UNIQUE" => ConstraintKind::Unique,
                _ => continue,
            };
            let columns: Vec<String> = keys
                .iter()
                .filter(|k| k.0 == schema && k.1 == table && k.2 == cname)
                .map(|k| k.3.clone())
                .collect();
            let Some(rel) = out.iter_mut().find(|s| s.name == schema).and_then(|s| s.relations.iter_mut().find(|r| r.name == table)) else {
                continue;
            };
            if kind == ConstraintKind::Foreign {
                for k in keys.iter().filter(|k| k.0 == schema && k.1 == table && k.2 == cname) {
                    if let (Some(rs), Some(rt), Some(rc)) = (&k.4, &k.5, &k.6)
                        && let Some(c) = rel.columns.iter_mut().find(|c| c.name == k.3) {
                            c.foreign_key_to = Some(ColumnRef { schema: rs.clone(), table: rt.clone(), column: rc.clone() });
                        }
                }
            }
            rel.constraints.push(ConstraintMeta { name: cname, kind, columns });
        }
        for (schema, name, rtype, ret) in funcs {
            if let Some(s) = out.iter_mut().find(|s| s.name == schema) {
                s.functions.push(FunctionMeta {
                    name,
                    signature: String::new(),
                    return_type: ret,
                    kind: if rtype == "PROCEDURE" { FunctionKind::Procedure } else { FunctionKind::Function },
                });
            }
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        // Text protocol: SingleStore may have no prepared statements.
        let (s, t) = (q(schema), q(table));
        let read = |column: &str| {
            format!(
                "SELECT index_name, non_unique, {column} FROM information_schema.statistics
                 WHERE table_schema = {s} AND table_name = {t} ORDER BY index_name, seq_in_index"
            )
        };
        let conn = self.conn().await?;
        let mut rows: Vec<(String, i64, Option<String>)> = conn.query(read("column_name")).await.map_err(|e| server_error(e.into()))?;
        // An index on an expression has no column (TiDB writes the text NULL);
        // only MySQL 8 and TiDB have the expression.
        if rows.iter().any(|r| r.2.as_deref().is_none_or(|c| c == "NULL"))
            && let Ok(better) = conn.query(read("COALESCE(expression, column_name)")).await
        {
            rows = better;
        }
        let mut out: Vec<IndexMeta> = Vec::new();
        for (name, non_unique, col) in rows {
            // SingleStore's entry for how rows are spread, not an index.
            if name.starts_with("__SHARDKEY") {
                continue;
            }
            let col = col.unwrap_or_else(|| "(expression)".into());
            match out.last_mut() {
                Some(i) if i.name == name => i.columns.push(col),
                _ => out.push(IndexMeta { primary: name.eq_ignore_ascii_case("PRIMARY"), unique: non_unique == 0, name, columns: vec![col] }),
            }
        }
        Ok(out)
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let target = format!("{}.{}", Dialect::MySql.quote_ident(schema), Dialect::MySql.quote_ident(name));
        let (what, col) = match kind {
            DefinitionKind::Table => ("TABLE", 1),
            DefinitionKind::View => ("VIEW", 1),
            DefinitionKind::Function => ("FUNCTION", 2),
            DefinitionKind::Procedure => ("PROCEDURE", 2),
        };
        let text = |row: mysql_async::Row| format!("{};", row.get::<Option<String>, _>(col).flatten().unwrap_or_default().trim_end().trim_end_matches(';'));
        let flavor = self.session.target.flavor;
        let conn = self.conn().await?;
        let sql = format!("SHOW CREATE {what} {target}");
        match conn.query_first::<mysql_async::Row, _>(&sql).await {
            Ok(row) => Ok(text(row.with_context(|| format!("{target} not found"))?)),
            // SingleStore wants the variant of an overloaded routine.
            Err(e) if flavor == Flavor::SingleStore && col == 2 => {
                let mut variants = Vec::new();
                while let Ok(Some(row)) = conn.query_first(format!("{sql} WITH ID {}", variants.len())).await {
                    variants.push(text(row));
                }
                if variants.is_empty() { Err(server_error(e.into())) } else { Ok(variants.join("\n\n")) }
            }
            Err(e) => Err(server_error(e.into())),
        }
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let flavor = self.session.target.flavor;
        let conn = self.conn().await?;
        // Prepared, never a text query: the server refuses a second
        // statement, which a text query would run.
        let json = match flavor {
            Flavor::MySql => conn.exec::<String, _, _>(format!("EXPLAIN FORMAT=JSON {sql}"), ()).await,
            Flavor::TiDb => match conn.exec::<String, _, _>(format!("EXPLAIN FORMAT='tidb_json' {sql}"), ()).await {
                Ok(rows) => Ok(rows),
                // Versions without that format.
                Err(mysql_async::Error::Server(_)) => {
                    let rows: Vec<mysql_async::Row> = conn.exec(format!("EXPLAIN FORMAT='brief' {sql}"), ()).await.map_err(|e| server_error(e.into()))?;
                    return Ok(Plan { format: PlanFormat::Text, text: table_text(rows) });
                }
                Err(e) => Err(e),
            },
            // It may have no prepared statements, so the text is checked here.
            Flavor::SingleStore => {
                check_explainable(sql)?;
                conn.query::<String, _>(format!("EXPLAIN JSON {sql}")).await
            }
        };
        let rows = json.map_err(|e| server_error(e.into()))?;
        Ok(Plan { format: PlanFormat::Json, text: rows.join("\n") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(endpoint: &str, options: &[(&str, OptionValue)]) -> ConnectParams {
        let mut config = ConnectionConfig::new(Dialect::MySql);
        config.endpoint = endpoint.into();
        config.options = options.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        ConnectParams { config, password: None }
    }

    #[test]
    fn tls_follows_the_options_and_pasted_urls() {
        // (encrypted, certificate checked, host checked)
        let policy = |endpoint: &str, options: &[(&str, OptionValue)]| {
            let o = opts(&params(endpoint, options)).unwrap();
            o.ssl_opts().map(|s| (!s.accept_invalid_certs(), !s.skip_domain_validation()))
        };
        let yes = OptionValue::Bool(true);
        assert_eq!(policy("h/db", &[]), None);
        assert_eq!(policy("h/db", &[("ssl", yes.clone())]), Some((false, false)));
        assert_eq!(policy("h/db", &[("ssl", yes.clone()), ("rejectUnauthorized", yes.clone())]), Some((true, true)));
        assert_eq!(policy("h/db", &[("tls", yes.clone())]), Some((true, true)));
        assert_eq!(policy("h/db", &[("tls", yes.clone()), ("trustServerCertificate", yes.clone())]), Some((false, false)));
        assert_eq!(policy("mysql://h/db?ssl-mode=REQUIRED", &[]), Some((false, false)));
        assert_eq!(policy("mysql://h/db?ssl-mode=VERIFY_CA&connect_timeout=5", &[]), Some((true, false)));
        assert_eq!(policy("mysql://h/db?sslaccept=strict", &[]), Some((true, true)));
        assert_eq!(policy("mysql://h/db?require_ssl=true&verify_ca=false", &[]), Some((false, true)));
    }

    #[test]
    fn default_port_follows_the_product() {
        let tidb = [("product", OptionValue::Text("tidb".into()))];
        for (endpoint, port) in [("h/test", 4000), ("h:3306/test", 3306), ("mysql://u:p@h/test", 4000), ("mysql://u:p@h:3306/test?charset=utf8", 3306)] {
            let o = opts(&params(endpoint, &tidb)).unwrap();
            assert_eq!((o.ip_or_hostname(), o.tcp_port(), o.db_name()), ("h", port, Some("test")), "{endpoint}");
        }
        assert_eq!(opts(&params("mysql://h/db", &[])).unwrap().tcp_port(), 3306);
    }

    #[test]
    fn read_only_connections_refuse_writes() {
        for sql in [
            "select 1", "(select 1);", "show create table t", "select replace(a, 'x', 'y') from t", "select 'it\\'s'", "with x as (select 1) select * from x",
            "select t.update, `delete` from t", "# c\ndescribe t", "explain select 1", "select 1 --x",
        ] {
            assert!(check_read_only(sql).is_ok(), "{sql}");
        }
        for sql in [
            "", "delete from t", "select 1; delete from t", "with x as (select 1) delete from t", "with x as (select 1) insert into t select * from x",
            "select 1 into outfile 'x'", "select 1.into outfile 'x'", "select 1.5into outfile 'x'", "select .5into outfile 'x'", "select 1e5into outfile 'x'", "select * from t for update", "explain analyze delete from t", "select 1 /*!, sleep(1) */",
            "select /*M! 1 */ 1", "/*! delete from t */", "select nextval(s)", "select next value for s", "call p()", "set @x = 1", "commit", "show tables; drop table t",
            // One statement or two, depending on the server's sql_mode.
            "select 'a\\'; delete from t; -- '", "select \"a\\\"; delete from t; -- \"",
        ] {
            assert!(check_read_only(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn explains_one_statement_only() {
        assert!(check_explainable("select ';' from t;").is_ok());
        for sql in ["select 1; delete from t", "select 'a\\'; delete from t; -- '", "select 1 /*! ; delete from t */", "analyze table t"] {
            assert!(check_explainable(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn vectors_are_text_in_both_forms() {
        let binary = [1f32.to_le_bytes(), (-2.5f32).to_le_bytes()].concat();
        assert_eq!(vector_text(Value::Bytes(binary)), Val::Text("[1,-2.5]".into()));
        assert_eq!(vector_text(Value::Bytes(b"[1,2]".to_vec())), Val::Text("[1,2]".into()));
        assert_eq!(vector_text(Value::NULL), Val::Null);
    }
}
