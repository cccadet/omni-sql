//! Firestore (Standard edition, Native mode) through its REST API, read-only.
//! SELECTs are read by `omni_sql::firestore`; nothing else runs.
//!
//! Google charges for every document read, so connecting and listing cost at
//! most one read, fields come from a few documents of one collection at a
//! time, and every query carries a limit.
//!
//! A plain `http://` address is taken as the emulator: no credentials are
//! sent to it. It asks for no composite indexes, unlike the service.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, DefinitionKind, DocValue, Driver, IndexMeta, OptionValue, Plan, PlanFormat,
    RelationKind, RelationMeta, ResultSet, RunWarning, SchemaMeta,
};
use omni_sql::firestore::{Aggregate, Filter, FirestoreQuery, Literal, NAME, field_path, firestore_query};
use reqwest::{Client, Method, Url};
use serde_json::{Map, Value, json};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::google::SignIn;
use crate::http::{Backoff, client, or_cancel, transport_error};

const GOOGLE_API: &str = "https://firestore.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/datastore";
const DEFAULT_DATABASE: &str = "(default)";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const ATTEMPTS: usize = 4;
/// Documents read to learn a collection's fields.
const SAMPLE_DOCS: usize = 20;
/// Documents asked for at first; later pages follow their size.
const FIRST_PAGE: usize = 100;
const MAX_PAGE: usize = 1000;
const PAGE_BYTES: usize = 4 << 20;
/// Documents are buffered to infer the columns; past this the result is
/// shown truncated.
const BUFFER_BYTES: usize = 16 << 20;
const BUFFER_DOCS: usize = 100_000;
/// Reads that ask for a confirmation, unless the connection says otherwise.
const WARN_READS: u64 = 10_000;
/// How long a count made before a query is used again.
const COUNT_AGE: Duration = Duration::from_secs(300);
/// A ping within this time of an answer costs no read.
const PING_AGE: Duration = Duration::from_secs(300);
const MAX_DEPTH: usize = 16;

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

// ───────────────────────── the API

/// An error the server answered.
#[derive(Debug)]
struct ServerError {
    status: u16,
    /// `FAILED_PRECONDITION`, `PERMISSION_DENIED`…
    code: String,
    message: String,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 401 {
            return write!(f, "authentication failed: {}", self.message);
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServerError {}

impl ServerError {
    /// Streamed calls answer their error inside a list.
    fn of(status: u16, body: &str) -> Self {
        let parsed: Value = serde_json::from_str(body).unwrap_or_default();
        let error = parsed.as_array().and_then(|a| a.iter().find(|v| !v["error"].is_null())).unwrap_or(&parsed)["error"].clone();
        let message = match text(&error, "message") {
            "" => format!("the server answered {status}"),
            m => m.to_string(),
        };
        Self { status, code: text(&error, "status").to_string(), message }
    }

    fn missing_index(&self) -> Option<RunWarning> {
        if self.code != "FAILED_PRECONDITION" || !self.message.to_lowercase().contains("index") {
            return None;
        }
        // Only Google's own pages are offered to open.
        let create_url = self
            .message
            .split_whitespace()
            .find(|w| ["https://console.firebase.google.com/", "https://console.cloud.google.com/"].iter().any(|p| w.starts_with(p)))
            .map(|w| w.trim_end_matches(['.', ',', ')']).to_string());
        Some(RunWarning::MissingIndex { message: self.message.clone(), create_url })
    }
}

struct Api {
    http: Client,
    base: Url,
    emulator: bool,
    project: String,
    database: String,
    sign_in: SignIn,
}

impl Api {
    fn new(params: &ConnectParams) -> Result<Self> {
        let config = &params.config;
        let bad = |s: &str| s.is_empty() || s.contains(['/', '?', '#']) || s.contains(char::is_whitespace);
        let project = config.endpoint.trim().to_string();
        if bad(&project) {
            bail!("invalid project: use the project id, such as my-project-123");
        }
        let option = |key: &str| config.option_str(key).map(str::trim).filter(|s| !s.is_empty());
        let database = option("database").unwrap_or(DEFAULT_DATABASE).to_string();
        if bad(&database) {
            bail!("invalid database: use its id, or leave it empty for (default)");
        }
        let address = match option("apiEndpoint") {
            None => GOOGLE_API.to_string(),
            Some(a) if a.contains("://") => a.to_string(),
            Some(a) if a.starts_with("localhost") || a.starts_with("127.0.0.1") => format!("http://{a}"),
            Some(a) => format!("https://{a}"),
        };
        let mut base = Url::parse(&address).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host()).context("invalid API address")?;
        if !base.username().is_empty() || base.password().is_some() {
            bail!("the API address cannot have a user or password");
        }
        base.set_query(None);
        base.set_fragment(None);
        base.set_path("");
        let emulator = base.scheme() == "http";
        let sign_in = if emulator { SignIn::none() } else { SignIn::choose(option("keyFile"), params.password.as_deref(), SCOPE)? };
        Ok(Self { http: client(false)?, base, emulator, project, database, sign_in })
    }

    /// `projects/…/databases/…/documents`, the start of every document's name.
    fn root(&self) -> String {
        format!("projects/{}/databases/{}/documents", self.project, self.database)
    }

    /// One request under the database. `path` segments are encoded. Also
    /// returns the size of the answer.
    async fn call(&self, method: Method, path: &[&str], query: &[(&str, &str)], body: Option<&Value>) -> Result<(Value, usize)> {
        let mut url = self.base.clone();
        url.path_segments_mut().map_err(|()| anyhow!("invalid API address"))?.pop_if_empty().extend(["v1", "projects", &self.project, "databases", &self.database]).extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut waits = Backoff::default();
        let mut renewed = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut request = self.http.request(method.clone(), url.clone()).timeout(REQUEST_TIMEOUT);
            if let Some(body) = body {
                request = request.json(body);
            }
            if self.emulator {
                // The emulator's own name for its administrator.
                request = request.bearer_auth("owner");
            } else if let Some(token) = self.sign_in.bearer(&self.http).await? {
                request = request.bearer_auth(token);
            }
            if let Some(project) = &self.sign_in.quota_project {
                request = request.header("x-goog-user-project", project);
            }
            let answer = match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    response.text().await.map(|body| (status, body))
                }
                Err(e) => Err(e),
            };
            match answer {
                Ok((status, body)) if status.is_success() => {
                    let value: Value = serde_json::from_str(&body).map_err(|_| anyhow!("the server's answer is not one of the Firestore API"))?;
                    if value.as_array().is_some_and(|a| a.iter().any(|v| !v["error"].is_null())) {
                        return Err(ServerError::of(status.as_u16(), &body).into());
                    }
                    return Ok((value, body.len()));
                }
                Ok((status, _)) if status == 401 && !renewed && self.sign_in.renews() => {
                    self.sign_in.expire().await;
                    renewed = true;
                }
                Ok((status, body)) => {
                    let busy = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504);
                    if !busy || attempt >= ATTEMPTS {
                        return Err(ServerError::of(status.as_u16(), &body).into());
                    }
                    waits.wait().await;
                }
                Err(_) if attempt < ATTEMPTS => waits.wait().await,
                Err(e) => return Err(transport_error(e)),
            }
        }
    }

    /// Calls `method` on the documents under `parent`.
    async fn documents(&self, parent: &[String], method: &str, body: &Value) -> Result<(Value, usize)> {
        let last = match parent.last() {
            Some(l) => format!("{l}:{method}"),
            None => format!("documents:{method}"),
        };
        let mut path = vec![];
        if let Some((_, before)) = parent.split_last() {
            path.push("documents");
            path.extend(before.iter().map(String::as_str));
        }
        path.push(&last);
        self.call(Method::POST, &path, &[], Some(body)).await
    }

    async fn collections(&self, page_size: usize, all: bool) -> Result<Vec<String>> {
        let mut out: Vec<String> = vec![];
        let mut token = String::new();
        loop {
            let mut body = json!({ "pageSize": page_size });
            if !token.is_empty() {
                body["pageToken"] = token.into();
            }
            let (page, _) = self.documents(&[], "listCollectionIds", &body).await?;
            let names = page["collectionIds"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string));
            let before = out.len();
            out.extend(names);
            token = text(&page, "nextPageToken").to_string();
            if !all || token.is_empty() || out.len() == before {
                return Ok(out);
            }
        }
    }

    // ───────── queries

    /// The value of a filter as the API takes it. Text compared with a
    /// document's name is a reference.
    fn value(&self, q: &FirestoreQuery, path: &[String], v: &Literal) -> Result<Value> {
        Ok(match v {
            Literal::List(l) => json!({ "arrayValue": { "values": l.iter().map(|v| self.value(q, path, v)).collect::<Result<Vec<_>>>()? } }),
            Literal::Text(t) if path[0] == NAME => json!({ "referenceValue": self.document_name(q, t)? }),
            _ if path[0] == NAME => bail!("{NAME} is a document's id: compare it with text"),
            Literal::Null => json!({ "nullValue": null }),
            Literal::Bool(b) => json!({ "booleanValue": b }),
            Literal::Int(i) => json!({ "integerValue": i.to_string() }),
            Literal::Double(d) => json!({ "doubleValue": d }),
            Literal::Text(t) => json!({ "stringValue": t }),
            Literal::Time(t) => json!({ "timestampValue": timestamp(t)? }),
        })
    }

    fn document_name(&self, q: &FirestoreQuery, id: &str) -> Result<String> {
        let path = if id.contains('/') {
            id.trim_start_matches('/').to_string()
        } else if q.group {
            bail!("in a collection group, compare {NAME} with the document's path, such as 'users/alice/orders/1'");
        } else {
            q.parent.iter().map(String::as_str).chain([q.collection.as_str(), id]).collect::<Vec<_>>().join("/")
        };
        if id.is_empty() || !path.split('/').count().is_multiple_of(2) || path.split('/').any(str::is_empty) {
            bail!("'{id}' is not a document's id or path");
        }
        Ok(format!("{}/{path}", self.root()))
    }

    fn filter(&self, q: &FirestoreQuery, f: &Filter) -> Result<Value> {
        let all = |op: &str, list: &[Filter]| -> Result<Value> {
            Ok(json!({ "compositeFilter": { "op": op, "filters": list.iter().map(|f| self.filter(q, f)).collect::<Result<Vec<_>>>()? } }))
        };
        match f {
            Filter::And(list) => all("AND", list),
            Filter::Or(list) => all("OR", list),
            Filter::Field { path, op, value } => Ok(json!({ "fieldFilter": { "field": { "fieldPath": field_path(path) }, "op": op, "value": self.value(q, path, value)? } })),
            Filter::Unary { path, op } => Ok(json!({ "unaryFilter": { "field": { "fieldPath": field_path(path) }, "op": op } })),
        }
    }

    /// Source and filter: what the counts share with the query itself.
    fn source(&self, q: &FirestoreQuery) -> Result<Value> {
        if let Some(database) = q.database.as_deref().filter(|d| *d != self.database) {
            bail!("this connection reads the database {}, not {database}", self.database);
        }
        let mut from = json!({ "collectionId": q.collection });
        if q.group {
            from["allDescendants"] = true.into();
        }
        let mut out = json!({ "from": [from] });
        if let Some(f) = &q.filter {
            out["where"] = self.filter(q, f)?;
        }
        Ok(out)
    }

    fn structured(&self, q: &FirestoreQuery, limit: Option<u64>) -> Result<Value> {
        let mut out = self.source(q)?;
        let order = q.full_order();
        if let Some(columns) = &q.columns {
            // The next page starts after the last document's ordered fields.
            let mut seen = HashSet::new();
            let paths = columns.iter().map(|c| &c.path).chain(order.iter().map(|(p, _)| p));
            let fields: Vec<Value> = paths.map(|p| field_path(p)).filter(|p| seen.insert(p.clone())).map(|p| json!({ "fieldPath": p })).collect();
            out["select"] = json!({ "fields": fields });
        }
        out["orderBy"] = order.iter().map(|(p, desc)| json!({ "field": { "fieldPath": field_path(p) }, "direction": if *desc { "DESCENDING" } else { "ASCENDING" } })).collect();
        if q.offset > 0 {
            out["offset"] = i32::try_from(q.offset).context("OFFSET is too large")?.into();
        }
        if let Some(limit) = limit {
            out["limit"] = limit.min(i32::MAX as u64).into();
        }
        Ok(out)
    }

    fn aggregation(&self, q: &FirestoreQuery) -> Result<Value> {
        let list = q.aggregates.iter().enumerate().map(|(i, a)| {
            let mut out = json!({ "alias": format!("a{i}") });
            out[a.kind] = match &a.path {
                Some(p) => json!({ "field": { "fieldPath": field_path(p) } }),
                None => json!({}),
            };
            out
        });
        Ok(json!({ "structuredQuery": self.source(q)?, "aggregations": list.collect::<Vec<_>>() }))
    }

    async fn aggregate(&self, q: &FirestoreQuery, body: Value) -> Result<Value> {
        let (answer, _) = self.documents(&q.parent, "runAggregationQuery", &json!({ "structuredAggregationQuery": body })).await?;
        let fields = answer.as_array().into_iter().flatten().map(|v| &v["result"]["aggregateFields"]).find(|f| f.is_object());
        fields.cloned().context("the server sent no aggregate")
    }

    /// Documents the filter matches, counting no further than `up_to`.
    async fn count(&self, q: &FirestoreQuery, up_to: Option<u64>) -> Result<u64> {
        let count = up_to.map_or(json!({}), |n| json!({ "upTo": n.to_string() }));
        let fields = self.aggregate(q, json!({ "structuredQuery": self.source(q)?, "aggregations": [{ "alias": "n", "count": count }] })).await?;
        text(&fields["n"], "integerValue").parse().context("the server sent no count")
    }

    /// Reads up to `wanted` documents, page by page, and stops at the
    /// buffer's size. Says whether more were left by that.
    async fn read(&self, q: &FirestoreQuery, wanted: usize) -> Result<(Vec<Doc>, bool)> {
        let mut docs: Vec<Doc> = vec![];
        let mut bytes = 0;
        let order = q.full_order();
        let mut body = self.structured(q, None)?;
        while docs.len() < wanted {
            let size = if docs.is_empty() { FIRST_PAGE } else { (PAGE_BYTES / (bytes / docs.len()).max(1)).clamp(10, MAX_PAGE) };
            let page = size.min(wanted - docs.len());
            body["limit"] = page.into();
            let (answer, length) = self.documents(&q.parent, "runQuery", &json!({ "structuredQuery": body })).await?;
            bytes += length;
            let before = docs.len();
            docs.extend(answer.as_array().into_iter().flatten().filter_map(|v| Doc::of(&v["document"])));
            let Some(last) = docs.last().filter(|_| docs.len() - before >= page) else { return Ok((docs, false)) };
            if docs.len() >= wanted {
                break;
            }
            if bytes >= BUFFER_BYTES {
                return Ok((docs, true));
            }
            let values = order.iter().map(|(p, _)| last.get(p).context("the server left out a field of the order")).collect::<Result<Vec<_>>>()?;
            body["startAt"] = json!({ "values": values, "before": false });
            // Applied by the first page.
            if let Some(b) = body.as_object_mut() {
                b.remove("offset");
            }
        }
        Ok((docs, false))
    }

    /// The indexes Firestore uses for `q`, planned without reading documents.
    async fn plan(&self, q: &FirestoreQuery) -> Result<Value> {
        let options = json!({ "analyze": false });
        let (answer, _) = if q.aggregates.is_empty() {
            self.documents(&q.parent, "runQuery", &json!({ "structuredQuery": self.structured(q, q.limit)?, "explainOptions": options })).await?
        } else {
            self.documents(&q.parent, "runAggregationQuery", &json!({ "structuredAggregationQuery": self.aggregation(q)?, "explainOptions": options })).await?
        };
        Ok(answer.as_array().into_iter().flatten().map(|v| &v["explainMetrics"]["planSummary"]).find(|p| p.is_object()).cloned().unwrap_or(Value::Null))
    }
}

/// `2024-01-31`, `2024-01-31 10:20[:30[.5]]`, with `Z`, an offset or neither
/// (UTC), as RFC 3339.
fn timestamp(t: &str) -> Result<String> {
    let t = t.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&t.replacen(' ', "T", 1)) {
        return Ok(d.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true));
    }
    let time = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"].iter().find_map(|f| chrono::NaiveDateTime::parse_from_str(&t.replacen(' ', "T", 1), f).ok());
    let time = time.or_else(|| chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0));
    let time = time.with_context(|| format!("'{t}' is not a timestamp such as 2024-01-31 10:20:30"))?;
    Ok(time.and_utc().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

// ───────────────────────── documents → rows

struct Doc {
    /// `projects/…/documents/users/alice`.
    name: String,
    fields: Map<String, Value>,
}

/// A document's path below the database.
fn short_name(name: &str) -> &str {
    name.split_once("/documents/").map_or(name, |(_, path)| path)
}

impl Doc {
    fn of(v: &Value) -> Option<Self> {
        Some(Self { name: v["name"].as_str()?.to_string(), fields: v["fields"].as_object().cloned().unwrap_or_default() })
    }

    /// The typed value at `path`; `None` when the document does not have it.
    fn get(&self, path: &[String]) -> Option<Value> {
        if path[0] == NAME {
            return Some(json!({ "referenceValue": self.name }));
        }
        let mut v = self.fields.get(&path[0])?;
        for name in &path[1..] {
            v = v["mapValue"]["fields"].get(name)?;
        }
        Some(v.clone())
    }

    /// Its id, or its path where ids of several collections mix.
    fn id(&self, group: bool) -> &str {
        let path = short_name(&self.name);
        if group { path } else { path.rsplit('/').next().unwrap_or(path) }
    }
}

/// The value inside `{"stringValue": …}` and its type's name.
fn typed(v: &Value) -> (&'static str, &Value) {
    const TYPES: [(&str, &str); 10] = [
        ("stringValue", "STRING"),
        ("integerValue", "INTEGER"),
        ("doubleValue", "DOUBLE"),
        ("booleanValue", "BOOLEAN"),
        ("timestampValue", "TIMESTAMP"),
        ("mapValue", "MAP"),
        ("arrayValue", "ARRAY"),
        ("referenceValue", "REFERENCE"),
        ("geoPointValue", "GEOPOINT"),
        ("bytesValue", "BYTES"),
    ];
    TYPES.iter().find_map(|(key, name)| v.get(key).map(|inner| (*name, inner))).unwrap_or(("NULL", &Value::Null))
}

fn elements(array: &Value) -> &[Value] {
    array["values"].as_array().map_or(&[], Vec::as_slice)
}

/// The type the values share: `T`, `T[]` for lists, `NUMBER` for mixed
/// numbers, `MIXED` otherwise. Nulls and missing fields don't count.
fn values_type(values: &[&Value], depth: usize) -> String {
    let present: Vec<(&str, &Value)> = values.iter().map(|v| typed(v)).filter(|(t, _)| *t != "NULL").collect();
    let Some((first, _)) = present.first() else { return "NULL".into() };
    if present.iter().all(|(t, _)| t == first) {
        if *first != "ARRAY" || depth >= MAX_DEPTH {
            return first.to_string();
        }
        let inner: Vec<&Value> = present.iter().flat_map(|(_, v)| elements(v)).collect();
        return match values_type(&inner, depth + 1).as_str() {
            "NULL" => "ARRAY".into(),
            t => format!("{t}[]"),
        };
    }
    if present.iter().all(|(t, _)| matches!(*t, "INTEGER" | "DOUBLE")) { "NUMBER".into() } else { "MIXED".into() }
}

fn kind_for(db_type: &str) -> Kind {
    match db_type {
        "INTEGER" => Kind::Int,
        "DOUBLE" => Kind::Float,
        "BOOLEAN" => Kind::Bool,
        _ => Kind::Text,
    }
}

/// A double is JSON's number, or the text `NaN`, `Infinity`, `-Infinity`.
fn double(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

/// The value as plain JSON, for nested maps and lists.
fn plain(v: &Value) -> Value {
    let (kind, inner) = typed(v);
    match kind {
        "INTEGER" => inner.as_str().and_then(|s| s.parse::<i64>().ok()).map_or(Value::Null, Value::from),
        "MAP" => inner["fields"].as_object().map(|f| f.iter().map(|(k, v)| (k.clone(), plain(v))).collect::<Map<_, _>>()).unwrap_or_default().into(),
        "ARRAY" => elements(inner).iter().map(plain).collect(),
        "REFERENCE" => short_name(inner.as_str().unwrap_or_default()).into(),
        _ => inner.clone(),
    }
}

fn cell(v: Option<&Value>) -> Val {
    let Some(v) = v else { return Val::Null };
    let (kind, inner) = typed(v);
    match kind {
        "NULL" => Val::Null,
        "INTEGER" => inner.as_str().and_then(|s| s.parse().ok()).map_or(Val::Null, Val::Int),
        "DOUBLE" => double(inner).map_or(Val::Null, Val::Float),
        "BOOLEAN" => Val::Bool(inner.as_bool().unwrap_or_default()),
        _ => match plain(v) {
            Value::String(s) => Val::Text(s),
            other => Val::Text(other.to_string()),
        },
    }
}

/// A value as a tree with its types, for the document view.
fn doc_value(v: &Value) -> DocValue {
    let (kind, inner) = typed(v);
    let scalar = |text: String, kind| DocValue::Scalar { text, kind };
    match kind {
        "MAP" => DocValue::Object(inner["fields"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), doc_value(v))).collect()),
        "ARRAY" => DocValue::Array(elements(inner).iter().map(doc_value).collect()),
        "NULL" => scalar("null".into(), "null"),
        "STRING" => scalar(inner.to_string(), "String"),
        "INTEGER" => scalar(inner.as_str().unwrap_or_default().into(), "Integer"),
        "DOUBLE" => scalar(double(inner).unwrap_or_default().to_string(), "Double"),
        "BOOLEAN" => scalar(inner.to_string(), "Boolean"),
        "TIMESTAMP" => scalar(inner.as_str().unwrap_or_default().into(), "Timestamp"),
        "REFERENCE" => scalar(short_name(inner.as_str().unwrap_or_default()).into(), "Reference"),
        "BYTES" => scalar(inner.as_str().unwrap_or_default().into(), "Bytes"),
        _ => scalar(inner.to_string(), "GeoPoint"),
    }
}

/// The fields of the documents, in the order they appear.
fn field_names(docs: &[Doc]) -> Vec<&String> {
    let mut seen = HashSet::new();
    docs.iter().flat_map(|d| d.fields.keys()).filter(|k| seen.insert(*k)).collect()
}

fn write_documents(q: &FirestoreQuery, docs: &[Doc], out: &ResultSet) {
    let columns: Vec<(String, Vec<String>)> = match &q.columns {
        Some(c) => c.iter().map(|c| (c.name.clone(), c.path.clone())).collect(),
        None if docs.is_empty() => vec![(NAME.into(), vec![NAME.into()])],
        None => std::iter::once(NAME.to_string()).chain(field_names(docs).into_iter().cloned()).map(|n| (n.clone(), vec![n])).collect(),
    };
    let values: Vec<Vec<Option<Value>>> = columns.iter().map(|(_, p)| docs.iter().map(|d| d.get(p)).collect()).collect();
    let is_id: Vec<bool> = columns.iter().map(|(_, p)| p[0] == NAME).collect();
    let specs: Vec<ColSpec> = columns
        .iter()
        .zip(&values)
        .zip(&is_id)
        .map(|(((name, _), values), id)| {
            let db_type = if *id { "STRING".into() } else { values_type(&values.iter().flatten().collect::<Vec<_>>(), 0) };
            ColSpec { name: name.clone(), kind: kind_for(&db_type), db_type }
        })
        .collect();
    let mut w = BatchWriter::new(out, &specs);
    for (row, d) in docs.iter().enumerate() {
        let cells = values.iter().zip(&is_id).map(|(v, id)| if *id { Val::Text(d.id(q.group).to_string()) } else { cell(v[row].as_ref()) });
        if !w.push_row(cells) {
            break;
        }
    }
}

fn sampled_columns(docs: &[Doc]) -> Vec<ColumnMeta> {
    let column = |name: &str, data_type: String, nullable: bool| ColumnMeta {
        name: name.into(),
        data_type,
        nullable,
        is_primary_key: name == NAME,
        default_value: None,
        description: None,
        foreign_key_to: None,
        fields: vec![],
    };
    let fields = field_names(docs).into_iter().map(|name| {
        let values: Vec<&Value> = docs.iter().filter_map(|d| d.fields.get(name)).collect();
        let nullable = values.len() < docs.len() || values.iter().any(|v| typed(v).0 == "NULL");
        column(name, values_type(&values, 0), nullable)
    });
    std::iter::once(column(NAME, "STRING".into(), false)).chain(fields).collect()
}

fn aggregate_row(aggregates: &[Aggregate], fields: &Value, out: &ResultSet) {
    let values: Vec<&Value> = (0..aggregates.len()).map(|i| &fields[format!("a{i}")]).collect();
    let specs: Vec<ColSpec> = aggregates
        .iter()
        .zip(&values)
        .map(|(a, v)| {
            let db_type = values_type(&[*v], 0);
            ColSpec { name: a.name.clone(), kind: kind_for(&db_type), db_type }
        })
        .collect();
    BatchWriter::new(out, &specs).push_row(values.iter().map(|v| cell(Some(v))));
}

// ───────────────────────── the connection

pub struct FirestoreDriver;

#[async_trait]
impl Driver for FirestoreDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let api = Api::new(params)?;
        let config = &params.config;
        let warn_reads = match config.options.get("warnReads") {
            Some(OptionValue::Number(n)) => Some(format!("{n:.0}")),
            Some(OptionValue::Text(t)) => Some(t.trim().to_string()).filter(|t| !t.is_empty()),
            _ => None,
        };
        let warn_reads = match warn_reads {
            Some(n) => n.parse().ok().filter(|n| *n > 0).with_context(|| format!("invalid number of documents to warn from: {n}"))?,
            None => WARN_READS,
        };
        // Signs in; the first request says whether the database is there.
        if !api.emulator {
            api.sign_in.bearer(&api.http).await?;
        }
        Ok(Box::new(FirestoreConnection {
            api,
            warn_reads,
            checks: config.option_bool("costChecks").unwrap_or(true),
            answered: None,
            planned: HashSet::new(),
            counts: HashMap::new(),
        }))
    }
}

struct FirestoreConnection {
    api: Api,
    warn_reads: u64,
    /// Whether checks before a query may read (`costChecks`).
    checks: bool,
    /// When the server last answered.
    answered: Option<Instant>,
    /// Shapes of queries whose indexes exist.
    planned: HashSet<String>,
    /// Counts made before a query, by its filter.
    counts: HashMap<String, (Instant, u64)>,
}

impl FirestoreConnection {
    async fn run(&self, q: &FirestoreQuery, out: &ResultSet) -> Result<()> {
        if !q.aggregates.is_empty() {
            let fields = self.api.aggregate(q, self.api.aggregation(q)?).await?;
            aggregate_row(&q.aggregates, &fields, out);
            return Ok(());
        }
        let limit = q.limit.map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX));
        let kept = out.max_rows().min(BUFFER_DOCS);
        // One document more than the Row limit says whether more exist.
        let (mut docs, mut more) = self.api.read(q, limit.min(kept.saturating_add(1))).await?;
        let read = docs.len() as u64 + q.offset;
        if docs.len() > kept {
            docs.truncate(kept);
            more = true;
        }
        write_documents(q, &docs, out);
        let shown = out.row_count().min(docs.len());
        out.set_documents(
            docs[..shown]
                .iter()
                .map(|d| {
                    let id = DocValue::Scalar { text: d.id(q.group).to_string(), kind: "Id" };
                    DocValue::Object(std::iter::once((NAME.to_string(), id)).chain(d.fields.iter().map(|(k, v)| (k.clone(), doc_value(v)))).collect())
                })
                .collect(),
        );
        if more {
            out.mark_truncated();
            // The grid already tells about the Row limit.
            if docs.len() < out.max_rows() {
                out.add_message(format!("Showing the first {} documents; add a filter or select fewer fields.", docs.len()));
            }
        }
        out.add_message(format!("Documents read: {read}"));
        if q.order.iter().any(|(p, _)| p[0] != NAME) {
            out.add_message("Documents without the fields of ORDER BY are left out.");
        }
        if docs.is_empty() && q.filter.as_ref().is_some_and(Filter::compares_date_text) {
            out.add_message("Text never equals a timestamp: for a timestamp field, write TIMESTAMP '2024-01-31 10:20:30'.");
        }
        Ok(())
    }

    /// An empty query on a whole collection of the catalog.
    fn collection(&self, schema: &str, table: &str) -> Result<FirestoreQuery> {
        if schema != self.api.database {
            bail!("this connection reads the database {}, not {schema}", self.api.database);
        }
        Ok(FirestoreQuery {
            database: None,
            parent: vec![],
            collection: table.into(),
            group: false,
            columns: None,
            aggregates: vec![],
            filter: None,
            order: vec![],
            limit: None,
            offset: 0,
        })
    }

    fn done<T>(&mut self, r: Result<T>) -> Result<T> {
        self.answered = r.is_ok().then(Instant::now);
        r
    }
}

#[async_trait]
impl Connection for FirestoreConnection {
    async fn ping(&mut self) -> Result<()> {
        // Requests are independent: a recent answer is as good as another read.
        if self.answered.is_some_and(|at| at.elapsed() < PING_AGE) {
            return Ok(());
        }
        let r = self.api.collections(1, false).await.map(|_| ());
        self.done(r)
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let q = firestore_query(sql).map_err(|e| anyhow!(e))?;
        // Dropping the request is all there is to stop: pages are small.
        let r = or_cancel(cancel, self.run(&q, out), async || {}).await;
        // The server refusing one query does not mean it is gone.
        if r.is_ok() {
            self.answered = Some(Instant::now());
        }
        r
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        self.ping().await?;
        Ok(vec![self.api.database.clone()])
    }

    /// The collections, without fields: reading them costs, so `sample` does
    /// it for one collection when asked.
    async fn introspect(&mut self, _schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let r = self.api.collections(300, true).await;
        let mut names = self.done(r)?;
        names.sort();
        let relations = names
            .into_iter()
            .map(|name| RelationMeta { name, kind: RelationKind::Table, description: None, columns: vec![], constraints: vec![], stats: None })
            .collect();
        Ok(vec![SchemaMeta { name: self.api.database.clone(), relations, functions: vec![] }])
    }

    async fn sample(&mut self, schema: &str, table: &str) -> Result<Vec<ColumnMeta>> {
        let q = self.collection(schema, table)?;
        let r = self.api.read(&q, SAMPLE_DOCS).await;
        Ok(sampled_columns(&self.done(r)?.0))
    }

    async fn count_rows(&mut self, schema: &str, table: &str) -> Result<u64> {
        let q = self.collection(schema, table)?;
        let r = self.api.count(&q, None).await;
        self.done(r)
    }

    /// The composite indexes: Firestore keeps one per field by itself.
    async fn indexes(&mut self, _schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let mut out = vec![];
        let mut token = String::new();
        loop {
            let mut query = vec![("pageSize", "100")];
            if !token.is_empty() {
                query.push(("pageToken", &token));
            }
            let (page, _) = self.api.call(Method::GET, &["collectionGroups", table, "indexes"], &query, None).await?;
            for index in page["indexes"].as_array().into_iter().flatten() {
                let columns = index["fields"].as_array().into_iter().flatten().filter(|f| text(f, "fieldPath") != NAME).map(|f| {
                    let suffix = match (text(f, "order"), text(f, "arrayConfig")) {
                        ("DESCENDING", _) => " DESC",
                        (_, "CONTAINS") => " CONTAINS",
                        _ => "",
                    };
                    format!("{}{suffix}", text(f, "fieldPath"))
                });
                let id = text(index, "name").rsplit('/').next().unwrap_or_default();
                let state = match text(index, "state") {
                    "READY" | "" => String::new(),
                    state => format!(" ({})", state.to_lowercase()),
                };
                out.push(IndexMeta { name: format!("{id}{state}"), unique: false, primary: false, columns: columns.collect() });
            }
            token = text(&page, "nextPageToken").to_string();
            if token.is_empty() {
                return Ok(out);
            }
        }
    }

    async fn definition(&mut self, _kind: DefinitionKind, _schema: &str, _name: &str) -> Result<String> {
        bail!("Firestore collections have no SQL definition")
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let q = firestore_query(sql).map_err(|e| anyhow!(e))?;
        let plan = self.api.plan(&q).await?;
        let query = if q.aggregates.is_empty() { self.api.structured(&q, q.limit)? } else { self.api.aggregation(&q)? };
        let plan = if plan.is_null() { "the server sent no plan".into() } else { plan };
        Ok(Plan { format: PlanFormat::Json, text: serde_json::to_string_pretty(&json!({ "plan": plan, "query": query }))? })
    }

    async fn preflight(&mut self, sql: &str, max_rows: usize, known_rows: Option<u64>) -> Result<Vec<RunWarning>> {
        // What cannot be read fails when it runs, with its reason.
        let Ok(q) = firestore_query(sql) else { return Ok(vec![]) };
        let mut out = vec![];
        if self.checks && q.may_need_index() && !self.planned.contains(&q.shape()) {
            match self.api.plan(&q).await {
                Ok(_) => {
                    self.planned.insert(q.shape());
                }
                Err(e) => match e.downcast_ref::<ServerError>().and_then(ServerError::missing_index) {
                    Some(warning) => return Ok(vec![warning]),
                    // The query itself will tell.
                    None => tracing::debug!("cannot plan the Firestore query: {e:#}"),
                },
            }
        }
        if !q.aggregates.is_empty() {
            return Ok(out);
        }
        // What the run reads at most.
        let kept = max_rows.min(BUFFER_DOCS) as u64 + 1;
        let most = q.limit.unwrap_or(u64::MAX).min(kept).saturating_add(q.offset);
        if most < self.warn_reads {
            return Ok(out);
        }
        let found = match known_rows.filter(|n| q.filter.is_none() && *n >= self.warn_reads) {
            Some(n) => n,
            None if !self.checks => return Ok(out),
            None => {
                let key = format!("{} {:?} {:?}", q.shape(), q.parent, q.filter);
                self.counts.retain(|_, (at, _)| at.elapsed() < COUNT_AGE);
                match self.counts.get(&key) {
                    Some((_, n)) => *n,
                    None => {
                        let n = self.api.count(&q, Some(self.warn_reads)).await?;
                        self.counts.insert(key, (Instant::now(), n));
                        n
                    }
                }
            }
        };
        if found >= self.warn_reads {
            out.push(RunWarning::ManyReads { at_least: found.min(most) });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Auth;
    use crate::jwt::testing::{Reply, Request, reply, serve};
    use omni_core::{ConnectionConfig, Dialect, ResultState};
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<Request>>>;

    /// A connection to a server that behaves as the real service.
    async fn connected(options: &[(&str, OptionValue)], answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> (FirestoreConnection, Seen) {
        let (url, seen) = serve(answer).await;
        let mut config = ConnectionConfig::new(Dialect::Firestore);
        config.endpoint = "proj-1".into();
        config.options.insert("apiEndpoint".into(), OptionValue::Text(url));
        for (key, value) in options {
            config.options.insert(key.to_string(), value.clone());
        }
        let mut api = Api::new(&ConnectParams { config: config.clone(), password: None }).unwrap();
        api.emulator = false;
        api.sign_in = SignIn::new(Auth::Token("t0k".into()), None, SCOPE);
        let checks = config.option_bool("costChecks").unwrap_or(true);
        (FirestoreConnection { api, warn_reads: 1000, checks, answered: None, planned: HashSet::new(), counts: HashMap::new() }, seen)
    }

    fn document(id: usize) -> Value {
        json!({ "document": { "name": format!("projects/proj-1/databases/(default)/documents/t/d{id:04}"), "fields": { "n": { "integerValue": id.to_string() } } } })
    }

    #[test]
    fn values_keep_their_types() {
        let show = |v: Value| match cell(Some(&v)) {
            Val::Text(t) => t,
            other => format!("{other:?}"),
        };
        assert_eq!(show(json!({ "integerValue": "9223372036854775807" })), "Int(9223372036854775807)");
        assert_eq!(show(json!({ "doubleValue": "-Infinity" })), "Float(-inf)");
        assert_eq!(show(json!({ "nullValue": null })), "Null");
        assert_eq!(show(json!({ "referenceValue": "projects/p/databases/(default)/documents/users/ana" })), "users/ana");
        let nested = json!({ "mapValue": { "fields": { "a": { "arrayValue": { "values": [{ "integerValue": "9007199254740993" }, { "mapValue": {} }] } }, "e": { "arrayValue": {} } } } });
        assert_eq!(show(nested), r#"{"a":[9007199254740993,{}],"e":[]}"#);
        let (i, d, s) = (json!({ "integerValue": "1" }), json!({ "doubleValue": 1.5 }), json!({ "stringValue": "x" }));
        assert_eq!((values_type(&[&i, &d], 0), values_type(&[&i, &s], 0)), ("NUMBER".into(), "MIXED".into()));
        assert_eq!(values_type(&[&json!({ "arrayValue": { "values": [s] } }), &json!({ "nullValue": null })], 0), "STRING[]");
    }

    #[test]
    fn timestamps_without_an_offset_are_utc() {
        for (given, sent) in [
            ("2024-02-29", "2024-02-29T00:00:00Z"),
            ("2024-02-29 10:11", "2024-02-29T10:11:00Z"),
            ("2024-02-29 10:11:12.5", "2024-02-29T10:11:12.500Z"),
            ("2024-02-29T10:11:12-03:00", "2024-02-29T13:11:12Z"),
        ] {
            assert_eq!(timestamp(given).unwrap(), sent);
        }
        assert!(timestamp("yesterday").is_err());
    }

    #[tokio::test]
    async fn pages_continue_after_the_last_document_and_stop_at_the_row_limit() {
        let (mut c, seen) = connected(&[], |r| {
            let q = &r.json()["structuredQuery"];
            let after = q["startAt"]["values"][0]["integerValue"].as_str().map_or(0, |n| n.parse::<usize>().unwrap() + 1);
            let limit = q["limit"].as_u64().unwrap() as usize;
            reply(200, (after..after + limit).map(document).collect())
        })
        .await;
        let out = ResultSet::with_budget("", usize::MAX, 150);
        c.execute("SELECT * FROM t ORDER BY n LIMIT 5000", &out, &CancellationToken::new()).await.unwrap();
        assert_eq!((out.row_count(), out.state()), (150, ResultState::Truncated));
        assert_eq!((out.cell_text(149, 0).as_deref(), out.cell_text(149, 1).as_deref()), (Some("d0149"), Some("149")));
        assert!(out.messages().contains(&"Documents read: 151".to_string()), "{:?}", out.messages());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].line, "POST /v1/projects/proj-1/databases/(default)/documents:runQuery");
        let second = seen[1].json()["structuredQuery"].clone();
        assert_eq!((&second["limit"], &second["startAt"]["before"]), (&json!(51), &json!(false)));
        assert_eq!(second["startAt"]["values"][1]["referenceValue"], "projects/proj-1/databases/(default)/documents/t/d0099");
    }

    #[tokio::test]
    async fn a_missing_index_is_found_once_per_shape_before_running() {
        let missing = Arc::new(Mutex::new(true));
        let state = missing.clone();
        let (mut c, seen) = connected(&[], move |r| {
            assert_eq!(r.json()["explainOptions"]["analyze"], json!(false), "nothing runs");
            if *state.lock().unwrap() {
                let message = "The query requires an index. You can create it here: https://console.firebase.google.com/v1/r/project/p/firestore/indexes?create_composite=abc";
                return reply(400, json!([{ "error": { "code": 400, "status": "FAILED_PRECONDITION", "message": message } }]));
            }
            reply(200, json!([{ "explainMetrics": { "planSummary": { "indexesUsed": [{}] } } }]))
        })
        .await;
        let sql = "SELECT * FROM t WHERE a = 1 ORDER BY b LIMIT 10";
        let found = c.preflight(sql, 500, None).await.unwrap();
        assert!(matches!(&found[..], [RunWarning::MissingIndex { create_url: Some(u), .. }] if u.ends_with("create_composite=abc")), "{found:?}");
        *missing.lock().unwrap() = false;
        assert!(c.preflight(sql, 500, None).await.unwrap().is_empty());
        assert!(c.preflight("SELECT * FROM t WHERE a = 2 ORDER BY b LIMIT 10", 500, None).await.unwrap().is_empty());
        assert_eq!(seen.lock().unwrap().len(), 2, "the shape was planned already");

        let other = ServerError { status: 400, code: "FAILED_PRECONDITION".into(), message: "needs an index: https://evil.example/https://console.firebase.google.com/".into() };
        assert!(matches!(other.missing_index(), Some(RunWarning::MissingIndex { create_url: None, .. })));
    }

    #[tokio::test]
    async fn large_reads_are_counted_only_when_they_are_possible() {
        let answer = |r: &Request| {
            let up_to = r.json()["structuredAggregationQuery"]["aggregations"][0]["count"]["upTo"].clone();
            reply(200, json!([{ "result": { "aggregateFields": { "n": { "integerValue": up_to } } } }]))
        };
        let (mut c, seen) = connected(&[], answer).await;
        for sql in ["SELECT * FROM t LIMIT 100", "SELECT COUNT(*) FROM t", "DELETE FROM t"] {
            assert!(c.preflight(sql, 50_000, None).await.unwrap().is_empty(), "{sql}");
        }
        assert!(c.preflight("SELECT * FROM t", 500, None).await.unwrap().is_empty(), "the Row limit bounds it");
        assert_eq!(c.preflight("SELECT * FROM t", 50_000, Some(8000)).await.unwrap(), [RunWarning::ManyReads { at_least: 8000 }]);
        assert!(seen.lock().unwrap().is_empty(), "nothing was read so far");
        for _ in 0..2 {
            assert_eq!(c.preflight("SELECT * FROM t WHERE n > 1", 50_000, None).await.unwrap(), [RunWarning::ManyReads { at_least: 1000 }]);
        }
        assert_eq!(seen.lock().unwrap().len(), 1, "the count is used again");

        let (mut off, seen) = connected(&[("costChecks", OptionValue::Bool(false))], answer).await;
        assert!(off.preflight("SELECT * FROM t WHERE a = 1 ORDER BY b", 50_000, None).await.unwrap().is_empty());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn errors_come_from_the_server() {
        let (mut c, _) = connected(&[], |_| reply(403, json!({ "error": { "code": 403, "status": "PERMISSION_DENIED", "message": "Missing or insufficient permissions." } }))).await;
        let e = c.ping().await.unwrap_err();
        assert_eq!(format!("{e:#}"), "Missing or insufficient permissions.");
        let e = c.execute("SELECT * FROM other.t", &ResultSet::new(""), &CancellationToken::new()).await.unwrap_err();
        assert!(format!("{e:#}").contains("(default)"), "{e:#}");
    }
}
