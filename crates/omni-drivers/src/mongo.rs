//! MongoDB through the official `mongodb` driver. Queries are Extended JSON
//! envelopes (`{"database", "collection", "operation", ...}`), never
//! JavaScript. Results become one row per document: top-level fields are
//! columns, their types are inferred from the returned values, and nested
//! values are shown as relaxed Extended JSON.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use futures::TryStreamExt;
use mongodb::bson::{Bson, Document, doc};
use mongodb::options::{ClientOptions, Credential};
use mongodb::results::CollectionType;
use mongodb::{Client, Collection};
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, DefinitionKind, DocValue, Driver, IndexMeta, Plan, PlanFormat,
    RelationKind, RelationMeta, ResultSet, SchemaMeta,
};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};

const OPERATIONS: [&str; 7] = ["find", "aggregate", "insertOne", "updateOne", "updateMany", "deleteOne", "deleteMany"];
const FIELDS: [&str; 9] = ["database", "collection", "operation", "filter", "projection", "sort", "pipeline", "document", "update"];
const MAX_TIME: Duration = Duration::from_secs(60);
/// Documents are buffered to infer the columns; past this the result is
/// shown truncated.
const BUFFER_BYTES: usize = 16 * 1024 * 1024;
const BUFFER_DOCS: usize = 100_000;
const SAMPLE_DOCS: i64 = 100;
const MAX_DEPTH: usize = 16;

pub struct MongoDriver;

#[async_trait]
impl Driver for MongoDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let config = &params.config;
        let uri = config.endpoint.trim();
        if !uri.starts_with("mongodb://") && !uri.starts_with("mongodb+srv://") {
            bail!("MongoDB needs a mongodb:// or mongodb+srv:// URI");
        }
        let authority = uri.split_once("://").map(|(_, r)| r.split(['/', '?']).next().unwrap_or_default()).unwrap_or_default();
        if authority.contains('@') {
            bail!("Put the user and password in the connection fields, not in the URI");
        }
        if params.password.as_deref().is_some_and(|p| !p.is_empty()) && config.user.is_empty() {
            bail!("MongoDB needs a user when a password is set");
        }
        let mut options = ClientOptions::parse(uri).await.context("Invalid MongoDB URI or connection options")?;
        options.server_selection_timeout = Some(Duration::from_secs(10));
        options.connect_timeout = Some(Duration::from_secs(10));
        options.app_name = Some("omni-sql".into());
        if !config.user.is_empty() {
            let mut credential = options.credential.take().unwrap_or_else(Credential::default);
            credential.username = Some(config.user.clone());
            credential.password = Some(params.password.clone().unwrap_or_default());
            options.credential = Some(credential);
        }
        let database = options.default_database.clone();
        let client = Client::with_options(options)?;
        let mut conn = MongoConnection { client, database: database.clone().unwrap_or_else(|| "test".into()), explicit: database.is_some() };
        conn.ping().await?;
        Ok(Box::new(conn))
    }
}

pub struct MongoConnection {
    client: Client,
    database: String,
    /// The URI names a database: list only it (works without listDatabases).
    explicit: bool,
}

/// A parsed native query envelope.
#[derive(Debug)]
pub struct MongoQuery {
    pub database: Option<String>,
    pub collection: String,
    pub operation: String,
    pub filter: Document,
    pub projection: Option<Document>,
    pub sort: Option<Document>,
    pub pipeline: Vec<Document>,
    pub document: Option<Document>,
    pub update: Option<Document>,
}

/// Parses canonical or relaxed Extended JSON (ObjectId, dates, Decimal128
/// survive). Nothing is ever evaluated.
pub fn parse_query(text: &str) -> Result<MongoQuery> {
    let json: serde_json::Value =
        serde_json::from_str(text.trim().trim_end_matches(';')).map_err(|_| anyhow!("MongoDB queries must be valid Extended JSON"))?;
    let bson = Bson::try_from(json).map_err(|e| anyhow!("MongoDB queries must be valid Extended JSON: {e}"))?;
    let Bson::Document(mut q) = bson else { bail!("A MongoDB query is a JSON object") };
    if let Some(k) = q.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        bail!("Unsupported MongoDB query field `{k}`; use the row limit to bound results");
    }
    let text_field = |q: &Document, k: &str| -> Result<Option<String>> {
        match q.get(k) {
            None => Ok(None),
            Some(Bson::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
            Some(_) => bail!("MongoDB `{k}` must be a non-empty string"),
        }
    };
    let collection = text_field(&q, "collection")?;
    let operation = text_field(&q, "operation")?;
    let (Some(collection), Some(operation)) = (collection, operation.filter(|o| OPERATIONS.contains(&o.as_str()))) else {
        bail!("Specify collection and operation ({})", OPERATIONS.join(", "));
    };
    let database = text_field(&q, "database")?;
    let mut object = |k: &str| -> Result<Option<Document>> {
        match q.remove(k) {
            None => Ok(None),
            Some(Bson::Document(d)) => Ok(Some(d)),
            Some(_) => bail!("MongoDB `{k}` must be an object"),
        }
    };
    let filter = object("filter")?.unwrap_or_default();
    let projection = object("projection")?;
    let sort = object("sort")?;
    let document = object("document")?;
    let update = object("update")?;
    if let Some(sort) = &sort {
        for (field, v) in sort {
            let n = match v {
                Bson::Int32(i) => *i as f64,
                Bson::Int64(i) => *i as f64,
                Bson::Double(d) => *d,
                _ => bail!("MongoDB sort directions must be numeric"),
            };
            if n != 1.0 && n != -1.0 {
                bail!("MongoDB sort direction for `{field}` must be 1 or -1");
            }
        }
    }
    let has_pipeline = q.contains_key("pipeline");
    let pipeline = match q.remove("pipeline") {
        None => vec![],
        Some(Bson::Array(stages)) => stages
            .into_iter()
            .map(|s| match s {
                Bson::Document(d) => Ok(d),
                _ => Err(anyhow!("MongoDB pipeline stages must be objects")),
            })
            .collect::<Result<_>>()?,
        Some(_) => bail!("MongoDB pipeline must be an array of stages"),
    };
    if operation == "aggregate" && !has_pipeline {
        bail!("MongoDB aggregate requires an array of pipeline stages");
    }
    // Aggregation stays read-only; writes use the explicit operations.
    if pipeline.iter().any(|s| s.contains_key("$out") || s.contains_key("$merge")) {
        bail!("MongoDB aggregation stages $out and $merge are not supported");
    }
    if operation == "insertOne" && document.is_none() {
        bail!("insertOne requires document");
    }
    if operation.starts_with("update") && update.is_none() {
        bail!("{operation} requires update");
    }
    Ok(MongoQuery { database, collection, operation, filter, projection, sort, pipeline, document, update })
}

/// The error with a hint for the codes users hit most.
fn explain_error(e: mongodb::error::Error) -> anyhow::Error {
    use mongodb::error::{ErrorKind, WriteFailure};
    let code = match e.kind.as_ref() {
        ErrorKind::Command(c) => Some(c.code),
        ErrorKind::Write(WriteFailure::WriteError(w)) => Some(w.code),
        _ => None,
    };
    let hint = match code {
        Some(18) => Some("authentication failed; check user, password and authSource"),
        Some(13) => Some("permission denied; check the database permissions"),
        Some(11000) => Some("duplicate key; check _id and unique indexes"),
        Some(50) => Some("the query hit the 60 s time limit"),
        _ if matches!(e.kind.as_ref(), ErrorKind::ServerSelection { .. }) => {
            Some("server unavailable; check the URI, TLS and network access")
        }
        _ => None,
    };
    match hint {
        Some(h) => anyhow!("MongoDB {h} ({e})"),
        None => anyhow!("MongoDB: {e}"),
    }
}

async fn or_cancel<T>(cancel: &CancellationToken, f: impl Future<Output = mongodb::error::Result<T>>) -> Result<T> {
    tokio::select! {
        r = f => r.map_err(explain_error),
        _ = cancel.cancelled() => bail!("query cancelled"),
    }
}

impl MongoConnection {
    fn collection(&self, q: &MongoQuery) -> Collection<Document> {
        self.client.database(q.database.as_deref().unwrap_or(&self.database)).collection(&q.collection)
    }
}

#[async_trait]
impl Connection for MongoConnection {
    async fn ping(&mut self) -> Result<()> {
        self.client.database(&self.database).run_command(doc! { "ping": 1 }).await.map_err(explain_error)?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let q = parse_query(sql)?;
        let coll = self.collection(&q);
        match q.operation.as_str() {
            "find" | "aggregate" => {
                // One document more than the Row limit says whether more exist.
                let max_docs = out.max_rows().min(BUFFER_DOCS);
                let mut cursor = if q.operation == "find" {
                    let mut find = coll.find(q.filter.clone()).max_time(MAX_TIME);
                    if let Some(p) = q.projection.clone() {
                        find = find.projection(p);
                    }
                    if let Some(s) = q.sort.clone() {
                        find = find.sort(s);
                    }
                    find = find.limit(max_docs as i64 + 1);
                    or_cancel(cancel, async { find.await }).await?
                } else {
                    or_cancel(cancel, async { coll.aggregate(q.pipeline.clone()).max_time(MAX_TIME).await }).await?
                };
                let mut docs = vec![];
                let mut bytes = 0;
                let mut more = false;
                while let Some(d) = or_cancel(cancel, cursor.try_next()).await? {
                    if docs.len() >= max_docs || bytes > BUFFER_BYTES {
                        more = true;
                        break;
                    }
                    bytes += mongodb::bson::to_vec(&d).map(|b| b.len()).unwrap_or(0);
                    docs.push(d);
                }
                write_documents(&docs, out);
                // The document view shows the rows the grid kept.
                let kept = out.row_count().min(docs.len());
                out.set_documents(docs[..kept].iter().map(document_value).collect());
                if more {
                    out.mark_truncated();
                    // The grid already tells about the Row limit.
                    if docs.len() < out.max_rows() {
                        out.add_message(format!("Showing the first {} documents; refine the filter or add a projection.", docs.len()));
                    }
                }
            }
            "insertOne" => {
                let r = or_cancel(cancel, async { coll.insert_one(q.document.clone().unwrap_or_default()).await }).await?;
                out.set_rows_affected(1);
                out.add_message(format!("Inserted _id {}", cell_text(&r.inserted_id).unwrap_or_default()));
            }
            "updateOne" | "updateMany" => {
                let update = q.update.clone().unwrap_or_default();
                let r = if q.operation == "updateOne" {
                    or_cancel(cancel, async { coll.update_one(q.filter.clone(), update).await }).await?
                } else {
                    or_cancel(cancel, async { coll.update_many(q.filter.clone(), update).await }).await?
                };
                out.set_rows_affected(r.modified_count);
                out.add_message(format!("Matched {}, modified {}", r.matched_count, r.modified_count));
            }
            _ => {
                let r = if q.operation == "deleteOne" {
                    or_cancel(cancel, async { coll.delete_one(q.filter.clone()).await }).await?
                } else {
                    or_cancel(cancel, async { coll.delete_many(q.filter.clone()).await }).await?
                };
                out.set_rows_affected(r.deleted_count);
            }
        }
        Ok(())
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        if self.explicit {
            return Ok(vec![self.database.clone()]);
        }
        let names = self.client.list_database_names().authorized_databases(true).await.map_err(explain_error)?;
        Ok(names)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let databases = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        let mut out = vec![];
        for name in databases {
            let db = self.client.database(&name);
            let specs: Vec<_> = db.list_collections().await.map_err(explain_error)?.try_collect().await.map_err(explain_error)?;
            let mut relations = vec![];
            for spec in specs {
                let coll = db.collection::<Document>(&spec.name);
                let samples: Vec<Document> = coll
                    .find(doc! {})
                    .limit(SAMPLE_DOCS)
                    .max_time(Duration::from_secs(10))
                    .await
                    .map_err(explain_error)?
                    .try_collect()
                    .await
                    .map_err(explain_error)?;
                let mut names = vec!["_id".to_string()];
                for d in &samples {
                    for k in d.keys() {
                        if !names.contains(k) {
                            names.push(k.clone());
                        }
                    }
                }
                let docs: Vec<&Document> = samples.iter().collect();
                relations.push(RelationMeta {
                    name: spec.name.clone(),
                    kind: if matches!(spec.collection_type, CollectionType::View) { RelationKind::View } else { RelationKind::Table },
                    description: None,
                    columns: metadata_columns(&docs, &names, 0),
                    constraints: vec![],
                    stats: None,
                });
            }
            relations.sort_by(|a, b| a.name.cmp(&b.name));
            out.push(SchemaMeta { name, relations, functions: vec![] });
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let coll = self.client.database(schema).collection::<Document>(table);
        let models: Vec<_> = coll.list_indexes().await.map_err(explain_error)?.try_collect().await.map_err(explain_error)?;
        Ok(models
            .into_iter()
            .map(|m| {
                let name = m.options.as_ref().and_then(|o| o.name.clone()).unwrap_or_default();
                let primary = name == "_id_";
                IndexMeta {
                    unique: primary || m.options.as_ref().and_then(|o| o.unique).unwrap_or(false),
                    primary,
                    columns: m.keys.keys().cloned().collect(),
                    name,
                }
            })
            .collect())
    }

    async fn definition(&mut self, _kind: DefinitionKind, _schema: &str, _name: &str) -> Result<String> {
        bail!("MongoDB collections have no SQL definition")
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let q = parse_query(sql)?;
        let mut command = match q.operation.as_str() {
            "find" => {
                let mut c = doc! { "find": &q.collection, "filter": q.filter.clone() };
                if let Some(p) = &q.projection {
                    c.insert("projection", p.clone());
                }
                if let Some(s) = &q.sort {
                    c.insert("sort", s.clone());
                }
                c
            }
            "aggregate" => doc! { "aggregate": &q.collection, "pipeline": q.pipeline.clone(), "cursor": {} },
            _ => bail!("Explain requires find or aggregate"),
        };
        command.insert("maxTimeMS", MAX_TIME.as_millis() as i64);
        let db = self.client.database(q.database.as_deref().unwrap_or(&self.database));
        let plan = db.run_command(doc! { "explain": command, "verbosity": "queryPlanner" }).await.map_err(explain_error)?;
        let text = serde_json::to_string_pretty(&Bson::Document(plan).into_relaxed_extjson())?;
        Ok(Plan { format: PlanFormat::Json, text })
    }
}

// ───────── documents → rows

fn value_type(v: &Bson) -> &'static str {
    match v {
        Bson::ObjectId(_) => "OBJECTID",
        Bson::DateTime(_) => "TIMESTAMP",
        Bson::Int64(_) => "BIGINT",
        Bson::Int32(_) => "INTEGER",
        Bson::Double(_) => "DOUBLE",
        Bson::Decimal128(_) => "DECIMAL128",
        Bson::Binary(_) => "BINARY",
        Bson::String(_) | Bson::Symbol(_) => "VARCHAR",
        Bson::Boolean(_) => "BOOLEAN",
        _ => "JSON",
    }
}

/// The type the values share: `T`, `T[]` for lists, `NUMERIC` for mixed
/// numbers, `JSON` otherwise. Nulls and missing fields don't count.
fn values_type(values: &[&Bson], depth: usize) -> String {
    let present: Vec<&Bson> = values.iter().copied().filter(|v| !matches!(v, Bson::Null | Bson::Undefined)).collect();
    if present.is_empty() || depth >= MAX_DEPTH {
        return "JSON".into();
    }
    if present.iter().all(|v| matches!(v, Bson::Array(_))) {
        let inner: Vec<&Bson> = present.iter().flat_map(|v| v.as_array().into_iter().flatten()).collect();
        return format!("{}[]", values_type(&inner, depth + 1));
    }
    let first = value_type(present[0]);
    if present.iter().all(|v| value_type(v) == first) && !matches!(present[0], Bson::Array(_)) {
        return first.into();
    }
    if present.iter().all(|v| matches!(value_type(v), "INTEGER" | "BIGINT" | "DOUBLE" | "DECIMAL128")) {
        return "NUMERIC".into();
    }
    "JSON".into()
}

fn kind_for(db_type: &str) -> Kind {
    match db_type {
        "INTEGER" | "BIGINT" => Kind::Int,
        "DOUBLE" => Kind::Float,
        "BOOLEAN" => Kind::Bool,
        _ => Kind::Text,
    }
}

/// Grid text: ObjectId as hex, dates as ISO 8601 UTC, numbers with every
/// digit, nested values as relaxed Extended JSON.
fn cell_text(v: &Bson) -> Option<String> {
    Some(match v {
        Bson::Null | Bson::Undefined => return None,
        Bson::String(s) | Bson::Symbol(s) => s.clone(),
        Bson::ObjectId(o) => o.to_hex(),
        Bson::DateTime(d) => d.try_to_rfc3339_string().unwrap_or_else(|_| d.timestamp_millis().to_string()),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Double(f) => f.to_string(),
        Bson::Boolean(b) => b.to_string(),
        Bson::Decimal128(d) => d.to_string(),
        other => other.clone().into_relaxed_extjson().to_string(),
    })
}

fn cell(v: Option<&Bson>) -> Val {
    match v {
        None | Some(Bson::Null | Bson::Undefined) => Val::Null,
        Some(Bson::Int32(i)) => Val::Int(*i as i64),
        Some(Bson::Int64(i)) => Val::Int(*i),
        Some(Bson::Double(f)) => Val::Float(*f),
        Some(Bson::Boolean(b)) => Val::Bool(*b),
        Some(other) => cell_text(other).map(Val::Text).unwrap_or(Val::Null),
    }
}

/// A document as a tree with the BSON type of each value, for the document view.
fn document_value(d: &Document) -> DocValue {
    DocValue::Object(d.iter().map(|(k, v)| (k.clone(), bson_value(v))).collect())
}

fn bson_value(v: &Bson) -> DocValue {
    let scalar = |text: String, kind: &'static str| DocValue::Scalar { text, kind };
    match v {
        Bson::Document(d) => document_value(d),
        Bson::Array(a) => DocValue::Array(a.iter().map(bson_value).collect()),
        Bson::Null | Bson::Undefined => scalar("null".into(), "null"),
        Bson::String(s) | Bson::Symbol(s) => scalar(serde_json::to_string(s).unwrap_or_default(), "String"),
        Bson::ObjectId(o) => scalar(o.to_hex(), "ObjectId"),
        Bson::DateTime(_) => scalar(cell_text(v).unwrap_or_default(), "Date"),
        Bson::Int32(i) => scalar(i.to_string(), "Int32"),
        Bson::Int64(i) => scalar(i.to_string(), "Int64"),
        Bson::Double(f) => scalar(f.to_string(), "Double"),
        Bson::Decimal128(d) => scalar(d.to_string(), "Decimal128"),
        Bson::Boolean(b) => scalar(b.to_string(), "Boolean"),
        Bson::Binary(_) => scalar(cell_text(v).unwrap_or_default(), "Binary"),
        Bson::Timestamp(_) => scalar(cell_text(v).unwrap_or_default(), "Timestamp"),
        Bson::RegularExpression(_) => scalar(cell_text(v).unwrap_or_default(), "Regex"),
        other => scalar(cell_text(other).unwrap_or_default(), "BSON"),
    }
}

fn write_documents(docs: &[Document], out: &ResultSet) {
    let mut names: Vec<&str> = vec![];
    for d in docs {
        for k in d.keys() {
            if !names.contains(&k.as_str()) {
                names.push(k);
            }
        }
    }
    let specs: Vec<ColSpec> = names
        .iter()
        .map(|n| {
            let values: Vec<&Bson> = docs.iter().filter_map(|d| d.get(*n)).collect();
            let db_type = values_type(&values, 0);
            ColSpec { name: n.to_string(), kind: kind_for(&db_type), db_type }
        })
        .collect();
    let mut w = BatchWriter::new(out, &specs);
    for d in docs {
        if !w.push_row(names.iter().map(|n| cell(d.get(*n)))) {
            break;
        }
    }
}

fn metadata_columns(docs: &[&Document], names: &[String], depth: usize) -> Vec<ColumnMeta> {
    names
        .iter()
        .map(|name| {
            let values: Vec<&Bson> = docs.iter().map(|d| d.get(name).unwrap_or(&Bson::Null)).collect();
            let nested: Vec<&Document> = values
                .iter()
                .flat_map(|v| match v {
                    Bson::Array(a) => a.iter().collect::<Vec<_>>(),
                    other => vec![*other],
                })
                .filter_map(|v| v.as_document())
                .collect();
            let fields = if depth < MAX_DEPTH && !nested.is_empty() {
                let mut keys: Vec<String> = vec![];
                for d in &nested {
                    for k in d.keys() {
                        if !keys.contains(k) {
                            keys.push(k.clone());
                        }
                    }
                }
                metadata_columns(&nested, &keys, depth + 1)
            } else {
                vec![]
            };
            ColumnMeta {
                name: name.clone(),
                data_type: values_type(&values, 0),
                nullable: values.iter().any(|v| matches!(v, Bson::Null | Bson::Undefined)),
                is_primary_key: depth == 0 && name == "_id",
                default_value: None,
                description: None,
                foreign_key_to: None,
                fields,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extended_json_envelopes() {
        let q = parse_query(r#"{"database":"shop","collection":"orders","operation":"find","filter":{"_id":{"$oid":"65a1b2c3d4e5f60718293a4b"}},"sort":{"at":-1}}"#)
            .unwrap();
        assert_eq!(q.database.as_deref(), Some("shop"));
        assert!(matches!(q.filter.get("_id"), Some(Bson::ObjectId(_))));
        assert_eq!(q.sort.unwrap().get_i32("at").unwrap(), -1);
        for bad in [
            "db.orders.find({})",
            r#"{"collection":"c","operation":"drop"}"#,
            r#"{"collection":"c","operation":"find","limit":5}"#,
            r#"{"collection":"c","operation":"find","sort":{"a":2}}"#,
            r#"{"collection":"c","operation":"aggregate","pipeline":[{"$out":"x"}]}"#,
            r#"{"collection":"c","operation":"insertOne"}"#,
            r#"{"collection":"c","operation":"updateMany","filter":{}}"#,
        ] {
            assert!(parse_query(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keeps_documents_with_bson_types() {
        let oid = mongodb::bson::oid::ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        let d = doc! { "_id": oid, "n": 1_i64, "s": "a\"b", "items": [{ "q": 2 }], "none": Bson::Null };
        let s = |text: &str, kind| DocValue::Scalar { text: text.into(), kind };
        assert_eq!(
            document_value(&d),
            DocValue::Object(vec![
                ("_id".into(), s("65a1b2c3d4e5f60718293a4b", "ObjectId")),
                ("n".into(), s("1", "Int64")),
                ("s".into(), s("\"a\\\"b\"", "String")),
                ("items".into(), DocValue::Array(vec![DocValue::Object(vec![("q".into(), s("2", "Int32"))])])),
                ("none".into(), s("null", "null")),
            ])
        );
    }

    #[test]
    fn infers_column_types_from_values() {
        let docs = [
            doc! { "_id": 1, "n": 1_i64, "tags": ["a", "b"], "mixed": 1, "when": mongodb::bson::DateTime::from_millis(0) },
            doc! { "_id": 2, "n": Bson::Null, "tags": [], "mixed": 2.5, "extra": { "k": 1 } },
        ];
        let rs = ResultSet::new("t");
        write_documents(&docs, &rs);
        let cols = rs.columns();
        let types: Vec<(&str, String)> = cols.iter().map(|c| (c.name.as_str(), c.data_type.clone())).collect();
        assert_eq!(
            types,
            [
                ("_id", "INTEGER".to_string()),
                ("n", "BIGINT".into()),
                ("tags", "VARCHAR[]".into()),
                ("mixed", "NUMERIC".into()),
                ("when", "TIMESTAMP".into()),
                ("extra", "JSON".into()),
            ]
        );
        assert_eq!(rs.cell_text(0, 4).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(rs.cell_text(0, 2).as_deref(), Some(r#"["a","b"]"#));
        assert_eq!(rs.cell_text(1, 5).as_deref(), Some(r#"{"k":1}"#));
        assert!(rs.is_null(0, 5));
    }
}
