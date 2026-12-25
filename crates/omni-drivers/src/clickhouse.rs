//! ClickHouse over its HTTP interface.
//!
//! Rows are read as `JSONCompactEachRowWithNamesAndTypes`: it is the one
//! streaming format that carries ClickHouse's own type names, writes every
//! type (Arrow refuses UUID, JSON or Variant, loses enum names and changes
//! between versions) and keeps nested values readable. Numbers are taken from
//! the text of the line, so decimals and wide integers stay exact.
//!
//! The server answers 200 before the query ends, so a failure may come in the
//! middle of the body; no row can be mistaken for it because every row line
//! starts with `[`.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, ConstraintKind, ConstraintMeta, DefinitionKind, Dialect, Driver, FunctionKind,
    FunctionMeta, IndexMeta, Plan, PlanFormat, RelationKind, RelationMeta, ResultSet, SchemaMeta,
};
use reqwest::Response;
use reqwest::header::HeaderValue;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::http::{self, Backoff, CANCEL_TIMEOUT};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";
/// Idle time after which the server forgets the session; its default maximum.
const SESSION_TIMEOUT: &str = "3600";
/// How long a statement waits for the one before it (cancelled, or stopped at
/// the row limit) to leave the session.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// A batch is closed at this size even with few rows.
const BATCH_BYTES: usize = 8 << 20;
/// Longest row accepted.
const MAX_LINE_BYTES: usize = 256 << 20;
/// Longest exception kept; the server sends at most 16 KiB.
const MAX_EXCEPTION_BYTES: usize = 64 << 10;

const NOT_IN_SYSTEM: &str = "NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA')";

/// What the server answered instead of a result.
#[derive(Debug)]
struct ServerError {
    code: Option<u32>,
    text: String,
}

impl ServerError {
    fn new(text: &str) -> Self {
        let text = text.trim();
        let code = text.split_once("Code: ").and_then(|(_, r)| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse().ok());
        // The server repeats its version in each error.
        let text = text.rfind(" (version ").filter(|_| text.ends_with(')')).map_or(text, |i| &text[..i]);
        Self { code, text: text.to_string() }
    }
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // UNKNOWN_USER, WRONG_PASSWORD, REQUIRED_PASSWORD, AUTHENTICATION_FAILED
        if matches!(self.code, Some(192 | 193 | 194 | 516)) {
            f.write_str("authentication failed: ")?;
        }
        f.write_str(&self.text)
    }
}

impl std::error::Error for ServerError {}

fn code_of(e: &anyhow::Error) -> Option<u32> {
    e.downcast_ref::<ServerError>().and_then(|e| e.code)
}

/// The exception inside `body`, which holds the end of an answer that failed
/// after its first rows: the marked block of current servers, or the bare
/// message older ones append.
fn exception_text(body: &[u8]) -> Option<String> {
    const MARK: &str = "__exception__";
    let body = String::from_utf8_lossy(body);
    if let Some((_, rest)) = body.split_once(MARK) {
        // <tag> <message> <length> <tag> __exception__
        let (_tag, rest) = rest.trim_start().split_once('\n')?;
        let message = rest.split(MARK).next().unwrap_or_default().trim_end();
        let message = match message.rsplit_once('\n') {
            Some((text, last)) if last.starts_with(|c: char| c.is_ascii_digit()) => text,
            _ => message,
        };
        return Some(message.trim().to_string()).filter(|m| !m.is_empty());
    }
    let from = body.find("Code: ")?;
    // Servers told not to change settings write it as one more row.
    body[from..].contains("DB::Exception").then(|| body[from..].trim().trim_end_matches(['"', ']']).to_string())
}

/// The values of a `[…]` line, each as the server wrote it.
fn split_row(line: &[u8]) -> Option<Vec<&[u8]>> {
    let inner = line.trim_ascii().strip_prefix(b"[")?.strip_suffix(b"]")?;
    let (mut values, mut start, mut depth, mut quoted, mut escaped) = (vec![], 0, 0usize, false, false);
    for (i, b) in inner.iter().enumerate() {
        if quoted {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => quoted = true,
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth = depth.checked_sub(1)?,
            b',' if depth == 0 => {
                values.push(inner[start..i].trim_ascii());
                start = i + 1;
            }
            _ => {}
        }
    }
    if quoted || depth > 0 {
        return None;
    }
    let last = inner[start..].trim_ascii();
    if !last.is_empty() || !values.is_empty() {
        values.push(last);
    }
    values.iter().all(|v| !v.is_empty()).then_some(values)
}

/// A JSON string whose bytes may not be UTF-8 (a ClickHouse String is bytes).
fn unquote(raw: &[u8]) -> Vec<u8> {
    let inner = raw.strip_prefix(b"\"").and_then(|r| r.strip_suffix(b"\"")).unwrap_or(raw);
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] != b'\\' || i + 1 == inner.len() {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        let c = inner[i + 1];
        i += 2;
        match c {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            // The server escapes only control characters this way: no surrogate pairs.
            b'u' => {
                let hex = inner.get(i..i + 4).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u32::from_str_radix(h, 16).ok());
                if let Some(c) = hex.and_then(char::from_u32) {
                    out.extend(c.encode_utf8(&mut [0; 4]).as_bytes());
                    i += 4;
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// The type inside `Nullable(…)` and `LowCardinality(…)`.
fn plain_type(mut t: &str) -> &str {
    while let Some(inner) = ["Nullable(", "LowCardinality("].iter().find_map(|w| t.strip_prefix(w)).and_then(|r| r.strip_suffix(')')) {
        t = inner;
    }
    t
}

fn is_nullable(t: &str) -> bool {
    t.starts_with("Nullable(") || t.starts_with("LowCardinality(Nullable(")
}

fn kind_of(db_type: &str) -> Kind {
    match plain_type(db_type) {
        "Bool" => Kind::Bool,
        "Int8" | "Int16" | "Int32" | "Int64" | "UInt8" | "UInt16" | "UInt32" => Kind::Int,
        "Float32" | "Float64" | "BFloat16" => Kind::Float,
        // UInt64 and wider do not fit an i64; decimals keep every digit as text.
        _ => Kind::Text,
    }
}

fn value(raw: &[u8], db_type: &str) -> Val {
    if raw == b"null" {
        return Val::Null;
    }
    if raw.first() != Some(&b'"') {
        return Val::Text(String::from_utf8_lossy(raw).into_owned());
    }
    let mut bytes = unquote(raw);
    if plain_type(db_type).starts_with("FixedString(") {
        // Padded with zeros up to its length, when it holds text.
        let text = bytes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        if std::str::from_utf8(&bytes[..text]).is_ok() {
            bytes.truncate(text);
        }
    }
    String::from_utf8(bytes).map_or_else(|e| Val::Bytes(e.into_bytes()), Val::Text)
}

/// The server's read-only mode refuses the rest, but lets an INSERT write to
/// a table function: a file, a bucket, another database.
fn check_read_only(sql: &str) -> Result<()> {
    let word = first_word(sql);
    if !matches!(word.as_str(), "SELECT" | "WITH" | "FROM" | "VALUES" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "EXISTS" | "USE") {
        bail!("this connection is read-only: {} is not allowed", if word.is_empty() { "this statement" } else { &word });
    }
    // An INSERT may come after WITH.
    let upper = sql.to_ascii_uppercase();
    let insert = upper.match_indices("INSERT").any(|(i, w)| {
        !upper[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_') && upper[i + w.len()..].starts_with(|c: char| c.is_whitespace() || matches!(c, '/' | '-' | '#'))
    });
    if word == "WITH" && insert {
        bail!("this connection is read-only: INSERT is not allowed");
    }
    Ok(())
}

/// The first keyword after comments, in upper case. It only chooses how the
/// answer is read, except in [`check_read_only`].
pub(crate) fn first_word(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        if rest.starts_with("--") || rest.starts_with('#') || rest.starts_with("//") {
            rest = rest.split_once('\n').map_or("", |(_, r)| r);
        } else if rest.starts_with("/*") {
            rest = rest.split_once("*/").map_or("", |(_, r)| r);
        } else {
            break;
        }
    }
    rest.chars().take_while(char::is_ascii_alphabetic).collect::<String>().to_ascii_uppercase()
}

/// Statements whose rows are read as they come. The others answer when done,
/// so their status and written rows are final.
fn streams(word: &str) -> bool {
    matches!(word, "SELECT" | "WITH" | "FROM" | "VALUES" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "EXISTS")
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The columns a key or index expression is made of: `(a, toDate(b))`.
fn split_expressions(text: &str) -> Vec<String> {
    let (mut parts, mut current, mut depth, mut quote, mut escaped) = (vec![], String::new(), 0i32, None, false);
    for c in text.chars() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\'' | '`' | '"' => quote = Some(c),
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(std::mem::take(&mut current));
                    continue;
                }
                _ => {}
            },
        }
        current.push(c);
    }
    parts.push(current);
    parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(|p| match p.strip_prefix('`').and_then(|p| p.strip_suffix('`')) {
            Some(name) => name.replace("\\`", "`").replace("\\\\", "\\"),
            None => p.to_string(),
        })
        .collect()
}

/// The argument names of a SQL function: `CREATE FUNCTION f AS (x, y) -> x + y`.
fn lambda_arguments(create: &str) -> String {
    let Some((_, body)) = create.split_once(" AS ") else { return String::new() };
    let Some((arguments, _)) = body.split_once("->") else { return String::new() };
    arguments.trim().trim_start_matches('(').trim_end_matches(')').trim().to_string()
}

pub struct ClickHouseDriver;

#[async_trait]
impl Driver for ClickHouseDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let config = &params.config;
        let header = |text: &str| {
            let mut value = HeaderValue::from_bytes(text.as_bytes()).map_err(|_| anyhow!("The user and the password cannot hold control characters"))?;
            value.set_sensitive(true);
            Ok::<_, anyhow::Error>(value)
        };
        let port = if config.option_bool("tls").unwrap_or(false) { 8443 } else { 8123 };
        let address = config.endpoint.split_once("://").map_or(config.endpoint.as_str(), |(_, r)| r).split('?').next().unwrap_or_default();
        let server = Server {
            http: http::client(config.option_bool("trustServerCertificate").unwrap_or(false))?,
            url: format!("{}/", http::base_url(config, port)),
            user: header(if config.user.is_empty() { "default" } else { &config.user })?,
            password: header(params.password.as_deref().unwrap_or_default())?,
        };
        let mut c = ClickHouseConnection {
            server,
            session: uuid::Uuid::new_v4().to_string(),
            session_timeout: Some(SESSION_TIMEOUT),
            session_open: false,
            database: crate::endpoint::parse_host_endpoint(address).database,
            settings: vec![],
            account_read_only: true,
            read_only: config.option_bool("readOnly").unwrap_or(false),
        };
        tokio::time::timeout(CONNECT_TIMEOUT, c.start())
            .await
            .map_err(|_| anyhow!("the server did not answer in {} s", CONNECT_TIMEOUT.as_secs()))??;
        Ok(Box::new(c))
    }
}

struct Server {
    http: reqwest::Client,
    url: String,
    user: HeaderValue,
    password: HeaderValue,
}

impl Server {
    /// Sends one statement; an answer other than success is a [`ServerError`].
    async fn post(&self, params: &[(&str, &str)], sql: &str) -> Result<Response> {
        let request = self
            .http
            .post(&self.url)
            .query(params)
            .header("X-ClickHouse-User", self.user.clone())
            .header("X-ClickHouse-Key", self.password.clone())
            .body(sql.to_string());
        let response = http::send(request).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let code = response.headers().get("X-ClickHouse-Exception-Code").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
        let body = response.text().await.unwrap_or_default();
        let body: String = body.chars().take(MAX_EXCEPTION_BYTES).collect();
        let mut e = ServerError::new(&body);
        e.code = code.or(e.code);
        if e.text.is_empty() {
            e.text = format!("the server answered {status}");
        }
        if status.as_u16() == 401 && !e.to_string().starts_with("authentication failed") {
            bail!("authentication failed: {}", e.text);
        }
        Err(e.into())
    }

    /// Stops a statement, outside its session: that one is locked while the
    /// statement runs. `wait` returns when it has stopped, and looks again if
    /// the server had not registered it yet.
    async fn kill(&self, query_id: &str, wait: bool) {
        let sql = format!("KILL QUERY WHERE query_id = {} {}", literal(query_id), if wait { "SYNC" } else { "ASYNC" });
        for _ in 0..if wait { 3 } else { 1 } {
            let stopped = match self.post(&[], &sql).await {
                Ok(r) => r.text().await.unwrap_or_default(),
                Err(e) => return tracing::debug!("ClickHouse did not stop the query: {e:#}"),
            };
            if !wait || !stopped.trim().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

struct ClickHouseConnection {
    server: Server,
    session: String,
    session_timeout: Option<&'static str>,
    /// Whether the server should still know the session.
    session_open: bool,
    /// Sent with each statement, so an expired session does not move the
    /// unqualified names to another database.
    database: Option<String>,
    /// Settings the rows are read with; none when the account may not change them.
    settings: Vec<(&'static str, &'static str)>,
    /// The account's own profile already forbids writing.
    account_read_only: bool,
    read_only: bool,
}

impl ClickHouseConnection {
    /// Proves the credentials and learns what the account may set.
    async fn start(&mut self) -> Result<()> {
        let rows = self.rows("SELECT version(), currentDatabase(), toString(getSetting('readonly'))").await?;
        let row = rows.into_iter().next().unwrap_or_default();
        let [Some(version), database, Some(read_only)] = <[_; 3]>::try_from(row).map_err(|_| anyhow!("unexpected answer from the server"))? else {
            bail!("unexpected answer from the server");
        };
        self.database = database;
        self.account_read_only = read_only != "0";
        // 1 also forbids changing any setting.
        if read_only != "1" {
            self.settings = vec![
                ("output_format_json_quote_denormals", "1"),
                ("output_format_json_quote_64bit_integers", "0"),
                ("output_format_json_escape_forward_slashes", "0"),
            ];
            let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
            if (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (23, 9) {
                self.settings.push(("http_write_exception_in_output_format", "0"));
            }
        }
        Ok(())
    }

    /// Sends `sql` in the connection's session. `read_only` makes the server
    /// refuse anything that writes.
    async fn send(&mut self, sql: &str, query_id: &str, read_only: bool, out: &ResultSet) -> Result<Response> {
        let word = first_word(sql);
        let started = std::time::Instant::now();
        let mut backoff = Backoff::default();
        loop {
            let mut params = vec![("query_id", query_id), ("session_id", self.session.as_str()), ("default_format", FORMAT)];
            params.extend(self.session_timeout.map(|t| ("session_timeout", t)));
            if self.session_open {
                params.push(("session_check", "1"));
            }
            // USE must reach the session, and work when the current database is gone.
            if let Some(database) = self.database.as_deref().filter(|_| word != "USE") {
                params.push(("database", database));
            }
            if !streams(&word) {
                params.push(("wait_end_of_query", "1"));
            }
            params.extend(&self.settings);
            // An account that is read-only by itself may not change the setting.
            if read_only && !self.account_read_only {
                params.push(("readonly", "2"));
            }
            match self.server.post(&params, sql).await {
                Ok(response) => {
                    self.session_open = true;
                    return Ok(response);
                }
                // None of these three ran the statement.
                Err(e) if code_of(&e) == Some(373) && started.elapsed() < LOCK_WAIT => backoff.wait().await,
                Err(e) if code_of(&e) == Some(372) && self.session_open => {
                    self.session_open = false;
                    out.add_message("The server closed the idle session: SET values and temporary tables were lost");
                }
                Err(e) if code_of(&e) == Some(374) && self.session_timeout.is_some() => self.session_timeout = None,
                Err(e) => return Err(e),
            }
        }
    }

    /// Runs `sql` into `out`. False when the result is full and the server
    /// still has rows.
    async fn run(&mut self, sql: &str, query_id: &str, read_only: bool, out: &ResultSet) -> Result<bool> {
        let response = self.send(sql, query_id, read_only, out).await?;
        if first_word(sql) == "INSERT"
            && let Some(n) = response.headers().get("X-ClickHouse-Summary").and_then(|v| written_rows(v.as_bytes()))
        {
            out.set_rows_affected(n);
        }
        read_body(response, out, self.settings.is_empty()).await
    }

    /// Runs a metadata query and returns its rows as text.
    async fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let rs = ResultSet::new("");
        let id = uuid::Uuid::new_v4().to_string();
        self.run(sql, &id, false, &rs).await?;
        let columns = rs.columns().len();
        Ok((0..rs.row_count()).map(|r| (0..columns).map(|c| rs.cell_text(r, c)).collect()).collect())
    }
}

fn written_rows(summary: &[u8]) -> Option<u64> {
    let summary: serde_json::Value = serde_json::from_slice(summary).ok()?;
    let n = &summary["written_rows"];
    n.as_u64().or_else(|| n.as_str()?.parse().ok())
}

/// Turns the lines of an answer into rows.
struct Lines<'a> {
    out: &'a ResultSet,
    /// Rows in [`FORMAT`]; otherwise the statement chose its own format and
    /// its text is shown as it is, one line per row.
    rows: bool,
    /// The server may write an exception as a row (settings could not be sent).
    exception_rows: bool,
    /// Such a row: the exception if it is the last one, else a value.
    held: Option<Vec<u8>>,
    /// Marks the exception in other formats.
    tag: bool,
    names: Option<Vec<String>>,
    types: Vec<String>,
    writer: Option<BatchWriter<'a>>,
    count: usize,
    bytes: usize,
}

enum Step {
    More,
    Full,
    /// Not a row: what the server writes when it fails.
    Failure,
}

impl Lines<'_> {
    fn line(&mut self, line: &[u8]) -> Step {
        if !self.rows {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if self.tag && line == b"__exception__" {
                return Step::Failure;
            }
            if self.writer.is_none() {
                self.writer = Some(BatchWriter::new(self.out, &[ColSpec { name: "output".into(), db_type: "String".into(), kind: Kind::Text }]));
            }
            let value = String::from_utf8(line.to_vec()).map_or_else(|e| Val::Bytes(e.into_bytes()), Val::Text);
            return self.push(vec![value], line.len());
        }
        // An empty line separates the totals.
        if line.trim_ascii().is_empty() {
            return Step::More;
        }
        if let Some(held) = self.held.take()
            && let Some(values) = split_row(&held)
            && let Step::Full = self.row(&values, held.len())
        {
            return Step::Full;
        }
        let Some(values) = split_row(line) else { return Step::Failure };
        let text = |raw: &&[u8]| String::from_utf8_lossy(&unquote(raw)).into_owned();
        if self.writer.is_none() {
            let Some(names) = self.names.take() else {
                self.names = Some(values.iter().map(text).collect());
                return Step::More;
            };
            if names.len() != values.len() {
                return Step::Failure;
            }
            self.types = values.iter().map(text).collect();
            let specs: Vec<ColSpec> =
                names.into_iter().zip(&self.types).map(|(name, t)| ColSpec { name, db_type: t.clone(), kind: kind_of(t) }).collect();
            self.writer = Some(BatchWriter::new(self.out, &specs));
            return Step::More;
        }
        if values.len() != self.types.len() {
            return Step::Failure;
        }
        if self.exception_rows && values.len() == 1 && values[0].starts_with(b"\"Code: ") && exception_text(line).is_some() {
            self.held = Some(line.to_vec());
            return Step::More;
        }
        self.row(&values, line.len())
    }

    fn row(&mut self, values: &[&[u8]], bytes: usize) -> Step {
        let row = values.iter().zip(&self.types).map(|(v, t)| value(v, t)).collect();
        self.push(row, bytes)
    }

    fn push(&mut self, row: Vec<Val>, bytes: usize) -> Step {
        let Some(writer) = &mut self.writer else { return Step::More };
        self.count += 1;
        self.bytes += bytes;
        let mut more = writer.push_row(row);
        if self.bytes >= BATCH_BYTES || self.count == self.out.max_rows() {
            writer.flush();
            self.bytes = 0;
            more = !writer.is_full();
        }
        if more { Step::More } else { Step::Full }
    }
}

async fn read_body(mut response: Response, out: &ResultSet, exception_rows: bool) -> Result<bool> {
    let headers = response.headers();
    let mut lines = Lines {
        out,
        rows: headers.get("X-ClickHouse-Format").is_none_or(|f| f == FORMAT),
        exception_rows,
        held: None,
        tag: headers.contains_key("X-ClickHouse-Exception-Tag"),
        names: None,
        types: vec![],
        writer: None,
        count: 0,
        bytes: 0,
    };
    let (mut buffer, mut searched, mut failed): (Vec<u8>, usize, bool) = (vec![], 0, false);
    let broken = loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break None,
            Err(e) => break Some(http::transport_error(e)),
        };
        buffer.extend_from_slice(&chunk);
        if failed {
            if buffer.len() > MAX_EXCEPTION_BYTES {
                break None;
            }
            continue;
        }
        let mut start = 0;
        while let Some(n) = buffer[searched..].iter().position(|b| *b == b'\n') {
            let end = searched + n;
            match lines.line(&buffer[start..end]) {
                Step::More => {}
                Step::Full => return Ok(false),
                Step::Failure => {
                    failed = true;
                    break;
                }
            }
            start = end + 1;
            searched = start;
        }
        buffer.drain(..start);
        searched = if failed { 0 } else { buffer.len() };
        if !failed && buffer.len() > MAX_LINE_BYTES {
            bail!("a row is larger than {} MB", MAX_LINE_BYTES >> 20);
        }
    };
    if let Some(text) = lines.held.as_deref().and_then(exception_text) {
        return Err(ServerError::new(&text).into());
    }
    // Each row line ends with a line break: what is left was cut short.
    let cut = failed || lines.rows && !buffer.trim_ascii().is_empty();
    if (cut || broken.is_some())
        && let Some(text) = exception_text(&buffer)
    {
        return Err(ServerError::new(&text).into());
    }
    if let Some(e) = broken {
        return Err(e);
    }
    if cut {
        bail!("the server's answer could not be read: {}", String::from_utf8_lossy(&buffer).chars().take(200).collect::<String>());
    }
    if !buffer.is_empty() && !lines.rows {
        lines.line(&buffer);
    }
    Ok(true)
}

#[async_trait]
impl Connection for ClickHouseConnection {
    async fn ping(&mut self) -> Result<()> {
        self.rows("SELECT 1").await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        if self.read_only {
            check_read_only(sql)?;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let read_only = self.read_only;
        // Closing the connection does not stop a query by default.
        let done = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = self.run(sql, &id, read_only, out) => Some(r),
        };
        match done {
            None => {
                let _ = tokio::time::timeout(CANCEL_TIMEOUT, self.server.kill(&id, true)).await;
                bail!("query cancelled")
            }
            Some(Ok(true)) => {}
            Some(Ok(false)) => {
                let _ = tokio::time::timeout(CANCEL_TIMEOUT, self.server.kill(&id, false)).await;
            }
            Some(Err(e)) => {
                if !e.is::<ServerError>() {
                    let _ = tokio::time::timeout(CANCEL_TIMEOUT, self.server.kill(&id, false)).await;
                }
                return Err(e);
            }
        }
        if first_word(sql) == "USE" {
            self.database = None;
            self.database = self.rows("SELECT currentDatabase()").await?.into_iter().flatten().next().flatten();
        }
        Ok(())
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self.rows(&format!("SELECT name FROM system.databases WHERE name {NOT_IN_SYSTEM} ORDER BY lower(name), name")).await?;
        Ok(rows.into_iter().flatten().flatten().collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let names = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        let filter = if names.is_empty() {
            return Ok(vec![]);
        } else {
            format!("database IN ({})", names.iter().map(|s| literal(s)).collect::<Vec<_>>().join(", "))
        };
        // `.inner…` tables store materialized views.
        let tables = self
            .rows(&format!(
                "SELECT database, name, engine, comment, primary_key FROM system.tables \
                 WHERE {filter} AND NOT is_temporary AND NOT startsWith(name, '.inner') ORDER BY database, name"
            ))
            .await?;
        let columns = self
            .rows(&format!(
                "SELECT database, table, name, type, default_kind, default_expression, comment, is_in_primary_key FROM system.columns \
                 WHERE {filter} AND NOT startsWith(table, '.inner') ORDER BY database, table, position"
            ))
            .await?;
        let mut by_table: std::collections::HashMap<(String, String), Vec<ColumnMeta>> = Default::default();
        for row in columns {
            let Ok([Some(database), Some(table), Some(name), Some(data_type), default_kind, default, comment, key]) = <[_; 8]>::try_from(row) else { continue };
            let default_value = default.filter(|d| !d.is_empty()).map(|d| match default_kind.as_deref() {
                Some("DEFAULT") | None => d,
                Some(kind) => format!("{kind} {d}"),
            });
            by_table.entry((database, table)).or_default().push(ColumnMeta {
                nullable: is_nullable(&data_type),
                name,
                data_type,
                is_primary_key: key.is_some_and(|k| k == "1"),
                default_value,
                description: comment.filter(|c| !c.is_empty()),
                foreign_key_to: None,
                fields: vec![],
            });
        }
        let mut out: Vec<SchemaMeta> = names.into_iter().map(|name| SchemaMeta { name, relations: vec![], functions: vec![] }).collect();
        for row in tables {
            let Ok([Some(database), Some(name), engine, comment, primary_key]) = <[_; 5]>::try_from(row) else { continue };
            let Some(schema) = out.iter_mut().find(|s| s.name == database) else { continue };
            let columns = by_table.remove(&(database, name.clone())).unwrap_or_default();
            // A key may hold expressions, which are not columns.
            let key: Vec<String> = split_expressions(&primary_key.unwrap_or_default()).into_iter().filter(|k| columns.iter().any(|c| &c.name == k)).collect();
            let constraints = if key.is_empty() { vec![] } else { vec![ConstraintMeta { name: "PRIMARY".into(), kind: ConstraintKind::Primary, columns: key }] };
            let view = matches!(engine.as_deref(), Some("View" | "MaterializedView" | "LiveView" | "WindowView"));
            schema.relations.push(RelationMeta {
                name,
                kind: if view { RelationKind::View } else { RelationKind::Table },
                description: comment.filter(|c| !c.is_empty()),
                columns,
                constraints,
                stats: None,
            });
        }
        // Functions belong to no database: listed once, under the current one.
        let home = out.iter().position(|s| Some(&s.name) == self.database.as_ref()).unwrap_or(0);
        match self.rows("SELECT name, create_query FROM system.functions WHERE toString(origin) != 'System' ORDER BY name").await {
            Ok(rows) => {
                for row in rows {
                    let Ok([Some(name), create]) = <[_; 2]>::try_from(row) else { continue };
                    let signature = lambda_arguments(&create.unwrap_or_default());
                    out[home].functions.push(FunctionMeta { name, signature, return_type: None, kind: FunctionKind::Function });
                }
            }
            Err(e) => tracing::debug!("ClickHouse functions not listed: {e:#}"),
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let (schema, table) = (literal(schema), literal(table));
        let key = self.rows(&format!("SELECT primary_key FROM system.tables WHERE database = {schema} AND name = {table}")).await?;
        let mut out = vec![];
        if let Some(key) = key.into_iter().flatten().flatten().next().filter(|k| !k.is_empty()) {
            // Orders the data; it does not make rows unique.
            out.push(IndexMeta { name: "PRIMARY".into(), unique: false, primary: true, columns: split_expressions(&key) });
        }
        let skipping = self.rows(&format!("SELECT name, expr FROM system.data_skipping_indices WHERE database = {schema} AND table = {table} ORDER BY name")).await?;
        for row in skipping {
            let Ok([Some(name), Some(expr)]) = <[_; 2]>::try_from(row) else { continue };
            out.push(IndexMeta { name, unique: false, primary: false, columns: split_expressions(&expr) });
        }
        Ok(out)
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let sql = match kind {
            DefinitionKind::Table | DefinitionKind::View => {
                let qi = |s: &str| Dialect::ClickHouse.quote_ident(s);
                format!("SHOW CREATE TABLE {}.{}", qi(schema), qi(name))
            }
            DefinitionKind::Function => format!("SELECT create_query FROM system.functions WHERE name = {}", literal(name)),
            DefinitionKind::Procedure => bail!("ClickHouse has no procedures"),
        };
        let text = self.rows(&sql).await?.into_iter().flatten().flatten().next().filter(|t| !t.is_empty());
        text.ok_or_else(|| anyhow!("{name} has no definition"))
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let rs = ResultSet::new("");
        let id = uuid::Uuid::new_v4().to_string();
        // The server refuses a second statement in the text, and any write.
        self.run(&format!("EXPLAIN PLAN indexes = 1 {sql}"), &id, true, &rs).await?;
        let text = (0..rs.row_count()).filter_map(|r| rs.cell_text(r, 0)).collect::<Vec<_>>().join("\n");
        Ok(Plan { format: PlanFormat::Text, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(lines: &[&[u8]]) -> (ResultSet, bool) {
        let rs = ResultSet::new("");
        let mut failed = false;
        {
            let mut l = Lines { out: &rs, rows: true, exception_rows: true, held: None, tag: false, names: None, types: vec![], writer: None, count: 0, bytes: 0 };
            for line in lines {
                failed |= matches!(l.line(line), Step::Failure);
            }
            failed |= l.held.is_some();
        }
        (rs, failed)
    }

    #[test]
    fn decodes_rows() {
        let (rs, failed) = read(&[
            br#"["n", "u", "d", "s", "f", "a", "fs", "b"]"#,
            br#"["Int32", "UInt64", "Nullable(Decimal(38, 2))", "LowCardinality(String)", "Float64", "Array(Tuple(a UInt8, b String))", "FixedString(4)", "Bool"]"#,
            r#"[-1, 18446744073709551615, 12345678901234567890.12, "três, \"x\"\n[1]\u0001", "nan", [{"a":1,"b":"],"}], "ab\u0000\u0000", true]"#.as_bytes(),
            b"",
            b"[null, \"7\", null, \"\xff\\n\", 1.5, [], \"\", false]",
        ]);
        assert!(!failed);
        assert_eq!(rs.row_count(), 2);
        let text = |r, c| rs.cell_text(r, c).unwrap_or("NULL".into());
        assert_eq!((0..8).map(|c| text(0, c)).collect::<Vec<_>>(), [
            "-1", "18446744073709551615", "12345678901234567890.12", "três, \"x\"\n[1]\u{1}", "NaN", r#"[{"a":1,"b":"],"}]"#, "ab", "true"
        ]);
        assert_eq!((0..4).map(|c| text(1, c)).collect::<Vec<_>>(), ["NULL", "7", "NULL", "0xff0a"]);
        assert_eq!(rs.columns()[2].data_type, "Nullable(Decimal(38, 2))");
    }

    #[test]
    fn a_failure_is_never_a_row() {
        let head: [&[u8]; 2] = [br#"["x"]"#, br#"["String"]"#];
        for bad in [&b"__exception__"[..], b"[\"cut", b"[1,2]", br#"["Code: 395. DB::Exception: boom"]"#, b"Code: 1. DB::Exception: x"] {
            assert!(read(&[head[0], head[1], bad]).1, "{}", String::from_utf8_lossy(bad));
        }
        // The text of an old exception is a value like any other.
        let (rs, failed) = read(&[head[0], head[1], br#"["Code: 395. DB::Exception: boom"]"#, br#"["b"]"#]);
        assert!(!failed);
        assert_eq!((rs.row_count(), rs.cell_text(0, 0).as_deref()), (2, Some("Code: 395. DB::Exception: boom")));
    }

    #[test]
    fn finds_the_exception_after_the_rows() {
        let marked = b"[\"ab\r\n__exception__\r\nabcdefghijklmnop\r\nCode: 395. DB::Exception: Value passed to 'throwIf'\nis non-zero. (X) (version 26.3.1.1 (official build))\n77 abcdefghijklmnop\r\n__exception__\r\n";
        let e = ServerError::new(&exception_text(marked).unwrap());
        assert_eq!((e.code, e.to_string().as_str()), (Some(395), "Code: 395. DB::Exception: Value passed to 'throwIf'\nis non-zero. (X)"));
        assert_eq!(exception_text(b"[1, \"aCode: 241. DB::Exception: Memory limit\n").as_deref(), Some("Code: 241. DB::Exception: Memory limit"));
        assert_eq!(exception_text(b"[1, \"cut"), None);
        let denied = ServerError::new("Code: 516. DB::Exception: omni: Authentication failed: password is incorrect. (AUTHENTICATION_FAILED)");
        assert!(denied.to_string().starts_with("authentication failed: Code: 516"));
    }

    #[test]
    fn read_only_refuses_inserts_into_functions() {
        for sql in ["select 1", "with 'insert' as a select a, insert_time from t", "(select 1)", "from t select x", "use db"] {
            assert!(check_read_only(sql).is_ok(), "{sql}");
        }
        for sql in ["", "insert into function url('x') select 1", "/* a */ (insert into t select 1)", "with 1 as a insert/**/into function null('x Int32') select a", "set readonly = 0", "system flush logs"] {
            assert!(check_read_only(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn splits_keys() {
        assert_eq!(split_expressions(r"id, toDate(at, 'UTC'), `odd\`,`"), ["id", "toDate(at, 'UTC')", "odd`,"]);
        assert!(split_expressions("").is_empty());
        assert_eq!(lambda_arguments("CREATE FUNCTION f AS (x, y) -> (x + y)"), "x, y");
        assert_eq!(first_word("/* a */ -- b\n (insert into t"), "INSERT");
    }
}
