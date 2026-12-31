//! One-time import of the previous app's `localStorage`: editor tabs,
//! query history, theme, language and every other `omni-sql:*` key.
//!
//! The previous app was a Tauri WebView (identifier `dev.omnisql`):
//! - Windows (WebView2/Chromium) keeps it in a LevelDB under
//!   `%LOCALAPPDATA%\dev.omnisql\EBWebView\Default\Local Storage\leveldb`.
//! - macOS and Linux (WebKit) keep it in SQLite files with an `ItemTable`.
//!
//! The files are copied to a temporary folder first and read from the copy,
//! so the original is never modified and the old app may still be running.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Deserialize;

use crate::{now_ms, HistoryEntry, Store, TabRecord};

const KEY_PREFIX: &str = "omni-sql:";
const DONE_FLAG: &str = "legacy_local_storage_imported";
/// Origins the packaged app used, preferred over dev servers.
const APP_ORIGINS: [&str; 3] = ["http://tauri.localhost", "https://tauri.localhost", "tauri://localhost"];

/// `omni-sql:*` items by their full key.
pub type Items = BTreeMap<String, String>;

/// Where the previous app's WebView kept its storage on this OS.
pub fn default_location() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("OMNI_SQL_LEGACY_LOCAL_STORAGE") {
        return Some(PathBuf::from(p));
    }
    if cfg!(windows) {
        dirs::data_local_dir().map(|d| d.join("dev.omnisql").join("EBWebView").join("Default").join("Local Storage").join("leveldb"))
    } else if cfg!(target_os = "macos") {
        dirs::home_dir().map(|h| h.join("Library").join("WebKit").join("dev.omnisql"))
    } else {
        dirs::data_dir().map(|d| d.join("dev.omnisql"))
    }
}

/// Reads the `omni-sql:*` items from a Chromium LevelDB folder or from a
/// folder holding WebKit `localstorage` SQLite files.
pub fn read(location: &Path) -> Result<Items> {
    if location.join("CURRENT").is_file() {
        read_chromium(location)
    } else {
        read_webkit(location)
    }
}

// ───────── Chromium (WebView2)

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file() && name != "LOCK" {
            std::fs::copy(entry.path(), to.join(&name)).with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

fn temp_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("omni-sql-{tag}-{}-{}", std::process::id(), now_ms()))
}

/// Decodes Chromium's string encoding: a format byte, then UTF-16LE (0) or
/// Latin-1 (1).
fn chromium_string(bytes: &[u8]) -> Option<String> {
    let (&format, rest) = bytes.split_first()?;
    match format {
        0 => {
            if rest.len() % 2 != 0 {
                return None;
            }
            let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16(&units).ok()
        }
        1 => Some(rest.iter().map(|&b| b as char).collect()),
        _ => None,
    }
}

fn read_chromium(dir: &Path) -> Result<Items> {
    let copy = temp_dir("leveldb");
    let result = (|| {
        copy_dir(dir, &copy)?;
        let options = rusty_leveldb::Options { create_if_missing: false, ..Default::default() };
        let mut db = rusty_leveldb::DB::open(&copy, options).map_err(|e| anyhow::anyhow!("opening the LevelDB copy: {e}"))?;
        let mut it = db.new_iter().map_err(|e| anyhow::anyhow!("reading the LevelDB copy: {e}"))?;
        // Data keys are `_<origin>\0<encoded key>`.
        let mut by_origin: BTreeMap<String, Items> = BTreeMap::new();
        use rusty_leveldb::LdbIterator as _;
        while let Some((k, v)) = it.next() {
            let Some(rest) = k.strip_prefix(b"_") else { continue };
            let Some(nul) = rest.iter().position(|&b| b == 0) else { continue };
            let origin = String::from_utf8_lossy(&rest[..nul]).into_owned();
            let (Some(key), Some(value)) = (chromium_string(&rest[nul + 1..]), chromium_string(&v)) else { continue };
            if key.starts_with(KEY_PREFIX) {
                by_origin.entry(origin).or_default().insert(key, value);
            }
        }
        Ok(pick_origin(by_origin))
    })();
    let _ = std::fs::remove_dir_all(&copy);
    result
}

/// The packaged app's origin when present, else the one with most items.
fn pick_origin(mut by_origin: BTreeMap<String, Items>) -> Items {
    for o in APP_ORIGINS {
        if let Some(items) = by_origin.remove(o) {
            return items;
        }
    }
    by_origin.into_values().max_by_key(BTreeMap::len).unwrap_or_default()
}

// ───────── WebKit (macOS, Linux)

fn find_webkit_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && depth > 0 {
            find_webkit_files(&path, depth - 1, out);
        } else {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name.ends_with(".localstorage") || name == "localstorage.sqlite3" {
                out.push(path);
            }
        }
    }
}

fn read_webkit(dir: &Path) -> Result<Items> {
    let mut files = Vec::new();
    if dir.is_file() {
        files.push(dir.to_path_buf());
    } else {
        find_webkit_files(dir, 6, &mut files);
    }
    let mut by_file: BTreeMap<String, Items> = BTreeMap::new();
    for file in files {
        let copy = temp_dir("webkit");
        std::fs::create_dir_all(&copy)?;
        let target = copy.join("db.sqlite");
        let items = (|| -> Result<Items> {
            std::fs::copy(&file, &target)?;
            for suffix in ["-wal", "-shm"] {
                let side = PathBuf::from(format!("{}{suffix}", file.display()));
                if side.exists() {
                    std::fs::copy(&side, format!("{}{suffix}", target.display()))?;
                }
            }
            let db = rusqlite::Connection::open(&target)?;
            let mut st = db.prepare("SELECT key, value FROM ItemTable")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
            let mut items = Items::new();
            for row in rows.flatten() {
                let (key, raw) = row;
                if !key.starts_with(KEY_PREFIX) || raw.len() % 2 != 0 {
                    continue;
                }
                let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                if let Ok(value) = String::from_utf16(&units) {
                    items.insert(key, value);
                }
            }
            Ok(items)
        })();
        let _ = std::fs::remove_dir_all(&copy);
        if let Ok(items) = items
            && !items.is_empty() {
                by_file.insert(file.display().to_string(), items);
            }
    }
    // Prefer the packaged app's origin (file names carry it).
    if let Some(k) = by_file.keys().find(|k| k.contains("tauri")).cloned() {
        return Ok(by_file.remove(&k).unwrap_or_default());
    }
    Ok(by_file.into_values().max_by_key(BTreeMap::len).unwrap_or_default())
}

// ───────── applying

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldTab {
    id: Option<String>,
    title: Option<String>,
    #[serde(default)]
    sql: String,
    connection_id: Option<String>,
    query_limit: Option<u32>,
    file_path: Option<String>,
    saved_sql: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldSession {
    #[serde(default)]
    tabs: Vec<OldTab>,
    active_tab_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OldHistory {
    Sql(String),
    Entry {
        sql: String,
        ok: Option<bool>,
        status: Option<String>,
        #[serde(rename = "executedAt")]
        executed_at: Option<String>,
    },
}

/// What one import brought in.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub tabs: usize,
    pub history: usize,
    pub settings: usize,
}

impl Store {
    /// Imports the previous app's localStorage once. Later calls (and an
    /// absent location) do nothing.
    pub fn import_local_storage_once(&self, location: &Path) -> Result<Imported> {
        if self.setting::<bool>(DONE_FLAG).unwrap_or(false) || !location.exists() {
            return Ok(Imported::default());
        }
        let items = read(location)?;
        let imported = self.apply_local_storage(&items)?;
        self.set_setting(DONE_FLAG, &true)?;
        Ok(imported)
    }

    /// Writes the old items into this database: tabs are appended after the
    /// current ones, history keeps its order and times, theme and language
    /// become settings, and every item is also kept verbatim under
    /// `legacy:<key>` for features that come later (layout, environments).
    pub fn apply_local_storage(&self, items: &Items) -> Result<Imported> {
        let mut out = Imported::default();

        if let Some(session) = items.get("omni-sql:session").and_then(|s| serde_json::from_str::<OldSession>(s).ok()) {
            let mut tabs = self.tabs()?;
            let keep_active = tabs.iter().any(|t| t.active);
            let existing: std::collections::HashSet<String> = tabs.iter().map(|t| t.id.clone()).collect();
            for (i, t) in session.tabs.into_iter().enumerate() {
                let id = t.id.filter(|id| !existing.contains(id)).unwrap_or_else(|| format!("tab-imported-{}-{i}", now_ms()));
                let active = !keep_active && session.active_tab_id.as_deref() == Some(id.as_str());
                tabs.push(TabRecord {
                    title: t.title.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| format!("SQL {}", i + 1)),
                    connection_id: t.connection_id,
                    sql: t.sql,
                    active,
                    id,
                    query_limit: t.query_limit.filter(|n| *n > 0).unwrap_or(crate::DEFAULT_QUERY_LIMIT),
                    file_path: t.file_path,
                    saved_sql: t.saved_sql,
                });
                out.tabs += 1;
            }
            if out.tabs > 0 {
                self.save_tabs(&tabs)?;
            }
        }

        if let Some(history) = items.get("omni-sql:history").and_then(|s| serde_json::from_str::<Vec<OldHistory>>(s).ok()) {
            let now = now_ms();
            // Stored newest first; insert oldest first.
            for (i, h) in history.into_iter().enumerate().collect::<Vec<_>>().into_iter().rev() {
                let (sql, ok, at) = match h {
                    OldHistory::Sql(sql) => (sql, None, None),
                    OldHistory::Entry { sql, ok, status, executed_at } => {
                        let ok = ok.or(match status.as_deref() {
                            Some("success" | "ok") => Some(true),
                            Some("failure" | "error") => Some(false),
                            _ => None,
                        });
                        let at = executed_at.and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok()).map(|d| d.timestamp_millis());
                        (sql, ok, at)
                    }
                };
                if sql.trim().is_empty() {
                    continue;
                }
                self.add_history(&HistoryEntry {
                    id: 0,
                    connection_id: None,
                    sql,
                    executed_at: at.unwrap_or(now - i as i64),
                    elapsed_ms: 0,
                    rows: None,
                    error: (ok == Some(false)).then(|| "failed (imported from the previous app)".to_string()),
                })?;
                out.history += 1;
            }
        }

        if let Some(theme) = items.get("omni-sql:theme").map(|s| s.trim().trim_matches('"'))
            && matches!(theme, "light" | "dark") && self.setting::<String>("theme").is_none() {
                self.set_setting("theme", &theme)?;
                out.settings += 1;
            }
        if let Some(lang) = items.get("omni-sql:language").map(|s| s.trim().trim_matches('"'))
            && matches!(lang, "en" | "pt-BR" | "zh-CN") && self.setting::<String>("language").is_none() {
                self.set_setting("language", &lang)?;
                out.settings += 1;
            }
        for (k, v) in items {
            self.set_setting(&format!("legacy:{k}"), v)?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u8> {
        let mut out = vec![0u8];
        for u in s.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    }

    fn latin1(s: &str) -> Vec<u8> {
        let mut out = vec![1u8];
        out.extend(s.chars().map(|c| c as u8));
        out
    }

    fn data_key(origin: &str, key: &[u8]) -> Vec<u8> {
        let mut k = b"_".to_vec();
        k.extend_from_slice(origin.as_bytes());
        k.push(0);
        k.extend_from_slice(key);
        k
    }

    #[test]
    fn imports_chromium_local_storage_once() {
        let dir = temp_dir("test-leveldb");
        {
            let options = rusty_leveldb::Options { create_if_missing: true, ..Default::default() };
            let mut db = rusty_leveldb::DB::open(&dir, options).unwrap();
            let app = "http://tauri.localhost";
            let session = r#"{"tabs":[{"id":"tab-a","title":"Vendas","sql":"select 'ação' from t","connectionId":"conn-1","queryLimit":100,"filePath":"C:\\sql\\vendas.sql","savedSql":"select 1"},{"id":"tab-b","title":"","sql":"select 2","connectionId":null}],"activeTabId":"tab-b","counter":2}"#;
            let history = r#"[{"sql":"select 2","ok":false,"executedAt":"2026-12-01T10:00:00.000Z"},"select 1"]"#;
            db.put(&data_key(app, &latin1("omni-sql:session")), &utf16(session)).unwrap();
            db.put(&data_key(app, &latin1("omni-sql:history")), &utf16(history)).unwrap();
            db.put(&data_key(app, &latin1("omni-sql:theme")), &latin1("light")).unwrap();
            db.put(&data_key(app, &latin1("omni-sql:sidebarWidth")), &latin1("312")).unwrap();
            db.put(&data_key(app, &latin1("unrelated")), &latin1("x")).unwrap();
            // A dev-server origin must not win over the packaged app.
            db.put(&data_key("http://localhost:1420", &latin1("omni-sql:theme")), &latin1("dark")).unwrap();
            db.put(b"VERSION", b"1").unwrap();
            db.flush().unwrap();
        }

        let items = read(&dir).unwrap();
        assert_eq!(items.get("omni-sql:theme").map(String::as_str), Some("light"));
        assert!(!items.contains_key("unrelated"));

        let s = Store::open_in_memory().unwrap();
        s.save_tabs(&[TabRecord::new("tab-new", "Query 1", None, "select 0", true)]).unwrap();
        let got = s.import_local_storage_once(&dir).unwrap();
        assert_eq!(got, Imported { tabs: 2, history: 2, settings: 1 });
        assert_eq!(s.import_local_storage_once(&dir).unwrap(), Imported::default(), "only once");

        let tabs = s.tabs().unwrap();
        assert_eq!(tabs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["tab-new", "tab-a", "tab-b"]);
        assert_eq!(tabs[1].sql, "select 'ação' from t");
        assert_eq!(tabs[1].connection_id.as_deref(), Some("conn-1"));
        assert_eq!((tabs[1].query_limit, tabs[1].file_path.as_deref(), tabs[1].saved_sql.as_deref()), (100, Some("C:\\sql\\vendas.sql"), Some("select 1")));
        assert_eq!(tabs[2].query_limit, crate::DEFAULT_QUERY_LIMIT);
        assert_eq!(tabs[2].title, "SQL 2", "empty titles get a name");
        assert_eq!(tabs.iter().filter(|t| t.active).count(), 1, "the current active tab stays active");

        let history = s.history(None, "", 10).unwrap();
        assert_eq!(history.len(), 2);
        let failed = history.iter().find(|h| h.sql == "select 2").unwrap();
        assert!(failed.error.is_some());
        assert_eq!(failed.executed_at, 1_796_119_200_000);

        assert_eq!(s.setting::<String>("theme").as_deref(), Some("light"));
        assert_eq!(s.setting::<String>("legacy:omni-sql:sidebarWidth").as_deref(), Some("312"));
        assert!(dir.join("CURRENT").exists(), "the original is left in place");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn reads_webkit_item_table() {
        let dir = temp_dir("test-webkit");
        std::fs::create_dir_all(dir.join("LocalStorage")).unwrap();
        let file = dir.join("LocalStorage").join("tauri_localhost_0.localstorage");
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB NOT NULL ON CONFLICT FAIL)").unwrap();
        let value: Vec<u8> = "dark".encode_utf16().flat_map(u16::to_le_bytes).collect();
        db.execute("INSERT INTO ItemTable VALUES ('omni-sql:theme', ?1)", [value]).unwrap();
        drop(db);
        let items = read(&dir).unwrap();
        assert_eq!(items.get("omni-sql:theme").map(String::as_str), Some("dark"));
        std::fs::remove_dir_all(dir).ok();
    }
}
