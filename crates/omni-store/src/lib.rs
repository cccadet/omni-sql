//! The app database (`omni-sql.db`) and the OS keyring.
//!
//! One SQLite file holds everything the app persists: connections and
//! groups, the metadata cache, editor tabs (session restore), query history
//! and settings. Secrets never touch it; they live in the OS keyring under
//! the same service/slot the previous app used, so nothing has to migrate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use omni_core::{ConnectionConfig, ConnectionGroup, Dialect, SchemaMeta};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub mod analyses;
pub mod installed;
pub mod local_storage;
pub mod transfer;
pub mod secrets;

const SCHEMA: &str = r#"
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS connection_groups (
  id        TEXT PRIMARY KEY,
  name      TEXT NOT NULL,
  position  INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS connections (
  id            TEXT PRIMARY KEY,
  label         TEXT NOT NULL,
  dialect       TEXT NOT NULL,
  endpoint      TEXT NOT NULL,
  user          TEXT NOT NULL,
  options_json  TEXT NOT NULL DEFAULT '{}',
  schemas_json  TEXT NOT NULL DEFAULT '[]',
  group_id      TEXT REFERENCES connection_groups(id) ON DELETE SET NULL,
  position      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS metadata (
  connection_id TEXT NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
  schema        TEXT NOT NULL,
  payload_json  TEXT NOT NULL,
  synced_at     INTEGER NOT NULL,
  PRIMARY KEY (connection_id, schema)
);
CREATE TABLE IF NOT EXISTS tabs (
  id             TEXT PRIMARY KEY,
  position       INTEGER NOT NULL,
  title          TEXT NOT NULL,
  connection_id  TEXT,
  sql            TEXT NOT NULL,
  active         INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS history (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  connection_id  TEXT,
  sql            TEXT NOT NULL,
  executed_at    INTEGER NOT NULL,
  elapsed_ms     INTEGER NOT NULL,
  rows           INTEGER,
  error          TEXT
);
CREATE INDEX IF NOT EXISTS idx_history_time ON history(executed_at DESC);
CREATE TABLE IF NOT EXISTS settings (
  key         TEXT PRIMARY KEY,
  value_json  TEXT NOT NULL
);
"#;

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Default location of the app database.
pub fn default_path() -> PathBuf {
    if let Ok(p) = std::env::var("OMNI_SQL_DB") {
        return PathBuf::from(p);
    }
    omni_core::paths::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("omni-sql")
        .join("omni-sql.db")
}

/// Location of the previous (Node) app's metadata cache, used for the
/// one-time import of connections and groups.
pub fn legacy_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("OMNI_SQL_METADATA_DB") {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share")))?;
    Some(base.join("omni-sql").join("metadata.db"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabRecord {
    pub id: String,
    pub title: String,
    pub connection_id: Option<String>,
    pub sql: String,
    pub active: bool,
    /// Rows kept per statement (the toolbar's Row limit).
    #[serde(default = "default_query_limit")]
    pub query_limit: u32,
    /// The `.sql` file the tab was saved to or opened from.
    #[serde(default)]
    pub file_path: Option<String>,
    /// The text last written to `file_path`, to tell unsaved changes.
    #[serde(default)]
    pub saved_sql: Option<String>,
}

/// Row limit of a new tab, as in the old app.
pub const DEFAULT_QUERY_LIMIT: u32 = 1000;

/// Row limits offered in the toolbar, as in the old app.
pub const QUERY_LIMITS: [u32; 6] = [10, 100, 500, 1000, 5000, 10000];

fn default_query_limit() -> u32 {
    DEFAULT_QUERY_LIMIT
}

impl TabRecord {
    /// A tab with the defaults for everything but its text.
    pub fn new(id: impl Into<String>, title: impl Into<String>, connection_id: Option<String>, sql: impl Into<String>, active: bool) -> Self {
        Self { id: id.into(), title: title.into(), connection_id, sql: sql.into(), active, query_limit: DEFAULT_QUERY_LIMIT, file_path: None, saved_sql: None }
    }
}

/// Columns added after the first schema.
fn migrate(db: &Connection) -> Result<()> {
    let columns: Vec<String> = db.prepare("SELECT name FROM pragma_table_info('tabs')")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for (name, ddl) in [
        ("query_limit", "ALTER TABLE tabs ADD COLUMN query_limit INTEGER NOT NULL DEFAULT 1000"),
        ("file_path", "ALTER TABLE tabs ADD COLUMN file_path TEXT"),
        ("saved_sql", "ALTER TABLE tabs ADD COLUMN saved_sql TEXT"),
    ] {
        if !columns.iter().any(|c| c == name) {
            db.execute(ddl, [])?;
        }
    }
    Ok(())
}

/// [`HistoryEntry::error`] of a run the user cancelled.
pub const CANCELLED: &str = "cancelled";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: i64,
    pub connection_id: Option<String>,
    pub sql: String,
    pub executed_at: i64,
    pub elapsed_ms: i64,
    pub rows: Option<i64>,
    pub error: Option<String>,
}

/// Thread-safe handle to the app database.
#[derive(Clone)]
pub struct Store {
    db: Arc<Mutex<Connection>>,
    path: PathBuf,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let db = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch(analyses::SCHEMA)?;
        migrate(&db)?;
        Ok(Self { db: Arc::new(Mutex::new(db)), path })
    }

    pub fn open_in_memory() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch(analyses::SCHEMA)?;
        migrate(&db)?;
        Ok(Self { db: Arc::new(Mutex::new(db)), path: PathBuf::from(":memory:") })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    // ───────── connections

    pub fn connections(&self) -> Result<Vec<ConnectionConfig>> {
        let db = self.db.lock();
        let mut st = db.prepare(
            "SELECT id, label, dialect, endpoint, user, options_json, schemas_json, group_id
             FROM connections ORDER BY position, label COLLATE NOCASE",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, label, dialect, endpoint, user, options, schemas, group_id) = row?;
            let Some(dialect) = Dialect::from_id(&dialect) else { continue };
            out.push(ConnectionConfig {
                id,
                label,
                dialect,
                endpoint,
                user,
                options: serde_json::from_str(&options).unwrap_or_default(),
                schemas: serde_json::from_str(&schemas).unwrap_or_default(),
                group_id,
            });
        }
        Ok(out)
    }

    pub fn connection(&self, id: &str) -> Result<Option<ConnectionConfig>> {
        Ok(self.connections()?.into_iter().find(|c| c.id == id))
    }

    pub fn save_connection(&self, c: &ConnectionConfig) -> Result<()> {
        let db = self.db.lock();
        db.execute(
            "INSERT INTO connections (id, label, dialect, endpoint, user, options_json, schemas_json, group_id, position)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, (SELECT COALESCE(MAX(position) + 1, 0) FROM connections))
             ON CONFLICT(id) DO UPDATE SET label = ?2, dialect = ?3, endpoint = ?4, user = ?5,
               options_json = ?6, schemas_json = ?7, group_id = ?8",
            params![
                c.id,
                c.label,
                c.dialect.id(),
                c.endpoint,
                c.user,
                serde_json::to_string(&c.options)?,
                serde_json::to_string(&c.schemas)?,
                c.group_id,
            ],
        )?;
        Ok(())
    }

    pub fn delete_connection(&self, id: &str) -> Result<()> {
        self.db.lock().execute("DELETE FROM connections WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn move_connection(&self, id: &str, group_id: Option<&str>) -> Result<()> {
        self.db.lock().execute("UPDATE connections SET group_id = ?2 WHERE id = ?1", params![id, group_id])?;
        Ok(())
    }

    // ───────── groups

    pub fn groups(&self) -> Result<Vec<ConnectionGroup>> {
        let db = self.db.lock();
        let mut st = db.prepare("SELECT id, name FROM connection_groups ORDER BY position, name COLLATE NOCASE")?;
        let rows = st.query_map([], |r| Ok(ConnectionGroup { id: r.get(0)?, name: r.get(1)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_group(&self, g: &ConnectionGroup) -> Result<()> {
        self.db.lock().execute(
            "INSERT INTO connection_groups (id, name, position)
             VALUES (?1, ?2, (SELECT COALESCE(MAX(position) + 1, 0) FROM connection_groups))
             ON CONFLICT(id) DO UPDATE SET name = ?2",
            params![g.id, g.name],
        )?;
        Ok(())
    }

    pub fn delete_group(&self, id: &str) -> Result<()> {
        self.db.lock().execute("DELETE FROM connection_groups WHERE id = ?1", [id])?;
        Ok(())
    }

    // ───────── metadata cache

    /// Replaces the connection's cached catalog: schemas no longer selected
    /// for sync, or dropped in the database, leave it.
    pub fn save_metadata(&self, connection_id: &str, schemas: &[SchemaMeta]) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM metadata WHERE connection_id = ?1", [connection_id])?;
        let now = now_ms();
        for s in schemas {
            tx.execute(
                "INSERT INTO metadata (connection_id, schema, payload_json, synced_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(connection_id, schema) DO UPDATE SET payload_json = ?3, synced_at = ?4",
                params![connection_id, s.name, serde_json::to_string(s)?, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Saves details learned about a cached catalog, which stays as old as it was.
    pub fn update_metadata(&self, connection_id: &str, schemas: &[SchemaMeta]) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        for s in schemas {
            tx.execute("UPDATE metadata SET payload_json = ?3 WHERE connection_id = ?1 AND schema = ?2", params![connection_id, s.name, serde_json::to_string(s)?])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn metadata(&self, connection_id: &str) -> Result<(Vec<SchemaMeta>, Option<i64>)> {
        let db = self.db.lock();
        let mut st = db.prepare(
            "SELECT payload_json, synced_at FROM metadata WHERE connection_id = ?1 ORDER BY schema",
        )?;
        let mut out = Vec::new();
        let mut synced: Option<i64> = None;
        for row in st.query_map([connection_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (json, at) = row?;
            if let Ok(s) = serde_json::from_str::<SchemaMeta>(&json) {
                out.push(s);
            }
            synced = Some(synced.map_or(at, |s: i64| s.min(at)));
        }
        Ok((out, synced))
    }

    // ───────── tabs (session restore)

    pub fn tabs(&self) -> Result<Vec<TabRecord>> {
        let db = self.db.lock();
        let mut st = db.prepare("SELECT id, title, connection_id, sql, active, query_limit, file_path, saved_sql FROM tabs ORDER BY position")?;
        let rows = st.query_map([], |r| {
            Ok(TabRecord {
                id: r.get(0)?,
                title: r.get(1)?,
                connection_id: r.get(2)?,
                sql: r.get(3)?,
                active: r.get::<_, i64>(4)? != 0,
                query_limit: r.get::<_, i64>(5)?.clamp(1, u32::MAX as i64) as u32,
                file_path: r.get(6)?,
                saved_sql: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_tabs(&self, tabs: &[TabRecord]) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM tabs", [])?;
        for (i, t) in tabs.iter().enumerate() {
            tx.execute(
                "INSERT INTO tabs (id, position, title, connection_id, sql, active, query_limit, file_path, saved_sql) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![t.id, i as i64, t.title, t.connection_id, t.sql, t.active as i64, t.query_limit as i64, t.file_path, t.saved_sql],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Writes only what changed since `before` (what this window last read or
    /// wrote): tabs that another copy of the app opened or edited stay.
    pub fn update_tabs(&self, before: &[TabRecord], tabs: &[TabRecord]) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        for gone in before.iter().filter(|b| !tabs.iter().any(|t| t.id == b.id)) {
            tx.execute("DELETE FROM tabs WHERE id = ?1", [&gone.id])?;
        }
        for (i, t) in tabs.iter().enumerate() {
            let old = before.iter().position(|b| b.id == t.id);
            if old.is_some_and(|o| before[o] == *t) {
                // Closing a tab moves the others: the stored place may differ
                // even when the list looks the same.
                tx.execute("UPDATE tabs SET position = ?2 WHERE id = ?1 AND position <> ?2", params![t.id, i as i64])?;
                continue;
            }
            tx.execute(
                "INSERT OR REPLACE INTO tabs (id, position, title, connection_id, sql, active, query_limit, file_path, saved_sql) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![t.id, i as i64, t.title, t.connection_id, t.sql, t.active as i64, t.query_limit as i64, t.file_path, t.saved_sql],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ───────── history

    pub fn add_history(&self, e: &HistoryEntry) -> Result<()> {
        let db = self.db.lock();
        db.execute(
            "INSERT INTO history (connection_id, sql, executed_at, elapsed_ms, rows, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![e.connection_id, e.sql, e.executed_at, e.elapsed_ms, e.rows, e.error],
        )?;
        // Keep the history bounded.
        db.execute("DELETE FROM history WHERE id NOT IN (SELECT id FROM history ORDER BY executed_at DESC LIMIT 5000)", [])?;
        Ok(())
    }

    pub fn history(&self, connection_id: Option<&str>, search: &str, limit: usize) -> Result<Vec<HistoryEntry>> {
        let db = self.db.lock();
        let mut st = db.prepare(
            "SELECT id, connection_id, sql, executed_at, elapsed_ms, rows, error FROM history
             WHERE (?1 IS NULL OR connection_id = ?1) AND (?2 = '' OR sql LIKE '%' || ?2 || '%')
             ORDER BY executed_at DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![connection_id, search, limit as i64], |r| {
            Ok(HistoryEntry {
                id: r.get(0)?,
                connection_id: r.get(1)?,
                sql: r.get(2)?,
                executed_at: r.get(3)?,
                elapsed_ms: r.get(4)?,
                rows: r.get(5)?,
                error: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn clear_history(&self) -> Result<()> {
        self.db.lock().execute("DELETE FROM history", [])?;
        Ok(())
    }

    // ───────── settings

    pub fn setting<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let db = self.db.lock();
        let json: Option<String> = db
            .query_row("SELECT value_json FROM settings WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        json.and_then(|j| serde_json::from_str(&j).ok())
    }

    pub fn set_setting<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.db.lock().execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value_json = ?2",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    // ───────── one-time import from the previous app

    /// Imports connections and groups from the previous app's metadata.db,
    /// once. Returns how many connections were imported.
    pub fn import_legacy_once(&self, legacy: &Path) -> Result<usize> {
        if self.setting::<bool>("legacy_imported").unwrap_or(false) || !legacy.exists() {
            return Ok(0);
        }
        let old = Connection::open_with_flags(legacy, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", legacy.display()))?;
        let has = |table: &str| -> bool {
            old.query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |_| Ok(()))
                .optional()
                .ok()
                .flatten()
                .is_some()
        };
        if has("connection_groups") {
            let mut st = old.prepare("SELECT id, name FROM connection_groups")?;
            for g in st.query_map([], |r| Ok(ConnectionGroup { id: r.get(0)?, name: r.get(1)? }))? {
                self.save_group(&g?)?;
            }
        }
        let mut imported = 0;
        if has("connections") {
            let group_col = old.prepare("SELECT group_id FROM connections LIMIT 0").is_ok();
            let sql = if group_col {
                "SELECT id, label, dialect, endpoint, user, options_json, schemas_json, group_id FROM connections"
            } else {
                "SELECT id, label, dialect, endpoint, user, options_json, schemas_json, NULL FROM connections"
            };
            let mut st = old.prepare(sql)?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })?;
            for row in rows {
                let (id, label, dialect, endpoint, user, options, schemas, group_id) = row?;
                let Some(dialect) = Dialect::from_id(&dialect) else { continue };
                self.save_connection(&ConnectionConfig {
                    id,
                    label,
                    dialect,
                    endpoint,
                    user,
                    options: options.and_then(|o| serde_json::from_str(&o).ok()).unwrap_or_default(),
                    schemas: schemas.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                    group_id,
                })?;
                imported += 1;
            }
        }
        self.set_setting("legacy_imported", &true)?;
        Ok(imported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core::{ColumnMeta, RelationKind, RelationMeta};

    #[test]
    fn connections_groups_metadata_tabs_roundtrip() {
        let s = Store::open_in_memory().unwrap();
        let g = ConnectionGroup { id: "g1".into(), name: "Prod".into() };
        s.save_group(&g).unwrap();
        let mut c = ConnectionConfig::new(Dialect::Postgres);
        c.label = "Local".into();
        c.endpoint = "localhost:5432/db".into();
        c.group_id = Some("g1".into());
        c.options.insert("ssl".into(), omni_core::OptionValue::Bool(true));
        s.save_connection(&c).unwrap();
        assert_eq!(s.connections().unwrap(), vec![c.clone()]);

        let schema = SchemaMeta {
            name: "public".into(),
            relations: vec![RelationMeta {
                name: "t".into(),
                kind: RelationKind::Table,
                description: None,
                columns: vec![ColumnMeta {
                    name: "id".into(),
                    data_type: "int".into(),
                    nullable: false,
                    is_primary_key: true,
                    default_value: None,
                    description: None,
                    foreign_key_to: None,
                    fields: vec![],
                }],
                constraints: vec![],
                stats: None,
            }],
            functions: vec![],
        };
        // A later sync of other schemas leaves only those.
        let unselected = SchemaMeta { name: "old".into(), relations: vec![], functions: vec![] };
        s.save_metadata(&c.id, &[unselected]).unwrap();
        s.save_metadata(&c.id, std::slice::from_ref(&schema)).unwrap();
        assert_eq!(s.metadata(&c.id).unwrap().0, vec![schema]);

        s.delete_group("g1").unwrap();
        assert_eq!(s.connections().unwrap()[0].group_id, None, "ON DELETE SET NULL");
        s.delete_connection(&c.id).unwrap();
        assert!(s.metadata(&c.id).unwrap().0.is_empty(), "cascade");

        let mut saved = TabRecord::new("t2", "report", Some("c1".into()), "select 2", false);
        saved.query_limit = 100;
        saved.file_path = Some("C:/sql/report.sql".into());
        saved.saved_sql = Some("select 2".into());
        let tabs = vec![TabRecord::new("t1", "Query 1", None, "select 1", true), saved];
        s.save_tabs(&tabs).unwrap();
        assert_eq!(s.tabs().unwrap(), tabs);
        s.set_setting("theme", &"dark").unwrap();
        assert_eq!(s.setting::<String>("theme").as_deref(), Some("dark"));
    }

    #[test]
    fn two_windows_keep_each_others_tabs() {
        let s = Store::open_in_memory().unwrap();
        let tab = |id: &str, sql: &str| TabRecord::new(id, id, None, sql, id == "a");
        let shared = vec![tab("a", "1"), tab("b", "2")];
        s.save_tabs(&shared).unwrap();
        // One window adds a tab and edits another; the other, unaware, edits its own.
        s.update_tabs(&shared, &[tab("a", "1"), tab("b", "edited"), tab("new", "3")]).unwrap();
        s.update_tabs(&shared, &[tab("a", "changed"), tab("b", "2")]).unwrap();
        let mut now: Vec<_> = s.tabs().unwrap().into_iter().map(|t| (t.id, t.sql)).collect();
        now.sort();
        assert_eq!(now, [("a".into(), "changed".to_string()), ("b".into(), "edited".into()), ("new".into(), "3".into())]);
        // A tab closed here goes away.
        s.update_tabs(&[tab("a", "changed"), tab("b", "2")], &[tab("a", "changed")]).unwrap();
        assert_eq!(s.tabs().unwrap().len(), 2);
    }

    #[test]
    fn closing_a_tab_keeps_the_order_of_the_others() {
        let s = Store::open_in_memory().unwrap();
        let tab = |id: &str| TabRecord { id: id.into(), title: id.into(), connection_id: None, sql: String::new(), active: false, query_limit: 100, file_path: None, saved_sql: None };
        let all = [tab("a"), tab("b"), tab("c"), tab("d")];
        s.save_tabs(&all).unwrap();
        let left = [tab("a"), tab("c"), tab("d")];
        s.update_tabs(&all, &left).unwrap();
        // Another tab opens at the end, before the next start.
        let more = [tab("a"), tab("c"), tab("d"), tab("e")];
        s.update_tabs(&left, &more).unwrap();
        let order: Vec<String> = s.tabs().unwrap().into_iter().map(|t| t.id).collect();
        assert_eq!(order, ["a", "c", "d", "e"]);
    }

    #[test]
    fn imports_legacy_connections_once() {
        let dir = std::env::temp_dir().join(format!("omni-legacy-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("metadata.db");
        let old = Connection::open(&legacy).unwrap();
        old.execute_batch(
            "CREATE TABLE connection_groups (id TEXT PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE connections (id TEXT PRIMARY KEY, label TEXT, dialect TEXT, endpoint TEXT, user TEXT,
               options_json TEXT, password_slot TEXT, last_synced_at INTEGER, schemas_json TEXT, group_id TEXT);
             INSERT INTO connection_groups VALUES ('g', 'Team');
             INSERT INTO connections VALUES ('conn-1', 'PG', 'postgres', 'h:5432/d', 'u', '{\"mcpAccess\":\"write\"}', 'connection:conn-1', NULL, '[\"public\"]', 'g');
             INSERT INTO connections VALUES ('conn-2', 'X', 'unknown-dialect', '', '', NULL, NULL, NULL, NULL, NULL);",
        )
        .unwrap();
        drop(old);
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.import_legacy_once(&legacy).unwrap(), 1);
        assert_eq!(s.import_legacy_once(&legacy).unwrap(), 0, "only once");
        let c = &s.connections().unwrap()[0];
        assert_eq!(c.mcp_access(), omni_core::McpAccess::Write);
        assert_eq!(c.schemas, vec!["public".to_string()]);
        assert_eq!(c.group_id.as_deref(), Some("g"));
        std::fs::remove_dir_all(dir).ok();
    }
}
