//! SQLite through rusqlite (bundled). Runs on blocking threads; cancel uses
//! SQLite's interrupt.

// std Mutex is enough here: the lock is only taken inside blocking tasks.
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use omni_core::*;
use rusqlite::types::ValueRef;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};

pub struct SqliteDriver;

#[async_trait]
impl Driver for SqliteDriver {
    async fn connect(&self, p: &ConnectParams) -> Result<Box<dyn Connection>> {
        let path = p.config.endpoint.trim().to_string();
        let read_only = p.config.option_bool("readOnly").unwrap_or(false);
        let conn = tokio::task::spawn_blocking(move || -> Result<rusqlite::Connection> {
            let flags = if read_only {
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI
            } else {
                // Never a new, empty database because of a mistyped path.
                rusqlite::OpenFlags::default() & !rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            };
            let c = match rusqlite::Connection::open_with_flags(&path, flags) {
                Err(_) if !path.starts_with("file:") && !std::path::Path::new(&path).exists() => anyhow::bail!("the database file does not exist: {path}"),
                opened => opened.with_context(|| format!("opening {path}"))?,
            };
            c.busy_timeout(std::time::Duration::from_secs(5))?;
            Ok(c)
        })
        .await??;
        Ok(Box::new(SqliteConnection { conn: Arc::new(Mutex::new(conn)) }))
    }
}

pub struct SqliteConnection {
    conn: Arc<Mutex<rusqlite::Connection>>,
}

impl SqliteConnection {
    async fn with<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let c = conn.lock().map_err(|_| anyhow::anyhow!("sqlite connection poisoned"))?;
            f(&c)
        })
        .await?
    }
}

fn kind_of(decl: Option<&str>) -> Kind {
    let d = decl.unwrap_or("").to_ascii_uppercase();
    if d.contains("INT") {
        Kind::Int
    } else if d.contains("REAL") || d.contains("FLOA") || d.contains("DOUB") || d.contains("NUMERIC") || d.contains("DECIMAL") {
        Kind::Float
    } else if d.contains("BLOB") {
        Kind::Bytes
    } else if d.contains("BOOL") {
        Kind::Bool
    } else {
        Kind::Text
    }
}

/// Rows read before choosing the type of undeclared columns.
const INFER_ROWS: usize = 1000;

/// Integer if every sampled value is an integer, real if they are numbers,
/// blob if they are all blobs; anything mixed or textual stays text.
fn infer_kind<'a>(vals: impl Iterator<Item = &'a Val>) -> Kind {
    let mut kind: Option<Kind> = None;
    for v in vals {
        let k = match v {
            Val::Null => continue,
            Val::Int(_) => Kind::Int,
            Val::Float(_) => Kind::Float,
            Val::Bytes(_) => Kind::Bytes,
            _ => return Kind::Text,
        };
        kind = Some(match (kind, k) {
            (None, k) => k,
            (Some(a), b) if a == b => a,
            (Some(Kind::Int | Kind::Float), Kind::Int | Kind::Float) => Kind::Float,
            _ => return Kind::Text,
        });
    }
    kind.unwrap_or(Kind::Text)
}

fn val(v: ValueRef<'_>) -> Val {
    match v {
        ValueRef::Null => Val::Null,
        ValueRef::Integer(i) => Val::Int(i),
        ValueRef::Real(f) => Val::Float(f),
        ValueRef::Text(t) => Val::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Val::Bytes(b.to_vec()),
    }
}

#[async_trait]
impl Connection for SqliteConnection {
    async fn ping(&mut self) -> Result<()> {
        self.with(|c| Ok(c.query_row("SELECT 1", [], |_| Ok(()))?)).await
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let interrupt = {
            let c = self.conn.lock().map_err(|_| anyhow::anyhow!("sqlite connection poisoned"))?;
            c.get_interrupt_handle()
        };
        let watcher = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                interrupt.interrupt();
            })
        };
        let sql = sql.to_string();
        let out = out.clone();
        let res = self
            .with(move |c| {
                let mut st = c.prepare(&sql)?;
                if st.column_count() == 0 {
                    let n = st.execute([])?;
                    out.set_rows_affected(n as u64);
                    return Ok(());
                }
                let mut specs: Vec<ColSpec> = st
                    .columns()
                    .map(|col| ColSpec {
                        name: col.name().to_string(),
                        db_type: col.decl_type().unwrap_or("").to_string(),
                        kind: kind_of(col.decl_type()),
                    })
                    .collect();
                let n = specs.len();
                // Columns without a declared type (`count(*)`, expressions) take
                // the type of the values in the first rows, as the old app did.
                let undeclared: Vec<usize> = (0..n).filter(|&i| specs[i].db_type.is_empty()).collect();
                let mut rows = st.query([])?;
                let mut head: Vec<Vec<Val>> = Vec::new();
                let mut done = false;
                if !undeclared.is_empty() {
                    while head.len() < INFER_ROWS {
                        match rows.next()? {
                            Some(row) => head.push((0..n).map(|i| row.get_ref(i).map(val).unwrap_or(Val::Null)).collect()),
                            None => {
                                done = true;
                                break;
                            }
                        }
                    }
                    for &i in &undeclared {
                        specs[i].kind = infer_kind(head.iter().map(|r| &r[i]));
                    }
                }
                let mut w = BatchWriter::new(&out, &specs);
                for vals in head {
                    if !w.push_row(vals) {
                        return Ok(());
                    }
                }
                if done {
                    return Ok(());
                }
                while let Some(row) = rows.next()? {
                    let vals: Vec<Val> = (0..n).map(|i| row.get_ref(i).map(val).unwrap_or(Val::Null)).collect();
                    if !w.push_row(vals) {
                        break;
                    }
                }
                Ok(())
            })
            .await;
        watcher.abort();
        res
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT name FROM pragma_database_list ORDER BY seq")?;
            let names = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(names.into_iter().filter(|n| n != "temp").collect())
        })
        .await
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let wanted = schemas.to_vec();
        self.with(move |c| {
            let mut dbs: Vec<String> = c
                .prepare("SELECT name FROM pragma_database_list ORDER BY seq")?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            dbs.retain(|d| d != "temp" && (wanted.is_empty() || wanted.contains(d)));
            let mut out = Vec::new();
            for db in dbs {
                let q = format!(
                    "SELECT name, type FROM \"{}\".sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
                    db.replace('"', "\"\"")
                );
                let rels: Vec<(String, String)> =
                    c.prepare(&q)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
                let mut relations = Vec::new();
                for (name, ty) in rels {
                    let mut columns: Vec<ColumnMeta> = c
                        .prepare("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?1, ?2) ORDER BY cid")?
                        .query_map([&name, &db], |r| {
                            Ok(ColumnMeta {
                                name: r.get(0)?,
                                data_type: r.get(1)?,
                                nullable: r.get::<_, i64>(2)? == 0,
                                default_value: r.get(3)?,
                                is_primary_key: r.get::<_, i64>(4)? > 0,
                                description: None,
                                foreign_key_to: None,
                                fields: vec![],
                            })
                        })?
                        .collect::<rusqlite::Result<_>>()?;
                    let fks: Vec<(String, String, Option<String>)> = c
                        .prepare("SELECT \"from\", \"table\", \"to\" FROM pragma_foreign_key_list(?1, ?2)")?
                        .query_map([&name, &db], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<rusqlite::Result<_>>()?;
                    for (from, table, to) in fks {
                        if let Some(col) = columns.iter_mut().find(|c| c.name == from) {
                            col.foreign_key_to = Some(ColumnRef { schema: db.clone(), table, column: to.unwrap_or_default() });
                        }
                    }
                    let pk: Vec<String> = columns.iter().filter(|c| c.is_primary_key).map(|c| c.name.clone()).collect();
                    let constraints = if pk.is_empty() {
                        vec![]
                    } else {
                        vec![ConstraintMeta { name: format!("{name}_pk"), kind: ConstraintKind::Primary, columns: pk }]
                    };
                    relations.push(RelationMeta {
                        name,
                        kind: if ty == "view" { RelationKind::View } else { RelationKind::Table },
                        description: None,
                        columns,
                        constraints,
                        stats: None,
                    });
                }
                out.push(SchemaMeta { name: db, relations, functions: vec![] });
            }
            Ok(out)
        })
        .await
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let (schema, table) = (schema.to_string(), table.to_string());
        self.with(move |c| {
            let list: Vec<(String, bool, String)> = c
                .prepare("SELECT name, \"unique\", origin FROM pragma_index_list(?1, ?2)")?
                .query_map([&table, &schema], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut out = Vec::new();
            for (name, unique, origin) in list {
                let columns = c
                    .prepare("SELECT name FROM pragma_index_info(?1, ?2) ORDER BY seqno")?
                    .query_map([&name, &schema], |r| r.get::<_, Option<String>>(0))?
                    .filter_map(|r| r.ok().flatten())
                    .collect();
                out.push(IndexMeta { name, unique, primary: origin == "pk", columns });
            }
            Ok(out)
        })
        .await
    }

    async fn definition(&mut self, _kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let (schema, name) = (schema.to_string(), name.to_string());
        self.with(move |c| {
            let q = format!("SELECT sql FROM \"{}\".sqlite_master WHERE name = ?1", schema.replace('"', "\"\""));
            let sql: Option<String> = c.query_row(&q, [&name], |r| r.get(0))?;
            Ok(sql.map(|s| format!("{s};")).unwrap_or_default())
        })
        .await
    }

    async fn dump_table(&mut self, schema: &str, table: &RelationMeta) -> Result<TableDump> {
        let create = self.definition(DefinitionKind::Table, schema, &table.name).await?;
        let (schema, name) = (schema.to_string(), table.name.clone());
        let after = self
            .with(move |c| {
                let q = format!(
                    "SELECT sql FROM \"{}\".sqlite_master WHERE tbl_name = ?1 AND type IN ('index', 'trigger') AND sql IS NOT NULL ORDER BY type, name",
                    schema.replace('"', "\"\"")
                );
                let mut statement = c.prepare(&q)?;
                let rows = statement.query_map([&name], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(TableDump { create, after, ..Default::default() })
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let sql = format!("EXPLAIN QUERY PLAN {sql}");
        self.with(move |c| {
            let mut st = c.prepare(&sql)?;
            let rows: Vec<(i64, i64, String)> =
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
            // Indent children under their parent ids.
            let mut depth = std::collections::HashMap::new();
            let mut text = String::new();
            for (id, parent, detail) in rows {
                let d = depth.get(&parent).map_or(0, |d| d + 1);
                depth.insert(id, d);
                text.push_str(&format!("{}{}\n", "  ".repeat(d), detail));
            }
            Ok(Plan { format: PlanFormat::Text, text })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_queries_and_introspects() {
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        cfg.endpoint = ":memory:".into();
        let mut c = SqliteDriver.connect(&ConnectParams { config: cfg, password: None }).await.unwrap();
        let cancel = CancellationToken::new();
        let ddl = ResultSet::new("ddl");
        c.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL)", &ddl, &cancel).await.unwrap();
        let ins = ResultSet::new("ins");
        c.execute("INSERT INTO t (name, score) VALUES ('a', 1.5), ('b', NULL), ('ç', 3)", &ins, &cancel).await.unwrap();
        assert_eq!(ins.rows_affected(), Some(3));
        let rs = ResultSet::new("sel");
        c.execute("SELECT id, name, score FROM t ORDER BY id", &rs, &cancel).await.unwrap();
        assert_eq!(rs.row_count(), 3);
        assert_eq!(rs.cell_text(2, 1).as_deref(), Some("ç"));
        assert_eq!(rs.cell_text(1, 2), None);
        let agg = ResultSet::new("agg");
        c.execute("SELECT count(*) AS n, avg(score) AS a, 'x' || name AS s FROM t", &agg, &cancel).await.unwrap();
        let schema = agg.schema().unwrap();
        assert_eq!(schema.field(0).data_type(), &arrow::datatypes::DataType::Int64);
        assert_eq!(schema.field(1).data_type(), &arrow::datatypes::DataType::Float64);
        assert_eq!(schema.field(2).data_type(), &arrow::datatypes::DataType::Utf8);
        assert_eq!(agg.cell_text(0, 0).as_deref(), Some("3"));
        let meta = c.introspect(&[]).await.unwrap();
        let t = &meta[0].relations[0];
        assert_eq!(t.primary_key(), vec!["id"]);
        assert!(!t.columns[1].nullable);
        assert!(c.explain("SELECT * FROM t WHERE id = 1").await.unwrap().text.contains("t"));
    }

    #[tokio::test]
    async fn a_mistyped_path_creates_no_database() {
        let path = std::env::temp_dir().join(format!("omni-missing-{}.db", std::process::id()));
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        cfg.endpoint = path.display().to_string();
        let params = ConnectParams { config: cfg, password: None };
        let e = format!("{:#}", SqliteDriver.connect(&params).await.err().expect("no such file"));
        assert!(e.contains("does not exist"), "{e}");
        assert!(!path.exists());
        // An empty file is a valid new database.
        std::fs::File::create(&path).unwrap();
        let mut c = SqliteDriver.connect(&params).await.unwrap();
        c.execute("CREATE TABLE t (id INTEGER)", &ResultSet::new("ddl"), &CancellationToken::new()).await.unwrap();
        drop(c);
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn cancel_interrupts_a_long_query() {
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        cfg.endpoint = ":memory:".into();
        let mut c = SqliteDriver.connect(&ConnectParams { config: cfg, password: None }).await.unwrap();
        let cancel = CancellationToken::new();
        let rs = ResultSet::new("long");
        let t = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            t.cancel();
        });
        let started = std::time::Instant::now();
        let r = c
            .execute(
                "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT count(*) FROM n",
                &rs,
                &cancel,
            )
            .await;
        assert!(r.is_err(), "interrupted");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        c.ping().await.unwrap();
    }
}
