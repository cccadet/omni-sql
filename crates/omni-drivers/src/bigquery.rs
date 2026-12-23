//! BigQuery through its REST API (v2, JSON over HTTPS), signed in with a
//! service account key, gcloud's own sign-in, or an access token.
//!
//! Each request is independent: several statements in one text run as one
//! script and only the last result comes back.
//!
//! A plain `http://` address is taken as the emulator: no credentials are
//! sent to it, it answers one request at a time and only stops a statement
//! when the request is dropped. It carries out dry runs and rolls them back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use futures::{StreamExt, TryStreamExt};
use omni_core::{
    CancellationToken, ColumnMeta, ColumnRef, ConnectParams, Connection, ConnectionConfig, ConstraintKind, ConstraintMeta, DefinitionKind, Dialect,
    Driver, FunctionKind, FunctionMeta, IndexMeta, OptionValue, Plan, PlanFormat, RelationKind, RelationMeta, ResultSet, SchemaMeta,
};
use reqwest::{Client, Method, Url, header};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::http::{Backoff, CANCEL_TIMEOUT, client, or_cancel, transport_error};
use crate::jwt::RsaKey;
use crate::snowflake::{Tok, statements, tokens};

const GOOGLE_API: &str = "https://bigquery.googleapis.com";
const GOOGLE_TOKENS: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/bigquery";
/// For signing in; statements have no limit.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the server holds a request while the query runs. Short: the job
/// to cancel is only known from the first answer.
const HOLD: Duration = Duration::from_secs(1);
/// Rows asked for at a time; the server also cuts pages by size.
const PAGE_ROWS: usize = 10_000;
/// Tries of a request the server was too busy for.
const ATTEMPTS: usize = 6;
/// How long to ask for the state of a query that is running.
const PATIENCE: Duration = Duration::from_secs(300);
/// Datasets or tables asked about at the same time.
const PARALLEL: usize = 6;

fn qi(name: &str) -> String {
    Dialect::BigQuery.quote_ident(name)
}

fn literal(value: &str) -> String {
    let mut out = String::from("'");
    for c in value.chars() {
        match c {
            '\\' | '\'' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

// ───────────────────────── signing in

enum Auth {
    None,
    Token(String),
    /// A service account: a signed claim is exchanged for a token.
    Account { email: String, key: Box<RsaKey>, key_id: Option<String>, tokens: Url },
    /// A person's sign-in kept by gcloud.
    Person { client_id: String, client_secret: String, refresh_token: String, tokens: Url },
}

impl Auth {
    /// Reads a service account key or gcloud's credentials file. Also returns
    /// the project a person's requests count against.
    fn from_file(path: &Path) -> Result<(Self, Option<String>)> {
        let content = std::fs::read_to_string(path).with_context(|| format!("cannot read the credentials file {}", path.display()))?;
        // Without the parser's message, which may quote the file.
        let file: Value = serde_json::from_str(&content).map_err(|_| anyhow!("{} is not a JSON credentials file", path.display()))?;
        let field = |key: &str| match text(&file, key) {
            "" => Err(anyhow!("the credentials file {} has no {key}", path.display())),
            value => Ok(value.to_string()),
        };
        match text(&file, "type") {
            "service_account" => {
                let tokens = Url::parse(file["token_uri"].as_str().unwrap_or(GOOGLE_TOKENS)).ok();
                let safe = |u: &Url| u.scheme() == "https" || u.host_str() == Some("127.0.0.1");
                let auth = Auth::Account {
                    email: field("client_email")?,
                    key: Box::new(RsaKey::from_pem(&field("private_key")?, None)?),
                    key_id: field("private_key_id").ok(),
                    tokens: tokens.filter(safe).context("the credentials file has an invalid token_uri")?,
                };
                Ok((auth, None))
            }
            "authorized_user" => {
                let auth = Auth::Person {
                    client_id: field("client_id")?,
                    client_secret: field("client_secret")?,
                    refresh_token: field("refresh_token")?,
                    tokens: Url::parse(GOOGLE_TOKENS)?,
                };
                Ok((auth, field("quota_project_id").ok()))
            }
            other => bail!("credentials of type \"{other}\" are not supported: use a service account key or gcloud auth application-default login"),
        }
    }
}

/// Where Google's own tools look for the sign-in of this computer.
fn default_credentials() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(file) = set("GOOGLE_APPLICATION_CREDENTIALS") {
        return Some(file);
    }
    let folder = set("CLOUDSDK_CONFIG").or_else(|| if cfg!(windows) { Some(set("APPDATA")?.join("gcloud")) } else { Some(set("HOME")?.join(".config/gcloud")) })?;
    Some(folder.join("application_default_credentials.json")).filter(|f| f.is_file())
}

// ───────────────────────── the API

/// `10 GB`, `500 MiB` or a plain number, as the API takes it: bytes.
fn parse_bytes(value: &str) -> Option<u64> {
    let value = value.trim();
    let digits = value.find(|c: char| !c.is_ascii_digit()).unwrap_or(value.len());
    let unit: u64 = match value[digits..].trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "KB" => 1000,
        "MB" => 1000_u64.pow(2),
        "GB" => 1000_u64.pow(3),
        "TB" => 1000_u64.pow(4),
        "KIB" => 1 << 10,
        "MIB" => 1 << 20,
        "GIB" => 1 << 30,
        "TIB" => 1 << 40,
        _ => return None,
    };
    value[..digits].parse::<u64>().ok()?.checked_mul(unit).filter(|n| *n > 0)
}

fn show_bytes(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < units.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{n} bytes") } else { format!("{value:.1} {} ({n} bytes)", units[unit]) }
}

struct Api {
    http: Client,
    base: Url,
    emulator: bool,
    project: String,
    auth: Auth,
    quota_project: Option<String>,
    token: Mutex<Option<(String, Instant)>>,
    location: Option<String>,
    dataset: Option<String>,
    max_bytes: Option<u64>,
}

/// A running or finished query: its location has to be repeated in every
/// request about it.
struct Job {
    id: String,
    location: Option<String>,
}

impl Job {
    fn of(response: &Value) -> Option<Self> {
        let job = &response["jobReference"];
        Some(Self { id: job["jobId"].as_str()?.to_string(), location: job["location"].as_str().map(str::to_string) })
    }

    fn query<'a>(&'a self, more: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        self.location.iter().map(|l| ("location", l.as_str())).chain(more.iter().copied()).collect()
    }
}

/// The server's message, and whether trying again may help.
fn server_error(status: reqwest::StatusCode, body: &str) -> (anyhow::Error, bool) {
    let parsed: Value = serde_json::from_str(body).unwrap_or_default();
    let error = &parsed["error"];
    let message = match text(error, "message") {
        "" => format!("the server answered {status}"),
        m => m.to_string(),
    };
    let busy = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
        || error["errors"].as_array().into_iter().flatten().any(|e| matches!(text(e, "reason"), "rateLimitExceeded" | "backendError"));
    let e = if status == 401 { anyhow!("authentication failed: {message}") } else { anyhow!(message) };
    (e, busy)
}

impl Api {
    fn new(params: &ConnectParams) -> Result<Self> {
        let config = &params.config;
        let project = config.endpoint.trim().to_string();
        if project.is_empty() || project.contains(['/', '?', '#', '`']) || project.contains(char::is_whitespace) {
            bail!("invalid project: use the project id, such as my-project-123");
        }
        let option = |key: &str| config.option_str(key).map(str::trim).filter(|s| !s.is_empty());
        let base = Self::address(option("apiEndpoint"))?;
        let emulator = base.scheme() == "http";
        let password = params.password.as_deref().map(str::trim).filter(|p| !p.is_empty());
        let (auth, quota_project) = if emulator {
            (Auth::None, None)
        } else if let Some(path) = option("keyFile") {
            Auth::from_file(Path::new(path))?
        } else if let Some(token) = password {
            (Auth::Token(token.to_string()), None)
        } else {
            let file = default_credentials().context(
                "authentication failed: no credentials found. Choose a service account key file, or run: gcloud auth application-default login",
            )?;
            Auth::from_file(&file)?
        };
        Ok(Self {
            http: client(false)?,
            base,
            emulator,
            project,
            auth,
            quota_project,
            token: Mutex::default(),
            location: option("location").map(str::to_string),
            dataset: option("dataset").map(str::to_string),
            max_bytes: Self::max_bytes(config)?,
        })
    }

    fn max_bytes(config: &ConnectionConfig) -> Result<Option<u64>> {
        let limit = match config.options.get("maximumBytesBilled") {
            Some(OptionValue::Number(n)) => format!("{n:.0}"),
            Some(OptionValue::Text(s)) if !s.trim().is_empty() => s.clone(),
            _ => return Ok(None),
        };
        parse_bytes(&limit).map(Some).with_context(|| format!("invalid limit of bytes billed: {limit}. Write it as 10 GB or as a number of bytes"))
    }

    fn address(option: Option<&str>) -> Result<Url> {
        let text = match option {
            None => GOOGLE_API.to_string(),
            Some(a) if a.contains("://") => a.to_string(),
            Some(a) if a.starts_with("localhost") || a.starts_with("127.0.0.1") => format!("http://{a}"),
            Some(a) => format!("https://{a}"),
        };
        let mut url = Url::parse(&text).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host()).context("invalid API address")?;
        if !url.username().is_empty() || url.password().is_some() {
            bail!("the API address cannot have a user or password");
        }
        url.set_query(None);
        url.set_fragment(None);
        let path = url.path().trim_end_matches('/').trim_end_matches("/bigquery/v2").to_string();
        url.set_path(&path);
        Ok(url)
    }

    async fn bearer(&self) -> Result<Option<String>> {
        let (url, form) = match &self.auth {
            Auth::None => return Ok(None),
            Auth::Token(token) => return Ok(Some(token.clone())),
            Auth::Account { tokens, .. } | Auth::Person { tokens, .. } => (tokens, &self.auth),
        };
        let mut token = self.token.lock().await;
        if let Some((token, until)) = &*token
            && Instant::now() < *until
        {
            return Ok(Some(token.clone()));
        }
        let form: Vec<(&str, String)> = match form {
            Auth::Account { email, key, key_id, tokens } => {
                let now = chrono::Utc::now().timestamp();
                let claims = json!({ "iss": email, "scope": SCOPE, "aud": tokens.as_str(), "iat": now, "exp": now + 3600 });
                vec![("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer".into()), ("assertion", key.sign(&claims, key_id.as_deref())?)]
            }
            Auth::Person { client_id, client_secret, refresh_token, .. } => vec![
                ("grant_type", "refresh_token".into()),
                ("client_id", client_id.clone()),
                ("client_secret", client_secret.clone()),
                ("refresh_token", refresh_token.clone()),
            ],
            _ => return Ok(None),
        };
        let response = self.http.post(url.clone()).form(&form).timeout(CONNECT_TIMEOUT).send().await.map_err(transport_error).context("cannot sign in to Google")?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or_default();
        let Some(new) = body["access_token"].as_str().filter(|t| status.is_success() && !t.is_empty()) else {
            let parts: Vec<&str> = [text(&body, "error"), text(&body, "error_description")].into_iter().filter(|p| !p.is_empty()).collect();
            bail!("authentication failed: {}", if parts.is_empty() { format!("the sign-in server answered {status}") } else { parts.join(": ") });
        };
        let seconds = body["expires_in"].as_u64().unwrap_or(3600);
        // Renewed five minutes early.
        let usable = if seconds > 600 { seconds - 300 } else { seconds / 2 };
        *token = Some((new.to_string(), Instant::now() + Duration::from_secs(usable)));
        Ok(Some(new.to_string()))
    }

    /// One request under the project. `path` segments are encoded.
    async fn call(&self, method: Method, path: &[&str], query: &[(&str, &str)], body: Option<&Value>) -> Result<Value> {
        let mut url = self.base.clone();
        url.path_segments_mut().map_err(|()| anyhow!("invalid API address"))?.pop_if_empty().extend(["bigquery", "v2", "projects", &self.project]).extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut waits = Backoff::default();
        let mut renewed = false;
        let mut attempt = 1;
        // A query keeps running on the server while the network is away.
        let (patient, started) = (method == Method::GET && path.first() == Some(&"queries"), Instant::now());
        loop {
            // The request id keeps a query sent again from running twice. The
            // emulator does not look at it.
            let more = if patient { started.elapsed() < PATIENCE } else { attempt < ATTEMPTS };
            let again = more && !self.emulator;
            attempt += 1;
            let mut request = self.http.request(method.clone(), url.clone());
            request = match body {
                Some(body) => request.json(body),
                None if method == Method::POST => request.header(header::CONTENT_LENGTH, 0),
                None => request,
            };
            if let Some(token) = self.bearer().await? {
                request = request.bearer_auth(token);
            }
            if let Some(project) = &self.quota_project {
                request = request.header("x-goog-user-project", project);
            }
            let answer = match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        response.json::<Value>().await.map(Ok)
                    } else {
                        response.text().await.map(|body| Err((status, body)))
                    }
                }
                Err(e) => Err(e),
            };
            match answer {
                Ok(Ok(value)) if value.is_object() => return Ok(value),
                Ok(Ok(_)) => bail!("the server's answer is not one of the BigQuery API"),
                Ok(Err((status, _))) if status == 401 && !renewed && matches!(self.auth, Auth::Account { .. } | Auth::Person { .. }) => {
                    *self.token.lock().await = None;
                    renewed = true;
                }
                Ok(Err((status, body))) => {
                    let (e, busy) = server_error(status, &body);
                    if !busy || !again {
                        return Err(e);
                    }
                    waits.wait().await;
                }
                Err(_) if again => waits.wait().await,
                Err(e) if patient => return Err(transport_error(e).context("the query may still be running on the server")),
                Err(e) => return Err(transport_error(e)),
            }
        }
    }

    /// The body of a query as the user runs it.
    fn request(&self, sql: &str, max_rows: usize) -> Value {
        let mut body = self.catalog_request(sql, self.location.as_deref());
        body["maxResults"] = max_rows.clamp(1, PAGE_ROWS).into();
        if let Some(dataset) = &self.dataset {
            let (project, dataset) = dataset.rsplit_once('.').unwrap_or((&self.project, dataset));
            body["defaultDataset"] = json!({ "projectId": project, "datasetId": dataset });
        }
        if let Some(limit) = self.max_bytes {
            body["maximumBytesBilled"] = limit.to_string().into();
        }
        body
    }

    /// One of the driver's own, without the user's defaults and limit.
    fn catalog_request(&self, sql: &str, location: Option<&str>) -> Value {
        let mut body = json!({
            "query": sql,
            "useLegacySql": false,
            "timeoutMs": HOLD.as_millis() as u64,
            "maxResults": PAGE_ROWS,
            "formatOptions": { "useInt64Timestamp": true },
            "requestId": uuid::Uuid::new_v4().to_string(),
        });
        if let Some(location) = location {
            body["location"] = location.into();
        }
        body
    }

    async fn dry_run(&self, sql: &str) -> Result<Value> {
        let mut body = self.request(sql, PAGE_ROWS);
        body["dryRun"] = true.into();
        // Request ids are for queries that run.
        if let Some(body) = body.as_object_mut() {
            body.remove("requestId");
        }
        self.call(Method::POST, &["queries"], &[], Some(&body)).await
    }

    /// The statement's type as the server reads it, without running it.
    async fn statement_type(&self, sql: &str) -> Result<Option<String>> {
        let named = |v: &Value| v["statementType"].as_str().filter(|t| !t.is_empty()).map(str::to_string);
        if let Some(kind) = named(&self.dry_run(sql).await?) {
            return Ok(Some(kind));
        }
        if self.emulator {
            return Ok(None);
        }
        // The job resource always has it.
        let request = self.request(sql, PAGE_ROWS);
        let mut job = json!({ "configuration": { "dryRun": true, "query": { "query": sql, "useLegacySql": false } } });
        for key in ["defaultDataset", "maximumBytesBilled"] {
            if !request[key].is_null() {
                job["configuration"]["query"][key] = request[key].clone();
            }
        }
        if let Some(location) = &self.location {
            job["jobReference"] = json!({ "projectId": self.project, "location": location });
        }
        let job = self.call(Method::POST, &["jobs"], &[], Some(&job)).await?;
        Ok(named(&job["statistics"]["query"]))
    }

    /// The next page, or the state of a job that has not finished.
    async fn page(&self, job: &Job, token: Option<&str>, max_rows: &str) -> Result<Value> {
        let hold = HOLD.as_millis().to_string();
        let mut query = job.query(&[("maxResults", max_rows), ("timeoutMs", &hold), ("formatOptions.useInt64Timestamp", "true")]);
        query.extend(token.map(|t| ("pageToken", t)));
        self.call(Method::GET, &["queries", &job.id], &query, None).await
    }

    /// Waits for the job behind `response` and returns its first page.
    async fn complete(&self, mut response: Value, job: Option<&Job>, max_rows: &str) -> Result<Value> {
        let mut waits = Backoff::default();
        while response["jobComplete"] == Value::Bool(false) {
            let asked = Instant::now();
            let mut next = self.page(job.context("the server did not say which job is running")?, None, max_rows).await?;
            // Only the first answer may have it.
            if next["statementType"].is_null() {
                next["statementType"] = response["statementType"].take();
            }
            response = next;
            // The server holds the request; one that does not is not hurried.
            if asked.elapsed() < HOLD / 2 && response["jobComplete"] == Value::Bool(false) {
                waits.wait().await;
            }
        }
        Ok(response)
    }

    async fn cancel(&self, job: &Job) {
        if let Err(e) = self.call(Method::POST, &["jobs", &job.id, "cancel"], &job.query(&[]), None).await {
            tracing::debug!("BigQuery cancel refused: {e:#}");
        }
    }

    /// The rows of a catalog query, as text.
    async fn rows<const N: usize>(&self, sql: &str, location: Option<&str>) -> Result<Vec<[String; N]>> {
        let first = self.call(Method::POST, &["queries"], &[], Some(&self.catalog_request(sql, location))).await?;
        let job = Job::of(&first);
        let max = PAGE_ROWS.to_string();
        let mut page = self.complete(first, job.as_ref(), &max).await?;
        let mut out = vec![];
        loop {
            for row in page["rows"].as_array().into_iter().flatten() {
                out.push(std::array::from_fn(|i| row["f"][i]["v"].as_str().unwrap_or_default().to_string()));
            }
            let (Some(token), Some(job)) = (next_page(&page, "pageToken"), &job) else { return Ok(out) };
            page = self.page(job, Some(&token), &max).await?;
        }
    }

    /// Every item of a listing (`datasets`, `tables`).
    async fn list(&self, path: &[&str], items: &str) -> Result<Vec<Value>> {
        let mut out = vec![];
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![("maxResults", "1000")];
            query.extend(token.as_deref().map(|t| ("pageToken", t)));
            let mut page = self.call(Method::GET, path, &query, None).await?;
            if let Value::Array(found) = page[items].take() {
                out.extend(found);
            }
            token = next_page(&page, "nextPageToken");
            if token.is_none() {
                return Ok(out);
            }
        }
    }
}

fn next_page(page: &Value, key: &str) -> Option<String> {
    page[key].as_str().filter(|t| !t.is_empty()).map(str::to_string)
}

// ───────────────────────── read-only

/// The part of the read-only check that does not need the server: one
/// statement, which starts as a query does.
fn check_read_only(sql: &str, emulator: bool) -> Result<()> {
    let refuse = |what: &str| Err(anyhow!("this connection is read-only: {what} is not allowed"));
    let parsed = match tokens(sql, true) {
        Ok(t) => t,
        Err(e) => bail!("this connection is read-only and the statement could not be checked: {e}"),
    };
    let [statement] = statements(&parsed)[..] else { return refuse("running several statements, or none,") };
    // |> may end in INSERT or CREATE. The emulator does not tell it from a query.
    if emulator && statement.contains(&Tok::Pipe) {
        return refuse("|>");
    }
    match statement.iter().find(|t| **t != Tok::Symbol('(')) {
        Some(Tok::Word(w)) if matches!(w.as_str(), "SELECT" | "WITH" | "FROM") => Ok(()),
        Some(Tok::Word(w)) => refuse(w),
        _ => refuse("this statement"),
    }
}

// ───────────────────────── values

/// The GoogleSQL name of a field's type; the API uses the old names.
fn type_name(field: &Value) -> String {
    let name = match text(field, "type").to_ascii_uppercase().as_str() {
        "INTEGER" | "INT64" => "INT64".into(),
        "FLOAT" | "FLOAT64" => "FLOAT64".into(),
        "BOOLEAN" | "BOOL" => "BOOL".into(),
        "RECORD" | "STRUCT" => {
            let fields: Vec<String> = fields_of(field).iter().map(|f| format!("{} {}", text(f, "name"), type_name(f)).trim().to_string()).collect();
            format!("STRUCT<{}>", fields.join(", "))
        }
        "RANGE" => format!("RANGE<{}>", text(&field["rangeElementType"], "type")),
        name @ ("NUMERIC" | "BIGNUMERIC") => match (field["precision"].as_str(), field["scale"].as_str()) {
            (Some(p), Some(s)) => format!("{name}({p}, {s})"),
            (Some(p), None) => format!("{name}({p})"),
            _ => name.into(),
        },
        name @ ("STRING" | "BYTES") => match field["maxLength"].as_str() {
            Some(n) => format!("{name}({n})"),
            None => name.into(),
        },
        other => other.into(),
    };
    if repeated(field) { format!("ARRAY<{name}>") } else { name }
}

fn fields_of(field: &Value) -> &[Value] {
    field["fields"].as_array().map_or(&[], Vec::as_slice)
}

fn repeated(field: &Value) -> bool {
    text(field, "mode").eq_ignore_ascii_case("REPEATED")
}

fn column_spec(field: &Value) -> ColSpec {
    let kind = match text(field, "type").to_ascii_uppercase().as_str() {
        _ if repeated(field) => Kind::Text,
        "INTEGER" | "INT64" => Kind::Int,
        "FLOAT" | "FLOAT64" => Kind::Float,
        "BOOLEAN" | "BOOL" => Kind::Bool,
        "BYTES" => Kind::Bytes,
        _ => Kind::Text,
    };
    ColSpec { name: text(field, "name").to_string(), db_type: type_name(field), kind }
}

fn cell(field: &Value, spec: &ColSpec, v: &Value) -> Result<Val> {
    if v.is_null() {
        return Ok(Val::Null);
    }
    let value = if repeated(field) || matches!(text(field, "type"), "RECORD" | "STRUCT") {
        let mut out = String::new();
        write_json(field, v, repeated(field), &mut out).map(|()| Val::Text(out))
    } else {
        v.as_str().and_then(|s| match spec.kind {
            Kind::Int => s.parse().ok().map(Val::Int),
            Kind::Float => s.parse().ok().map(Val::Float),
            Kind::Bool => s.parse().ok().map(Val::Bool),
            Kind::Bytes => BASE64_STANDARD.decode(s).ok().map(Val::Bytes),
            Kind::Text => scalar(field, s).map(Val::Text),
        })
    };
    value.with_context(|| format!("unexpected value for {} in column {}: {v}", spec.db_type, spec.name))
}

/// The text of a value, with timestamps written out.
fn scalar(field: &Value, s: &str) -> Option<String> {
    match text(field, "type") {
        "TIMESTAMP" => timestamp(s),
        "RANGE" if text(&field["rangeElementType"], "type") == "TIMESTAMP" => {
            let (from, to) = s.strip_prefix('[')?.strip_suffix(')')?.split_once(", ")?;
            let bound = |b: &str| if b.eq_ignore_ascii_case("UNBOUNDED") { Some(b.to_string()) } else { timestamp(b) };
            Some(format!("[{}, {})", bound(from)?, bound(to)?))
        }
        _ => Some(s.to_string()),
    }
}

/// Microseconds since 1970, as asked for, or seconds with a fraction or an
/// exponent, which a server that ignores the request sends.
fn timestamp(s: &str) -> Option<String> {
    let micros = if s.contains(['.', 'e', 'E']) {
        let seconds: f64 = s.parse().ok()?;
        let micros = (seconds * 1e6).round();
        if micros.abs() > 1e18 {
            return None;
        }
        micros as i64
    } else {
        s.parse().ok()?
    };
    let at = chrono::DateTime::from_timestamp_micros(micros)?;
    let fraction = match micros.rem_euclid(1_000_000) {
        0 => String::new(),
        f => format!(".{}", format!("{f:06}").trim_end_matches('0')),
    };
    Some(format!("{}{fraction}+00:00", at.format("%Y-%m-%d %H:%M:%S")))
}

/// Writes a value of `field` as JSON. By hand: numbers keep every digit, and
/// a struct may have several fields of one name.
fn write_json(field: &Value, v: &Value, array: bool, out: &mut String) -> Option<()> {
    if v.is_null() {
        out.push_str("null");
        return Some(());
    }
    if array {
        out.push('[');
        for (i, item) in v.as_array()?.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json(field, &item["v"], false, out)?;
        }
        out.push(']');
        return Some(());
    }
    match text(field, "type") {
        "RECORD" | "STRUCT" => {
            let values = v["f"].as_array()?;
            out.push('{');
            for (i, (f, value)) in fields_of(field).iter().zip(values).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(text(f, "name")).to_string());
                out.push(':');
                write_json(f, &value["v"], repeated(f), out)?;
            }
            out.push('}');
        }
        // As they came; NaN and infinity are not JSON numbers.
        "INTEGER" | "INT64" | "FLOAT" | "FLOAT64" | "NUMERIC" | "BIGNUMERIC" | "BOOLEAN" | "BOOL" | "JSON"
            if v.as_str().is_some_and(|s| serde_json::from_str::<Value>(s).is_ok()) =>
        {
            out.push_str(v.as_str()?)
        }
        _ => out.push_str(&Value::from(scalar(field, v.as_str()?)?).to_string()),
    }
    Some(())
}

/// Rows changed by the statement, when the server says so.
fn rows_affected(response: &Value) -> Option<u64> {
    let count = |v: &Value| v.as_str().and_then(|s| s.parse::<u64>().ok());
    count(&response["numDmlAffectedRows"]).or_else(|| {
        let stats = &response["dmlStats"];
        ["insertedRowCount", "updatedRowCount", "deletedRowCount"].into_iter().filter_map(|k| count(&stats[k])).reduce(u64::saturating_add)
    })
}

/// Whether statements of this type return no rows, whatever schema comes with
/// the answer (CREATE TABLE AS describes the new table).
fn changes_data(statement_type: &str) -> bool {
    matches!(statement_type, "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "TRUNCATE_TABLE")
        || ["CREATE_", "DROP_", "ALTER_"].iter().any(|p| statement_type.starts_with(p))
}

// ───────────────────────── connection

pub struct BigQueryDriver;

#[async_trait]
impl Driver for BigQueryDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let mut connection =
            BigQueryConnection { api: Arc::new(Api::new(params)?), read_only: params.config.option_bool("readOnly").unwrap_or(false) };
        tokio::time::timeout(CONNECT_TIMEOUT, connection.ping())
            .await
            .map_err(|_| anyhow!("the server did not answer the sign-in in {} s", CONNECT_TIMEOUT.as_secs()))??;
        Ok(Box::new(connection))
    }
}

struct BigQueryConnection {
    api: Arc<Api>,
    read_only: bool,
}

impl BigQueryConnection {
    /// Sends a query and returns its first answer, which has the job's id.
    async fn submit(&self, request: Value, cancel: &CancellationToken) -> Result<Value> {
        // In a task: on a cancel the request has to finish, to learn the job.
        let api = self.api.clone();
        let mut submitted = tokio::spawn(async move { api.call(Method::POST, &["queries"], &[], Some(&request)).await });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if self.api.emulator {
                    submitted.abort();
                } else {
                    let api = self.api.clone();
                    let stop = tokio::spawn(async move {
                        if let Ok(Ok(r)) = submitted.await
                            && r["jobComplete"] == Value::Bool(false)
                            && let Some(job) = Job::of(&r)
                        {
                            api.cancel(&job).await;
                        }
                    });
                    let _ = tokio::time::timeout(CANCEL_TIMEOUT, stop).await;
                }
                bail!("query cancelled")
            }
            r = &mut submitted => r?,
        }
    }

    /// Tables, columns, keys and functions of one dataset.
    async fn describe(api: Arc<Api>, dataset: String, location: Option<String>) -> Result<SchemaMeta> {
        let location = location.as_deref();
        let schema = format!("{}.{}.INFORMATION_SCHEMA", qi(&api.project), qi(&dataset));
        let mut meta = SchemaMeta { name: dataset, relations: vec![], functions: vec![] };
        let tables = format!("SELECT table_name, table_type FROM {schema}.TABLES ORDER BY table_name");
        let columns = |default: &str| {
            format!(
                "SELECT table_name, column_name, is_nullable, data_type, {default} FROM {schema}.COLUMNS \
                 WHERE ordinal_position IS NOT NULL ORDER BY table_name, ordinal_position"
            )
        };
        let listed = async {
            let tables = api.rows::<2>(&tables, location).await?;
            // The emulator has no column_default.
            let columns = match api.rows::<5>(&columns(if api.emulator { "''" } else { "column_default" }), location).await {
                Err(_) if !api.emulator => api.rows::<5>(&columns("''"), location).await?,
                r => r?,
            };
            anyhow::Ok((tables, columns))
        };
        let (tables, columns) = match listed.await {
            Ok(listed) => listed,
            // Needs no query: for who may not run them here, and for the
            // emulator, where a dataset without tables has no such views.
            Err(e) => {
                tracing::debug!("no INFORMATION_SCHEMA in BigQuery ({e:#}); asking for each table");
                meta.relations = Self::describe_tables(&api, &meta.name).await?;
                return Ok(meta);
            }
        };
        let mut at = HashMap::new();
        for [name, kind] in tables {
            at.insert(name.clone(), meta.relations.len());
            let kind = if kind.contains("VIEW") { RelationKind::View } else { RelationKind::Table };
            meta.relations.push(RelationMeta { name, kind, description: None, columns: vec![], constraints: vec![] });
        }
        for [table, name, nullable, data_type, default] in columns {
            let Some(i) = at.get(&table) else { continue };
            let default_value = Some(default).filter(|d| !d.is_empty() && d != "NULL");
            meta.relations[*i].columns.push(ColumnMeta { default_value, ..column(&name, data_type, nullable != "NO") });
        }
        if api.emulator {
            return Ok(meta);
        }

        let fields = format!("SELECT table_name, column_name, field_path, data_type, description FROM {schema}.COLUMN_FIELD_PATHS ORDER BY table_name, column_name, field_path");
        let described = format!("SELECT table_name, option_value FROM {schema}.TABLE_OPTIONS WHERE option_name = 'description'");
        let keys = format!(
            "SELECT c.table_name, c.constraint_name, c.constraint_type, k.column_name, CAST(k.position_in_unique_constraint AS STRING) \
             FROM {schema}.TABLE_CONSTRAINTS c JOIN {schema}.KEY_COLUMN_USAGE k ON c.constraint_name = k.constraint_name AND c.table_name = k.table_name \
             ORDER BY c.table_name, c.constraint_name, k.ordinal_position"
        );
        let targets = format!("SELECT constraint_name, table_schema, table_name, column_name FROM {schema}.CONSTRAINT_COLUMN_USAGE");
        let routines = format!("SELECT routine_name, routine_type, data_type FROM {schema}.ROUTINES ORDER BY routine_name");
        let parameters = format!(
            "SELECT specific_name, parameter_name, data_type FROM {schema}.PARAMETERS WHERE parameter_name IS NOT NULL ORDER BY specific_name, ordinal_position"
        );
        let (fields, described, keys, targets, routines, parameters) = futures::join!(
            api.rows::<5>(&fields, location),
            api.rows::<2>(&described, location),
            api.rows::<5>(&keys, location),
            api.rows::<4>(&targets, location),
            api.rows::<3>(&routines, location),
            api.rows::<3>(&parameters, location)
        );
        /// Tables are still worth showing without the rest.
        fn or_none<T>(what: &str, r: Result<Vec<T>>) -> Vec<T> {
            r.unwrap_or_else(|e| {
                tracing::debug!("cannot list BigQuery {what}: {e:#}");
                vec![]
            })
        }
        for [table, name, path, data_type, description] in or_none("fields", fields) {
            let Some(column) = at.get(&table).and_then(|i| meta.relations[*i].columns.iter_mut().find(|c| c.name == name)) else { continue };
            add_field(column, &path, data_type, Some(description).filter(|d| !d.is_empty()));
        }
        for [table, option] in or_none("descriptions", described) {
            if let Some(i) = at.get(&table) {
                meta.relations[*i].description = Some(unquote(&option)).filter(|d| !d.is_empty());
            }
        }
        add_keys(&mut meta, &at, &or_none("keys", keys), &or_none("key targets", targets));
        let mut arguments: HashMap<String, Vec<String>> = HashMap::new();
        for [routine, name, data_type] in or_none("parameters", parameters) {
            arguments.entry(routine).or_default().push(format!("{name} {data_type}"));
        }
        meta.functions = or_none("routines", routines)
            .into_iter()
            .map(|[name, kind, data_type]| FunctionMeta {
                signature: arguments.remove(&name).unwrap_or_default().join(", "),
                return_type: Some(data_type).filter(|t| !t.is_empty()),
                kind: if kind == "PROCEDURE" { FunctionKind::Procedure } else { FunctionKind::Function },
                name,
            })
            .collect();
        Ok(meta)
    }

    /// The same from the tables API, one request for each table.
    async fn describe_tables(api: &Arc<Api>, dataset: &str) -> Result<Vec<RelationMeta>> {
        let tables = api.list(&["datasets", dataset, "tables"], "tables").await?;
        let requests: Vec<_> = tables
            .iter()
            .map(|t| {
                let (api, dataset, table) = (api.clone(), dataset.to_string(), text(&t["tableReference"], "tableId").to_string());
                async move { api.call(Method::GET, &["datasets", &dataset, "tables", &table], &[], None).await }
            })
            .collect();
        let tables: Vec<Value> = futures::stream::iter(requests).buffered(PARALLEL).try_collect().await?;
        Ok(tables.iter().map(relation).collect())
    }
}

fn column(name: &str, data_type: String, nullable: bool) -> ColumnMeta {
    ColumnMeta {
        name: name.into(),
        data_type,
        nullable,
        is_primary_key: false,
        default_value: None,
        description: None,
        foreign_key_to: None,
        fields: vec![],
    }
}

/// Puts the field `path` (`column.a.b`) in its place under `column`. Parents
/// come first.
fn add_field(column: &mut ColumnMeta, path: &str, data_type: String, description: Option<String>) {
    let mut names = path.split('.').skip(1).peekable();
    let mut parent = column;
    if names.peek().is_none() {
        parent.description = description;
        return;
    }
    while let Some(name) = names.next() {
        if names.peek().is_none() {
            parent.fields.push(ColumnMeta { description, ..self::column(name, data_type, true) });
            return;
        }
        let Some(next) = parent.fields.iter_mut().find(|f| f.name == name) else { return };
        parent = next;
    }
}

/// The text of a quoted option value, such as `"a \"b\""`.
fn unquote(value: &str) -> String {
    serde_json::from_str(value).unwrap_or_else(|_| value.trim_matches('"').to_string())
}

/// `keys`: table, constraint, type, column, position in the referenced key.
/// `targets`: constraint, dataset, table and column it is about.
fn add_keys(meta: &mut SchemaMeta, at: &HashMap<String, usize>, keys: &[[String; 5]], targets: &[[String; 4]]) {
    for [table, name, kind, column, position] in keys {
        let Some(i) = at.get(table) else { continue };
        let kind = match kind.as_str() {
            "PRIMARY KEY" => ConstraintKind::Primary,
            "FOREIGN KEY" => ConstraintKind::Foreign,
            _ => continue,
        };
        let target = || {
            let mut found = targets.iter().filter(|t| t[0] == *name);
            let [_, schema, other, first] = found.next()?;
            // The usage view has no order: with several columns the place in
            // the referenced primary key tells which one it is.
            let referenced = if found.next().is_none() {
                first
            } else {
                let position: usize = position.parse().ok()?;
                let primary = keys.iter().filter(|k| schema == &meta.name && k[0] == *other && k[2] == "PRIMARY KEY");
                &primary.map(|k| &k[3]).nth(position.checked_sub(1)?)?.clone()
            };
            Some(ColumnRef { schema: schema.clone(), table: other.clone(), column: referenced.clone() })
        };
        let target = if kind == ConstraintKind::Foreign { target() } else { None };
        let relation = &mut meta.relations[*i];
        match relation.constraints.last_mut() {
            Some(c) if c.name == *name => c.columns.push(column.clone()),
            _ => relation.constraints.push(ConstraintMeta { name: name.clone(), kind, columns: vec![column.clone()] }),
        }
        if let Some(c) = relation.columns.iter_mut().find(|c| c.name == *column) {
            c.is_primary_key |= kind == ConstraintKind::Primary;
            c.foreign_key_to = target.or(c.foreign_key_to.take());
        }
    }
}

/// A table as the tables API describes it.
fn relation(table: &Value) -> RelationMeta {
    let some = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    fn columns(fields: &[Value]) -> Vec<ColumnMeta> {
        fields
            .iter()
            .map(|f| ColumnMeta {
                default_value: f["defaultValueExpression"].as_str().map(str::to_string),
                description: f["description"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
                fields: columns(fields_of(f)),
                ..column(text(f, "name"), type_name(f), !text(f, "mode").eq_ignore_ascii_case("REQUIRED"))
            })
            .collect()
    }
    let mut out = RelationMeta {
        name: text(&table["tableReference"], "tableId").to_string(),
        kind: if text(table, "type").contains("VIEW") { RelationKind::View } else { RelationKind::Table },
        description: some(&table["description"]),
        columns: columns(fields_of(&table["schema"])),
        constraints: vec![],
    };
    let keys = &table["tableConstraints"];
    let primary: Vec<String> = keys["primaryKey"]["columns"].as_array().into_iter().flatten().filter_map(some).collect();
    if !primary.is_empty() {
        out.columns.iter_mut().filter(|c| primary.contains(&c.name)).for_each(|c| c.is_primary_key = true);
        out.constraints.push(ConstraintMeta { name: format!("{}.pk$", out.name), kind: ConstraintKind::Primary, columns: primary });
    }
    for key in keys["foreignKeys"].as_array().into_iter().flatten() {
        let mut names = vec![];
        for pair in key["columnReferences"].as_array().into_iter().flatten() {
            let name = text(pair, "referencingColumn");
            names.push(name.to_string());
            let other = &key["referencedTable"];
            if let Some(c) = out.columns.iter_mut().find(|c| c.name == name) {
                c.foreign_key_to =
                    Some(ColumnRef { schema: text(other, "datasetId").into(), table: text(other, "tableId").into(), column: text(pair, "referencedColumn").into() });
            }
        }
        out.constraints.push(ConstraintMeta { name: text(key, "name").into(), kind: ConstraintKind::Foreign, columns: names });
    }
    out
}

/// CREATE statement of a table as the tables API describes it, for when the
/// server does not write its own.
fn create_statement(project: &str, dataset: &str, table: &Value) -> String {
    let meta = relation(table);
    let name = format!("{}.{}.{}", qi(project), qi(dataset), qi(&meta.name));
    for (kind, what) in [("view", "VIEW"), ("materializedView", "MATERIALIZED VIEW")] {
        if let Some(query) = table[kind]["query"].as_str() {
            return format!("CREATE {what} {name} AS\n{query};");
        }
    }
    let mut lines: Vec<String> = meta
        .columns
        .iter()
        .map(|c| {
            let default = c.default_value.as_ref().map(|d| format!(" DEFAULT {d}")).unwrap_or_default();
            format!("  {} {}{default}{}", qi(&c.name), c.data_type, if c.nullable { "" } else { " NOT NULL" })
        })
        .collect();
    if let Some(key) = meta.constraints.iter().find(|c| c.kind == ConstraintKind::Primary) {
        lines.push(format!("  PRIMARY KEY ({}) NOT ENFORCED", key.columns.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ")));
    }
    format!("CREATE TABLE {name} (\n{}\n);", lines.join(",\n"))
}

#[async_trait]
impl Connection for BigQueryConnection {
    /// A dry run: proves the sign-in and the right to run queries, for free.
    async fn ping(&mut self) -> Result<()> {
        self.api.dry_run("SELECT 1").await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let api = self.api.clone();
        if self.read_only {
            check_read_only(sql, api.emulator)?;
            match or_cancel(cancel, api.statement_type(sql), async || {}).await?.as_deref() {
                Some("SELECT") => {}
                None if api.emulator => {}
                Some(other) => bail!("this connection is read-only: {other} is not allowed"),
                None => bail!("this connection is read-only and the server did not say what the statement does"),
            }
        }
        let first = self.submit(api.request(sql, out.max_rows()), cancel).await?;
        let job = Job::of(&first);
        let max = out.max_rows().clamp(1, PAGE_ROWS).to_string();
        let stop = async || {
            if let Some(job) = &job {
                api.cancel(job).await;
            }
        };
        let mut page = or_cancel(cancel, api.complete(first, job.as_ref(), &max), stop).await?;

        let fields = match page["schema"]["fields"].take() {
            Value::Array(fields) if !fields.is_empty() && !changes_data(text(&page, "statementType")) => fields,
            _ => {
                if let Some(n) = rows_affected(&page) {
                    out.set_rows_affected(n);
                }
                return Ok(());
            }
        };
        let specs: Vec<ColSpec> = fields.iter().map(column_spec).collect();
        let mut writer = BatchWriter::new(out, &specs);
        loop {
            for row in page["rows"].as_array().into_iter().flatten() {
                let cells = row["f"].as_array().filter(|c| c.len() == fields.len()).context("a row does not match the result's columns")?;
                let values = fields.iter().zip(&specs).zip(cells).map(|((f, s), c)| cell(f, s, &c["v"])).collect::<Result<Vec<_>>>()?;
                if !writer.push_row(values) {
                    return Ok(());
                }
            }
            // So that a full result does not ask for one more page.
            writer.flush();
            let Some(token) = next_page(&page, "pageToken").filter(|_| !writer.is_full()) else { return Ok(()) };
            let job = job.as_ref().context("the result has more pages, but the server did not say of which job")?;
            page = or_cancel(cancel, api.page(job, Some(&token), &max), async || {}).await?;
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let datasets = self.api.list(&["datasets"], "datasets").await?;
        let mut names: Vec<String> = datasets.iter().map(|d| text(&d["datasetReference"], "datasetId").to_string()).collect();
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        // Catalog queries have to run where the dataset is.
        let datasets = match self.api.list(&["datasets"], "datasets").await {
            Err(e) if !schemas.is_empty() => {
                tracing::debug!("cannot list BigQuery datasets: {e:#}");
                vec![]
            }
            r => r?,
        };
        let known: Vec<(String, Option<String>)> = datasets
            .iter()
            .map(|d| (text(&d["datasetReference"], "datasetId").to_string(), d["location"].as_str().map(str::to_string)))
            .collect();
        let wanted: Vec<(String, Option<String>)> = if schemas.is_empty() {
            known
        } else {
            let location = |name: &String| known.iter().find(|k| k.0 == *name).and_then(|k| k.1.clone());
            schemas.iter().map(|s| (s.clone(), location(s).or_else(|| self.api.location.clone()))).collect()
        };
        // Listing them all, one that this user may not read does not hide the rest.
        let lenient = schemas.is_empty();
        let described: Vec<_> = wanted
            .into_iter()
            .map(|(name, location)| {
                let api = self.api.clone();
                async move {
                    match Self::describe(api, name.clone(), location).await {
                        Err(e) if lenient => {
                            tracing::debug!("cannot describe the BigQuery dataset {name}: {e:#}");
                            Ok(SchemaMeta { name, relations: vec![], functions: vec![] })
                        }
                        r => r,
                    }
                }
            })
            .collect();
        futures::stream::iter(described).buffered(PARALLEL).try_collect().await
    }

    /// BigQuery has search and vector indexes only.
    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(vec![])
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let api = &self.api;
        let (view, column) = match kind {
            DefinitionKind::Table | DefinitionKind::View => ("TABLES", "table_name"),
            DefinitionKind::Function | DefinitionKind::Procedure => ("ROUTINES", "routine_name"),
        };
        if view == "ROUTINES" && api.emulator {
            bail!("the emulator does not show the definition of functions");
        }
        let mut failure = None;
        if !api.emulator {
            let dataset = api.call(Method::GET, &["datasets", schema], &[], None).await.unwrap_or_default();
            let sql = format!("SELECT ddl FROM {}.{}.INFORMATION_SCHEMA.{view} WHERE {column} = {}", qi(&api.project), qi(schema), literal(name));
            match api.rows::<1>(&sql, dataset["location"].as_str()).await {
                Ok(rows) => {
                    if let Some([ddl]) = rows.into_iter().next().filter(|[ddl]| !ddl.is_empty()) {
                        return Ok(ddl);
                    }
                }
                Err(e) => failure = Some(e),
            }
        }
        if view == "ROUTINES" {
            return Err(failure.unwrap_or_else(|| anyhow!("{schema}.{name} was not found")));
        }
        let table = api.call(Method::GET, &["datasets", schema, "tables", name], &[], None).await?;
        Ok(create_statement(&api.project, schema, &table))
    }

    /// BigQuery has no EXPLAIN; a dry run says what the query would read.
    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let parsed = tokens(sql, true)?;
        if statements(&parsed).len() != 1 {
            bail!("explain one statement at a time");
        }
        // The emulator carries out dry runs before rolling back.
        if self.api.emulator && check_read_only(sql, true).is_err() {
            bail!("the emulator can only explain queries");
        }
        let run = self.api.dry_run(sql).await?;
        let mut lines = vec!["Dry run: the statement was not executed.".to_string()];
        if let Some(kind) = run["statementType"].as_str() {
            lines.push(format!("Statement: {kind}"));
        }
        if let Some(bytes) = run["totalBytesProcessed"].as_str().and_then(|b| b.parse().ok()) {
            lines.push(format!("Bytes processed: {}", show_bytes(bytes)));
        }
        let fields = fields_of(&run["schema"]);
        if !fields.is_empty() {
            lines.push("Columns:".into());
            lines.extend(fields.iter().map(|f| format!("  {} {}", text(f, "name"), type_name(f))));
        }
        Ok(Plan { format: PlanFormat::Text, text: lines.join("\n") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::testing::{Reply, Request, plain_pem, reply, serve};
    use omni_core::result::CellValue;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn read_only_accepts_queries_and_refuses_the_rest() {
        for sql in ["select 1;", "# insert\n(select \"\"\"a;'\"\"\", r'\\'', `drop;`)", "with x as (select 1) select * from x", "from t |> where a > 1"] {
            assert!(check_read_only(sql, false).is_ok(), "{sql}: {:?}", check_read_only(sql, false));
        }
        for sql in [
            "", "insert into t values (1)", "select 1; delete from t", "begin select 1; end", "declare x int64; select 1", "create table t as select 1",
            "export data options() as select 1", "call p()", "execute immediate 'x'", "/* open", "select 'a", "select '\\'; drop table t; --'; drop table t",
            "-- x\rdrop table t", "`select` 1",
        ] {
            assert!(check_read_only(sql, false).is_err(), "{sql}");
        }
        assert!(check_read_only("from t |> insert into u", true).is_err());
    }

    #[test]
    fn limits_are_read_as_bytes() {
        assert_eq!(parse_bytes("10 GB"), Some(10_000_000_000));
        assert_eq!(parse_bytes("1gib"), Some(1 << 30));
        assert_eq!(parse_bytes("1000000"), Some(1_000_000));
        for bad in ["", "ten", "1.5 GB", "-1", "0", "99999999999999999999", "10 parsecs"] {
            assert_eq!(parse_bytes(bad), None, "{bad}");
        }
    }

    #[test]
    fn values_keep_every_digit() {
        let show = |field: Value, v: Value| {
            let spec = column_spec(&field);
            cell(&field, &spec, &v).map(|v| match v { Val::Text(t) => t, other => format!("{other:?}") })
        };
        let of = |kind: &str| json!({ "name": "c", "type": kind });
        assert_eq!(show(of("INTEGER"), json!("9223372036854775807")).unwrap(), "Int(9223372036854775807)");
        assert_eq!(show(of("FLOAT"), json!("-Infinity")).unwrap(), "Float(-inf)");
        assert_eq!(show(of("BIGNUMERIC"), json!("1234567890123456789012345678901234567890.5")).unwrap(), "1234567890123456789012345678901234567890.5");
        assert_eq!(show(of("BYTES"), json!("AP8=")).unwrap(), "Bytes([0, 255])");
        assert_eq!(show(of("TIMESTAMP"), json!("1704103200123456")).unwrap(), "2024-01-01 10:00:00.123456+00:00");
        assert_eq!(show(of("TIMESTAMP"), json!("-1")).unwrap(), "1969-12-31 23:59:59.999999+00:00");
        assert_eq!(show(of("TIMESTAMP"), json!("1.7041032E9")).unwrap(), "2024-01-01 10:00:00+00:00");
        assert_eq!(show(of("STRING"), Value::Null).unwrap(), "Null");
        assert!(show(of("INTEGER"), json!("x")).is_err());
        assert_eq!(show(json!({ "name": "c", "type": "RANGE", "rangeElementType": { "type": "TIMESTAMP" } }), json!("[0, UNBOUNDED)")).unwrap(), "[1970-01-01 00:00:00+00:00, UNBOUNDED)");

        let nested = json!({ "name": "c", "type": "RECORD", "mode": "REPEATED", "fields": [
            { "name": "a", "type": "NUMERIC" }, { "name": "a", "type": "STRING", "mode": "REPEATED" }, { "name": "f", "type": "FLOAT" }, { "name": "j", "type": "JSON" }
        ] });
        assert_eq!(type_name(&nested), "ARRAY<STRUCT<a NUMERIC, a ARRAY<STRING>, f FLOAT64, j JSON>>");
        let v = json!([{ "v": { "f": [{ "v": "12345678901234567890.12" }, { "v": [{ "v": "x\"y" }] }, { "v": "NaN" }, { "v": "{\"k\":1}" }] } }, { "v": { "f": [{ "v": null }, { "v": [] }, { "v": null }, { "v": null }] } }]);
        assert_eq!(show(nested, v).unwrap(), r#"[{"a":12345678901234567890.12,"a":["x\"y"],"f":"NaN","j":{"k":1}},{"a":null,"a":[],"f":null,"j":null}]"#);
    }

    /// A connection to `url` that behaves as with the real service.
    fn connected(url: &str, auth: Auth) -> BigQueryConnection {
        let mut config = ConnectionConfig::new(Dialect::BigQuery);
        config.endpoint = "proj-1".into();
        for (key, value) in [("apiEndpoint", url), ("dataset", "vendas"), ("location", "southamerica-east1"), ("maximumBytesBilled", "1 GB")] {
            config.options.insert(key.into(), OptionValue::Text(value.into()));
        }
        let mut api = Api::new(&ConnectParams { config, password: None }).unwrap();
        api.emulator = false;
        api.auth = auth;
        BigQueryConnection { api: Arc::new(api), read_only: false }
    }

    async fn run(c: &mut BigQueryConnection, sql: &str) -> Result<ResultSet> {
        let rs = ResultSet::new(sql);
        c.execute(sql, &rs, &CancellationToken::new()).await.map(|()| rs)
    }

    fn job(more: Value) -> Value {
        let mut out = json!({ "jobReference": { "projectId": "proj-1", "jobId": "j1", "location": "southamerica-east1" }, "jobComplete": true });
        out.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        out
    }

    fn one(name: &str, value: &str) -> Value {
        job(json!({ "schema": { "fields": [{ "name": name, "type": "INTEGER" }] }, "rows": [{ "f": [{ "v": value }] }] }))
    }

    #[tokio::test]
    async fn signs_in_polls_and_reads_every_page() {
        let polls = AtomicUsize::new(0);
        let (url, seen) = serve(move |r: &Request| {
            if r.line == "POST /token" {
                return reply(200, json!({ "access_token": "ya29.x", "expires_in": 3600 }));
            }
            if r.line.starts_with("POST") {
                return reply(200, job(json!({ "jobComplete": false, "statementType": "SELECT" })));
            }
            if r.line.contains("pageToken=p2") {
                return reply(200, job(json!({ "rows": [{ "f": [{ "v": "2" }] }] })));
            }
            match polls.fetch_add(1, Ordering::SeqCst) {
                0 => reply(200, job(json!({ "jobComplete": false }))),
                _ => {
                    let mut page = one("n", "1");
                    page["pageToken"] = "p2".into();
                    reply(200, page)
                }
            }
        })
        .await;
        let file = std::env::temp_dir().join(format!("omni-bigquery-{}.json", uuid::Uuid::new_v4()));
        let key = json!({ "type": "service_account", "client_email": "a@b.iam", "private_key": plain_pem(), "private_key_id": "k1", "token_uri": format!("{url}/token") });
        std::fs::write(&file, key.to_string()).unwrap();
        let auth = Auth::from_file(&file);
        std::fs::remove_file(&file).unwrap();
        let mut c = connected(&url, auth.unwrap().0);
        let rs = run(&mut c, "select n from t").await.unwrap();
        assert_eq!((rs.row_count(), rs.cell_value(1, 0)), (2, CellValue::Int(2)));
        assert_eq!(rs.columns()[0].data_type, "INT64");

        let seen = seen.lock().unwrap().clone();
        assert!(seen[0].body.starts_with("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion="), "{}", seen[0].body);
        let claims = seen[0].body.split('.').nth(1).unwrap();
        let claims: Value = serde_json::from_slice(&base64::prelude::BASE64_URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        assert_eq!((claims["iss"].as_str(), claims["aud"].as_str()), (Some("a@b.iam"), Some(format!("{url}/token").as_str())));
        assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), 3600);

        assert_eq!(seen[1].line, "POST /bigquery/v2/projects/proj-1/queries");
        assert_eq!(seen[1].header("authorization"), Some("Bearer ya29.x"));
        let sent = seen[1].json();
        assert_eq!((&sent["useLegacySql"], &sent["maximumBytesBilled"]), (&json!(false), &json!("1000000000")));
        assert_eq!(sent["defaultDataset"], json!({ "projectId": "proj-1", "datasetId": "vendas" }));
        for r in &seen[2..] {
            assert!(r.line.starts_with("GET /bigquery/v2/projects/proj-1/queries/j1?location=southamerica-east1&"), "{}", r.line);
            assert!(r.line.contains("formatOptions.useInt64Timestamp=true"), "{}", r.line);
        }
        assert_eq!(seen.len(), 5, "one sign-in for them all");
    }

    #[tokio::test]
    async fn a_refused_sign_in_says_so() {
        let (url, _) = serve(|_| reply(400, json!({ "error": "invalid_grant", "error_description": "Bad Request" }))).await;
        let person = Auth::Person { client_id: "id".into(), client_secret: "s3cret".into(), refresh_token: "r3fresh".into(), tokens: Url::parse(&url).unwrap() };
        let e = format!("{:#}", connected(&url, person).ping().await.unwrap_err());
        assert_eq!(e, "authentication failed: invalid_grant: Bad Request");

        let (url, _) = serve(|_| reply(401, json!({ "error": { "code": 401, "message": "Invalid Credentials" } }))).await;
        let e = format!("{:#}", connected(&url, Auth::Token("t0ken".into())).ping().await.unwrap_err());
        assert_eq!(e, "authentication failed: Invalid Credentials");
    }

    #[tokio::test]
    async fn an_expired_token_is_renewed_once() {
        let signed = AtomicUsize::new(0);
        let (url, _) = serve(move |r: &Request| match (r.line.as_str(), r.header("authorization")) {
            ("POST /", _) => reply(200, json!({ "access_token": format!("t{}", signed.fetch_add(1, Ordering::SeqCst)), "expires_in": 3600 })),
            (_, Some("Bearer t1")) => reply(200, one("n", "1")),
            _ => reply(401, json!({ "error": { "message": "expired" } })),
        })
        .await;
        let person = Auth::Person { client_id: String::new(), client_secret: String::new(), refresh_token: String::new(), tokens: Url::parse(&url).unwrap() };
        assert_eq!(run(&mut connected(&url, person), "select 1").await.unwrap().row_count(), 1);
    }

    #[tokio::test]
    async fn cancel_stops_the_job_on_the_server() {
        // Before the answer that names the job, and while it runs.
        for (held, wait) in [(400, 100), (0, 400)] {
            let (url, seen) = serve(move |r: &Request| match r.line.as_str() {
                l if l.contains("/cancel") => reply(200, json!({ "kind": "bigquery#jobCancelResponse" })),
                l if l.starts_with("POST") && r.json()["query"] == "select 1" => reply(200, one("n", "1")),
                l => Reply { after: Duration::from_millis(if l.starts_with("POST") { held } else { 0 }), ..reply(200, job(json!({ "jobComplete": false }))) },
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
            let canceled: Vec<Request> = seen.lock().unwrap().iter().filter(|r| r.line.contains("/cancel")).cloned().collect();
            assert_eq!(canceled.len(), 1);
            assert_eq!(canceled[0].line, "POST /bigquery/v2/projects/proj-1/jobs/j1/cancel?location=southamerica-east1");
            assert_eq!(canceled[0].header("content-length"), Some("0"), "Google refuses a POST without a length");
            assert_eq!(run(&mut c, "select 1").await.unwrap().row_count(), 1);
        }
    }

    #[tokio::test]
    async fn errors_and_counts_come_from_the_server() {
        let busy = AtomicUsize::new(0);
        let (url, seen) = serve(move |r: &Request| match r.json()["query"].as_str().unwrap_or_default() {
            "select a" => reply(400, json!({ "error": { "code": 400, "message": "Unrecognized name: a at [1:8]", "errors": [{ "reason": "invalidQuery" }] } })),
            "merge" => reply(200, job(json!({ "dmlStats": { "insertedRowCount": "2", "deletedRowCount": "3" } }))),
            "create table t as select 1 as x" => reply(200, job(json!({ "statementType": "CREATE_TABLE_AS_SELECT", "schema": { "fields": [{ "name": "x", "type": "INTEGER" }] } }))),
            _ if busy.fetch_add(1, Ordering::SeqCst) < 2 => reply(403, json!({ "error": { "message": "slow down", "errors": [{ "reason": "rateLimitExceeded" }] } })),
            _ => reply(200, job(json!({ "numDmlAffectedRows": "4" }))),
        })
        .await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        assert_eq!(run(&mut c, "select a").await.unwrap_err().to_string(), "Unrecognized name: a at [1:8]");
        assert_eq!(run(&mut c, "merge").await.unwrap().rows_affected(), Some(5));
        let created = run(&mut c, "create table t as select 1 as x").await.unwrap();
        assert_eq!((created.rows_affected(), created.has_columns()), (None, false));
        assert_eq!(run(&mut c, "update").await.unwrap().rows_affected(), Some(4));
        let ids: Vec<Value> = seen.lock().unwrap()[3..].iter().map(|r| r.json()["requestId"].clone()).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids[0].is_string() && ids.iter().all(|i| *i == ids[0]), "the same request id: {ids:?}");
    }

    #[tokio::test]
    async fn read_only_runs_only_what_the_server_calls_a_query() {
        let (url, seen) = serve(|r: &Request| {
            let body = r.json();
            let sql = body["query"].as_str().unwrap_or_default().to_string();
            match (r.line.ends_with("/jobs"), sql.as_str()) {
                (true, _) => reply(200, json!({ "statistics": { "query": { "statementType": if body.to_string().contains("untold") { "INSERT" } else { "SELECT" } } } })),
                (_, "from t |> insert into u") => reply(200, job(json!({ "statementType": "INSERT" }))),
                (_, "select 1") if body["dryRun"] == true => reply(200, job(json!({ "statementType": "SELECT" }))),
                (_, "select 1") => reply(200, one("n", "1")),
                _ => reply(200, job(json!({}))),
            }
        })
        .await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        c.read_only = true;
        assert_eq!(run(&mut c, "select 1").await.unwrap().row_count(), 1);
        for sql in ["from t |> insert into u", "select untold", "delete from t where true"] {
            assert!(run(&mut c, sql).await.unwrap_err().to_string().contains("read-only"), "{sql}");
        }
        let executed: Vec<Value> = seen.lock().unwrap().iter().map(Request::json).filter(|b| b["dryRun"] != true && b["configuration"]["dryRun"] != true).collect();
        assert_eq!(executed.len(), 1, "{executed:?}");
    }

    #[tokio::test]
    async fn explain_is_a_dry_run() {
        let (url, seen) = serve(|_| reply(200, json!({ "statementType": "SELECT", "totalBytesProcessed": "1500000", "schema": { "fields": [{ "name": "n", "type": "INTEGER" }] } }))).await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        let plan = c.explain("select n from t").await.unwrap().text;
        assert!(plan.contains("1.5 MB") && plan.contains("n INT64"), "{plan}");
        assert!(c.explain("select 1; delete from t").await.is_err());
        let seen = seen.lock().unwrap();
        assert_eq!((seen.len(), &seen[0].json()["dryRun"]), (1, &json!(true)));
    }

    #[tokio::test]
    async fn catalog_rows_become_metadata() {
        fn table(rows: &[&[&str]]) -> Reply {
            let rows: Vec<Value> = rows.iter().map(|r| json!({ "f": r.iter().map(|v| json!({ "v": v })).collect::<Vec<_>>() })).collect();
            reply(200, job(json!({ "schema": { "fields": [{ "name": "x", "type": "STRING" }] }, "rows": rows })))
        }
        let (url, seen) = serve(|r: &Request| {
            let sql = r.json()["query"].as_str().unwrap_or_default().to_string();
            if r.line.contains("/datasets?") {
                reply(200, json!({ "datasets": [{ "datasetReference": { "datasetId": "vendas" }, "location": "EU" }] }))
            } else if sql.contains(".TABLES ") {
                table(&[&["clientes", "BASE TABLE"], &["itens", "BASE TABLE"], &["v", "MATERIALIZED VIEW"]])
            } else if sql.contains(".COLUMNS ") {
                table(&[
                    &["clientes", "a", "NO", "INT64", "NULL"], &["clientes", "b", "NO", "INT64", "7"], &["itens", "x", "YES", "INT64", "NULL"],
                    &["itens", "y", "YES", "INT64", "NULL"], &["itens", "s", "YES", "STRUCT<p STRUCT<q INT64>>", "NULL"],
                ])
            } else if sql.contains(".COLUMN_FIELD_PATHS ") {
                table(&[&["itens", "s", "s", "STRUCT<p STRUCT<q INT64>>", "dados"], &["itens", "s", "s.p", "STRUCT<q INT64>", ""], &["itens", "s", "s.p.q", "INT64", "fim"]])
            } else if sql.contains(".TABLE_OPTIONS ") {
                table(&[&["itens", "\"os \\\"itens\\\"\""]])
            } else if sql.contains(".KEY_COLUMN_USAGE ") {
                table(&[
                    &["clientes", "clientes.pk$", "PRIMARY KEY", "a", ""], &["clientes", "clientes.pk$", "PRIMARY KEY", "b", ""],
                    &["itens", "itens.fk$1", "FOREIGN KEY", "x", "2"], &["itens", "itens.fk$1", "FOREIGN KEY", "y", "1"],
                ])
            } else if sql.contains(".CONSTRAINT_COLUMN_USAGE") {
                table(&[&["itens.fk$1", "vendas", "clientes", "a"], &["itens.fk$1", "vendas", "clientes", "b"]])
            } else if sql.contains(".ROUTINES ") {
                table(&[&["soma", "FUNCTION", "INT64"]])
            } else if sql.contains(".PARAMETERS ") {
                table(&[&["soma", "a", "INT64"], &["soma", "b", "INT64"]])
            } else {
                reply(400, json!({ "error": { "message": sql } }))
            }
        })
        .await;
        let mut c = connected(&url, Auth::Token("t0k".into()));
        let meta = c.introspect(&["vendas".into()]).await.unwrap().remove(0);
        let [customers, items, view] = &meta.relations[..] else { panic!("{:?}", meta.relations) };
        assert_eq!(customers.primary_key(), ["a", "b"]);
        assert_eq!(customers.columns.iter().map(|c| c.default_value.as_deref()).collect::<Vec<_>>(), [None, Some("7")]);
        assert_eq!(view.kind, RelationKind::View);
        assert_eq!(items.description.as_deref(), Some("os \"itens\""));
        let target = |i: usize| items.columns[i].foreign_key_to.as_ref().map(|r| format!("{}.{}.{}", r.schema, r.table, r.column));
        assert_eq!((target(0), target(1)), (Some("vendas.clientes.b".into()), Some("vendas.clientes.a".into())));
        assert_eq!(items.columns[2].fields[0].fields[0].description.as_deref(), Some("fim"));
        assert_eq!((meta.functions[0].signature.as_str(), meta.functions[0].return_type.as_deref()), ("a INT64, b INT64", Some("INT64")));
        assert!(seen.lock().unwrap()[1..].iter().all(|r| r.json()["location"] == "EU"), "catalog queries run where the dataset is");
    }
}
