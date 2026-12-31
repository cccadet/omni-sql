//! Analyses: a question with the queries that answer it and the local
//! datasets they read. The datasets live in `local.duckdb`; here is only
//! which ones belong to an analysis (one may belong to several).

use anyhow::{ensure, Context as _, Result};
use rusqlite::{params, OptionalExtension};

use crate::{now_ms, Store};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS analyses (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  title       TEXT NOT NULL,
  notes       TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS analysis_queries (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  analysis_id    INTEGER NOT NULL REFERENCES analyses(id) ON DELETE CASCADE,
  title          TEXT NOT NULL,
  notes          TEXT NOT NULL DEFAULT '',
  sql            TEXT NOT NULL,
  connection_id  TEXT,
  by_agent       INTEGER NOT NULL DEFAULT 0,
  created_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_analysis_queries ON analysis_queries(analysis_id);
CREATE TABLE IF NOT EXISTS analysis_datasets (
  analysis_id  INTEGER NOT NULL REFERENCES analyses(id) ON DELETE CASCADE,
  dataset_id   TEXT NOT NULL,
  PRIMARY KEY (analysis_id, dataset_id)
);
"#;

pub const MAX_ANALYSES: usize = 1000;
pub const MAX_ANALYSIS_QUERIES: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub id: i64,
    pub title: String,
    /// The question it answers and what to know about it; may be empty.
    pub notes: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// In the order they were saved.
    pub queries: Vec<AnalysisQuery>,
    /// Ids of local datasets.
    pub datasets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisQuery {
    pub id: i64,
    pub title: String,
    pub notes: String,
    pub sql: String,
    pub connection_id: Option<String>,
    /// Saved by an MCP client, not in the window.
    pub by_agent: bool,
    pub created_at: i64,
}

/// A query to keep in an analysis.
#[derive(Debug, Clone, Default)]
pub struct NewQuery {
    pub title: String,
    pub notes: String,
    pub sql: String,
    pub connection_id: Option<String>,
    pub by_agent: bool,
}

impl Store {
    /// Every analysis, the last one changed first.
    pub fn analyses(&self) -> Result<Vec<Analysis>> {
        let db = self.db.lock();
        let mut all: Vec<Analysis> = db
            .prepare("SELECT id, title, notes, created_at, updated_at FROM analyses ORDER BY updated_at DESC, id DESC")?
            .query_map([], |r| {
                Ok(Analysis { id: r.get(0)?, title: r.get(1)?, notes: r.get(2)?, created_at: r.get(3)?, updated_at: r.get(4)?, queries: vec![], datasets: vec![] })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let at: std::collections::HashMap<i64, usize> = all.iter().enumerate().map(|(i, a)| (a.id, i)).collect();
        let mut st = db.prepare("SELECT analysis_id, id, title, notes, sql, connection_id, by_agent, created_at FROM analysis_queries ORDER BY id")?;
        let queries = st.query_map([], |r| {
            let q = AnalysisQuery { id: r.get(1)?, title: r.get(2)?, notes: r.get(3)?, sql: r.get(4)?, connection_id: r.get(5)?, by_agent: r.get(6)?, created_at: r.get(7)? };
            Ok((r.get::<_, i64>(0)?, q))
        })?;
        for row in queries {
            let (id, query) = row?;
            if let Some(i) = at.get(&id) {
                all[*i].queries.push(query);
            }
        }
        let mut st = db.prepare("SELECT analysis_id, dataset_id FROM analysis_datasets ORDER BY rowid")?;
        for row in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (id, dataset) = row?;
            if let Some(i) = at.get(&id) {
                all[*i].datasets.push(dataset);
            }
        }
        Ok(all)
    }

    pub fn analysis(&self, id: i64) -> Result<Option<Analysis>> {
        Ok(self.analyses()?.into_iter().find(|a| a.id == id))
    }

    /// The analysis with this title, whatever the case.
    pub fn analysis_titled(&self, title: &str) -> Result<Option<Analysis>> {
        // Not in SQL: SQLite's lower() leaves "É" as it is.
        let title = title.trim().to_lowercase();
        Ok(self.analyses()?.into_iter().find(|a| a.title.to_lowercase() == title))
    }

    /// Creates an analysis; its title must be new.
    pub fn create_analysis(&self, title: &str, notes: &str) -> Result<i64> {
        self.check_title(title, None)?;
        ensure!(self.analyses()?.len() < MAX_ANALYSES, "there are already {MAX_ANALYSES} analyses; delete some first");
        let db = self.db.lock();
        let now = now_ms();
        db.execute("INSERT INTO analyses (title, notes, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)", params![title.trim(), notes.trim(), now])?;
        Ok(db.last_insert_rowid())
    }

    pub fn update_analysis(&self, id: i64, title: &str, notes: &str) -> Result<()> {
        self.check_title(title, Some(id))?;
        let changed = self.db.lock().execute("UPDATE analyses SET title = ?2, notes = ?3, updated_at = ?4 WHERE id = ?1", params![id, title.trim(), notes.trim(), now_ms()])?;
        ensure!(changed == 1, "the analysis no longer exists");
        Ok(())
    }

    fn check_title(&self, title: &str, id: Option<i64>) -> Result<()> {
        ensure!(!title.trim().is_empty(), "the analysis needs a title");
        ensure!(self.analysis_titled(title)?.is_none_or(|a| Some(a.id) == id), "there is already an analysis with this title");
        Ok(())
    }

    /// Removes the analysis and its saved queries; its datasets stay.
    pub fn delete_analysis(&self, id: i64) -> Result<()> {
        self.db.lock().execute("DELETE FROM analyses WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Keeps a query in an analysis; the same title and SQL are kept once.
    pub fn save_analysis_query(&self, analysis: i64, q: &NewQuery) -> Result<i64> {
        ensure!(!q.title.trim().is_empty() && !q.sql.trim().is_empty(), "the query needs a title and SQL");
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        touch(&tx, analysis)?;
        let same: Option<i64> = tx
            .query_row(
                "SELECT id FROM analysis_queries WHERE analysis_id = ?1 AND title = ?2 AND sql = ?3 AND connection_id IS ?4",
                params![analysis, q.title.trim(), q.sql, q.connection_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = same {
            return Ok(id);
        }
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM analysis_queries WHERE analysis_id = ?1", [analysis], |r| r.get(0))?;
        ensure!((count as usize) < MAX_ANALYSIS_QUERIES, "the analysis already has {MAX_ANALYSIS_QUERIES} queries; remove some first");
        tx.execute(
            "INSERT INTO analysis_queries (analysis_id, title, notes, sql, connection_id, by_agent, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![analysis, q.title.trim(), q.notes.trim(), q.sql, q.connection_id, q.by_agent, now_ms()],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    pub fn delete_analysis_query(&self, id: i64) -> Result<()> {
        self.db.lock().execute("DELETE FROM analysis_queries WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn link_dataset(&self, analysis: i64, dataset: &str) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        touch(&tx, analysis)?;
        tx.execute("INSERT OR IGNORE INTO analysis_datasets (analysis_id, dataset_id) VALUES (?1, ?2)", params![analysis, dataset])?;
        Ok(tx.commit()?)
    }

    pub fn unlink_dataset(&self, analysis: i64, dataset: &str) -> Result<()> {
        self.db.lock().execute("DELETE FROM analysis_datasets WHERE analysis_id = ?1 AND dataset_id = ?2", params![analysis, dataset])?;
        Ok(())
    }

    /// The dataset was deleted: no analysis has it any more.
    pub fn forget_dataset(&self, dataset: &str) -> Result<()> {
        self.db.lock().execute("DELETE FROM analysis_datasets WHERE dataset_id = ?1", [dataset])?;
        Ok(())
    }
}

fn touch(db: &rusqlite::Connection, analysis: i64) -> Result<()> {
    let changed = db.execute("UPDATE analyses SET updated_at = ?2 WHERE id = ?1", params![analysis, now_ms()]).context("saving the analysis")?;
    ensure!(changed == 1, "the analysis no longer exists");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_analysis_keeps_its_queries_and_shares_datasets() {
        let s = Store::open_in_memory().unwrap();
        let sales = s.create_analysis(" Época 2026 ", "Which regions?").unwrap();
        let churn = s.create_analysis("Churn", "").unwrap();
        assert!(s.create_analysis("ÉPOCA 2026", "").is_err(), "titles are unique whatever the case");
        assert!(s.update_analysis(churn, "época 2026", "").is_err());
        s.update_analysis(sales, "Época 2026", "Which regions met it?").unwrap();

        let q = NewQuery { title: "Totals".into(), sql: "select 1".into(), connection_id: Some("c1".into()), by_agent: true, ..Default::default() };
        let id = s.save_analysis_query(sales, &q).unwrap();
        assert_eq!(s.save_analysis_query(sales, &q).unwrap(), id, "saved once");
        // Same title, other SQL: both stay.
        s.save_analysis_query(sales, &NewQuery { sql: "select 2".into(), ..q.clone() }).unwrap();
        for analysis in [sales, churn, sales] {
            s.link_dataset(analysis, "d1").unwrap();
        }
        s.link_dataset(sales, "d2").unwrap();
        s.clear_history().unwrap();

        let a = s.analysis_titled("época 2026").unwrap().unwrap();
        assert_eq!((a.notes.as_str(), a.queries.len(), a.datasets.as_slice()), ("Which regions met it?", 2, ["d1".to_string(), "d2".into()].as_slice()));
        assert!(a.queries[0].by_agent);

        s.unlink_dataset(sales, "d1").unwrap();
        assert_eq!(s.analysis(churn).unwrap().unwrap().datasets, ["d1"]);
        s.forget_dataset("d1").unwrap();
        assert!(s.analysis(churn).unwrap().unwrap().datasets.is_empty());

        s.delete_analysis(sales).unwrap();
        assert!(s.save_analysis_query(sales, &q).is_err());
        assert!(s.link_dataset(sales, "d1").is_err());
        let left: i64 = s.db.lock().query_row("SELECT (SELECT COUNT(*) FROM analysis_queries) + (SELECT COUNT(*) FROM analysis_datasets)", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "its queries and links go with it");
    }
}
