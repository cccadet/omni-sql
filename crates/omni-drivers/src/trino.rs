//! Trino over its client protocol: `POST /v1/statement`, then one GET per
//! page of rows until the answer has no `nextUri`.
//!
//! The session (catalog, schema, properties, roles, prepared statements,
//! transaction) lives in the client: the server changes it through response
//! headers and expects it back with each statement.
//!
//! Trino has three levels (catalog.schema.table). A connection shows the
//! schemas of one catalog, the one unqualified names resolve in:
//! `host:port/catalog` or `host:port/catalog/schema`. Without one, the only
//! catalog that is not the server's own is taken; when there are several the
//! connection still runs qualified names, and listing schemas names the
//! catalogs to choose from.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::pin::pin;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine as _;
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, DefinitionKind, Dialect, Driver, FunctionKind, FunctionMeta, IndexMeta, Plan,
    PlanFormat, RelationKind, RelationMeta, ResultSet, SchemaMeta,
};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Response, StatusCode};
use serde_json::Value;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::http::{self, Backoff, CANCEL_TIMEOUT};

/// Covers the first statement, which is slow on a server that just started.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a page is asked for again while the server or a proxy is busy.
const RETRY_FOR: Duration = Duration::from_secs(60);
/// The same while nothing answers at the address: a coordinator that stopped
/// takes its queries with it.
const RETRY_UNREACHABLE: Duration = Duration::from_secs(10);
const BATCH_BYTES: usize = 8 << 20;
/// Functions are listed with one statement per schema.
const MAX_FUNCTION_SCHEMAS: usize = 50;
const NO_TRANSACTION: &str = "NONE";

static NULL: Value = Value::Null;

// ───────────────────────── reading SQL

#[derive(Debug, PartialEq)]
pub(crate) enum Token<'a> {
    Word(&'a str),
    /// A quoted identifier, without the quotes.
    Quoted(String),
    /// Punctuation; `'` stands for a whole string.
    Other(char),
}

/// The tokens of a statement with their positions, comments left out. None
/// when a string, identifier or comment has no end, so what follows it cannot
/// be told apart. `comments` start a comment that ends with the line.
pub(crate) fn tokens<'a>(sql: &'a str, comments: &[&str]) -> Option<Vec<(usize, Token<'a>)>> {
    let mut out = vec![];
    let mut i = 0;
    while let Some(c) = sql[i..].chars().next() {
        let rest = &sql[i..];
        if c.is_whitespace() {
            i += c.len_utf8();
        } else if comments.iter().any(|p| rest.starts_with(p)) {
            i += rest.find(['\n', '\r']).unwrap_or(rest.len());
        } else if let Some(comment) = rest.strip_prefix("/*") {
            i += 2 + comment.find("*/")? + 2;
        } else if let Some(text) = rest.strip_prefix("$$") {
            out.push((i, Token::Other('\'')));
            i += 2 + text.find("$$")? + 2;
        } else if c == '\'' || c == '"' {
            // A doubled quote is part of the text.
            let (mut end, mut text) = (1, String::new());
            loop {
                let n = rest[end..].find(c)?;
                text.push_str(&rest[end..end + n]);
                end += n + 1;
                if !rest[end..].starts_with(c) {
                    break;
                }
                text.push(c);
                end += 1;
            }
            out.push((i, if c == '"' { Token::Quoted(text) } else { Token::Other('\'') }));
            i += end;
        } else if c.is_alphanumeric() || c == '_' {
            let len = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
            out.push((i, Token::Word(&rest[..len])));
            i += len;
        } else {
            out.push((i, Token::Other(c)));
            i += c.len_utf8();
        }
    }
    Some(out)
}

/// The statement without the semicolon at its end, which Trino refuses.
fn without_semicolon(sql: &str) -> &str {
    let mut end = sql.len();
    for (at, token) in tokens(sql, &["--"]).unwrap_or_default().into_iter().rev() {
        if token != Token::Other(';') {
            break;
        }
        end = at;
    }
    &sql[..end]
}

/// Table functions that only read. Others may send their text to the database
/// behind the catalog (`system.query`), which can write there.
const READING_FUNCTIONS: &[&str] = &["sequence", "exclude_columns", "table_changes"];

/// Fails unless `sql` is one statement that only reads.
fn check_read_only(sql: &str) -> Result<()> {
    let refuse = |why: &str| anyhow!("This connection is read-only: {why}");
    let tokens = tokens(without_semicolon(sql), &["--"]).ok_or_else(|| refuse("the statement has an unfinished string or comment"))?;
    let tokens: Vec<Token> = tokens.into_iter().map(|(_, t)| t).collect();
    if tokens.contains(&Token::Other(';')) {
        return Err(refuse("run one statement at a time"));
    }
    let mut words = tokens.iter().skip_while(|t| **t == Token::Other('('));
    let mut word = || match words.next() {
        Some(Token::Word(w)) => w.to_ascii_uppercase(),
        _ => String::new(),
    };
    let allowed = match word().as_str() {
        // Trino has no data-changing WITH: INSERT and the others come first.
        "SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "DESCRIBE" | "DESC" | "USE" => true,
        "EXPLAIN" => word() != "ANALYZE",
        _ => false,
    };
    if !allowed {
        return Err(refuse("only queries can run"));
    }
    for (i, t) in tokens.iter().enumerate() {
        let opens = matches!(t, Token::Word(w) if w.eq_ignore_ascii_case("TABLE")) && tokens.get(i + 1) == Some(&Token::Other('('));
        if opens && !reads_table(&tokens[i + 2..]) {
            return Err(refuse("this table function may write"));
        }
    }
    Ok(())
}

/// Whether what follows `TABLE(` is a table, a query or a known function.
fn reads_table(tokens: &[Token]) -> bool {
    if matches!(tokens.first(), Some(Token::Word(w)) if ["SELECT", "WITH", "VALUES", "TABLE"].iter().any(|k| w.eq_ignore_ascii_case(k))) {
        return true;
    }
    let mut i = 0;
    loop {
        let name = match tokens.get(i) {
            Some(Token::Word(w)) => w.to_string(),
            Some(Token::Quoted(q)) => q.clone(),
            _ => return false,
        };
        match tokens.get(i + 1) {
            Some(Token::Other('.')) => i += 2,
            Some(Token::Other(')')) => return true,
            Some(Token::Other('(')) => return READING_FUNCTIONS.iter().any(|f| name.eq_ignore_ascii_case(f)),
            _ => return false,
        }
    }
}

// ───────────────────────── values

fn kind_of(signature: &Value) -> Kind {
    match signature["rawType"].as_str().unwrap_or_default() {
        "boolean" => Kind::Bool,
        "tinyint" | "smallint" | "integer" | "bigint" => Kind::Int,
        "real" | "double" => Kind::Float,
        "varbinary" => Kind::Bytes,
        _ => Kind::Text,
    }
}

fn value(signature: &Value, v: &Value) -> Val {
    match v {
        Value::Null => Val::Null,
        Value::Bool(b) => Val::Bool(*b),
        Value::Number(n) => n.as_i64().map(Val::Int).or_else(|| n.as_f64().map(Val::Float)).unwrap_or_else(|| Val::Text(n.to_string())),
        Value::String(s) if signature["rawType"] == "varbinary" => match base64::engine::general_purpose::STANDARD.decode(s) {
            Ok(bytes) => Val::Bytes(bytes),
            Err(_) => Val::Text(s.clone()),
        },
        Value::String(s) => Val::Text(s.clone()),
        Value::Array(_) | Value::Object(_) => {
            let mut text = String::new();
            write_json(signature, v, &mut text);
            Val::Text(text)
        }
    }
}

/// The type inside argument `i` of a signature.
fn argument(signature: &Value, i: usize) -> &Value {
    signature["arguments"].get(i).map_or(&NULL, |a| match &a["value"] {
        named if named.get("typeSignature").is_some() => &named["typeSignature"],
        plain => plain,
    })
}

fn quote(s: &str, out: &mut String) {
    let _ = write!(out, "{}", Value::from(s));
}

/// JSON text of a nested value. A row arrives as a bare array: its field names
/// are only in the type.
fn write_json(signature: &Value, v: &Value, out: &mut String) {
    let raw = signature["rawType"].as_str().unwrap_or_default();
    match v {
        Value::Array(items) => {
            let row = raw == "row";
            out.push(if row { '{' } else { '[' });
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if row {
                    let name = &signature["arguments"][i]["value"]["fieldName"];
                    match name.as_str().or_else(|| name["name"].as_str()) {
                        Some(name) => quote(name, out),
                        None => quote(&format!("field{i}"), out),
                    }
                    out.push(':');
                }
                write_json(argument(signature, if row { i } else { 0 }), item, out);
            }
            out.push(if row { '}' } else { ']' });
        }
        Value::Object(map) if raw == "map" => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                quote(key, out);
                out.push(':');
                write_json(argument(signature, 1), item, out);
            }
            out.push('}');
        }
        other => {
            let _ = write!(out, "{other}");
        }
    }
}

// ───────────────────────── session

/// What `X-Trino-…` headers carry between statements. Values are kept as the
/// server encoded them and sent back as they came.
#[derive(Debug, Clone, Default, PartialEq)]
struct Session {
    catalog: Option<String>,
    schema: Option<String>,
    path: Option<String>,
    authorization_user: Option<String>,
    properties: BTreeMap<String, String>,
    roles: BTreeMap<String, String>,
    prepared: BTreeMap<String, String>,
    transaction: Option<String>,
}

impl Session {
    fn apply(&mut self, headers: &HeaderMap) {
        let all = |name: &str| headers.get_all(format!("x-trino-{name}")).iter().map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_string()).collect::<Vec<_>>();
        let last = |name: &str| all(name).pop();
        let pairs = |name: &str| all(name).into_iter().filter_map(|v| v.split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))).collect::<Vec<_>>();
        if let Some(catalog) = last("set-catalog") {
            self.catalog = Some(catalog);
        }
        if let Some(schema) = last("set-schema") {
            self.schema = Some(schema);
        }
        if let Some(path) = last("set-path") {
            self.path = Some(path);
        }
        if let Some(user) = last("set-authorization-user") {
            self.authorization_user = Some(user);
        }
        if headers.contains_key("x-trino-reset-authorization-user") {
            self.authorization_user = None;
        }
        self.properties.extend(pairs("set-session"));
        for name in all("clear-session") {
            self.properties.remove(&name);
        }
        self.roles.extend(pairs("set-role"));
        self.prepared.extend(pairs("added-prepare"));
        for name in all("deallocated-prepare") {
            self.prepared.remove(&name);
        }
        if let Some(id) = last("started-transaction-id") {
            self.transaction = Some(id);
        }
        if headers.contains_key("x-trino-clear-transaction-id") {
            self.transaction = None;
        }
    }

    fn headers(&self) -> Result<HeaderMap> {
        let mut out = HeaderMap::new();
        let mut set = |name: &'static str, text: Option<&str>| {
            if let Some(text) = text {
                out.insert(name, header(text)?);
            }
            Ok::<_, anyhow::Error>(())
        };
        let list = |map: &BTreeMap<String, String>| (!map.is_empty()).then(|| map.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(","));
        set("x-trino-catalog", self.catalog.as_deref())?;
        // Refused without a catalog.
        set("x-trino-schema", self.schema.as_deref().filter(|_| self.catalog.is_some()))?;
        set("x-trino-path", self.path.as_deref())?;
        set("x-trino-session", list(&self.properties).as_deref())?;
        set("x-trino-role", list(&self.roles).as_deref())?;
        set("x-trino-prepared-statement", list(&self.prepared).as_deref())?;
        // Without it the server refuses START TRANSACTION.
        set("x-trino-transaction-id", Some(self.transaction.as_deref().unwrap_or(NO_TRANSACTION)))?;
        Ok(out)
    }
}

fn header(text: &str) -> Result<HeaderValue> {
    HeaderValue::from_bytes(text.as_bytes()).map_err(|_| anyhow!("The user, catalog and schema cannot hold control characters"))
}

/// Catalog and schema of `host:port/catalog/schema`.
fn catalog_and_schema(endpoint: &str) -> (Option<String>, Option<String>) {
    let address = endpoint.split_once("://").map_or(endpoint, |(_, r)| r).split('?').next().unwrap_or_default();
    let mut parts = address.split('/').skip(1).map(|p| Some(p.trim().to_lowercase()).filter(|p| !p.is_empty()));
    (parts.next().flatten(), parts.next().flatten())
}

pub struct TrinoDriver;

#[async_trait]
impl Driver for TrinoDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let config = &params.config;
        let base = http::base_url(config, if config.option_bool("tls").unwrap_or(false) { 443 } else { 8080 });
        let (catalog, schema) = catalog_and_schema(&config.endpoint);
        let password = params.password.as_deref().unwrap_or_default();
        let user = config.user.trim();
        let mut headers = HeaderMap::new();
        if !password.is_empty() {
            if !base.starts_with("https://") {
                bail!("Trino accepts a password only over TLS: turn on encryption, or leave the password empty");
            }
            // No user: the secret is a token (JWT).
            let secret = match user {
                "" => format!("Bearer {password}"),
                user => format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))),
            };
            let mut secret = HeaderValue::from_str(&secret).map_err(|_| anyhow!("The token cannot hold control characters"))?;
            secret.set_sensitive(true);
            headers.insert("authorization", secret);
        } else if user.is_empty() {
            bail!("Trino needs a user name");
        }
        if !user.is_empty() {
            headers.insert("x-trino-user", header(user)?);
        }
        headers.insert("x-trino-source", HeaderValue::from_static("omni-sql"));
        // Without PARAMETRIC_DATETIME times are cut to milliseconds.
        headers.insert("x-trino-client-capabilities", HeaderValue::from_static("PATH,PARAMETRIC_DATETIME"));
        let mut c = TrinoConnection {
            http: http::client(config.option_bool("trustServerCertificate").unwrap_or(false))?,
            base,
            headers,
            session: Session { catalog, schema, ..Default::default() },
            read_only: config.option_bool("readOnly").unwrap_or(false),
        };
        tokio::time::timeout(CONNECT_TIMEOUT, c.start())
            .await
            .map_err(|_| anyhow!("the server did not answer in {} s", CONNECT_TIMEOUT.as_secs()))??;
        Ok(Box::new(c))
    }
}

struct TrinoConnection {
    http: reqwest::Client,
    base: String,
    /// Identity, sent with every request.
    headers: HeaderMap,
    session: Session,
    read_only: bool,
}

/// One answer of the protocol, with the session changes its headers carry.
struct Page {
    headers: HeaderMap,
    body: Value,
}

impl Page {
    fn next(&self) -> Option<&str> {
        self.body["nextUri"].as_str()
    }
}

async fn read_page(response: Response) -> Result<Page> {
    let response = http::check(response, |_| None).await?;
    let headers = response.headers().clone();
    let bytes = response.bytes().await.map_err(http::transport_error)?;
    let body = serde_json::from_slice(&bytes).map_err(|_| anyhow!("the server's answer is not Trino's: check the address"))?;
    Ok(Page { headers, body })
}

/// Collects the pages of one statement.
struct Rows<'a> {
    out: &'a ResultSet,
    signatures: Vec<Value>,
    writer: Option<BatchWriter<'a>>,
    count: usize,
    bytes: usize,
}

impl Rows<'_> {
    /// False when the result is full.
    fn page(&mut self, body: &Value) -> bool {
        // A statement that changes something answers with its count, also as a row.
        if body["updateType"].is_string() {
            if let Some(n) = body["updateCount"].as_u64() {
                self.out.set_rows_affected(n);
            }
            return true;
        }
        if self.writer.is_none()
            && let Some(columns) = body["columns"].as_array()
        {
            let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
            self.signatures = columns.iter().map(|c| c["typeSignature"].clone()).collect();
            let specs: Vec<ColSpec> =
                columns.iter().map(|c| ColSpec { name: text(&c["name"]), db_type: text(&c["type"]), kind: kind_of(&c["typeSignature"]) }).collect();
            self.writer = Some(BatchWriter::new(self.out, &specs));
        }
        let (Some(writer), Some(rows)) = (&mut self.writer, body["data"].as_array()) else { return true };
        for row in rows {
            let values: Vec<Val> = self.signatures.iter().enumerate().map(|(i, s)| value(s, row.get(i).unwrap_or(&NULL))).collect();
            self.bytes += values.iter().map(|v| match v { Val::Text(s) => s.len(), Val::Bytes(b) => b.len(), _ => 8 }).sum::<usize>();
            self.count += 1;
            let mut more = writer.push_row(values);
            if self.bytes >= BATCH_BYTES || self.count == self.out.max_rows() {
                writer.flush();
                self.bytes = 0;
                more = !writer.is_full();
            }
            if !more {
                return false;
            }
        }
        true
    }
}

fn failure(body: &Value) -> Option<anyhow::Error> {
    let error = body.get("error").filter(|e| !e.is_null())?;
    let message = error["message"].as_str().or_else(|| error["errorName"].as_str()).unwrap_or("the query failed");
    Some(anyhow!(message.to_string()))
}

impl TrinoConnection {
    /// The address of a `nextUri` on the server this connection was given. The
    /// server writes the host it sees itself, which behind a proxy may be
    /// unreachable or without TLS, where the credentials must not go.
    fn address(&self, uri: &str) -> String {
        let path = uri.split_once("://").map_or(uri, |(_, r)| r);
        format!("{}{}", self.base, path.find('/').map_or("", |i| &path[i..]))
    }

    async fn post(&self, sql: &str) -> Result<Page> {
        let mut session = self.session.headers()?;
        // SET SESSION AUTHORIZATION: another user, signed in as the original one.
        if let Some(user) = &self.session.authorization_user {
            session.insert("x-trino-user", header(user)?);
            if let Some(original) = self.headers.get("x-trino-user") {
                session.insert("x-trino-original-user", original.clone());
            }
        }
        let mut headers = self.headers.clone();
        headers.extend(session);
        let request = self.http.post(format!("{}/v1/statement", self.base)).headers(headers).body(sql.to_string());
        read_page(http::send(request).await?).await
    }

    /// The next page. Asking again for the same one is safe.
    async fn get(&self, uri: &str) -> Result<Page> {
        let (started, mut backoff) = (Instant::now(), Backoff::default());
        loop {
            let retry = started.elapsed() < RETRY_FOR;
            match self.http.get(self.address(uri)).headers(self.headers.clone()).send().await {
                Ok(r) if retry && matches!(r.status(), StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT) => {}
                Ok(r) if retry && r.status() == StatusCode::TOO_MANY_REQUESTS => {
                    let seconds = r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0u64);
                    tokio::time::sleep(Duration::from_secs(seconds.min(30))).await;
                }
                Ok(r) => return read_page(r).await,
                Err(e) if retry && !(e.is_connect() && started.elapsed() > RETRY_UNREACHABLE) => tracing::debug!("Trino page asked for again: {e:#}"),
                Err(e) => return Err(http::transport_error(e)),
            }
            backoff.wait().await;
        }
    }

    /// Stops the statement behind `page`. A client that only stops asking
    /// leaves it holding the cluster's resources for minutes.
    async fn stop(&self, uri: Option<&str>) {
        let Some(uri) = uri else { return };
        let request = self.http.delete(self.address(uri)).headers(self.headers.clone());
        match tokio::time::timeout(CANCEL_TIMEOUT, http::send(request)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::debug!("Trino did not stop the query: {e:#}"),
            Err(_) => tracing::debug!("Trino did not acknowledge the cancel in time"),
        }
    }

    async fn run(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let sql = without_semicolon(sql);
        let mut page = {
            let mut post = pin!(self.post(sql));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // Only its answer says how to stop the statement.
                    let stop = async { if let Ok(page) = post.await { self.stop(page.next()).await } };
                    let _ = tokio::time::timeout(CANCEL_TIMEOUT, stop).await;
                    bail!("query cancelled")
                }
                r = &mut post => r?,
            }
        };
        let mut rows = Rows { out, signatures: vec![], writer: None, count: 0, bytes: 0 };
        loop {
            self.session.apply(&page.headers);
            if let Some(e) = failure(&page.body) {
                // The server ended the transaction (idle too long, or failed).
                if page.body["error"]["errorName"] == "UNKNOWN_TRANSACTION" {
                    self.session.transaction = None;
                }
                return Err(e);
            }
            let more = rows.page(&page.body);
            let Some(next) = page.next() else { return Ok(()) };
            if !more {
                self.stop(Some(next)).await;
                return Ok(());
            }
            let got = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = self.get(next) => Some(r),
            };
            match got {
                Some(Ok(p)) => page = p,
                Some(Err(e)) => {
                    self.stop(Some(next)).await;
                    return Err(e);
                }
                None => {
                    self.stop(Some(next)).await;
                    bail!("query cancelled")
                }
            }
        }
    }

    async fn query(&mut self, sql: &str) -> Result<ResultSet> {
        let rs = ResultSet::new("");
        self.run(sql, &rs, &CancellationToken::new()).await?;
        Ok(rs)
    }

    /// Runs a metadata query and returns its rows as text.
    async fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let rs = self.query(sql).await?;
        let columns = rs.columns().len();
        Ok((0..rs.row_count()).map(|r| (0..columns).map(|c| rs.cell_text(r, c)).collect()).collect())
    }

    async fn catalogs(&mut self) -> Result<Vec<String>> {
        Ok(self.rows("SHOW CATALOGS").await?.into_iter().flatten().flatten().collect())
    }

    /// Proves the credentials and settles the catalog.
    async fn start(&mut self) -> Result<()> {
        // Listed without the session's catalog, which may not exist.
        let chosen = self.session.catalog.take();
        let catalogs = self.catalogs().await?;
        self.session.catalog = match chosen {
            Some(c) if catalogs.contains(&c) => Some(c),
            Some(c) => bail!("The catalog {c} does not exist or this user cannot see it. Catalogs: {}", catalogs.join(", ")),
            None => {
                let mut own = catalogs.into_iter().filter(|c| c != "system" && c != "jmx");
                own.next().filter(|_| own.next().is_none())
            }
        };
        Ok(())
    }

    /// The catalog the explorer shows.
    async fn catalog(&mut self) -> Result<String> {
        match &self.session.catalog {
            Some(c) => Ok(c.clone()),
            None => bail!("Choose a catalog in the connection's address (host:port/catalog). Catalogs: {}", self.catalogs().await?.join(", ")),
        }
    }
}

fn qi(s: &str) -> String {
    Dialect::Trino.quote_ident(s)
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[async_trait]
impl Connection for TrinoConnection {
    async fn ping(&mut self) -> Result<()> {
        self.query("SELECT 1").await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if self.read_only {
            check_read_only(sql)?;
        }
        self.run(sql, out, cancel).await
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let catalog = self.catalog().await?;
        let rows = self.rows(&format!("SELECT schema_name FROM {}.information_schema.schemata ORDER BY 1", qi(&catalog))).await?;
        Ok(rows.into_iter().flatten().flatten().filter(|s| s != "information_schema").collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let catalog = self.catalog().await?;
        let names = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        if names.is_empty() {
            return Ok(vec![]);
        }
        // Always by schema: some connectors read every table of the catalog otherwise.
        let list = names.iter().map(|s| literal(s)).collect::<Vec<_>>().join(", ");
        let from = format!("{}.information_schema", qi(&catalog));
        let tables = self.rows(&format!("SELECT table_schema, table_name, table_type FROM {from}.tables WHERE table_schema IN ({list}) ORDER BY 1, 2")).await?;
        let columns = |comment: &str| {
            format!(
                "SELECT table_schema, table_name, column_name, data_type, is_nullable, column_default, {comment} FROM {from}.columns \
                 WHERE table_schema IN ({list}) ORDER BY table_schema, table_name, ordinal_position"
            )
        };
        // `comment` is a hidden column, absent in old versions.
        let columns = match self.rows(&columns("comment")).await {
            Ok(rows) => rows,
            Err(_) => self.rows(&columns("NULL")).await?,
        };
        let of_catalog = format!("catalog_name = {} AND schema_name IN ({list})", literal(&catalog));
        let comments = self
            .rows(&format!("SELECT schema_name, table_name, comment FROM system.metadata.table_comments WHERE {of_catalog} AND comment IS NOT NULL"))
            .await
            .unwrap_or_else(|e| {
                tracing::debug!("Trino table comments not listed: {e:#}");
                vec![]
            });
        // information_schema calls them tables.
        let materialized = self.rows(&format!("SELECT schema_name, name FROM system.metadata.materialized_views WHERE {of_catalog}")).await.unwrap_or_else(|e| {
            tracing::debug!("Trino materialized views not listed: {e:#}");
            vec![]
        });
        let materialized: HashSet<Vec<Option<String>>> = materialized.into_iter().collect();
        let mut comments: HashMap<(Option<String>, Option<String>), Option<String>> =
            comments.into_iter().filter_map(|r| <[_; 3]>::try_from(r).ok()).map(|[s, t, c]| ((s, t), c)).collect();

        let mut by_table: HashMap<(Option<String>, Option<String>), Vec<ColumnMeta>> = HashMap::new();
        for row in columns {
            let Ok([schema, table, Some(name), data_type, nullable, default_value, comment]) = <[_; 7]>::try_from(row) else { continue };
            by_table.entry((schema, table)).or_default().push(ColumnMeta {
                name,
                data_type: data_type.unwrap_or_default(),
                nullable: nullable.is_none_or(|n| n != "NO"),
                is_primary_key: false,
                default_value,
                description: comment.filter(|c| !c.is_empty()),
                foreign_key_to: None,
                fields: vec![],
            });
        }
        let mut out: Vec<SchemaMeta> = names.into_iter().map(|name| SchemaMeta { name, relations: vec![], functions: vec![] }).collect();
        for row in tables {
            let Ok([Some(schema), Some(name), kind]) = <[_; 3]>::try_from(row) else { continue };
            let Some(target) = out.iter_mut().find(|s| s.name == schema) else { continue };
            let key = (Some(schema.clone()), Some(name.clone()));
            let view = kind.is_some_and(|k| k.contains("VIEW")) || materialized.contains(&vec![key.0.clone(), key.1.clone()]);
            target.relations.push(RelationMeta {
                name,
                kind: if view { RelationKind::View } else { RelationKind::Table },
                description: comments.remove(&key).flatten().filter(|c| !c.is_empty()),
                columns: by_table.remove(&key).unwrap_or_default(),
                constraints: vec![],
                stats: None,
            });
        }
        if out.len() <= MAX_FUNCTION_SCHEMAS {
            for schema in &mut out {
                let rs = match self.query(&format!("SHOW FUNCTIONS FROM {}.{}", qi(&catalog), qi(&schema.name))).await {
                    Ok(rs) => rs,
                    // The catalog does not store functions.
                    Err(e) => {
                        tracing::debug!("Trino functions not listed: {e:#}");
                        break;
                    }
                };
                let columns = rs.columns();
                let text = |row: usize, name: &str| columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)).and_then(|c| rs.cell_text(row, c));
                for row in 0..rs.row_count() {
                    let Some(name) = text(row, "Function") else { continue };
                    schema.functions.push(FunctionMeta {
                        name,
                        signature: text(row, "Argument Types").unwrap_or_default(),
                        return_type: text(row, "Return Type"),
                        kind: FunctionKind::Function,
                    });
                }
            }
        }
        Ok(out)
    }

    /// The engine has no keys or indexes of its own.
    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(vec![])
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let target = format!("{}.{}.{}", qi(&self.catalog().await?), qi(schema), qi(name));
        let rows = match kind {
            DefinitionKind::Table => self.rows(&format!("SHOW CREATE TABLE {target}")).await?,
            DefinitionKind::View => match self.rows(&format!("SHOW CREATE VIEW {target}")).await {
                Ok(rows) => rows,
                Err(e) => self.rows(&format!("SHOW CREATE MATERIALIZED VIEW {target}")).await.map_err(|_| e)?,
            },
            DefinitionKind::Function => self.rows(&format!("SHOW CREATE FUNCTION {target}")).await?,
            DefinitionKind::Procedure => bail!("Trino does not show the definition of procedures"),
        };
        // One row per overload of a function.
        let text = rows.into_iter().flatten().flatten().collect::<Vec<_>>().join("\n\n");
        if text.is_empty() { Err(anyhow!("{name} has no definition")) } else { Ok(text) }
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        // One statement per request: a second one in the text is a syntax error.
        let rows = self.rows(&format!("EXPLAIN (TYPE DISTRIBUTED, FORMAT TEXT) {}", without_semicolon(sql))).await?;
        Ok(Plan { format: PlanFormat::Text, text: rows.into_iter().flatten().flatten().collect::<Vec<_>>().join("\n") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn read_only_lets_only_queries_through() {
        for ok in [
            "select 1;",
            "-- x\n /* y */ WITH a AS (SELECT 1) SELECT ';' FROM a ; -- end",
            "(select 1)",
            "SHOW TABLES",
            "use memory.default",
            "explain select 1",
            "EXPLAIN (TYPE LOGICAL) INSERT INTO t VALUES 1",
            "select * from table(sequence(1, 3))",
            "select * from table(exclude_columns(input => TABLE(tpch.tiny.nation), columns => descriptor(name)))",
        ] {
            assert!(check_read_only(ok).is_ok(), "{ok}: {:?}", check_read_only(ok));
        }
        for bad in [
            "",
            "insert into t values 1",
            "select 1; delete from t",
            "explain analyze delete from t",
            "EXPLAIN/**/ANALYZE VERBOSE insert into t values 1",
            "-- select\ndrop table t",
            "-- select\rdrop table t",
            "/* select */ call system.runtime.kill_query('x')",
            "execute p",
            "prepare p from select 1",
            "set session authorization admin",
            "select 'open",
            "select /* open",
            "\"select\" 1",
            "select * from table(pg.system.query(query => 'with d as (delete from t returning *) select * from d'))",
            "select * from TABLE /* c */ (\"pg\".\"system\".\"QUERY\"(query => 'x'))",
            "select * from table(system . raw_query(query => 'x'))",
        ] {
            assert!(check_read_only(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn cuts_the_last_semicolon() {
        assert_eq!(without_semicolon("select ';' ; ; -- end;"), "select ';' ");
        assert_eq!(without_semicolon("select 1; select 2"), "select 1; select 2");
    }

    #[test]
    fn decodes_pages() {
        let sig = |raw: &str, args: Value| json!({"rawType": raw, "arguments": args});
        let of = |s: Value| json!({"kind": "TYPE", "value": s});
        let field = |name: Value, s: Value| json!({"kind": "NAMED_TYPE", "value": {"fieldName": name, "typeSignature": s}});
        let row = sig("row", json!([field(json!({"name": "a"}), sig("bigint", json!([]))), field(Value::Null, sig("array", json!([of(sig("varchar", json!([])))])))]));
        let map = sig("map", json!([of(sig("varchar", json!([]))), of(row)]));
        let column = |name: &str, t: &str, s: Value| json!({"name": name, "type": t, "typeSignature": s});
        let body = json!({
            "columns": [
                column("n", "bigint", sig("bigint", json!([]))),
                column("d", "decimal(38,2)", sig("decimal", json!([]))),
                column("f", "double", sig("double", json!([]))),
                column("b", "varbinary", sig("varbinary", json!([]))),
                column("m", "map(varchar, row(a bigint, array(varchar)))", map),
            ],
            "data": [
                [9007199254740993i64, "12345678901234567890.12", "-Infinity", "AP8=", {"k\"": [1, ["x", null]]}],
                [null, null, 1.5, null, null],
            ],
        });
        let rs = ResultSet::new("");
        {
            let mut rows = Rows { out: &rs, signatures: vec![], writer: None, count: 0, bytes: 0 };
            assert!(rows.page(&json!({"stats": {}})));
            assert!(rows.page(&body));
        }
        let text = |r, c| rs.cell_text(r, c);
        assert_eq!(text(0, 0).as_deref(), Some("9007199254740993"));
        assert_eq!(text(0, 1).as_deref(), Some("12345678901234567890.12"));
        assert_eq!(rs.cell_value(0, 2), omni_core::result::CellValue::Float(f64::NEG_INFINITY));
        assert_eq!(rs.cell_value(0, 3), omni_core::result::CellValue::Bytes(vec![0, 255]));
        assert_eq!(text(0, 4).as_deref(), Some(r#"{"k\"":{"a":1,"field1":["x",null]}}"#));
        assert!(rs.is_null(1, 0) && rs.is_null(1, 1) && rs.is_null(1, 4));
        assert_eq!(rs.columns()[1].data_type, "decimal(38,2)");
    }

    #[test]
    fn the_session_follows_the_headers() {
        let mut s = Session { catalog: Some("tpch".into()), schema: Some("tiny".into()), ..Default::default() };
        let mut h = HeaderMap::new();
        h.append("x-trino-set-catalog", HeaderValue::from_static("memory"));
        h.append("x-trino-set-session", HeaderValue::from_static("query_max_run_time=1%2C5+h"));
        h.append("x-trino-set-session", HeaderValue::from_static("b=2"));
        h.append("x-trino-started-transaction-id", HeaderValue::from_static("t1"));
        s.apply(&h);
        let sent = s.headers().unwrap();
        assert_eq!(sent["x-trino-catalog"], "memory");
        assert_eq!(sent["x-trino-session"], "b=2,query_max_run_time=1%2C5+h");
        assert_eq!(sent["x-trino-transaction-id"], "t1");
        let mut h = HeaderMap::new();
        h.append("x-trino-clear-session", HeaderValue::from_static("b"));
        h.append("x-trino-clear-transaction-id", HeaderValue::from_static("true"));
        s.apply(&h);
        let sent = s.headers().unwrap();
        assert_eq!(sent["x-trino-session"], "query_max_run_time=1%2C5+h");
        assert_eq!(sent["x-trino-transaction-id"], NO_TRANSACTION);
    }

    #[test]
    fn reads_addresses() {
        assert_eq!(catalog_and_schema("h:8080/Hive/sales"), (Some("hive".into()), Some("sales".into())));
        assert_eq!(catalog_and_schema("https://h/hive?x=1"), (Some("hive".into()), None));
        assert_eq!(catalog_and_schema("h"), (None, None));
    }
}
