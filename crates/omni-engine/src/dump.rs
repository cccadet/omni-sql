//! SQL dump of tables (the old app's `export.dump`): DDL and/or INSERT
//! statements written to `<path>.part` and renamed into place only when
//! complete, so a failure never leaves a partial file under the name.
//!
//! The file runs from top to bottom on an empty database: tables and rows
//! first (referenced tables before the ones that use them), then foreign
//! keys, then views.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Result};
use futures::channel::oneshot;
use omni_core::*;
use parking_lot::Mutex;

use crate::Engine;

/// Rows per INSERT (Oracle: one INSERT per row, it has no multi-row VALUES).
const INSERT_BATCH_ROWS: usize = 100;

#[derive(Debug, Clone)]
pub struct DumpRequest {
    pub schema: String,
    pub tables: Vec<String>,
    /// Views written after the tables, with the structure.
    pub views: Vec<String>,
    /// The file also creates the schema.
    pub whole_schema: bool,
    pub structure: bool,
    pub data: bool,
    /// Rows per table; `None`: every row.
    pub row_limit: Option<usize>,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DumpSummary {
    pub path: PathBuf,
    pub tables: usize,
    pub rows: usize,
    /// Tables whose row limit was reached.
    pub truncated: Vec<String>,
}

/// Statements for the dump's own connection, so that what the server writes
/// names every schema and leaves the foreign keys out.
fn session_setup(dialect: Dialect) -> Option<&'static str> {
    match dialect {
        Dialect::Postgres => Some("SET search_path = ''"),
        Dialect::Oracle => Some(
            "BEGIN \
               DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'REF_CONSTRAINTS', FALSE); \
               DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'SEGMENT_ATTRIBUTES', FALSE); \
             END;",
        ),
        _ => None,
    }
}

/// What the file starts and ends with.
fn frame(dialect: Dialect, req: &DumpRequest) -> (String, &'static str) {
    let schema = dialect.quote_ident(&req.schema);
    let create = req.whole_schema && req.structure;
    match dialect {
        Dialect::Postgres if create && req.schema != "public" => (format!("CREATE SCHEMA IF NOT EXISTS {schema};\n\n"), ""),
        Dialect::MySql | Dialect::MariaDb => {
            let database = if create { format!("CREATE DATABASE IF NOT EXISTS {schema};\n") } else { String::new() };
            (format!("{database}USE {schema};\nSET FOREIGN_KEY_CHECKS = 0;\n\n"), "SET FOREIGN_KEY_CHECKS = 1;\n")
        }
        Dialect::SqlServer if create && req.schema != "dbo" => {
            let name = req.schema.replace('\'', "''");
            (format!("IF SCHEMA_ID(N'{name}') IS NULL EXEC(N'CREATE SCHEMA {}');\n\n", schema.replace('\'', "''")), "")
        }
        Dialect::Sqlite => ("PRAGMA foreign_keys = OFF;\n\n".into(), "PRAGMA foreign_keys = ON;\n"),
        _ => (String::new(), ""),
    }
}

/// Adds a foreign key; rows left out by a row limit must not stop it.
fn add_foreign_key(dialect: Dialect, target: &str, name: &str, definition: &str, partial: bool) -> String {
    let name = dialect.quote_ident(name);
    match dialect {
        Dialect::SqlServer => {
            let check = if partial { "WITH NOCHECK" } else { "WITH CHECK" };
            format!("ALTER TABLE {target} {check} ADD CONSTRAINT {name} {definition};")
        }
        Dialect::Postgres if partial && !definition.ends_with("NOT VALID") => format!("ALTER TABLE {target} ADD CONSTRAINT {name} {definition} NOT VALID;"),
        Dialect::Oracle if partial => format!("ALTER TABLE {target} ADD CONSTRAINT {name} {definition} ENABLE NOVALIDATE;"),
        _ => format!("ALTER TABLE {target} ADD CONSTRAINT {name} {definition};"),
    }
}

/// `names` with each one after those `uses` says it needs; names in a cycle
/// keep their order.
fn after_needed(names: &[String], uses: impl Fn(&str, &str) -> bool) -> Vec<String> {
    let mut left: Vec<&String> = names.iter().collect();
    let mut out = Vec::with_capacity(names.len());
    while !left.is_empty() {
        let free = left.iter().position(|n| !left.iter().any(|o| o != n && uses(n, o))).unwrap_or(0);
        out.push(left.remove(free).clone());
    }
    out
}

/// A view's definition without the account that created it (MySQL), which may
/// not exist where the dump runs.
fn portable_view(sql: &str) -> String {
    match (sql.find(" DEFINER="), sql.find(" SQL SECURITY ")) {
        (Some(from), Some(to)) if from < to => format!("{}{}", &sql[..from], &sql[to..]),
        _ => sql.to_string(),
    }
}

/// Whether `sql` has `name` as a whole word.
fn mentions(sql: &str, name: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    sql.match_indices(name).any(|(i, _)| !sql[..i].chars().next_back().is_some_and(word) && !sql[i + name.len()..].chars().next().is_some_and(word))
}

fn statement_end(sql: &str) -> String {
    let t = sql.trim_end();
    if t.ends_with(';') || t.ends_with("\n/") { format!("{t}\n") } else { format!("{t};\n") }
}

/// Turns each batch into INSERT statements and writes them.
struct Writer {
    out: std::io::BufWriter<std::fs::File>,
    dialect: Dialect,
    target: String,
    columns: Option<(String, Vec<String>)>,
    /// Columns left out of the INSERTs.
    generated: Vec<String>,
    rows: usize,
    limit: Option<usize>,
    truncated: bool,
    error: Option<anyhow::Error>,
}

impl Writer {
    fn batch(&mut self, batch: &arrow::record_batch::RecordBatch) -> Result<bool> {
        let kept: Vec<usize> = batch.schema().fields().iter().enumerate().filter(|(_, f)| !self.generated.contains(f.name())).map(|(i, _)| i).collect();
        let batch = &batch.project(&kept)?;
        if self.columns.is_none() {
            let schema = batch.schema();
            let names = schema.fields().iter().map(|f| self.dialect.quote_ident(f.name())).collect::<Vec<_>>().join(", ");
            let types = schema
                .fields()
                .iter()
                .map(|f| f.metadata().get("db_type").cloned().unwrap_or_else(|| f.data_type().to_string()))
                .collect();
            self.columns = Some((format!("({names})"), types));
        }
        let (list, types) = self.columns.clone().expect("set above");
        let mut pending: Vec<String> = Vec::new();
        let mut more = true;
        for row in 0..batch.num_rows() {
            if self.limit.is_some_and(|l| self.rows >= l) {
                self.truncated = true;
                more = false;
                break;
            }
            let values = (0..batch.num_columns())
                .map(|c| omni_sql::edit::literal(self.dialect, &cell_value(batch.column(c).as_ref(), row), &types[c]))
                .collect::<Result<Vec<_>>>()?;
            pending.push(format!("({})", values.join(", ")));
            self.rows += 1;
            if pending.len() >= INSERT_BATCH_ROWS {
                self.flush(&list, &mut pending)?;
            }
        }
        self.flush(&list, &mut pending)?;
        Ok(more)
    }

    fn flush(&mut self, list: &str, pending: &mut Vec<String>) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        if self.dialect == Dialect::Oracle {
            for v in pending.iter() {
                writeln!(self.out, "INSERT INTO {} {list} VALUES {v};", self.target)?;
            }
        } else {
            writeln!(self.out, "INSERT INTO {} {list} VALUES\n  {};", self.target, pending.join(",\n  "))?;
        }
        pending.clear();
        Ok(())
    }
}

impl Engine {
    /// Writes a dump of `req.tables` from `req.schema`, on a connection of
    /// its own (tabs keep working). Cancel stops between batches.
    pub fn dump(&self, conn_id: &str, req: DumpRequest, cancel: CancellationToken) -> oneshot::Receiver<Result<DumpSummary>> {
        let (this, conn_id) = (self.clone(), conn_id.to_string());
        let working = self.track(&cancel);
        self.spawn(async move {
            let _working = working;
            if req.tables.is_empty() || (!req.structure && !req.data) {
                bail!("choose at least one table, and structure, data or both");
            }
            let e = this.entry(&conn_id)?;
            let params = this.params(&e)?;
            let dialect = params.config.dialect;
            if !dialect.dumps() {
                bail!("SQL dumps are available for relational connections");
            }
            let mut conn = this.driver(dialect)?.connect(&params).await?;
            if let Some(setup) = session_setup(dialect) {
                conn.execute(setup, &ResultSet::new(setup), &cancel).await?;
            }
            let schemas = conn.introspect(std::slice::from_ref(&req.schema)).await?;
            let relations: Vec<RelationMeta> = schemas.into_iter().filter(|s| s.name == req.schema).flat_map(|s| s.relations).collect();
            let relation = |name: &str| relations.iter().find(|r| r.name == name);
            let tables = after_needed(&req.tables, |table, other| {
                relation(table).is_some_and(|r| r.columns.iter().filter_map(|c| c.foreign_key_to.as_ref()).any(|k| k.schema == req.schema && k.table == other))
            });
            let part = PathBuf::from(format!("{}.part", req.path.display()));
            let result = async {
                let file = std::io::BufWriter::new(std::fs::File::create(&part)?);
                let writer = Arc::new(Mutex::new(Writer {
                    out: file,
                    dialect,
                    target: String::new(),
                    columns: None,
                    generated: Vec::new(),
                    rows: 0,
                    limit: req.row_limit,
                    truncated: false,
                    error: None,
                }));
                let now = chrono_like_now();
                writeln!(writer.lock().out, "-- omni-sql dump · {} · schema {} · {now}\n", dialect.label(), req.schema)?;
                let (start, end) = frame(dialect, &req);
                write!(writer.lock().out, "{start}")?;
                let (mut rows, mut truncated) = (0, Vec::new());
                let mut foreign_keys = Vec::new();
                for table in &tables {
                    if cancel.is_cancelled() {
                        bail!("dump cancelled");
                    }
                    let target = format!("{}.{}", dialect.quote_ident(&req.schema), dialect.quote_ident(table));
                    {
                        let mut w = writer.lock();
                        writeln!(w.out, "-- Table {}.{table}", req.schema)?;
                        w.target = target.clone();
                        w.columns = None;
                        w.rows = 0;
                        w.truncated = false;
                    }
                    let parts = match relation(table) {
                        // PostgreSQL's also says which columns take no values.
                        _ if !req.structure && dialect != Dialect::Postgres => TableDump::default(),
                        Some(r) => conn.dump_table(&req.schema, r).await?,
                        None => TableDump { create: conn.definition(DefinitionKind::Table, &req.schema, table).await?, ..Default::default() },
                    };
                    writer.lock().generated = parts.generated.clone();
                    if req.structure {
                        let mut w = writer.lock();
                        for sql in &parts.before {
                            writeln!(w.out, "{sql};")?;
                        }
                        writeln!(w.out, "{}", statement_end(&parts.create))?;
                    }
                    let finish = |w: &mut Writer| -> Result<()> {
                        let structure = if req.structure { parts.after.as_slice() } else { &[] };
                        let with_rows = if req.structure && req.data { parts.after_rows.as_slice() } else { &[] };
                        for sql in structure.iter().chain(with_rows) {
                            writeln!(w.out, "{}", statement_end(sql).trim_end())?;
                        }
                        writeln!(w.out)?;
                        Ok(())
                    };
                    foreign_keys.extend(parts.foreign_keys.iter().filter(|_| req.structure).map(|(name, definition)| (target.clone(), name.clone(), definition.clone())));
                    if !req.data {
                        finish(&mut writer.lock())?;
                        continue;
                    }
                    let sink_writer = writer.clone();
                    let sink_cancel = cancel.clone();
                    let sink: BatchSink = Arc::new(move |batch| {
                        let mut w = sink_writer.lock();
                        if w.error.is_some() || sink_cancel.is_cancelled() {
                            return false;
                        }
                        match w.batch(&batch) {
                            Ok(more) => more,
                            Err(err) => {
                                w.error = Some(err);
                                false
                            }
                        }
                    });
                    let rs = ResultSet::streaming(format!("SELECT * FROM {target}"), sink);
                    conn.execute(&format!("SELECT * FROM {target}"), &rs, &cancel).await?;
                    let mut w = writer.lock();
                    if let Some(err) = w.error.take() {
                        return Err(err);
                    }
                    if cancel.is_cancelled() {
                        bail!("dump cancelled");
                    }
                    w.flush("", &mut Vec::new())?;
                    finish(&mut w)?;
                    rows += w.rows;
                    if w.truncated {
                        truncated.push(table.clone());
                    }
                }
                if !foreign_keys.is_empty() {
                    let mut w = writer.lock();
                    writeln!(w.out, "-- Foreign keys")?;
                    for (target, name, definition) in &foreign_keys {
                        writeln!(w.out, "{}", add_foreign_key(dialect, target, name, definition, !truncated.is_empty()))?;
                    }
                    writeln!(w.out)?;
                }
                if req.structure && !req.views.is_empty() {
                    let mut definitions = std::collections::HashMap::new();
                    for view in &req.views {
                        let sql = conn.definition(DefinitionKind::View, &req.schema, view).await?;
                        definitions.insert(view.clone(), portable_view(&sql));
                    }
                    let mut w = writer.lock();
                    for view in after_needed(&req.views, |view, other| mentions(&definitions[view], other)) {
                        writeln!(w.out, "-- View {}.{view}", req.schema)?;
                        let sql = statement_end(&definitions[&view]);
                        // SQL Server wants each view alone in its batch.
                        if dialect == Dialect::SqlServer { writeln!(w.out, "GO\n{sql}GO\n")? } else { writeln!(w.out, "{sql}")? }
                    }
                }
                write!(writer.lock().out, "{end}")?;
                writer.lock().out.flush()?;
                drop(writer);
                std::fs::rename(&part, &req.path)?;
                Ok(DumpSummary { path: req.path.clone(), tables: req.tables.len(), rows, truncated })
            }
            .await;
            if result.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            result
        })
    }
}

/// UTC time as `YYYY-MM-DDTHH:MM:SSZ`, without a date library.
fn chrono_like_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_all(engine: &Engine, conn: &str, sql: &str) {
        let run = engine.run(conn, "t", sql, Arc::new(|| {}));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let results = run.results.lock().clone();
            let n = omni_sql::split(sql, omni_sql::SqlDialect::get(Dialect::Sqlite)).len();
            if results.len() == n && results.iter().all(|r| r.state().is_finished()) {
                for r in results {
                    assert_eq!(r.state(), ResultState::Done, "{}", r.sql);
                }
                return;
            }
            assert!(std::time::Instant::now() < deadline, "run did not finish");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn sqlite(engine: &Engine, path: &std::path::Path) -> String {
        let mut cfg = ConnectionConfig::new(Dialect::Sqlite);
        cfg.endpoint = path.display().to_string();
        std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        engine.save_connection(cfg.clone(), None).unwrap();
        cfg.id
    }

    #[test]
    fn referenced_names_come_first_and_cycles_end() {
        let names: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let uses = [("a", "c"), ("c", "d"), ("b", "b")];
        assert_eq!(after_needed(&names, |x, y| uses.contains(&(x, y))), ["b", "d", "c", "a"]);
        let cycle = [("a", "b"), ("b", "a")];
        assert_eq!(after_needed(&names, |x, y| cycle.contains(&(x, y))).len(), 4);
        assert!(mentions("select * from \"v_a\"", "v_a") && !mentions("select * from v_ab", "v_a"));
        assert_eq!(portable_view("CREATE ALGORITHM=UNDEFINED DEFINER=`u`@`%` SQL SECURITY DEFINER VIEW `v` AS select 1"), "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select 1");
    }

    #[test]
    fn dumps_structure_and_rows_that_read_back() {
        let dir = std::env::temp_dir().join(format!("omni-dump-{}", omni_store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Engine::with_store(omni_store::Store::open_in_memory().unwrap()).unwrap();
        let src = sqlite(&engine, &dir.join("src.db"));
        run_all(&engine, &src, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, data BLOB); INSERT INTO t VALUES (1, 'it''s', x'00ff'), (2, NULL, NULL), (3, 'c', NULL)");
        let path = dir.join("out.sql");
        let req = DumpRequest { schema: "main".into(), tables: vec!["t".into()], views: vec![], whole_schema: false, structure: true, data: true, row_limit: Some(2), path: path.clone() };
        let got = futures::executor::block_on(engine.dump(&src, req, CancellationToken::new())).unwrap().unwrap();
        assert_eq!((got.rows, got.truncated.clone()), (2, vec!["t".to_string()]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("CREATE TABLE t"), "{text}");
        assert!(text.contains("(1, 'it''s', X'00ff'),\n  (2, NULL, NULL);"), "{text}");
        assert!(!text.contains("(3,") && !dir.join("out.sql.part").exists(), "{text}");
        let back = sqlite(&engine, &dir.join("back.db"));
        let body: String = text.lines().filter(|l| !l.starts_with("--")).collect::<Vec<_>>().join("\n");
        run_all(&engine, &back, &body);
        let rs = futures::executor::block_on(engine.run_bounded(&back, "SELECT count(*) FROM t", 10, true, CancellationToken::new())).unwrap().unwrap();
        assert_eq!(rs.cell_text(0, 0).as_deref(), Some("2"));
        std::fs::remove_dir_all(&dir).ok();
    }
}