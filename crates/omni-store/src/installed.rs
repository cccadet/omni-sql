//! The Microsoft Store version keeps its data apart from the installed (or
//! portable) copy's (see `omni_core::paths`). This brings that copy's data
//! over in two steps: `stage` copies its files while the app runs, and
//! `apply` merges them the next time it starts, before anything reads them.
//! The other copy's files are only read.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use omni_core::{ConnectionConfig, Dialect};
use rusqlite::params;

use crate::{secrets, Store};

/// Set once the user imported or said no, so the app asks only once.
pub const ANSWERED: &str = "import.installedAnswered";

/// The error of `stage` while the other copy runs.
pub const STILL_OPEN: &str = "the installed omni-sql is open";

/// Written last: without it the copy was interrupted, and is discarded.
const READY: &str = "ready";

/// The installed copy's data folder, when this is the Store version and there
/// is one. `OMNI_SQL_IMPORT_FROM` points elsewhere (development and tests).
pub fn source() -> Option<PathBuf> {
    let dir = match std::env::var_os("OMNI_SQL_IMPORT_FROM") {
        Some(dir) => PathBuf::from(dir),
        None => {
            omni_core::paths::package_family()?;
            dirs::data_dir()?.join("omni-sql")
        }
    };
    dir.join("omni-sql.db").is_file().then_some(dir)
}

pub fn analysis_in(dir: &Path) -> PathBuf {
    dir.join("analysis").join("local.duckdb")
}

fn wal(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn pending(store: &Path) -> PathBuf {
    store.with_file_name("import")
}

/// Opens a file that no other program has open (Windows only: the Store
/// version exists nowhere else). Waits a little: an antivirus may be reading it.
fn open_alone(path: &Path, wait: Duration) -> io::Result<File> {
    let deadline = Instant::now() + wait;
    loop {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
        match options.open(path) {
            // ERROR_SHARING_VIOLATION
            Err(e) if cfg!(windows) && e.raw_os_error() == Some(32) && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            result => return result,
        }
    }
}

fn open_source(path: &Path) -> Result<Option<File>> {
    match open_alone(path, Duration::from_secs(1)) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if cfg!(windows) && e.raw_os_error() == Some(32) => bail!(STILL_OPEN),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Copies the data in `from` beside the app database `store`, and the saved
/// passwords to this version's own entries. `with_analysis`: also the local
/// analysis database. Returns how many passwords could not be copied.
pub fn stage(from: &Path, store: &Path, with_analysis: bool) -> Result<usize> {
    let dir = pending(store);
    discard(&dir)?;
    let (db, analysis) = (from.join("omni-sql.db"), analysis_in(from));
    let mut files = vec![(db.clone(), "omni-sql.db"), (wal(&db, "-wal"), "omni-sql.db-wal")];
    if with_analysis {
        files.push((analysis.clone(), "local.duckdb"));
        files.push((wal(&analysis, ".wal"), "local.duckdb.wal"));
    }
    // All open before the first copy, so the other copy cannot start halfway.
    let mut open = Vec::new();
    for (path, name) in files {
        if let Some(file) = open_source(&path)? {
            open.push((file, name));
        }
    }
    std::fs::create_dir_all(&dir)?;
    let copied = (|| {
        for (mut file, name) in open {
            io::copy(&mut file, &mut File::create(dir.join(name))?).with_context(|| format!("copying {name}"))?;
        }
        // Reads the log, checks that it is a database of the app and brings an
        // older one up to date.
        let staged = Store::open(dir.join("omni-sql.db"))?;
        let failed = staged.connections()?.iter().filter(|c| adopt_password(c)).count();
        drop(staged);
        File::create(dir.join(READY))?;
        Ok(failed)
    })();
    if copied.is_err() {
        let _ = discard(&dir);
    }
    copied
}

/// Whether copying the connection's password failed.
fn adopt_password(c: &ConnectionConfig) -> bool {
    secrets::adopt(c).inspect_err(|e| tracing::warn!("password of an imported connection: {e:#}")).is_err()
}

fn discard(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", dir.display())),
        _ => Ok(()),
    }
}

/// Merges what `stage` copied, if anything. Called at startup, before the app
/// opens its databases. Returns whether there was something to import.
pub fn apply(store: &Path, analysis: &Path) -> Result<bool> {
    let dir = pending(store);
    if !dir.exists() {
        return Ok(false);
    }
    if !dir.join(READY).exists() {
        discard(&dir)?;
        return Ok(false);
    }
    // The window that asked for the import may still be closing.
    for file in [store, analysis] {
        match open_alone(file, Duration::from_secs(15)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e).with_context(|| format!("waiting for {}", file.display())),
            _ => {}
        }
    }
    let result = (|| {
        let datasets = dir.join("local.duckdb").exists();
        if datasets {
            replace_analysis(&dir, analysis)?;
        }
        let store = Store::open(store)?;
        store.merge(&dir.join("omni-sql.db"), datasets)?;
        store.set_setting(ANSWERED, &true)
    })();
    // After a failure too: the app then offers the import again.
    discard(&dir)?;
    result.map(|()| true)
}

/// The one here has no datasets (the caller of `stage` checked), but may have
/// tables made by hand: it is kept beside, not deleted.
fn replace_analysis(dir: &Path, analysis: &Path) -> Result<()> {
    std::fs::create_dir_all(analysis.parent().context("the analysis database has no folder")?)?;
    let kept = analysis.with_file_name(format!("local.before-import-{}.duckdb", crate::now_ms()));
    // The logs first: one must never sit beside another database.
    for (from, to) in [(wal(analysis, ".wal"), wal(&kept, ".wal")), (analysis.to_path_buf(), kept)] {
        if from.exists() {
            std::fs::rename(&from, &to)?;
        }
    }
    let staged = dir.join("local.duckdb");
    for (from, to) in [(wal(&staged, ".wal"), wal(analysis, ".wal")), (staged, analysis.to_path_buf())] {
        if from.exists() {
            std::fs::rename(&from, &to)?;
        }
    }
    Ok(())
}

impl Store {
    /// Adds everything in the app database `other`. What both have (the same
    /// connection, folder, tab, analysis or setting) becomes the other's; the
    /// rest stays. `datasets`: the other's local datasets came along too.
    fn merge(&self, other: &Path, datasets: bool) -> Result<()> {
        let mut db = self.db.lock();
        db.execute("ATTACH DATABASE ?1 AS other", [other.to_string_lossy()])?;
        let merged = (|| -> Result<()> {
            let tx = db.transaction()?;
            // Each copy made its own local analysis connection; one is enough.
            let duckdb = Dialect::DuckDb.id();
            let theirs: Option<String> = tx.query_row("SELECT min(id) FROM other.connections WHERE dialect = ?1", [duckdb], |r| r.get(0))?;
            if let Some(theirs) = theirs {
                let ours = "SELECT id FROM main.connections WHERE dialect = ?2 AND id NOT IN (SELECT id FROM other.connections)";
                for table in ["tabs", "history", "analysis_queries"] {
                    tx.execute(&format!("UPDATE main.{table} SET connection_id = ?1 WHERE connection_id IN ({ours})"), params![theirs, duckdb])?;
                }
                tx.execute("DELETE FROM main.connections WHERE dialect = ?1 AND id NOT IN (SELECT id FROM other.connections)", [duckdb])?;
            }
            tx.execute_batch(
                "INSERT INTO main.connection_groups (id, name, position)
                   SELECT id, name, position FROM other.connection_groups WHERE true
                   ON CONFLICT(id) DO UPDATE SET name = excluded.name, position = excluded.position;
                 INSERT INTO main.connections (id, label, dialect, endpoint, user, options_json, schemas_json, group_id, position)
                   SELECT id, label, dialect, endpoint, user, options_json, schemas_json, group_id, position FROM other.connections WHERE true
                   ON CONFLICT(id) DO UPDATE SET label = excluded.label, dialect = excluded.dialect, endpoint = excluded.endpoint,
                     user = excluded.user, options_json = excluded.options_json, schemas_json = excluded.schemas_json,
                     group_id = excluded.group_id, position = excluded.position;
                 INSERT OR REPLACE INTO main.metadata (connection_id, schema, payload_json, synced_at)
                   SELECT connection_id, schema, payload_json, synced_at FROM other.metadata;
                 INSERT OR REPLACE INTO main.settings (key, value_json) SELECT key, value_json FROM other.settings;
                 INSERT INTO main.history (connection_id, sql, executed_at, elapsed_ms, rows, error)
                   SELECT connection_id, sql, executed_at, elapsed_ms, rows, error FROM other.history o
                   WHERE NOT EXISTS (SELECT 1 FROM main.history h WHERE h.executed_at = o.executed_at AND h.sql = o.sql AND h.connection_id IS o.connection_id)
                   ORDER BY o.id;",
            )?;
            merge_analyses(&tx, datasets)?;
            // Theirs first, then the ones here that have something written.
            if tx.query_row("SELECT count(*) FROM other.tabs", [], |r| r.get::<_, i64>(0))? > 0 {
                tx.execute_batch(
                    "DELETE FROM main.tabs WHERE trim(sql) = '' OR id IN (SELECT id FROM other.tabs);
                     UPDATE main.tabs SET active = 0, position = position + (SELECT max(position) + 1 FROM other.tabs);
                     INSERT INTO main.tabs (id, position, title, connection_id, sql, active, query_limit, file_path, saved_sql)
                       SELECT id, position, title, connection_id, sql, active, query_limit, file_path, saved_sql FROM other.tabs;",
                )?;
            }
            tx.commit()?;
            Ok(())
        })();
        db.execute_batch("DETACH DATABASE other")?;
        merged
    }
}

/// Analyses are the same when their titles are: the ids are numbers that each
/// copy gave on its own.
fn merge_analyses(tx: &rusqlite::Transaction, datasets: bool) -> Result<()> {
    let titles = |db: &str| -> Result<Vec<(i64, String)>> {
        let mut st = tx.prepare(&format!("SELECT id, title FROM {db}.analyses ORDER BY id"))?;
        // Not in SQL: SQLite's lower() leaves "É" as it is.
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?.to_lowercase())))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let ours: std::collections::HashMap<String, i64> = titles("main")?.into_iter().map(|(id, title)| (title, id)).collect();
    for (theirs, title) in titles("other")? {
        let id = match ours.get(&title) {
            Some(&id) => {
                tx.execute(
                    "UPDATE main.analyses SET (title, notes, created_at, updated_at) = (SELECT title, notes, created_at, updated_at FROM other.analyses WHERE id = ?2) WHERE id = ?1",
                    [id, theirs],
                )?;
                id
            }
            None => {
                tx.execute("INSERT INTO main.analyses (title, notes, created_at, updated_at) SELECT title, notes, created_at, updated_at FROM other.analyses WHERE id = ?1", [theirs])?;
                tx.last_insert_rowid()
            }
        };
        tx.execute(
            "INSERT INTO main.analysis_queries (analysis_id, title, notes, sql, connection_id, by_agent, created_at)
               SELECT ?1, title, notes, sql, connection_id, by_agent, created_at FROM other.analysis_queries o
               WHERE analysis_id = ?2 AND NOT EXISTS (SELECT 1 FROM main.analysis_queries q WHERE q.analysis_id = ?1 AND q.title = o.title AND q.sql = o.sql AND q.connection_id IS o.connection_id)
               ORDER BY o.id",
            [id, theirs],
        )?;
        if datasets {
            tx.execute("INSERT OR IGNORE INTO main.analysis_datasets (analysis_id, dataset_id) SELECT ?1, dataset_id FROM other.analysis_datasets WHERE analysis_id = ?2 ORDER BY rowid", [id, theirs])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyses::NewQuery;
    use crate::{HistoryEntry, TabRecord};

    struct Folder(PathBuf);
    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("omni-installed-{name}-{}-{}", std::process::id(), crate::now_ms()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn connection(id: &str, label: &str, dialect: Dialect) -> ConnectionConfig {
        let mut c = ConnectionConfig::new(dialect);
        c.id = id.into();
        c.label = label.into();
        c
    }

    fn run(sql: &str, at: i64) -> HistoryEntry {
        HistoryEntry { id: 0, connection_id: Some("pg".into()), sql: sql.into(), executed_at: at, elapsed_ms: 1, rows: Some(1), error: None }
    }

    #[test]
    fn an_installed_copys_data_joins_what_is_here() {
        let root = Folder::new("merge");
        let (from, here) = (root.0.join("installed"), root.0.join("store"));
        let (path, analysis) = (here.join("omni-sql.db"), analysis_in(&here));
        {
            let s = Store::open(from.join("omni-sql.db")).unwrap();
            s.save_group(&omni_core::ConnectionGroup { id: "g".into(), name: "Clientes".into() }).unwrap();
            let mut pg = connection("pg", "Vendas", Dialect::Postgres);
            pg.group_id = Some("g".into());
            s.save_connection(&pg).unwrap();
            s.save_connection(&connection("duck-installed", "Local analysis", Dialect::DuckDb)).unwrap();
            s.save_tabs(&[TabRecord::new("t1", "Pedidos", Some("pg".into()), "SELECT 1", true)]).unwrap();
            s.add_history(&run("SELECT 1", 10)).unwrap();
            s.set_setting("theme", &"dark").unwrap();
            let sales = s.create_analysis("Vendas É", "do instalado").unwrap();
            s.save_analysis_query(sales, &NewQuery { title: "Total".into(), sql: "SELECT 1".into(), connection_id: Some("pg".into()), ..Default::default() }).unwrap();
            s.link_dataset(sales, "ds-1").unwrap();
            s.create_analysis("Metas", "").unwrap();
            std::fs::create_dir_all(from.join("analysis")).unwrap();
            std::fs::write(analysis_in(&from), "installed").unwrap();
            std::fs::write(wal(&analysis_in(&from), ".wal"), "installed log").unwrap();
        }
        {
            let s = Store::open(&path).unwrap();
            s.save_connection(&connection("pg", "Vendas (antiga)", Dialect::Postgres)).unwrap();
            s.save_connection(&connection("my", "Só daqui", Dialect::MySql)).unwrap();
            s.save_connection(&connection("duck-store", "Análise local", Dialect::DuckDb)).unwrap();
            s.save_tabs(&[
                TabRecord::new("blank", "Consulta 1", None, "", true),
                TabRecord::new("mine", "Minha", Some("duck-store".into()), "SELECT 2", false),
            ])
            .unwrap();
            s.set_setting("theme", &"light").unwrap();
            // Another id than the installed copy's "Vendas É".
            s.create_analysis("Só daqui", "").unwrap();
            let sales = s.create_analysis("vendas é", "da Store").unwrap();
            s.save_analysis_query(sales, &NewQuery { title: "Minha".into(), sql: "SELECT 2".into(), connection_id: Some("duck-store".into()), ..Default::default() }).unwrap();
            s.set_setting("only-here", &1).unwrap();
            std::fs::create_dir_all(here.join("analysis")).unwrap();
            std::fs::write(&analysis, "store").unwrap();
        }
        // Twice: importing again adds nothing.
        for _ in 0..2 {
            stage(&from, &path, true).unwrap();
            assert!(apply(&path, &analysis).unwrap());
        }
        assert!(!apply(&path, &analysis).unwrap(), "nothing left to import");

        let s = Store::open(&path).unwrap();
        let mut labels: Vec<_> = s.connections().unwrap().into_iter().map(|c| (c.id, c.label, c.group_id)).collect();
        labels.sort();
        assert_eq!(
            labels,
            [
                ("duck-installed".into(), "Local analysis".into(), None),
                ("my".into(), "Só daqui".into(), None),
                ("pg".into(), "Vendas".into(), Some("g".to_string())),
            ] as [(String, String, Option<String>); 3]
        );
        let tabs: Vec<_> = s.tabs().unwrap().into_iter().map(|t| (t.id, t.connection_id.unwrap_or_default(), t.active)).collect();
        assert_eq!(tabs, [("t1".into(), "pg".into(), true), ("mine".into(), "duck-installed".into(), false)] as [(String, String, bool); 2]);
        assert_eq!(s.history(None, "", 10).unwrap().len(), 1);
        assert_eq!(s.setting::<String>("theme").as_deref(), Some("dark"));
        assert_eq!(s.setting::<i32>("only-here"), Some(1));
        assert_eq!(s.setting::<bool>(ANSWERED), Some(true));
        let mut analyses: Vec<_> = s.analyses().unwrap().into_iter().map(|a| a.title).collect();
        analyses.sort();
        assert_eq!(analyses, ["Metas", "Só daqui", "Vendas É"]);
        let sales = s.analysis_titled("vendas é").unwrap().unwrap();
        assert_eq!((sales.notes.as_str(), sales.datasets), ("do instalado", vec!["ds-1".to_string()]));
        let queries: Vec<_> = sales.queries.into_iter().map(|q| (q.title, q.connection_id.unwrap_or_default())).collect();
        assert_eq!(queries, [("Minha".into(), "duck-installed".into()), ("Total".into(), "pg".into())] as [(String, String); 2]);

        assert_eq!(std::fs::read_to_string(&analysis).unwrap(), "installed");
        assert_eq!(std::fs::read_to_string(wal(&analysis, ".wal")).unwrap(), "installed log");
        let kept = std::fs::read_dir(here.join("analysis")).unwrap().filter_map(|f| std::fs::read_to_string(f.unwrap().path()).ok()).any(|t| t == "store");
        assert!(kept, "the replaced analysis database is kept");
        assert_eq!(std::fs::read_to_string(analysis_in(&from)).unwrap(), "installed", "the source is only read");
    }

    #[test]
    fn an_interrupted_or_invalid_copy_changes_nothing() {
        let root = Folder::new("broken");
        let (from, path) = (root.0.join("installed"), root.0.join("store").join("omni-sql.db"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("omni-sql.db"), "not a database, only a text long enough to be read as one".repeat(20)).unwrap();
        assert!(stage(&from, &path, true).is_err());
        assert!(!pending(&path).exists());

        std::fs::create_dir_all(pending(&path)).unwrap();
        std::fs::write(pending(&path).join("omni-sql.db"), "half").unwrap();
        assert!(!apply(&path, &analysis_in(&root.0)).unwrap());
        assert!(!pending(&path).exists());
    }

    #[cfg(windows)]
    #[test]
    fn an_open_installed_copy_is_not_read() {
        let root = Folder::new("open");
        let (from, path) = (root.0.join("installed"), root.0.join("store").join("omni-sql.db"));
        let running = Store::open(from.join("omni-sql.db")).unwrap();
        assert_eq!(stage(&from, &path, true).unwrap_err().to_string(), STILL_OPEN);
        drop(running);
        stage(&from, &path, true).unwrap();
    }
}
