//! Connection export and import (the old app's `connection-import.ts`):
//! omni-sql's own export file and DBeaver's `data-sources.json`. Passwords
//! are never exported; they stay in the keyring.

use std::collections::{BTreeMap, HashSet};

use anyhow::{bail, Result};
use omni_core::{ConnectionConfig, ConnectionGroup, Dialect, OptionValue};
use serde_json::{json, Map, Value};

pub const EXPORT_FORMAT: &str = "omni-sql.connections";
const EXPORT_VERSION: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    OmniSql,
    Dbeaver,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Ready,
    /// Same dialect, endpoint and user as a saved connection (or one earlier in the file).
    Duplicate,
    Unsupported(&'static str),
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub source_id: String,
    pub label: String,
    pub folder: Option<String>,
    /// DBeaver driver id or omni-sql dialect id.
    pub driver: String,
    pub status: Status,
    /// Present unless unsupported; `id` is fresh.
    pub config: Option<ConnectionConfig>,
}

/// Dialects an export can recreate; the built-in DuckDB is per machine.
fn importable(d: Dialect) -> bool {
    !matches!(d, Dialect::DuckDb)
}

fn dialect_id(d: Dialect) -> String {
    serde_json::to_value(d).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// The export file for `connections`, with their folder names.
pub fn export(connections: &[ConnectionConfig], groups: &[ConnectionGroup], exported_at: &str) -> String {
    let folder = |id: &Option<String>| id.as_ref().and_then(|id| groups.iter().find(|g| &g.id == id)).map(|g| g.name.clone());
    let list: Vec<Value> = connections
        .iter()
        .filter(|c| importable(c.dialect))
        .map(|c| {
            let mut o = Map::new();
            o.insert("ref".into(), json!(c.id));
            o.insert("label".into(), json!(c.label));
            o.insert("dialect".into(), json!(dialect_id(c.dialect)));
            o.insert("endpoint".into(), json!(c.endpoint));
            // The S3 access key id is half of a credential pair: re-entered with its secret.
            o.insert("user".into(), json!(if c.dialect == Dialect::S3 { "" } else { &c.user }));
            if let Some(f) = folder(&c.group_id) {
                o.insert("folder".into(), json!(f));
            }
            if !c.options.is_empty() {
                o.insert("options".into(), json!(c.options));
            }
            if !c.schemas.is_empty() {
                o.insert("schemas".into(), json!(c.schemas));
            }
            Value::Object(o)
        })
        .collect();
    let doc = json!({ "format": EXPORT_FORMAT, "version": EXPORT_VERSION, "exportedAt": exported_at, "connections": list });
    format!("{}\n", serde_json::to_string_pretty(&doc).unwrap_or_default())
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// `${dbeaver.default-user}` and the like are DBeaver variables, not values.
fn literal(v: Option<&Value>) -> String {
    let s = v.and_then(Value::as_str).unwrap_or_default();
    if s.starts_with("${") { String::new() } else { s.to_string() }
}

fn key(c: &ConnectionConfig, with_user: bool) -> String {
    // Exports drop the S3 access key id: an S3 connection is identified by its bucket alone.
    let user = if with_user && c.dialect != Dialect::S3 { c.user.to_lowercase() } else { String::new() };
    format!("{}|{}|{user}", dialect_id(c.dialect), c.endpoint.to_lowercase())
}

fn mark_duplicates(mut list: Vec<Candidate>, existing: &[ConnectionConfig]) -> Vec<Candidate> {
    let mut known: HashSet<String> = existing.iter().map(|c| key(c, true)).collect();
    let mut any_user: HashSet<String> = existing.iter().map(|c| key(c, false)).collect();
    for cand in &mut list {
        let Some(c) = &cand.config else { continue };
        let k = key(c, true);
        // Without a user (DBeaver keeps it encrypted) it matches any user at that endpoint.
        if known.contains(&k) || (c.user.is_empty() && any_user.contains(&key(c, false))) {
            cand.status = Status::Duplicate;
        }
        known.insert(k);
        any_user.insert(key(c, false));
    }
    list
}

pub fn parse(source: Source, contents: &str, existing: &[ConnectionConfig]) -> Result<Vec<Candidate>> {
    let Ok(doc) = serde_json::from_str::<Value>(contents) else { bail!("not a valid connection file") };
    let list = match source {
        Source::OmniSql => parse_omni(&doc)?,
        Source::Dbeaver => parse_dbeaver(&doc)?,
    };
    Ok(mark_duplicates(list, existing))
}

fn parse_omni(doc: &Value) -> Result<Vec<Candidate>> {
    let (Some(EXPORT_FORMAT), Some(list)) = (doc.get("format").and_then(Value::as_str), doc.get("connections").and_then(Value::as_array)) else {
        bail!("not an omni-sql connection export");
    };
    if doc.get("version").and_then(Value::as_u64).is_none_or(|v| v > EXPORT_VERSION) {
        bail!("the file comes from a newer omni-sql version");
    }
    Ok(list
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let source_id = Some(text(e.get("ref"))).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("entry-{i}"));
            let label = Some(text(e.get("label"))).filter(|s| !s.is_empty()).unwrap_or_else(|| source_id.clone());
            let driver = text(e.get("dialect"));
            let folder = Some(text(e.get("folder"))).filter(|s| !s.is_empty());
            let mut cand = Candidate { source_id, label: label.clone(), folder, driver: driver.clone(), status: Status::Ready, config: None };
            let dialect = serde_json::from_value::<Dialect>(json!(driver)).ok().filter(|d| importable(*d));
            let Some(dialect) = dialect else {
                cand.status = Status::Unsupported("driver not supported");
                return cand;
            };
            let options: Option<BTreeMap<String, OptionValue>> = match e.get("options") {
                None => Some(BTreeMap::new()),
                Some(v) => serde_json::from_value(v.clone()).ok(),
            };
            let schemas: Option<Vec<String>> = match e.get("schemas") {
                None => Some(vec![]),
                Some(v) => serde_json::from_value(v.clone()).ok(),
            };
            let endpoint = text(e.get("endpoint"));
            match (options, schemas, e.get("user").is_none_or(Value::is_string)) {
                (Some(options), Some(schemas), true) if !endpoint.is_empty() => {
                    let mut c = ConnectionConfig::new(dialect);
                    c.label = label;
                    c.endpoint = endpoint;
                    c.user = e.get("user").and_then(Value::as_str).unwrap_or_default().to_string();
                    c.options = options;
                    c.schemas = schemas;
                    cand.config = Some(c);
                }
                _ => cand.status = Status::Unsupported("invalid entry"),
            }
            cand
        })
        .collect())
}

fn dbeaver_dialect(provider: &str, driver: &str, url: &str) -> Option<Dialect> {
    let (p, d, u) = (provider.to_lowercase(), driver.to_lowercase(), url.to_lowercase());
    if d.contains("maria") || u.starts_with("jdbc:mariadb:") {
        Some(Dialect::MariaDb)
    } else if p == "mysql" || u.starts_with("jdbc:mysql:") {
        Some(Dialect::MySql)
    } else if p == "postgresql" || u.starts_with("jdbc:postgresql:") {
        Some(Dialect::Postgres)
    } else if p == "sqlserver" || p == "mssql" || d.starts_with("mssql") || u.starts_with("jdbc:sqlserver:") {
        Some(Dialect::SqlServer)
    } else if p == "oracle" || u.starts_with("jdbc:oracle:") {
        Some(Dialect::Oracle)
    } else {
        None
    }
}

fn default_port(d: Dialect) -> &'static str {
    match d {
        Dialect::Postgres => "5432",
        Dialect::SqlServer => "1433",
        Dialect::Oracle => "1521",
        _ => "3306",
    }
}

/// Host, port and database from a JDBC URL ("URL" connections).
fn parse_jdbc_url(d: Dialect, url: &str) -> Option<(String, String, String)> {
    let lower = url.to_lowercase();
    let host_port = |s: &str| -> (String, String) {
        match s.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h.to_string(), p.to_string()),
            _ => (s.to_string(), String::new()),
        }
    };
    match d {
        Dialect::SqlServer => {
            let rest = url.get("jdbc:sqlserver://".len()..).filter(|_| lower.starts_with("jdbc:sqlserver://"))?;
            let (addr, props) = rest.split_once(';').unwrap_or((rest, ""));
            let (addr, instance) = match addr.split_once('\\') {
                Some((a, i)) => (a, format!("\\{i}")),
                None => (addr, String::new()),
            };
            let (h, p) = host_port(addr.trim_end_matches('/'));
            let database = props
                .split(';')
                .filter_map(|kv| kv.split_once('='))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case("databaseName") || k.trim().eq_ignore_ascii_case("database"))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default();
            Some((format!("{h}{instance}"), p, database))
        }
        Dialect::Oracle => {
            let rest = url.get("jdbc:oracle:thin:@".len()..).filter(|_| lower.starts_with("jdbc:oracle:thin:@"))?;
            let rest = rest.trim_start_matches("//");
            let host_end = rest.find([':', '/'])?;
            let host = &rest[..host_end];
            let mut tail = &rest[host_end..];
            let mut port = String::new();
            if let Some(t) = tail.strip_prefix(':') {
                let n = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
                if n > 0 && t[n..].starts_with([':', '/']) {
                    port = t[..n].to_string();
                    tail = &t[n..];
                }
            }
            let db = tail.trim_start_matches([':', '/']);
            (!host.is_empty() && !db.is_empty() && !db.contains(char::is_whitespace)).then(|| (host.to_string(), port, db.to_string()))
        }
        _ => {
            let rest = url.split_once("://")?.1;
            let end = rest.find(['/', '?', ';']).unwrap_or(rest.len());
            let (h, p) = host_port(&rest[..end]);
            let db = rest[end..].strip_prefix('/').map(|s| s.split(['?', ';']).next().unwrap_or("")).unwrap_or("");
            (!h.is_empty()).then(|| (h, p, db.to_string()))
        }
    }
}

fn folder_path(folder: &str, folders: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(folder.to_string());
    while let Some(c) = current.take() {
        if !seen.insert(c.clone()) {
            break;
        }
        parts.insert(0, c.rsplit('/').next().unwrap_or(&c).to_string());
        let parent = text(folders.get(&c).and_then(|e| e.get("parent")));
        current = if !parent.is_empty() { Some(parent) } else { c.rsplit_once('/').map(|(p, _)| p.to_string()) };
    }
    parts.join(" / ")
}

fn parse_dbeaver(doc: &Value) -> Result<Vec<Candidate>> {
    let Some(conns) = doc.get("connections").and_then(Value::as_object) else { bail!("not a DBeaver data-sources.json") };
    let empty = Map::new();
    let folders = doc.get("folders").and_then(Value::as_object).unwrap_or(&empty);
    Ok(conns
        .iter()
        .filter(|(_, raw)| raw.is_object())
        .map(|(source_id, raw)| {
            let cfg = raw.get("configuration").and_then(Value::as_object).unwrap_or(&empty);
            let provider = text(raw.get("provider"));
            let driver = Some(text(raw.get("driver"))).filter(|s| !s.is_empty()).unwrap_or_else(|| provider.clone());
            let label = Some(text(raw.get("name"))).filter(|s| !s.is_empty()).unwrap_or_else(|| source_id.clone());
            let folder = Some(text(raw.get("folder"))).filter(|s| !s.is_empty()).map(|f| folder_path(&f, folders));
            let mut cand = Candidate { source_id: source_id.clone(), label: label.clone(), folder, driver: driver.clone(), status: Status::Ready, config: None };
            let url = text(cfg.get("url"));
            let Some(dialect) = dbeaver_dialect(&provider, &driver, &url) else {
                cand.status = Status::Unsupported("driver not supported");
                return cand;
            };
            let (mut host, mut port, mut database) = (text(cfg.get("host")), text(cfg.get("port")), text(cfg.get("database")));
            if host.is_empty() && !url.is_empty() && let Some((h, p, d)) = parse_jdbc_url(dialect, &url) {
                (host, port, database) = (h, p, d);
            }
            let server = text(cfg.get("server"));
            if dialect == Dialect::SqlServer && !host.is_empty() && !server.is_empty() && !host.contains('\\') {
                host = format!("{host}\\{server}");
            }
            if host.is_empty() {
                cand.status = Status::Unsupported("no address");
                return cand;
            }
            let mut c = ConnectionConfig::new(dialect);
            c.label = label;
            c.endpoint = format!("{host}:{}/{database}", if port.is_empty() { default_port(dialect) } else { &port });
            let auth = cfg.get("auth-properties");
            c.user = Some(literal(cfg.get("user"))).filter(|s| !s.is_empty()).unwrap_or_else(|| literal(auth.and_then(|a| a.get("user"))));
            let ssl = cfg.get("handlers").and_then(Value::as_object).is_some_and(|h| {
                h.iter().any(|(name, v)| name.to_lowercase().contains("ssl") && v.get("enabled") == Some(&Value::Bool(true)))
            });
            if ssl {
                c.options.insert("ssl".into(), OptionValue::Text("require".into()));
            }
            let environment = match text(cfg.get("type")).to_lowercase().as_str() {
                "dev" => Some("development"),
                "test" => Some("staging"),
                "prod" => Some("production"),
                _ => None,
            };
            if let Some(e) = environment {
                c.options.insert("environment".into(), OptionValue::Text(e.into()));
            }
            cand.config = Some(c);
            cand
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_reads_back_and_marks_duplicates() {
        let mut pg = ConnectionConfig::new(Dialect::Postgres);
        pg.label = "pg".into();
        pg.endpoint = "localhost:5432/app".into();
        pg.user = "omni".into();
        pg.group_id = Some("g1".into());
        let mut duck = ConnectionConfig::new(Dialect::DuckDb);
        duck.endpoint = "local".into();
        let groups = [ConnectionGroup { id: "g1".into(), name: "Work".into() }];
        let file = export(&[pg.clone(), duck], &groups, "2026-12-16T00:00:00Z");
        assert!(!file.contains("password"));
        let got = parse(Source::OmniSql, &file, &[]).unwrap();
        assert_eq!(got.len(), 1, "DuckDB is not exported");
        assert_eq!((got[0].status.clone(), got[0].folder.as_deref()), (Status::Ready, Some("Work")));
        let c = got[0].config.as_ref().unwrap();
        assert_eq!((c.endpoint.as_str(), c.user.as_str()), ("localhost:5432/app", "omni"));
        assert_ne!(c.id, pg.id);
        assert_eq!(parse(Source::OmniSql, &file, &[pg]).unwrap()[0].status, Status::Duplicate);
        assert!(parse(Source::OmniSql, &file.replace("\"version\": 1", "\"version\": 9"), &[]).is_err());
    }

    #[test]
    fn reads_dbeaver_data_sources() {
        let file = r#"{
          "folders": { "Prod": {}, "Prod/Billing": { "parent": "Prod" } },
          "connections": {
            "pg-1": { "provider": "postgresql", "driver": "postgres-jdbc", "name": "Billing", "folder": "Prod/Billing",
                      "configuration": { "host": "db1", "port": "6543", "database": "bill", "user": "${dbeaver.default-user}", "type": "prod",
                                         "handlers": { "postgre_ssl": { "enabled": true } } } },
            "ora-1": { "provider": "oracle", "driver": "oracle_thin", "name": "ORA",
                       "configuration": { "url": "jdbc:oracle:thin:@//orahost:1522/XEPDB1", "user": "scott" } },
            "ms-1": { "provider": "sqlserver", "driver": "mssql_jdbc_ms_new", "name": "MS",
                      "configuration": { "url": "jdbc:sqlserver://mshost\\SQL1;databaseName=sales" } },
            "x-1": { "provider": "generic", "driver": "h2", "name": "H2", "configuration": {} }
          }
        }"#;
        let got = parse(Source::Dbeaver, file, &[]).unwrap();
        let by = |id: &str| got.iter().find(|c| c.source_id == id).unwrap();
        let pg = by("pg-1").config.as_ref().unwrap();
        assert_eq!((pg.endpoint.as_str(), pg.user.as_str()), ("db1:6543/bill", ""));
        assert_eq!(pg.options.get("environment").and_then(|v| v.as_str()), Some("production"));
        assert_eq!(pg.options.get("ssl").and_then(|v| v.as_str()), Some("require"));
        assert_eq!(by("pg-1").folder.as_deref(), Some("Prod / Billing"));
        assert_eq!(by("ora-1").config.as_ref().unwrap().endpoint, "orahost:1522/XEPDB1");
        assert_eq!(by("ms-1").config.as_ref().unwrap().endpoint, "mshost\\SQL1:1433/sales");
        assert_eq!(by("x-1").status, Status::Unsupported("driver not supported"));
    }
}
