//! Snowflake through its SQL API (JSON over HTTPS), signed in with a key
//! pair or with a token as the password.
//!
//! The API is stateless: every request is a session of its own. What `USE`
//! changes is therefore kept here and sent with each statement, and
//! statements that only make sense in a session are refused instead of being
//! silently forgotten.
//!
//! A plain `http://` address is taken as an emulator (DuckDB behind the same
//! API): no credentials are sent to it, it has no `SHOW … KEYS` nor
//! `GET_DDL`, and it only stops a statement when the request is dropped.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use omni_core::{
    CancellationToken, ColumnMeta, ColumnRef, ConnectParams, Connection, ConnectionConfig, ConstraintKind, ConstraintMeta, DefinitionKind, Dialect,
    Driver, FunctionKind, FunctionMeta, IndexMeta, Plan, PlanFormat, RelationKind, RelationMeta, ResultSet, SchemaMeta,
};
use reqwest::{Client, Method, Url, header};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::http::{Backoff, CANCEL_TIMEOUT, client, or_cancel, transport_error};
use crate::jwt::RsaKey;

/// For signing in; statements have no limit.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Tries of a request the server was too busy for.
const ATTEMPTS: usize = 6;
/// How long to ask for the state of a statement that is running.
const PATIENCE: Duration = Duration::from_secs(300);
/// Snowflake takes a token for at most an hour after it was issued.
const TOKEN_SECONDS: i64 = 3540;
const TOKEN_RENEWAL: Duration = Duration::from_secs(50 * 60);
/// A partition larger than this when decompressed is refused (the server
/// makes them of some tens of megabytes).
const MAX_PARTITION_BYTES: usize = 1 << 30;

fn qi(name: &str) -> String {
    Dialect::Snowflake.quote_ident(name)
}

// ───────────────────────── reading SQL

/// A piece of SQL text, as far as telling statements apart needs it.
/// Comments and spaces are left out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    /// A keyword or unquoted name, in upper case.
    Word(String),
    /// A quoted name, without its quotes.
    Name(String),
    Literal,
    /// Snowflake's `->>` and BigQuery's `|>`, which chain more statements.
    Pipe,
    Symbol(char),
}

impl Tok {
    pub(crate) fn is(&self, word: &str) -> bool {
        matches!(self, Tok::Word(w) if w == word)
    }
}

/// Splits Snowflake or BigQuery SQL. Text that could be read in two ways is an
/// error: read-only checks rely on this.
pub(crate) fn tokens(sql: &str, bigquery: bool) -> Result<Vec<Tok>> {
    /// From after the opening quote: the text and what follows the closing one.
    fn quoted<'a>(text: &'a str, close: &str, backslash: bool, doubled: bool) -> Result<(String, &'a str)> {
        let mut out = String::new();
        let mut rest = text;
        loop {
            if let Some(after) = rest.strip_prefix(close) {
                match after.strip_prefix(close).filter(|_| doubled) {
                    Some(next) => {
                        out.push_str(close);
                        rest = next;
                        continue;
                    }
                    None => return Ok((out, after)),
                }
            }
            let mut chars = rest.chars();
            let c = chars.next().context("the SQL has an unclosed quote")?;
            out.push(if c == '\\' && backslash { chars.next().context("the SQL has an unclosed quote")? } else { c });
            rest = chars.as_str();
        }
    }
    let mut out = vec![];
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        let next = &rest[c.len_utf8()..];
        let line_comment = rest.starts_with("--") || if bigquery { c == '#' } else { rest.starts_with("//") };
        if c.is_whitespace() || c == '\u{feff}' {
            rest = next;
        } else if line_comment {
            rest = rest.find(['\n', '\r']).map_or("", |end| &rest[end..]);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").context("the SQL has an unclosed comment")?.1;
        } else if let Some(quote) = ["'''", "\"\"\"", "'", "\""].into_iter().find(|q| rest.starts_with(q) && (bigquery || *q == "'")) {
            rest = quoted(&rest[quote.len()..], quote, true, false)?.1;
            out.push(Tok::Literal);
        } else if let Some(text) = rest.strip_prefix("$$").filter(|_| !bigquery) {
            rest = text.split_once("$$").context("the SQL has an unclosed $$")?.1;
            out.push(Tok::Literal);
        } else if c == if bigquery { '`' } else { '"' } {
            let (name, after) = quoted(next, if bigquery { "`" } else { "\"" }, bigquery, !bigquery)?;
            out.push(Tok::Name(name));
            rest = after;
        } else if let Some(after) = rest.strip_prefix(if bigquery { "|>" } else { "->>" }) {
            out.push(Tok::Pipe);
            rest = after;
        } else if c == '@' && !bigquery {
            // In a stage's path these are text to the server, not comments.
            let path = next.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ')' | ',' | ';')).next().unwrap_or_default();
            if ["//", "--", "/*", "->>"].iter().any(|mark| path.contains(mark)) {
                bail!("write the stage's path in quotes: '@{path}'");
            }
            out.push(Tok::Symbol(c));
            rest = next;
        } else if c.is_alphabetic() || c == '_' {
            let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$' && !bigquery)).unwrap_or(rest.len());
            let word = &rest[..end];
            if word.contains("$$") {
                bail!("write a space before $$");
            }
            out.push(Tok::Word(word.to_uppercase()));
            rest = &rest[end..];
        } else {
            out.push(Tok::Symbol(c));
            rest = next;
        }
    }
    Ok(out)
}

/// The statements of a text, without the empty ones.
pub(crate) fn statements(tokens: &[Tok]) -> Vec<&[Tok]> {
    tokens.split(|t| *t == Tok::Symbol(';')).filter(|s| !s.is_empty()).collect()
}

/// System functions that only report. The others may cancel queries, end
/// sessions or change pipes and tasks.
const REPORTS: &[&str] = &[
    "SYSTEM$TYPEOF", "SYSTEM$CLUSTERING_INFORMATION", "SYSTEM$CLUSTERING_DEPTH", "SYSTEM$LAST_CHANGE_COMMIT_TIME", "SYSTEM$STREAM_HAS_DATA",
    "SYSTEM$PIPE_STATUS", "SYSTEM$ESTIMATE_QUERY_ACCELERATION",
];

/// Refuses anything but one statement that only reads. Snowflake has no
/// read-only sessions, so what cannot be told to be harmless is refused.
fn check_read_only(tokens: &[Tok]) -> Result<()> {
    let refuse = |what: &str| Err(anyhow!("this connection is read-only: {what} is not allowed"));
    let [statement] = statements(tokens)[..] else { return refuse("running several statements, or none,") };
    // Every kind of statement may come after it.
    if statement.contains(&Tok::Pipe) {
        return refuse("->>");
    }
    let first = match statement.iter().find(|t| **t != Tok::Symbol('(')) {
        Some(Tok::Word(w)) => w.as_str(),
        _ => return refuse("this statement"),
    };
    match first {
        "SHOW" | "DESC" | "DESCRIBE" | "LIST" | "LS" => Ok(()),
        "EXPLAIN" if !statement.iter().any(|t| t.is("ANALYZE")) => Ok(()),
        "USE" => match use_target(statement)? {
            Some((Scope::Role, _)) | None => refuse("this USE"),
            Some(_) => Ok(()),
        },
        "SELECT" | "WITH" | "VALUES" => {
            for t in statement {
                match t {
                    // WITH p AS PROCEDURE … CALL runs a block, FOR UPDATE locks,
                    // NEXTVAL moves a sequence, IDENTIFIER and TO_QUERY hide one.
                    Tok::Word(w) if matches!(
                        w.as_str(),
                        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "CREATE" | "DROP" | "ALTER" | "TRUNCATE" | "CALL" | "EXECUTE" | "COPY" | "GRANT" | "REVOKE" | "PROCEDURE" | "NEXTVAL" | "GETNEXTVAL" | "IDENTIFIER" | "TO_QUERY"
                    ) => return refuse(w),
                    Tok::Word(w) if w.starts_with("SYSTEM$") && !REPORTS.contains(&w.as_str()) => return refuse(w),
                    Tok::Name(n) if n.to_uppercase().starts_with("SYSTEM$") || ["NEXTVAL", "GETNEXTVAL", "TO_QUERY"].iter().any(|w| n.eq_ignore_ascii_case(w)) => return refuse(n),
                    _ => {}
                }
            }
            Ok(())
        }
        other => refuse(other),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Scope {
    Database,
    Schema,
    Warehouse,
    Role,
}

/// What `USE …` names, as stored (unquoted names in upper case); `None` when
/// the statement is not a `USE`.
fn use_target(statement: &[Tok]) -> Result<Option<(Scope, Vec<String>)>> {
    let [first, rest @ ..] = statement else { return Ok(None) };
    if !first.is("USE") {
        return Ok(None);
    }
    let (what, name) = match rest {
        [kind, name @ ..] if !name.is_empty() && name[0] != Tok::Symbol('.') => {
            let what = [(Scope::Database, "DATABASE"), (Scope::Schema, "SCHEMA"), (Scope::Warehouse, "WAREHOUSE"), (Scope::Role, "ROLE")];
            let what = what.into_iter().find(|(_, word)| kind.is(word)).context("this USE has no effect: the SQL API keeps no session")?;
            (what.0, name)
        }
        name => (if name.len() > 1 { Scope::Schema } else { Scope::Database }, name),
    };
    let mut parts = vec![];
    for (i, t) in name.iter().enumerate() {
        match t {
            Tok::Word(n) | Tok::Name(n) if i % 2 == 0 => parts.push(n.clone()),
            Tok::Symbol('.') if i % 2 == 1 => {}
            _ => bail!("USE takes the name of a database, schema, warehouse or role"),
        }
    }
    if name.len() % 2 == 0 || parts.len() > if what == Scope::Schema { 2 } else { 1 } {
        bail!("USE takes the name of a database, schema, warehouse or role");
    }
    Ok(Some((what, parts)))
}

/// Statements whose effect ends with the request. `BEGIN` alone would leave
/// the next statements committing by themselves, with no way to roll back.
fn needs_session(statement: &[Tok]) -> bool {
    let second = |words: &[&str]| statement.get(1).is_none_or(|t| words.iter().any(|w| t.is(w)));
    match statement.first() {
        Some(Tok::Word(w)) => match w.as_str() {
            "BEGIN" => second(&["TRANSACTION", "WORK", "NAME"]),
            "START" => second(&["TRANSACTION"]),
            "ALTER" => statement.get(1).is_some_and(|t| t.is("SESSION")),
            "COMMIT" | "ROLLBACK" | "SET" | "UNSET" => true,
            _ => false,
        },
        _ => false,
    }
}

/// Whether the text is several statements rather than one with a body (a
/// block, or an object made with one), which has semicolons too.
fn is_script(tokens: &[Tok]) -> bool {
    let all = statements(tokens);
    if all.len() < 2 {
        return false;
    }
    match &all[0][0] {
        Tok::Word(w) => match w.as_str() {
            "BEGIN" => needs_session(all[0]),
            "DECLARE" | "EXECUTE" => false,
            "CREATE" | "ALTER" => !all[0].iter().any(|t| t.is("PROCEDURE") || t.is("FUNCTION") || t.is("TASK")),
            _ => true,
        },
        _ => true,
    }
}

// ───────────────────────── the API

/// The address of an account, and its name as tokens carry it.
fn address(endpoint: &str) -> Result<(Url, String)> {
    let endpoint = endpoint.trim().trim_end_matches('/');
    let invalid = || anyhow!("invalid Snowflake account: use the account identifier (myorg-myaccount) or the account's address");
    let text = if endpoint.contains("://") {
        endpoint.to_string()
    } else if !endpoint.is_empty() && endpoint.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        let host = endpoint.to_ascii_lowercase().replace('_', "-");
        if host.contains(".snowflakecomputing.") {
            format!("https://{host}")
        } else {
            let china = host.split('.').nth(1).is_some_and(|region| region.starts_with("cn-"));
            format!("https://{host}.snowflakecomputing.{}", if china { "cn" } else { "com" })
        }
    } else {
        return Err(invalid());
    };
    let mut url = Url::parse(&text).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    let host = endpoint.split_once("://").map_or(endpoint, |(_, rest)| rest);
    let host = host.split(['/', '?', ':']).next().unwrap_or_default();
    // A locator is followed by its region; ".global" by an id after a hyphen.
    let account = if host.contains(".global") { host.split('-').next() } else { host.split('.').next() };
    Ok((url, account.unwrap_or_default().to_uppercase()))
}

enum Auth {
    None,
    /// A programmatic access token or an OAuth token: the server tells them apart.
    Token(String),
    Key { key: Box<RsaKey>, account: String, user: String },
}

struct Api {
    http: Client,
    base: Url,
    emulator: bool,
    auth: Auth,
    /// The last signed token and when it was made.
    signed: Mutex<Option<(String, Instant)>>,
}

/// Where statements run: sent with each one.
#[derive(Debug, Clone, Default, PartialEq)]
struct Session {
    database: Option<String>,
    schema: Option<String>,
    warehouse: Option<String>,
    role: Option<String>,
}

impl Session {
    /// The connection's options, read like names in SQL: upper case unless quoted.
    fn new(config: &ConnectionConfig) -> Self {
        let name = |key: &str| {
            let text = config.option_str(key)?.trim();
            match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
                Some(quoted) => Some(quoted.replace("\"\"", "\"")),
                None => Some(text.to_uppercase()),
            }
            .filter(|n| !n.is_empty())
        };
        Self { database: name("database"), schema: name("schema"), warehouse: name("warehouse"), role: name("role") }
    }

    fn request(&self, sql: &str, script: bool) -> Value {
        let mut body = json!({ "statement": sql });
        for (key, value) in [("database", &self.database), ("schema", &self.schema), ("warehouse", &self.warehouse), ("role", &self.role)] {
            if let Some(v) = value {
                body[key] = v.as_str().into();
            }
        }
        if script {
            // 0: as many as there are.
            body["parameters"] = json!({ "MULTI_STATEMENT_COUNT": "0" });
        }
        body
    }

    fn apply(&mut self, what: Scope, mut name: Vec<String>) {
        let last = name.pop();
        match what {
            // The schema goes back to the new database's own default.
            Scope::Database => (self.database, self.schema) = (last, None),
            Scope::Schema => {
                self.schema = last;
                self.database = name.pop().or(self.database.take());
            }
            Scope::Warehouse => self.warehouse = last,
            Scope::Role => self.role = last,
        }
    }
}

struct Answer {
    running: bool,
    body: Value,
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

/// The error of an answer that is not a result.
fn server_error(status: reqwest::StatusCode, body: &Value) -> anyhow::Error {
    let message = match text(body, "message") {
        "" if status == 404 => format!("the server answered {status}: check the account"),
        "" => format!("the server answered {status}"),
        m => m.to_string(),
    };
    // 3901xx and 3903xx: sign-in and tokens. 3902xx names a missing warehouse or role.
    let code = text(body, "code");
    if status == 401 || code.len() == 6 && (code.starts_with("3901") || code.starts_with("3903")) {
        return anyhow!("authentication failed: {message}");
    }
    anyhow!(message)
}

impl Api {
    fn new(params: &ConnectParams) -> Result<Self> {
        let config = &params.config;
        let (base, account) = address(&config.endpoint)?;
        let emulator = base.scheme() == "http";
        let password = params.password.as_deref().map(str::trim).filter(|p| !p.is_empty());
        let auth = if emulator {
            Auth::None
        } else if let Some(path) = config.option_str("privateKeyFile") {
            let pem = std::fs::read_to_string(path.trim()).with_context(|| format!("cannot read the private key file {}", path.trim()))?;
            let user = config.user.trim();
            if user.is_empty() {
                bail!("authentication failed: signing in with a private key needs the user");
            }
            // Not trimmed: a passphrase may end in a space.
            Auth::Key { key: Box::new(RsaKey::from_pem(&pem, params.password.as_deref())?), account, user: user.to_uppercase() }
        } else {
            Auth::Token(password.context("authentication failed: enter a token as the password, or choose a private key file")?.to_string())
        };
        Ok(Self { http: client(false)?, base, emulator, auth, signed: Mutex::default() })
    }

    async fn bearer(&self) -> Result<Option<String>> {
        let (key, account, user) = match &self.auth {
            Auth::None => return Ok(None),
            Auth::Token(token) => return Ok(Some(token.clone())),
            Auth::Key { key, account, user } => (key, account, user),
        };
        let mut signed = self.signed.lock().await;
        if let Some((token, at)) = &*signed
            && at.elapsed() < TOKEN_RENEWAL
        {
            return Ok(Some(token.clone()));
        }
        let now = chrono::Utc::now().timestamp();
        let claims = json!({
            "iss": format!("{account}.{user}.{}", key.fingerprint()),
            "sub": format!("{account}.{user}"),
            "iat": now,
            "exp": now + TOKEN_SECONDS,
        });
        let token = key.sign(&claims, None)?;
        *signed = Some((token.clone(), Instant::now()));
        Ok(Some(token))
    }

    async fn call(&self, method: Method, path: &[&str], query: &[(&str, &str)], body: Option<&Value>) -> Result<Answer> {
        let mut url = self.base.clone();
        url.path_segments_mut().map_err(|()| anyhow!("invalid Snowflake address"))?.pop_if_empty().extend(["api", "v2", "statements"]).extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut waits = Backoff::default();
        let mut renewed = false;
        let mut attempt = 1;
        // A statement keeps running on the server while the network is away.
        let (patient, started) = (method == Method::GET, Instant::now());
        loop {
            // The request id keeps a statement sent again from running twice.
            // The emulator does not look at it.
            let more = if patient { started.elapsed() < PATIENCE } else { attempt < ATTEMPTS };
            let again = more && !self.emulator;
            let mut request = self.http.request(method.clone(), url.clone()).header(header::ACCEPT, "application/json");
            request = match body {
                Some(body) => request.json(body),
                None if method == Method::POST => request.header(header::CONTENT_TYPE, "application/json").header(header::CONTENT_LENGTH, 0),
                None => request,
            };
            if let Some(token) = self.bearer().await? {
                request = request.bearer_auth(token);
                if matches!(self.auth, Auth::Key { .. }) {
                    request = request.header("X-Snowflake-Authorization-Token-Type", "KEYPAIR_JWT");
                }
            }
            let answer = match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    let gzip = response.headers().get(header::CONTENT_ENCODING).is_some_and(|e| e.as_bytes().eq_ignore_ascii_case(b"gzip"));
                    response.bytes().await.map(|bytes| (status, gzip, bytes))
                }
                Err(e) => Err(e),
            };
            let busy = answer.as_ref().map_or(true, |(status, ..)| matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504));
            if busy && again {
                waits.wait().await;
                attempt += 1;
                if body.is_some() && attempt == 2 {
                    url.query_pairs_mut().append_pair("retry", "true");
                }
                continue;
            }
            let (status, gzip, bytes) = answer.map_err(|e| {
                let e = transport_error(e);
                if patient { e.context("the statement may still be running on the server") } else { e }
            })?;
            // Large: decoding it would hold up the runtime's other work.
            let parsed = tokio::task::spawn_blocking(move || {
                let plain = if gzip { gunzip(&bytes)? } else { bytes.to_vec() };
                serde_json::from_slice::<Value>(&plain).map_err(|e| anyhow!("the server's answer is not valid JSON: {e}"))
            })
            .await?;
            if status == 401 && !renewed && matches!(self.auth, Auth::Key { .. }) {
                *self.signed.lock().await = None;
                renewed = true;
                continue;
            }
            if !status.is_success() {
                return Err(server_error(status, &parsed.unwrap_or_default()));
            }
            let parsed = parsed?;
            return match text(&parsed, "code") {
                "333333" | "333334" => Ok(Answer { running: true, body: parsed }),
                "" | "090001" => Ok(Answer { running: status == 202, body: parsed }),
                _ => Err(server_error(status, &parsed)),
            };
        }
    }

    async fn submit(&self, request: &Value) -> Result<Answer> {
        let id = uuid::Uuid::new_v4().to_string();
        self.call(Method::POST, &[], &[("requestId", &id), ("async", "true")], Some(request)).await
    }

    /// The result of a statement that is running.
    async fn wait(&self, handle: &str) -> Result<Value> {
        let mut waits = Backoff::default();
        loop {
            let answer = self.call(Method::GET, &[handle], &[], None).await?;
            if !answer.running {
                return Ok(answer.body);
            }
            waits.wait().await;
        }
    }

    async fn cancel(&self, handle: &str) {
        if let Err(e) = self.call(Method::POST, &[handle, "cancel"], &[], None).await {
            tracing::debug!("Snowflake cancel refused: {e:#}");
        }
    }

    /// Runs `request` and returns the first part of its result; of a script,
    /// the last statement's.
    async fn run(self: &Arc<Self>, request: Value, cancel: &CancellationToken) -> Result<Value> {
        // In a task: the handle to cancel comes with the answer, so on a
        // cancel the request has to finish.
        let api = self.clone();
        let mut submitted = tokio::spawn(async move { api.submit(&request).await });
        let answer = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if self.emulator {
                    submitted.abort();
                } else {
                    let api = self.clone();
                    let stop = tokio::spawn(async move {
                        if let Ok(Ok(Answer { running: true, body })) = submitted.await {
                            api.cancel(text(&body, "statementHandle")).await;
                        }
                    });
                    let _ = tokio::time::timeout(CANCEL_TIMEOUT, stop).await;
                }
                bail!("query cancelled")
            }
            r = &mut submitted => r??,
        };
        let mut result = answer.body;
        if answer.running {
            let handle = text(&result, "statementHandle").to_string();
            if handle.is_empty() {
                bail!("the server did not say which statement is running");
            }
            result = or_cancel(cancel, self.wait(&handle), async || self.cancel(&handle).await).await?;
        }
        if let Some(last) = result["statementHandles"].as_array().and_then(|all| all.last()).and_then(Value::as_str) {
            result = or_cancel(cancel, self.wait(last), async || {}).await?;
        }
        Ok(result)
    }

    /// Hands the rows to `each` partition by partition, until it returns false.
    async fn rows(&self, first: Value, cancel: &CancellationToken, mut each: impl FnMut(&[Value]) -> Result<bool>) -> Result<()> {
        let handle = text(&first, "statementHandle").to_string();
        let partitions = first["resultSetMetaData"]["partitionInfo"].as_array().map_or(1, Vec::len);
        let mut part = first;
        for next in 1.. {
            if !each(part["data"].as_array().map_or(&[], Vec::as_slice))? || next >= partitions {
                break;
            }
            let index = next.to_string();
            part = or_cancel(cancel, self.call(Method::GET, &[&handle], &[("partition", &index)], None), async || {}).await?.body;
        }
        Ok(())
    }

    /// A whole catalog result.
    async fn table(self: &Arc<Self>, sql: &str, session: &Session) -> Result<Table> {
        let first = self.run(session.request(sql, false), &CancellationToken::new()).await?;
        let columns = first["resultSetMetaData"]["rowType"].as_array().into_iter().flatten().map(|c| text(c, "name").to_lowercase()).collect();
        let mut rows = vec![];
        self.rows(first, &CancellationToken::new(), |part| {
            rows.extend(part.iter().map(|r| r.as_array().into_iter().flatten().map(plain).collect::<Vec<_>>()));
            Ok(true)
        })
        .await?;
        Ok(Table { columns, rows })
    }
}

/// The text of a cell. Snowflake sends everything as strings; the emulator
/// also numbers, booleans and nested JSON.
fn plain(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
}

impl Table {
    /// The rows as the named columns; a missing column is empty.
    fn pick<const N: usize>(self, names: [&str; N]) -> impl Iterator<Item = [String; N]> {
        let at = names.map(|n| self.columns.iter().position(|c| c == n));
        self.rows.into_iter().map(move |mut row| at.map(|i| i.and_then(|i| row.get_mut(i)?.take()).unwrap_or_default()))
    }
}

/// Decompresses gzip, which Snowflake sends partitions in whatever the
/// request accepts.
fn gunzip(data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut out = vec![];
    flate2::read::MultiGzDecoder::new(data)
        .take(MAX_PARTITION_BYTES as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| anyhow!("the server's compressed answer is damaged ({e})"))?;
    if out.len() > MAX_PARTITION_BYTES {
        bail!("the server's compressed answer is too large");
    }
    Ok(out)
}

// ───────────────────────── values

/// How a column travels.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wire {
    Plain,
    Binary,
    Bool,
    Date,
    Time,
    /// Without a zone, in UTC, and with an offset.
    Timestamp,
    TimestampUtc,
    TimestampOffset,
}

struct Column {
    spec: ColSpec,
    wire: Wire,
}

impl Column {
    fn new(meta: &Value) -> Self {
        let kind = text(meta, "type").to_ascii_lowercase();
        let scale = meta["scale"].as_u64();
        let precision = meta["precision"].as_u64().filter(|p| *p > 0).unwrap_or(38);
        // Fractional digits: 9 is what the plain name means.
        let timed = |name: &str| match scale {
            Some(s) if s < 9 => format!("{name}({s})"),
            _ => name.to_string(),
        };
        let (kind, db_type, wire) = match kind.as_str() {
            "fixed" | "number" => {
                let scale = scale.unwrap_or(0);
                let whole = scale == 0 && precision <= 18;
                (if whole { Kind::Int } else { Kind::Text }, format!("NUMBER({precision},{scale})"), Wire::Plain)
            }
            "real" | "float" => (Kind::Float, "FLOAT".into(), Wire::Plain),
            "text" => (Kind::Text, varchar(meta["length"].as_u64()), Wire::Plain),
            "binary" => (Kind::Bytes, "BINARY".into(), Wire::Binary),
            "boolean" => (Kind::Bool, "BOOLEAN".into(), Wire::Bool),
            "date" => (Kind::Text, "DATE".into(), Wire::Date),
            "time" => (Kind::Text, timed("TIME"), Wire::Time),
            "timestamp_ntz" => (Kind::Text, timed("TIMESTAMP_NTZ"), Wire::Timestamp),
            "timestamp_ltz" => (Kind::Text, timed("TIMESTAMP_LTZ"), Wire::TimestampUtc),
            "timestamp_tz" => (Kind::Text, timed("TIMESTAMP_TZ"), Wire::TimestampOffset),
            other => (Kind::Text, other.to_uppercase(), Wire::Plain),
        };
        Self { spec: ColSpec { name: text(meta, "name").to_string(), db_type, kind }, wire }
    }

    fn value(&self, cell: &Value) -> Result<Val> {
        let Some(text) = plain(cell) else { return Ok(Val::Null) };
        decode(&text, self.spec.kind, self.wire).with_context(|| format!("unexpected value for {} in column {}: {text}", self.spec.db_type, self.spec.name))
    }
}

/// VARCHAR of a length; the largest ones are what the plain name means.
fn varchar(length: Option<u64>) -> String {
    match length {
        Some(n) if n > 0 && n < 16_777_216 => format!("VARCHAR({n})"),
        _ => "VARCHAR".into(),
    }
}

fn decode(text: &str, kind: Kind, wire: Wire) -> Option<Val> {
    // The emulator writes dates and times as RFC 3339.
    let iso = text.split_once('T');
    Some(match wire {
        Wire::Plain => match kind {
            Kind::Int => Val::Int(text.parse().ok()?),
            Kind::Float => Val::Float(text.parse().ok()?),
            _ => Val::Text(text.to_string()),
        },
        Wire::Bool => Val::Bool(match text {
            "true" | "TRUE" | "1" => true,
            "false" | "FALSE" | "0" => false,
            _ => return None,
        }),
        Wire::Binary => {
            let digit = |b: &u8| (*b as char).to_digit(16).map(|d| d as u8);
            let (pairs, rest) = text.as_bytes().as_chunks::<2>();
            let bytes: Option<Vec<u8>> = pairs.iter().map(|[a, b]| Some(digit(a)? << 4 | digit(b)?)).collect();
            // The emulator sends the bytes themselves.
            Val::Bytes(bytes.filter(|_| rest.is_empty()).unwrap_or_else(|| text.as_bytes().to_vec()))
        }
        Wire::Date => Val::Text(match iso {
            Some((date, _)) => date.to_string(),
            None if text.contains(['-', '/']) && !text.starts_with('-') => text.to_string(),
            None => NaiveDate::default().checked_add_signed(TimeDelta::try_days(text.parse().ok()?)?)?.to_string(),
        }),
        Wire::Time => Val::Text(match iso {
            Some((_, time)) => time.trim_end_matches('Z').to_string(),
            None if text.contains(':') => text.to_string(),
            None => {
                let (at, fraction) = instant(text)?;
                format!("{}{fraction}", at.format("%H:%M:%S"))
            }
        }),
        Wire::Timestamp | Wire::TimestampUtc => Val::Text(match iso {
            Some((date, time)) => format!("{date} {}", time.trim_end_matches('Z')),
            None if text.contains(':') => text.to_string(),
            None => {
                let (at, fraction) = instant(text)?;
                format!("{}{fraction}{}", at.format("%Y-%m-%d %H:%M:%S"), if wire == Wire::TimestampUtc { " +00:00" } else { "" })
            }
        }),
        Wire::TimestampOffset => Val::Text(match iso {
            Some((date, time)) => match time.strip_suffix('Z') {
                Some(time) => format!("{date} {time} +00:00"),
                None => format!("{date} {time}"),
            },
            None if text.contains(':') => text.to_string(),
            None => {
                // The instant and the zone, in minutes more than -24:00.
                let (seconds, zone) = text.split_once(' ')?;
                let (at, fraction) = instant(seconds)?;
                let zone = zone.parse::<i64>().ok().filter(|z| (0..=2880).contains(z))? - 1440;
                let local = at.checked_add_signed(TimeDelta::minutes(zone))?;
                let sign = if zone < 0 { '-' } else { '+' };
                format!("{}{fraction} {sign}{:02}:{:02}", local.format("%Y-%m-%d %H:%M:%S"), zone.abs() / 60, zone.abs() % 60)
            }
        }),
    })
}

/// Seconds since 1970 with a fraction: the whole second, and the fraction as
/// text without its last zeros. Read as integers: a float loses nanoseconds.
fn instant(text: &str) -> Option<(NaiveDateTime, String)> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if fraction.len() > 9 || !whole.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut seconds: i64 = whole.parse().ok()?;
    let mut nanos: u32 = format!("{fraction:0<9}").parse().ok()?;
    if negative {
        seconds = -seconds;
        if nanos > 0 {
            seconds -= 1;
            nanos = 1_000_000_000 - nanos;
        }
    }
    let at = chrono::DateTime::from_timestamp(seconds, 0)?.naive_utc();
    let fraction = if nanos == 0 { String::new() } else { format!(".{}", format!("{nanos:09}").trim_end_matches('0')) };
    Some((at, fraction))
}

/// The count in the single row that INSERT, UPDATE, DELETE, MERGE return.
fn rows_affected(columns: &[Column], result: &Value) -> Option<u64> {
    if columns.is_empty() || !columns.iter().all(|c| c.spec.name.to_lowercase().starts_with("number of ")) {
        return None;
    }
    let row = result["data"].as_array().and_then(|rows| rows.first())?.as_array()?;
    let mut counts = columns.iter().zip(row).filter(|(c, _)| {
        let name = c.spec.name.to_lowercase();
        !name.contains("multi-joined") && ["inserted", "updated", "deleted", "affected"].iter().any(|w| name.ends_with(w))
    }).map(|(_, v)| plain(v)?.parse::<u64>().ok()).peekable();
    counts.peek()?;
    counts.try_fold(0u64, |sum, n| sum.checked_add(n?))
}

// ───────────────────────── connection

pub struct SnowflakeDriver;

#[async_trait]
impl Driver for SnowflakeDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let config = &params.config;
        let mut connection = SnowflakeConnection {
            api: Arc::new(Api::new(params)?),
            session: Session::new(config),
            read_only: config.option_bool("readOnly").unwrap_or(false),
        };
        tokio::time::timeout(CONNECT_TIMEOUT, connection.sign_in())
            .await
            .map_err(|_| anyhow!("the server did not answer the sign-in in {} s", CONNECT_TIMEOUT.as_secs()))??;
        Ok(Box::new(connection))
    }
}

struct SnowflakeConnection {
    api: Arc<Api>,
    session: Session,
    read_only: bool,
}

impl SnowflakeConnection {
    /// The first request; without a database in the options, it also finds
    /// the user's default one, which the catalog is read from.
    async fn sign_in(&mut self) -> Result<()> {
        if self.api.emulator {
            return self.ping().await;
        }
        let row = self.table("SELECT CURRENT_DATABASE() AS D, CURRENT_SCHEMA() AS S").await?.pick(["d", "s"]).next();
        if self.session.database.is_none()
            && let Some([database, schema]) = row
            && !database.is_empty()
        {
            self.session.database = Some(database);
            self.session.schema = self.session.schema.take().or(Some(schema).filter(|s| !s.is_empty()));
        }
        Ok(())
    }

    async fn table(&self, sql: &str) -> Result<Table> {
        self.api.table(sql, &self.session).await
    }

    fn literal(&self, value: &str) -> String {
        let value = value.replace('\'', "''");
        // DuckDB, behind the emulator, has no backslash escapes.
        format!("'{}'", if self.api.emulator { value } else { value.replace('\\', "\\\\") })
    }

    fn database(&self) -> Result<&str> {
        self.session.database.as_deref().context("choose a database in the connection's options, or run USE DATABASE")
    }

    /// The catalog of the connection's database.
    fn catalog(&self) -> Result<String> {
        Ok(if self.api.emulator { "INFORMATION_SCHEMA".into() } else { format!("{}.INFORMATION_SCHEMA", qi(self.database()?)) })
    }

    /// `schemas` as they are stored: a name typed in lower case means the
    /// upper-case one unless both exist. All when empty.
    async fn stored_schemas(&mut self, schemas: &[String]) -> Result<Vec<String>> {
        let all = self.list_schemas().await?;
        if schemas.is_empty() {
            return Ok(all);
        }
        let mut names: Vec<String> = schemas.iter().filter_map(|s| all.iter().find(|a| *a == s).or_else(|| all.iter().find(|a| a.eq_ignore_ascii_case(s)))).cloned().collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Keys as (kind, schema, table, constraint, column, referenced), in
    /// column order.
    async fn keys(&self, schemas: &[String]) -> Result<Vec<Key>> {
        let database = self.database()?;
        // One request per schema while they are few, else one for them all.
        let scopes: Vec<String> = match schemas.len() {
            0..=3 => schemas.iter().map(|s| format!("SCHEMA {}.{}", qi(database), qi(s))).collect(),
            _ => vec![format!("DATABASE {}", qi(database))],
        };
        let mut keys = vec![];
        for scope in scopes {
            let [primary, unique, foreign] =
                ["PRIMARY KEYS", "UNIQUE KEYS", "IMPORTED KEYS"].map(|what| format!("SHOW {what} IN {scope}"));
            let (primary, unique, foreign) = futures::join!(self.table(&primary), self.table(&unique), self.table(&foreign));
            for (kind, table) in [(ConstraintKind::Primary, primary?), (ConstraintKind::Unique, unique?)] {
                for [schema, table, name, column, order] in table.pick(["schema_name", "table_name", "constraint_name", "column_name", "key_sequence"]) {
                    keys.push(Key { kind, schema, table, name, column, order: order.parse().unwrap_or(0), references: None });
                }
            }
            let names = [
                "fk_schema_name", "fk_table_name", "fk_name", "fk_column_name", "key_sequence", "pk_database_name", "pk_schema_name", "pk_table_name", "pk_column_name",
            ];
            for [schema, table, name, column, order, other_database, other_schema, other_table, other_column] in foreign?.pick(names) {
                let references = (other_database == database).then_some(ColumnRef { schema: other_schema, table: other_table, column: other_column });
                keys.push(Key { kind: ConstraintKind::Foreign, schema, table, name, column, order: order.parse().unwrap_or(0), references });
            }
        }
        keys.sort_by(|a, b| (&a.schema, &a.table, &a.name, a.order).cmp(&(&b.schema, &b.table, &b.name, b.order)));
        Ok(keys)
    }

    /// The same from the emulator's DuckDB.
    async fn emulator_keys(&self) -> Result<Vec<Key>> {
        let sql = "SELECT schema_name::VARCHAR AS s, table_name AS t, constraint_type AS k, constraint_index AS i, \
                   array_to_string(constraint_column_names, chr(10)) AS c, referenced_table AS r, array_to_string(referenced_column_names, chr(10)) AS rc \
                   FROM duckdb_constraints() WHERE constraint_type IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')";
        let mut keys = vec![];
        for [schema, table, kind, index, columns, other, other_columns] in self.table(sql).await?.pick(["s", "t", "k", "i", "c", "r", "rc"]) {
            let kind = match kind.as_str() {
                "PRIMARY KEY" => ConstraintKind::Primary,
                "UNIQUE" => ConstraintKind::Unique,
                _ => ConstraintKind::Foreign,
            };
            let mut others = other_columns.lines();
            for (order, column) in columns.lines().enumerate() {
                let references = others.next().filter(|_| kind == ConstraintKind::Foreign);
                let references = references.map(|c| ColumnRef { schema: schema.clone(), table: other.clone(), column: c.into() });
                keys.push(Key { kind, schema: schema.clone(), name: format!("{table}_{index}"), table: table.clone(), column: column.into(), order: order as i64, references });
            }
        }
        Ok(keys)
    }

    async fn functions(&self, catalog: &str, filter: &str) -> Vec<(String, FunctionMeta)> {
        let mut out = vec![];
        for (kind, view, prefix) in [(FunctionKind::Function, "FUNCTIONS", "FUNCTION"), (FunctionKind::Procedure, "PROCEDURES", "PROCEDURE")] {
            let sql = format!(
                "SELECT {prefix}_SCHEMA AS S, {prefix}_NAME AS N, ARGUMENT_SIGNATURE AS A, DATA_TYPE AS T FROM {catalog}.{view} WHERE {prefix}_SCHEMA IN ({filter}) ORDER BY 1, 2, 3"
            );
            match self.table(&sql).await {
                Ok(rows) => out.extend(rows.pick(["s", "n", "a", "t"]).map(|[schema, name, arguments, returns]| {
                    let signature = arguments.strip_prefix('(').and_then(|a| a.strip_suffix(')')).unwrap_or(&arguments).to_string();
                    (schema, FunctionMeta { name, signature, return_type: Some(returns).filter(|t| !t.is_empty()), kind })
                })),
                // Tables are still worth showing.
                Err(e) => tracing::debug!("cannot list Snowflake {view}: {e:#}"),
            }
        }
        out
    }
}

struct Key {
    kind: ConstraintKind,
    schema: String,
    table: String,
    name: String,
    column: String,
    order: i64,
    references: Option<ColumnRef>,
}

/// Adds `keys` (sorted by constraint and position) to the table they are of.
fn add_keys<'a>(relation: &mut RelationMeta, keys: impl Iterator<Item = &'a Key>) {
    for key in keys {
        match relation.constraints.last_mut() {
            Some(c) if c.name == key.name && c.kind == key.kind => c.columns.push(key.column.clone()),
            _ => relation.constraints.push(ConstraintMeta { name: key.name.clone(), kind: key.kind, columns: vec![key.column.clone()] }),
        }
        if let Some(column) = relation.columns.iter_mut().find(|c| c.name == key.column) {
            column.is_primary_key |= key.kind == ConstraintKind::Primary;
            if key.references.is_some() {
                column.foreign_key_to = key.references.clone();
            }
        }
    }
}

/// The argument types of `(A NUMBER, "b c" NUMBER(10,2))`: GET_DDL finds a
/// function by them, without the names.
fn argument_types(signature: &str) -> String {
    let inside = signature.trim().strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(signature);
    let (mut depth, mut quoted) = (0, false);
    let arguments = inside.split(|c| {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            _ => {}
        }
        c == ',' && depth == 0 && !quoted
    });
    let types: Vec<&str> = arguments
        .filter_map(|a| {
            let a = a.trim();
            let mut quoted = false;
            let end = a.find(|c: char| {
                quoted ^= c == '"';
                c == ' ' && !quoted
            })?;
            Some(a[end..].split(" DEFAULT ").next().unwrap_or_default().trim())
        })
        .collect();
    format!("({})", types.join(", "))
}

#[async_trait]
impl Connection for SnowflakeConnection {
    async fn ping(&mut self) -> Result<()> {
        self.table("SELECT 1").await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let parsed = tokens(sql, false);
        if self.read_only {
            match &parsed {
                Ok(t) => check_read_only(t)?,
                Err(e) => bail!("this connection is read-only and the statement could not be checked: {e}"),
            }
        }
        // What cannot be split is the server's to refuse.
        let parsed = parsed.unwrap_or_default();
        if let [statement] = statements(&parsed)[..] {
            if let Some((what, name)) = use_target(statement)? {
                // The server says whether it exists. The emulator cannot.
                if !self.api.emulator {
                    self.api.run(self.session.request(sql, false), cancel).await?;
                }
                self.session.apply(what, name);
                return Ok(());
            }
            if needs_session(statement) {
                bail!("Snowflake's SQL API keeps no session between statements, so this one would have no effect on the next. Run them together in a block: EXECUTE IMMEDIATE $$ BEGIN … END $$");
            }
        }
        let result = self.api.run(self.session.request(sql, is_script(&parsed)), cancel).await?;
        let columns: Vec<Column> = result["resultSetMetaData"]["rowType"].as_array().into_iter().flatten().map(Column::new).collect();
        // A query may name its columns like the counts of a write.
        let first = statements(&parsed).last().and_then(|s| s.iter().find(|t| **t != Tok::Symbol('(')).cloned());
        let query = first.is_some_and(|t| ["SELECT", "WITH", "VALUES", "SHOW", "DESC", "DESCRIBE"].iter().any(|w| t.is(w)));
        if let Some(n) = rows_affected(&columns, &result).filter(|_| !query) {
            out.set_rows_affected(n);
            return Ok(());
        }
        if columns.is_empty() {
            return Ok(());
        }
        let specs: Vec<ColSpec> = columns.iter().map(|c| c.spec.clone()).collect();
        let mut writer = BatchWriter::new(out, &specs);
        self.api
            .rows(result, cancel, |rows| {
                for row in rows {
                    let cells = row.as_array().filter(|r| r.len() == columns.len()).context("a row does not match the result's columns")?;
                    let values = columns.iter().zip(cells).map(|(c, v)| c.value(v)).collect::<Result<Vec<_>>>()?;
                    if !writer.push_row(values) {
                        return Ok(false);
                    }
                }
                // So that a full result does not ask for one more partition.
                writer.flush();
                Ok(!writer.is_full())
            })
            .await
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let sql = if self.api.emulator {
            // The cast keeps the emulator from rewriting the statement.
            "SELECT DISTINCT schema_name::VARCHAR AS n FROM INFORMATION_SCHEMA.SCHEMATA WHERE schema_name NOT IN ('information_schema', 'pg_catalog') ORDER BY 1".into()
        } else {
            format!("SELECT SCHEMA_NAME AS N FROM {}.SCHEMATA WHERE SCHEMA_NAME <> 'INFORMATION_SCHEMA' ORDER BY 1", self.catalog()?)
        };
        Ok(self.table(&sql).await?.pick(["n"]).map(|[n]| n).collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let schemas = self.stored_schemas(schemas).await?;
        if schemas.is_empty() {
            return Ok(vec![]);
        }
        let catalog = self.catalog()?;
        let filter = schemas.iter().map(|s| self.literal(s)).collect::<Vec<_>>().join(", ");
        let emulator = self.api.emulator;
        let comment = if emulator { "NULL" } else { "COMMENT" };
        let tables = format!("SELECT TABLE_SCHEMA::VARCHAR AS S, TABLE_NAME AS N, TABLE_TYPE AS T, {comment} AS C FROM {catalog}.TABLES WHERE TABLE_SCHEMA IN ({filter}) ORDER BY 1, 2");
        let columns = format!(
            "SELECT TABLE_SCHEMA::VARCHAR AS S, TABLE_NAME AS T, COLUMN_NAME AS N, DATA_TYPE AS D, CHARACTER_MAXIMUM_LENGTH AS L, NUMERIC_PRECISION AS P, NUMERIC_SCALE AS E, \
             IS_NULLABLE AS Y, COLUMN_DEFAULT AS V, {comment} AS C FROM {catalog}.COLUMNS WHERE TABLE_SCHEMA IN ({filter}) ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
        );
        let keys = async { if emulator { self.emulator_keys().await } else { self.keys(&schemas).await } };
        let functions = async { if emulator { vec![] } else { self.functions(&catalog, &filter).await } };
        let (tables, columns, keys, functions) = futures::join!(self.table(&tables), self.table(&columns), keys, functions);
        let keys = keys.unwrap_or_else(|e| {
            tracing::debug!("cannot list Snowflake keys: {e:#}");
            vec![]
        });

        let some = |s: String| Some(s).filter(|s| !s.is_empty());
        let mut found: BTreeMap<(String, String), RelationMeta> = BTreeMap::new();
        for [schema, name, kind, comment] in tables?.pick(["s", "n", "t", "c"]) {
            if emulator && name.starts_with("_metadata_") {
                continue;
            }
            let kind = if kind.contains("VIEW") { RelationKind::View } else { RelationKind::Table };
            found.insert((schema, name.clone()), RelationMeta { name, kind, description: some(comment), columns: vec![], constraints: vec![], stats: None });
        }
        for [schema, table, name, data_type, length, precision, scale, nullable, default, comment] in columns?.pick(["s", "t", "n", "d", "l", "p", "e", "y", "v", "c"]) {
            let Some(relation) = found.get_mut(&(schema, table)) else { continue };
            let data_type = match data_type.as_str() {
                "NUMBER" => format!("NUMBER({precision},{scale})"),
                "TEXT" => varchar(length.parse().ok()),
                _ => data_type,
            };
            relation.columns.push(ColumnMeta {
                name,
                data_type,
                nullable: nullable != "NO",
                is_primary_key: false,
                default_value: some(default),
                description: some(comment),
                foreign_key_to: None,
                fields: vec![],
            });
        }
        for ((schema, name), relation) in &mut found {
            add_keys(relation, keys.iter().filter(|k| k.schema == *schema && k.table == *name));
        }
        let mut out: BTreeMap<String, SchemaMeta> = schemas.into_iter().map(|name| (name.clone(), SchemaMeta { name, relations: vec![], functions: vec![] })).collect();
        for ((schema, _), relation) in found {
            if let Some(s) = out.get_mut(&schema) {
                s.relations.push(relation);
            }
        }
        for (schema, function) in functions {
            if let Some(s) = out.get_mut(&schema) {
                s.functions.push(function);
            }
        }
        Ok(out.into_values().collect())
    }

    /// Standard tables have none.
    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(vec![])
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        if self.api.emulator {
            return match kind {
                DefinitionKind::Table => {
                    let metas = self.introspect(&[schema.to_string()]).await?;
                    let relation = metas.iter().flat_map(|s| &s.relations).find(|r| r.name == name).with_context(|| format!("table {schema}.{name} was not found"))?;
                    Ok(crate::ddl::create_table(Dialect::Snowflake, schema, relation))
                }
                DefinitionKind::View => {
                    let sql = format!(
                        "SELECT view_definition::VARCHAR AS v FROM INFORMATION_SCHEMA.VIEWS WHERE table_schema = {} AND table_name = {}",
                        self.literal(schema),
                        self.literal(name)
                    );
                    self.table(&sql).await?.pick(["v"]).next().map(|[v]| v).with_context(|| format!("view {schema}.{name} was not found"))
                }
                _ => bail!("the emulator does not keep the definition of functions"),
            };
        }
        let object = format!("{}.{}.{}", qi(self.database()?), qi(schema), qi(name));
        let (kind, objects) = match kind {
            DefinitionKind::Table => ("TABLE", vec![object]),
            DefinitionKind::View => ("VIEW", vec![object]),
            DefinitionKind::Function | DefinitionKind::Procedure => {
                let what = if kind == DefinitionKind::Function { "FUNCTION" } else { "PROCEDURE" };
                let sql = format!(
                    "SELECT ARGUMENT_SIGNATURE AS A FROM {}.{what}S WHERE {what}_SCHEMA = {} AND {what}_NAME = {} ORDER BY 1",
                    self.catalog()?,
                    self.literal(schema),
                    self.literal(name)
                );
                let overloads: Vec<String> = self.table(&sql).await?.pick(["a"]).map(|[a]| format!("{object}{}", argument_types(&a))).collect();
                if overloads.is_empty() {
                    bail!("{} {schema}.{name} was not found", what.to_lowercase());
                }
                (what, overloads)
            }
        };
        let mut ddl = vec![];
        for object in objects {
            let sql = format!("SELECT GET_DDL('{kind}', {}, TRUE) AS D", self.literal(&object));
            ddl.extend(self.table(&sql).await?.pick(["d"]).map(|[d]| d));
        }
        Ok(ddl.join("\n\n"))
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let parsed = tokens(sql, false)?;
        // Anything after the statement would run.
        let [statement] = statements(&parsed)[..] else { bail!("explain one statement at a time") };
        let known = ["SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "CREATE", "VALUES"];
        if statement.contains(&Tok::Pipe) || !statement.iter().find(|t| **t != Tok::Symbol('(')).is_some_and(|t| known.iter().any(|w| t.is(w))) {
            bail!("Snowflake has no plan for this statement");
        }
        let using = if self.api.emulator { "" } else { "USING TEXT " };
        let plan = self.table(&format!("EXPLAIN {using}{sql}")).await?;
        let lines: Vec<String> = plan.rows.into_iter().map(|row| row.into_iter().flatten().collect::<Vec<_>>().join("\t")).collect();
        Ok(Plan { format: PlanFormat::Text, text: lines.join("\n") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::testing::{DES3, FINGERPRINT, Reply, Request, pem, reply, serve};
    use omni_core::OptionValue;
    use omni_core::result::CellValue;

    fn read_only(sql: &str) -> Result<()> {
        check_read_only(&tokens(sql, false)?)
    }

    #[test]
    fn read_only_accepts_queries_and_refuses_what_may_write() {
        for sql in [
            "select 1;", "-- insert\n/* x */ // y\n(select 'a;b' from \"delete\")", "with x as (select $$ drop; $$) select * from x", "show tables",
            "desc procedure p(int)", "explain delete from t", "use schema a.b", "use warehouse w", "select 'it\\'s; delete'", "select system$typeof(1)",
            "select x.$1:a.b::int from @stage x",
        ] {
            assert!(read_only(sql).is_ok(), "{sql}: {:?}", read_only(sql));
        }
        for sql in [
            "", "insert into t values (1)", "select 1; delete from t", "select 1 ->> insert into t select * from $1", "show tables ->> drop table t",
            "with p as procedure () returns int language sql as $$ begin delete from t; end $$ call p()", "call p()", "begin", "execute immediate 'x'",
            "select system$cancel_all_queries(1)", "select \"SYSTEM$ABORT_SESSION\"(1)", "select identifier('system$abort_session')(1)", "select s.nextval",
            "select * from t for update", "use role accountadmin", "use secondary roles all", "/* unclosed", "select 'a", "select '\\'; delete from t; --'; drop table t",
            "select * from table(to_query('select 1'))", "select * from t, table(getnextval(s))", "select $1 from @s/a//b ->> delete from t", "copy into t from @s", "put file://x @s", "get @s file://x", "set x = 1", "\u{feff}drop table t", "select a$$b from t; $$ delete",
        ] {
            assert!(read_only(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn use_statements_name_what_is_stored() {
        let target = |sql: &str| use_target(statements(&tokens(sql, false).unwrap())[0]);
        assert_eq!(target("use sales").unwrap(), Some((Scope::Database, vec!["SALES".into()])));
        assert_eq!(target("use a.\"b c\"").unwrap(), Some((Scope::Schema, vec!["A".into(), "b c".into()])));
        assert_eq!(target("USE WAREHOUSE \"w\"\"x\"").unwrap(), Some((Scope::Warehouse, vec!["w\"x".into()])));
        assert_eq!(target("select 1").unwrap(), None);
        for bad in ["use", "use secondary roles all", "use role a.b", "use schema a.b.c", "use schema a."] {
            assert!(target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tells_scripts_from_statements_with_a_body() {
        let script = |sql: &str| is_script(&tokens(sql, false).unwrap());
        assert!(script("select 1; select 2"));
        assert!(script("begin; delete from t; commit"));
        assert!(script("create table a (x int); insert into a values (1)"));
        assert!(!script("select 1;"));
        assert!(!script("begin delete from t; end;"));
        assert!(!script("create procedure p() returns int language sql as begin select 1; return 2; end"));
    }

    #[test]
    fn finds_the_account_in_its_address() {
        let parts = |e: &str| address(e).map(|(u, a)| (u.to_string(), a)).unwrap();
        assert_eq!(parts("MyOrg-my_account"), ("https://myorg-my-account.snowflakecomputing.com/".into(), "MYORG-MY_ACCOUNT".into()));
        assert_eq!(parts("xy12345.us-east-1.aws"), ("https://xy12345.us-east-1.aws.snowflakecomputing.com/".into(), "XY12345".into()));
        assert_eq!(parts("xy12345-abc.global").1, "XY12345");
        assert_eq!(parts("https://org-acc.privatelink.snowflakecomputing.com/console?x=1"), ("https://org-acc.privatelink.snowflakecomputing.com/".into(), "ORG-ACC".into()));
        assert_eq!(parts("http://127.0.0.1:8086").0, "http://127.0.0.1:8086/");
        for bad in ["", "evil.example/x", "https://ana:secret@x.snowflakecomputing.com", "ftp://x"] {
            let e = address(bad).unwrap_err().to_string();
            assert!(!e.contains("secret"), "{e}");
        }
    }

    #[test]
    fn decodes_the_wire_forms() {
        let show = |kind: &str, cell: Value| {
            let c = Column::new(&json!({ "name": "C", "type": kind, "scale": 9 }));
            c.value(&cell).map(|v| match v { Val::Text(t) => t, other => format!("{other:?}") })
        };
        assert_eq!(show("date", json!("18262")).unwrap(), "2020-01-01");
        assert_eq!(show("date", json!("-1")).unwrap(), "1969-12-31");
        assert_eq!(show("time", json!("36000.500000000")).unwrap(), "10:00:00.5");
        assert_eq!(show("timestamp_ntz", json!("1611871901.123456789")).unwrap(), "2021-01-28 22:11:41.123456789");
        assert_eq!(show("timestamp_ntz", json!("-1.500000000")).unwrap(), "1969-12-31 23:59:58.5");
        assert_eq!(show("TIMESTAMP_LTZ", json!("0.000000000")).unwrap(), "1970-01-01 00:00:00 +00:00");
        assert_eq!(show("timestamp_tz", json!("1616173619.000000000 1230")).unwrap(), "2021-03-19 13:36:59 -03:30");
        assert_eq!(show("binary", json!("00FF")).unwrap(), "Bytes([0, 255])");
        assert_eq!(show("boolean", json!("true")).unwrap(), "Bool(true)");
        assert_eq!(show("variant", json!("{\"a\":1}")).unwrap(), "{\"a\":1}");
        assert_eq!(show("fixed", Value::Null).unwrap(), "Null");
        // The emulator's.
        assert_eq!(show("timestamp_ntz", json!("2024-01-01T10:00:00Z")).unwrap(), "2024-01-01 10:00:00");
        assert_eq!(show("time", json!("0001-01-01T10:00:00Z")).unwrap(), "10:00:00");
        assert_eq!(show("date", json!("2024-01-01T00:00:00Z")).unwrap(), "2024-01-01");
        for (kind, bad) in [("date", "x"), ("timestamp_ntz", "1.x"), ("timestamp_tz", "1.0"), ("boolean", "maybe"), ("real", "x")] {
            assert!(show(kind, json!(bad)).is_err(), "{kind}");
        }
    }

    #[test]
    fn function_arguments_lose_their_names() {
        assert_eq!(argument_types("(A NUMBER, \"b, c\" NUMBER(10,2) DEFAULT 1, C VARCHAR)"), "(NUMBER, NUMBER(10,2), VARCHAR)");
        assert_eq!(argument_types("()"), "()");
    }

    /// zlib's level 9 of the lines `[i,i*i]` for i below 300: long enough for
    /// codes of its own.
    const GZIP: &str = "\
        H4sIAAAAAAACCjVWyXVDQQi7pxYdhh1q8XP/beSx+JaM+SwCCT4P7/v3IdD378PQ799HUN+/j4L8+/cxsH3/Pg7p/wLavyW8DQvZX9EDvXFCIJ4XBmlbkIC8vyAFVXsgA49HcrDNS4Bz\
        bBLC81VBfPJ50PHMBNV5YWi2DQuM+ytWWLQfNvh4ZofvSyDWJhH7VSHHjzzUeBZCTSxh0JvwIqA3GYmCaJIUA23e4iCeUiRAMtVJdr3zbYFsMNAH8gmhBPJBShkUA50KKAdLbWQGXDXw\
        mxjqYBr4NcD8xi7B8ubbAutrf/bANjGMwL5vDI6xMwHnfGsKrm2nQTaGOYQmrkXjPnYJkcnPCqKTsz/I1uEEianNGZJTrwukBgNX6Btc3KCLlTtUBj8PqA6mnlAfnL2gMdjHg247gmBv\
        OhQMo2laCEymj6EwndaGwbbb4bDYt4DV2iX87bcF5/GXD77DlAS3iZsMj8klBZ6TXyriTc5piK0jHSFTWwbCpt5MRAwGWYgaXOohlwpFSB78ipG6dBGkD86lyBzsy1Dbj3IUT48qUDp9\
        q0T59LIKlW/ZNnRbwj3qob33HmAda3o9wj4+6GmP83imZyDaePQcRCz7HiBSXfsEkfv6KRDlsrxpzj+iN9Nlud5kZ1u6N985lvFNea4lPRlIjvfkINGlPg2Flv2UIKkVACqQkq+WvCbX\
        xmUCqeu+t8jkdJlYQEbTe2IFmcxEEBvo5oTYQZb3HiD/2SfI5fwUuvTxL03gnUoSAsXl00IRunm2VMTl32IRtXW1XOTV24KRuji0ZOTh06JR72SyWgQWzxaOWsZRS0cd/srgR9sXFfC7\
        fqmCX2wfW0J+/R0Rke17ywjdPLSQdOD5u8B889NicmpCLSd889aCIrT2LSmys0ktKhLr36wlaeOag1U2Hwuw7syTJVhr87cC2/KDvEXs6nUC23KJnMHOi48L2Jd35Ar2XDzdwPHbJw4O\
        W/w9wLF8Jk9w8vbLC5zLfYrXe2fjBoFrdYKCwWU7DyHgWk2h0JbOnZ9oGb25Coe8uvdoUT37hJCfn4Lw6hrla7nduEkQXg2kZIjQ5pkCEb2tqBDJrSsNctpK6RC1xSEDoqvDlAkxWdyy\
        ILaaTdVCfvwtgvjqOxVDPLcvJS3x269SSPj2sQyS19/yFv/tewUkd8dQJaR456Sq18LbHT5LfNf4I+jTe2foy7HnJ1DaPcdP0dSfBf56lWxcfg5llX0PKO/+5JdQYV8/BZXdtUyvb4Y7\
        H/p+2L3MxFCtwYdJoLY7nEmhFoMnk/WS2rjkUHfb94DG3gZMCQ3j9dOrbO8I7qMl72zpuyXzLheGFu8ZwgKtu036gHm0Bwsb7OaK2WH07j1gdPcOJ4zq/BSM7zKS1xfRxhWCyd1QwjDJ\
        zVMEpnttscwy3brEYHb1isPMFwcJmO8Fx5Iw98VNChZ767G+PsA2rhIs3+KvDEvbvqjA6m2/VGFl20c1+Lv+qsOfbd810KO69gkn2znRXudv58de33sb1wguv3eGy9mbzNIfP6ZwPf9m\
        cLu45nC7fCzgfnlaotu+fgoeV5e/Pi83rhM8DwdnNI3G3gVeh5srvA5PN8Q7nN0R7/D3QND1xRNB1y8vBF8f4/U1u3GDEHJ9D+7jZOchBKE3J6EIu/kJ67Nl44Yj/OYtAuE3h9EHzc1n\
        FCJubvP18bxxkxB5c56MqJv/FOQ7XqQi3/ElDXl3M6cj6fiVgeTjXSaSj49ZSDme9jH142+fU3q87oPKju99UtnpQB9VfvpQhozrbzkyTk8qkHk6U4nM058qZI0u/QNzfgljEA0AAA==";
    /// The same of `olá`, stored and with the fixed codes.
    const STORED: &str = "H4sIAAAAAAAECgEEAPv/b2zDof4dykIEAAAA";
    const FIXED: &str = "H4sIAAAAAAAACsvPObwQAP4dykIEAAAA";

    #[test]
    fn opens_gzip() {
        use base64::Engine as _;
        let decode = |s: &str| base64::prelude::BASE64_STANDARD.decode(s).unwrap();
        let data = decode(GZIP);
        let lines: String = (0..300).map(|i| format!("[{i},{}]\n", i * i)).collect();
        assert_eq!(String::from_utf8(gunzip(&data).unwrap()).unwrap(), lines);
        assert_eq!(gunzip(&[decode(STORED), decode(FIXED)].concat()).unwrap(), "oláolá".as_bytes());
        for cut in 0..data.len() {
            assert!(cut == 0 || gunzip(&data[..cut]).is_err(), "{cut}");
            // Damage is an error or does not matter; never a panic or other text.
            let mut damaged = data.clone();
            damaged[cut] ^= 0x10;
            assert!(gunzip(&damaged).map_or(true, |text| text == lines.as_bytes()), "{cut}");
        }
    }

    /// A connection to `url` that behaves as with the real service.
    fn connected(url: &str, auth: Auth) -> SnowflakeConnection {
        let mut config = ConnectionConfig::new(Dialect::Snowflake);
        config.endpoint = url.into();
        config.options.insert("database".into(), OptionValue::Text("sales".into()));
        config.options.insert("warehouse".into(), OptionValue::Text("\"wh\"".into()));
        let mut api = Api::new(&ConnectParams { config: config.clone(), password: None }).unwrap();
        api.emulator = false;
        api.auth = auth;
        SnowflakeConnection { api: Arc::new(api), session: Session::new(&config), read_only: false }
    }

    fn result(columns: Value, data: Value, partitions: usize) -> Value {
        json!({
            "code": "090001", "statementHandle": "h1", "data": data,
            "resultSetMetaData": { "rowType": columns, "partitionInfo": vec![json!({ "rowCount": 1 }); partitions] },
        })
    }

    async fn run(c: &mut SnowflakeConnection, sql: &str) -> Result<ResultSet> {
        let rs = ResultSet::new(sql);
        c.execute(sql, &rs, &CancellationToken::new()).await.map(|()| rs)
    }

    #[tokio::test]
    async fn signs_in_polls_and_reads_every_partition() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let polls = AtomicUsize::new(0);
        let (url, seen) = serve(move |r: &Request| match r.line.as_str() {
            l if l.starts_with("POST /api/v2/statements?") => reply(202, json!({ "code": "333334", "statementHandle": "h1" })),
            "GET /api/v2/statements/h1" if polls.fetch_add(1, Ordering::SeqCst) == 0 => reply(202, json!({ "code": "333334", "statementHandle": "h1" })),
            "GET /api/v2/statements/h1" => reply(
                200,
                result(
                    json!([{ "name": "N", "type": "fixed", "precision": 38, "scale": 2 }, { "name": "T", "type": "text", "length": 16777216 }]),
                    json!([["12345678901234567890.12", null]]),
                    2,
                ),
            ),
            // {"data":[["0.10","três"]]}
            "GET /api/v2/statements/h1?partition=1" => {
                use base64::Engine as _;
                Reply { gzip: true, body: base64::prelude::BASE64_STANDARD.decode("H4sIAAAAAAAACqtWSkksSVSyio5WMtAzNFDSUSopOryqWCk2thYA366ykxsAAAA=").unwrap(), ..reply(200, json!({})) }
            }
            other => reply(500, json!({ "message": other })),
        })
        .await;
        let key = RsaKey::from_pem(&pem("ENCRYPTED PRIVATE KEY", DES3), Some("frase")).unwrap();
        let mut c = connected(&url, Auth::Key { key: Box::new(key), account: "ORG-ACC".into(), user: "ANA".into() });
        let rs = run(&mut c, "select n, t from x").await.unwrap();
        assert_eq!(rs.row_count(), 2);
        assert_eq!(rs.columns()[0].data_type, "NUMBER(38,2)");
        assert_eq!(rs.cell_text(0, 0).as_deref(), Some("12345678901234567890.12"));
        assert!(rs.is_null(0, 1));
        assert_eq!(rs.cell_text(1, 1).as_deref(), Some("três"));

        let post = seen.lock().unwrap()[0].clone();
        assert!(post.line.contains("async=true") && post.line.contains("requestId="), "{}", post.line);
        assert_eq!(post.json(), json!({ "statement": "select n, t from x", "database": "SALES", "warehouse": "wh" }));
        assert_eq!(post.header("x-snowflake-authorization-token-type"), Some("KEYPAIR_JWT"));
        let claims = post.header("authorization").unwrap().strip_prefix("Bearer ").unwrap().split('.').nth(1).unwrap();
        let claims: Value = {
            use base64::Engine as _;
            serde_json::from_slice(&base64::prelude::BASE64_URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap()
        };
        assert_eq!(claims["iss"], format!("ORG-ACC.ANA.{FINGERPRINT}"));
        assert_eq!(claims["sub"], "ORG-ACC.ANA");
    }

    #[tokio::test]
    async fn a_full_result_asks_for_no_more_partitions() {
        let (url, seen) = serve(|_| reply(200, result(json!([{ "name": "T", "type": "text" }]), json!([["a"], ["b"], ["c"]]), 9))).await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        let rs = ResultSet::with_budget("select", usize::MAX, 2);
        c.execute("select t from x", &rs, &CancellationToken::new()).await.unwrap();
        assert_eq!((rs.row_count(), rs.state()), (2, omni_core::ResultState::Truncated));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cancel_stops_the_statement_on_the_server() {
        // Before the answer that names the statement, and while it runs.
        for (held, wait) in [(400, 100), (0, 400)] {
            let (url, seen) = serve(move |r: &Request| match r.line.as_str() {
                "POST /api/v2/statements/h9/cancel" => reply(200, json!({ "code": "000604" })),
                l if l.starts_with("POST") && r.json()["statement"] == "select 1" => reply(200, result(json!([{ "name": "A", "type": "fixed", "precision": 1 }]), json!([["1"]]), 1)),
                l => Reply { after: Duration::from_millis(if l.starts_with("POST") { held } else { 0 }), ..reply(202, json!({ "code": "333334", "statementHandle": "h9" })) },
            })
            .await;
            let mut c = connected(&url, Auth::Token("t0k".into()));
            let cancel = CancellationToken::new();
            let trigger = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                trigger.cancel();
            });
            let started = Instant::now();
            assert!(c.execute("select slow", &ResultSet::new(""), &cancel).await.is_err());
            assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
            let canceled = seen.lock().unwrap().iter().filter(|r| r.line.ends_with("/cancel")).count();
            assert_eq!(canceled, 1);
            assert_eq!(run(&mut c, "select 1").await.unwrap().cell_value(0, 0), CellValue::Int(1));
        }
    }

    #[tokio::test]
    async fn errors_keep_the_servers_message() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let busy = AtomicUsize::new(0);
        let (url, seen) = serve(move |r: &Request| match r.json()["statement"].as_str().unwrap_or_default() {
            "select a" => reply(422, json!({ "code": "000904", "message": "SQL compilation error: invalid identifier 'A'", "sqlState": "42000" })),
            // The emulator's way.
            "select b" => reply(200, json!({ "code": "001007", "message": "Catalog Error: B" })),
            "select c" => reply(401, json!({ "code": "390144", "message": "JWT token is invalid." })),
            "select w" => reply(422, json!({ "code": "390201", "message": "The requested warehouse does not exist" })),
            _ if busy.fetch_add(1, Ordering::SeqCst) < 2 => reply(429, json!({ "code": "390505" })),
            _ => reply(200, result(json!([{ "name": "number of rows inserted", "type": "fixed" }, { "name": "number of multi-joined rows updated", "type": "fixed" }, { "name": "number of rows updated", "type": "fixed" }]), json!([["3", "9", "4"]]), 1)),
        })
        .await;
        let mut c = connected(&url, Auth::Token("t0k-secret".into()));
        assert_eq!(run(&mut c, "select a").await.unwrap_err().to_string(), "SQL compilation error: invalid identifier 'A'");
        assert_eq!(run(&mut c, "select b").await.unwrap_err().to_string(), "Catalog Error: B");
        let refused = format!("{:#}", run(&mut c, "select c").await.unwrap_err());
        assert!(refused.contains("authentication failed: JWT token is invalid.") && !refused.contains("secret"), "{refused}");
        assert!(!run(&mut c, "select w").await.unwrap_err().to_string().contains("authentication"));

        // Too many requests: the same statement again, marked as such.
        let rs = run(&mut c, "merge into t").await.unwrap();
        assert_eq!((rs.rows_affected(), rs.has_columns()), (Some(7), false));
        let lines: Vec<String> = seen.lock().unwrap()[4..].iter().map(|r| r.line.clone()).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], format!("{}&retry=true", lines[0]), "the same request id");
        assert_eq!(lines[2], lines[1]);
    }

    #[tokio::test]
    async fn use_is_remembered_between_requests() {
        let (url, seen) = serve(|r: &Request| match r.json()["statement"].as_str() {
            Some("use database nope") => reply(422, json!({ "code": "002043", "message": "Object does not exist" })),
            _ => reply(200, result(json!([{ "name": "status", "type": "text" }]), json!([["ok"]]), 1)),
        })
        .await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        run(&mut c, "use schema other.\"S x\"").await.unwrap();
        run(&mut c, "use role loader").await.unwrap();
        assert!(run(&mut c, "use database nope").await.is_err());
        run(&mut c, "select 1").await.unwrap();
        let last = seen.lock().unwrap().last().unwrap().json();
        assert_eq!(last, json!({ "statement": "select 1", "database": "OTHER", "schema": "S x", "warehouse": "wh", "role": "LOADER" }));

        let sent = seen.lock().unwrap().len();
        for lost in ["begin", "rollback", "alter session set timezone = 'UTC'", "set x = 1"] {
            assert!(run(&mut c, lost).await.unwrap_err().to_string().contains("no session"), "{lost}");
        }
        c.read_only = true;
        assert!(run(&mut c, "delete from t").await.unwrap_err().to_string().contains("read-only"));
        assert!(c.explain("select 1; delete from t").await.is_err());
        assert_eq!(seen.lock().unwrap().len(), sent, "refused before reaching the server");
    }

    #[tokio::test]
    async fn a_script_shows_its_last_result() {
        let (url, seen) = serve(|r: &Request| match r.line.as_str() {
            "GET /api/v2/statements/h3" => reply(200, result(json!([{ "name": "A", "type": "fixed", "precision": 5 }]), json!([["7"]]), 1)),
            _ => reply(200, json!({ "code": "090001", "statementHandle": "h1", "statementHandles": ["h2", "h3"], "resultSetMetaData": { "rowType": [{ "name": "multiple statement execution", "type": "text" }] }, "data": [["ok"]] })),
        })
        .await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        assert_eq!(run(&mut c, "select 1; select 7").await.unwrap().cell_value(0, 0), CellValue::Int(7));
        assert_eq!(seen.lock().unwrap()[0].json()["parameters"]["MULTI_STATEMENT_COUNT"], "0");
    }

    #[tokio::test]
    async fn catalog_rows_become_metadata() {
        fn table(names: &[&str], rows: Value) -> Reply {
            reply(200, result(names.iter().map(|n| json!({ "name": n, "type": "text" })).collect(), rows, 1))
        }
        let (url, seen) = serve(|r: &Request| {
            let sql = r.json()["statement"].as_str().unwrap_or_default().to_string();
            if sql.contains(".SCHEMATA") {
                table(&["N"], json!([["PUBLIC"], ["it's"]]))
            } else if sql.contains(".TABLES") {
                table(&["S", "N", "T", "C"], json!([["PUBLIC", "ORDERS", "BASE TABLE", "pedidos"], ["PUBLIC", "V", "VIEW", null]]))
            } else if sql.contains(".COLUMNS") {
                table(
                    &["S", "T", "N", "D", "L", "P", "E", "Y", "V", "C"],
                    json!([
                        ["PUBLIC", "ORDERS", "ID", "NUMBER", null, "38", "0", "NO", null, null],
                        ["PUBLIC", "ORDERS", "CUSTOMER", "TEXT", "20", null, null, "YES", "'x'", "quem"],
                        ["PUBLIC", "V", "ID", "TEXT", "16777216", null, null, "YES", null, null]
                    ]),
                )
            } else if sql.starts_with("SHOW PRIMARY KEYS") {
                table(&["created_on", "schema_name", "table_name", "column_name", "key_sequence", "constraint_name"], json!([["", "PUBLIC", "ORDERS", "CUSTOMER", "2", "PK"], ["", "PUBLIC", "ORDERS", "ID", "1", "PK"]]))
            } else if sql.starts_with("SHOW IMPORTED KEYS") {
                table(
                    &["pk_database_name", "pk_schema_name", "pk_table_name", "pk_column_name", "fk_schema_name", "fk_table_name", "fk_column_name", "key_sequence", "fk_name"],
                    json!([["SALES", "PUBLIC", "CUSTOMERS", "ID", "PUBLIC", "ORDERS", "CUSTOMER", "1", "FK"]]),
                )
            } else if sql.starts_with("SHOW UNIQUE KEYS") {
                table(&["schema_name"], json!([]))
            } else if sql.contains(".FUNCTIONS") {
                table(&["S", "N", "A", "T"], json!([["PUBLIC", "F", "(A NUMBER)", "FLOAT"]]))
            } else {
                reply(422, json!({ "code": "002003", "message": "no" }))
            }
        })
        .await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        let meta = c.introspect(&["public".into()]).await.unwrap();
        assert_eq!((meta.len(), meta[0].name.as_str(), meta[0].relations.len()), (1, "PUBLIC", 2));
        assert_eq!(meta[0].relations[1].kind, RelationKind::View);
        assert_eq!(meta[0].functions[0].signature, "A NUMBER");
        let orders = &meta[0].relations[0];
        assert_eq!(orders.primary_key(), ["ID", "CUSTOMER"], "in key order");
        assert_eq!(orders.columns[1].foreign_key_to, Some(ColumnRef { schema: "PUBLIC".into(), table: "CUSTOMERS".into(), column: "ID".into() }));
        assert_eq!(orders.description.as_deref(), Some("pedidos"));
        assert_eq!(orders.columns.iter().map(|c| (c.data_type.as_str(), c.nullable)).collect::<Vec<_>>(), [("NUMBER(38,0)", false), ("VARCHAR(20)", true)]);
        assert!(seen.lock().unwrap().iter().all(|r| !r.json()["statement"].as_str().unwrap().contains("it's")), "only the schemas asked for");
    }
}
