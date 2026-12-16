//! SQL dump of tables (the old app's `export.dump`): DDL and/or INSERT
//! statements written to `<path>.part` and renamed into place only when
//! complete, so a failure never leaves a partial file under the name.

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
    rows: usize,
    limit: Option<usize>,
    truncated: bool,
    error: Option<anyhow::Error>,
}

impl Writer {
    fn batch(&mut self, batch: &arrow::record_batch::RecordBatch) -> Result<bool> {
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
        self.spawn(async move {
            if req.tables.is_empty() || (!req.structure && !req.data) {
                bail!("choose at least one table, and structure, data or both");
            }
            let e = this.entry(&conn_id)?;
            let params = this.params(&e)?;
            let dialect = params.config.dialect;
            if matches!(dialect, Dialect::MongoDb | Dialect::S3 | Dialect::DuckDb) {
                bail!("SQL dumps are available for relational connections");
            }
            let mut conn = this.driver(dialect)?.connect(&params).await?;
            let part = PathBuf::from(format!("{}.part", req.path.display()));
            let result = async {
                let file = std::io::BufWriter::new(std::fs::File::create(&part)?);
                let writer = Arc::new(Mutex::new(Writer {
                    out: file,
                    dialect,
                    target: String::new(),
                    columns: None,
                    rows: 0,
                    limit: req.row_limit,
                    truncated: false,
                    error: None,
                }));
                let now = chrono_like_now();
                writeln!(writer.lock().out, "-- omni-sql dump · {} · schema {} · {now}\n", dialect.label(), req.schema)?;
                let (mut rows, mut truncated) = (0, Vec::new());
                for table in &req.tables {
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
                    if req.structure {
                        let ddl = conn.definition(DefinitionKind::Table, &req.schema, table).await?;
                        writeln!(writer.lock().out, "{}", statement_end(&ddl))?;
                    }
                    if !req.data {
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
                    writeln!(w.out)?;
                    rows += w.rows;
                    if w.truncated {
                        truncated.push(table.clone());
                    }
                }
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
        engine.save_connection(cfg.clone(), None).unwrap();
        cfg.id
    }

    #[test]
    fn dumps_structure_and_rows_that_read_back() {
        let dir = std::env::temp_dir().join(format!("omni-dump-{}", omni_store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Engine::with_store(omni_store::Store::open_in_memory().unwrap()).unwrap();
        let src = sqlite(&engine, &dir.join("src.db"));
        run_all(&engine, &src, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, data BLOB); INSERT INTO t VALUES (1, 'it''s', x'00ff'), (2, NULL, NULL), (3, 'c', NULL)");
        let path = dir.join("out.sql");
        let req = DumpRequest { schema: "main".into(), tables: vec!["t".into()], structure: true, data: true, row_limit: Some(2), path: path.clone() };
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