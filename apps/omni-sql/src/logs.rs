//! The log file: what is left to look at after the app fails or closes by
//! itself, since the installed app has no console. It stays on this computer,
//! in `logs` beside the app database, and takes at most two files of 1 MB.
//!
//! It must hold no SQL, data or passwords. So it takes only this app's own
//! warnings (query errors go to the screen, not to the log) and the
//! interface's, whatever `OMNI_SQL_LOG` says for the console, and of a panic
//! only the part of the message that cannot quote a value (see `safe_message`).

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use tracing_subscriber::filter::{EnvFilter, LevelFilter, filter_fn};
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

const MAX_BYTES: u64 = 1024 * 1024;

/// gpui-component asks for this font at every start to learn what the system
/// gives in place of a missing one, and GPUI warns that it failed to load. The
/// warning about any other font stays.
const FONT_PROBE: &str = "gpui-kit-font-that-is-not-installed";

/// What goes to the file: our crates (`omni_sql`, `omni_engine`…), the
/// interface's (`gpui`, `gpui_kit`…), and the errors that GPUI logs for a
/// task of either, which come without a target. Not the database clients.
fn in_file(target: &str, level: tracing::Level) -> bool {
    match target {
        "" => level == tracing::Level::ERROR,
        t if t.starts_with("omni_") => level <= tracing::Level::INFO,
        t if t.starts_with("gpui") => level <= tracing::Level::WARN,
        _ => false,
    }
}

static FILE: OnceLock<LogFile> = OnceLock::new();

/// Logs to the console, as `OMNI_SQL_LOG` says, and with `to_file` to the log
/// file too. `omni-sql mcp` does not write to the file: its client shows its
/// messages.
pub fn init(to_file: bool) {
    let console = fmt::layer()
        .with_writer(io::stderr)
        .with_filter(EnvFilter::try_from_env("OMNI_SQL_LOG").unwrap_or_else(|_| "info".into()));
    let registry = tracing_subscriber::registry().with(console);
    if !to_file {
        return registry.init();
    }
    match LogFile::open(&omni_engine::omni_store::default_path().with_file_name("logs"), MAX_BYTES) {
        Ok(file) => {
            let file = FILE.get_or_init(|| file);
            let ours = filter_fn(|event| in_file(event.target(), *event.level())).with_max_level_hint(LevelFilter::INFO);
            registry.with(fmt::layer().with_ansi(false).with_writer(move || file).with_filter(ours)).init();
            file.line(&format!("omni-sql {} started ({}, process {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::process::id()));
            log_panics(file);
        }
        // The app works without it: a read-only or full disk is no reason to stop.
        Err(e) => {
            registry.init();
            tracing::warn!("no log file: {e}");
        }
    }
}

/// The app is closing normally. A log without this line after "started" is of
/// an app that failed (an `ERROR` or `PANIC` line says why) or was ended by the
/// system or another program.
pub fn closed() {
    if let Some(file) = FILE.get() {
        file.line(&format!("omni-sql closed (process {})", std::process::id()));
    }
}

/// The log file, if there is one.
pub fn path() -> Option<&'static Path> {
    FILE.get().map(|f| f.path.as_path())
}

fn log_panics(file: &'static LogFile) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let place = info.location().map(|l| format!("{}:{}:{}", short_path(l.file()), l.line(), l.column())).unwrap_or_default();
        file.line(&format!(
            "PANIC at {place}, thread {}, version {}: {}",
            thread.name().unwrap_or("unnamed"),
            env!("CARGO_PKG_VERSION"),
            safe_message(info.payload_as_str().unwrap_or_default())
        ));
        previous(info);
    }));
}

/// A panic's message up to the first thing it quotes. `unwrap` on an error
/// prints the error, and slicing a text prints the text: either may be a
/// piece of SQL or of a result. The place says where to look anyway.
fn safe_message(message: &str) -> String {
    let (known, rest) = ["called `Result::unwrap()` on an `Err` value", "called `Result::unwrap_err()` on an `Ok` value", "called `Option::unwrap()` on a `None` value"]
        .iter()
        .find_map(|known| message.strip_prefix(known).map(|_| (*known, "")))
        .unwrap_or(("", message));
    let end = rest.find(['`', '"', '\'', '\n', ':', '(', '{']).unwrap_or(rest.len());
    // "index out of bounds: the len is 3 but the index is 5" has only numbers.
    let end = if rest.starts_with("index out of bounds: the len is ") { rest.find('\n').unwrap_or(rest.len()) } else { end };
    let kept: String = rest[..end].chars().take(200).collect();
    let cut = if kept.len() < message.len() - known.len() { " […]" } else { "" };
    format!("{known}{}{cut}", kept.trim_end())
}

/// Without the folders of the computer that built the app.
fn short_path(file: &str) -> String {
    let file = file.replace('\\', "/");
    let start = file.find("/registry/src/").and_then(|i| file[i + 14..].find('/').map(|j| i + 14 + j + 1));
    file[start.unwrap_or(0)..].to_string()
}

/// A file that starts again when it reaches its limit, keeping the previous
/// one as `omni-sql.old.log`. It is opened for each of its few lines, so two
/// copies of the app can share it and either can start it again.
struct LogFile {
    path: PathBuf,
    max: u64,
    writing: Mutex<()>,
}

impl LogFile {
    fn open(dir: &Path, max: u64) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        // With the system's own separators: Explorer does not take a `/`.
        let path: PathBuf = dir.join("omni-sql.log").components().collect();
        let file = Self { path, max, writing: Mutex::new(()) };
        file.append(b"")?;
        Ok(file)
    }

    fn append(&self, text: &[u8]) -> io::Result<()> {
        let len = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        if len > 0 && len + text.len() as u64 > self.max {
            // If it cannot be moved away, it stops here instead of growing.
            std::fs::rename(&self.path, self.path.with_extension("old.log"))?;
        }
        OpenOptions::new().create(true).append(true).open(&self.path)?.write_all(text)
    }

    /// One line, with the time, whatever the filters say.
    fn line(&self, text: &str) {
        let mut line = String::new();
        let _ = fmt::time::FormatTime::format_time(&fmt::time::SystemTime, &mut fmt::format::Writer::new(&mut line));
        self.append_text(format!("{line} {text}\n").as_bytes());
    }

    fn append_text(&self, text: &[u8]) {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        // Logging never stops the app: a line that cannot be written is lost.
        let _ = self.append(text);
    }
}

/// The formatter hands over one whole event at a time.
impl Write for &LogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !buf.windows(FONT_PROBE.len()).any(|w| w == FONT_PROBE.as_bytes()) {
            self.append_text(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_never_takes_more_than_two_files() {
        let dir = std::env::temp_dir().join(format!("omni-logs-{}", uuid::Uuid::new_v4().simple()));
        // Two copies of the app, both writing.
        let (log, other) = (LogFile::open(&dir, 1000).unwrap(), LogFile::open(&dir, 1000).unwrap());
        for i in 0..200 {
            other.line("other");
            log.line(&format!("event {i}"));
        }
        let sizes: Vec<u64> = std::fs::read_dir(&dir).unwrap().map(|f| std::fs::metadata(f.unwrap().path()).unwrap().len()).collect();
        assert_eq!(sizes.len(), 2, "{sizes:?}");
        assert!(sizes.iter().all(|s| (1..=1000).contains(s)), "{sizes:?}");
        assert!(std::fs::read_to_string(&log.path).unwrap().ends_with(" event 199\n"));
        // A second start continues the same file.
        LogFile::open(&dir, 1000).unwrap().line("again");
        let text = std::fs::read_to_string(&log.path).unwrap();
        assert!(text.contains(" event 199\n") && text.ends_with(" again\n"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_file_takes_our_warnings_and_not_the_database_clients() {
        use tracing::Level;
        assert!(in_file("omni_engine", Level::INFO) && in_file("gpui_kit", Level::WARN) && in_file("", Level::ERROR));
        assert!(!in_file("omni_drivers::trino", Level::DEBUG) && !in_file("tokio_postgres::connection", Level::ERROR));
    }

    #[test]
    fn the_file_skips_only_the_font_that_is_missing_on_purpose() {
        let dir = std::env::temp_dir().join(format!("omni-logs-{}", uuid::Uuid::new_v4().simple()));
        let file = LogFile::open(&dir, 1000).unwrap();
        for family in [FONT_PROBE, "Consolas"] {
            (&file).write_all(format!("WARN failed to load font Font {{ family: \"{family}\" }}\n").as_bytes()).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&file.path).unwrap(), "WARN failed to load font Font { family: \"Consolas\" }\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Real panics, so a new wording of the standard library shows up here.
    #[test]
    #[allow(clippy::unnecessary_literal_unwrap)]
    fn a_panic_is_logged_without_the_values_it_quotes() {
        fn message(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
            let payload = std::panic::catch_unwind(f).unwrap_err();
            let text = payload.downcast_ref::<String>().cloned().or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()));
            safe_message(&text.unwrap())
        }
        let sql = std::hint::black_box("SELECT 'segredo' é FROM t".to_string());
        let at = sql.find('é').unwrap() + 1;
        let (a, b, c, d) = (sql.clone(), sql.clone(), sql.clone(), sql.clone());
        for text in [
            message(move || drop(a[..at].to_string())),
            message(move || drop(b[500..].to_string())),
            message(move || Err::<(), _>(c).unwrap()),
            message(move || Err::<(), _>(d).expect("reading the result")),
            message(|| assert_eq!("segredo", "outro")),
        ] {
            assert!(!text.is_empty() && !text.contains("segredo") && !text.contains("SELECT") && !text.contains("FROM"), "{text}");
        }
        let empty: Vec<u8> = std::hint::black_box(vec![1, 2, 3]);
        assert_eq!(message(move || _ = std::hint::black_box(empty[std::hint::black_box(5)])), "index out of bounds: the len is 3 but the index is 5");
        assert_eq!(message(|| panic!("the grid lost its rows")), "the grid lost its rows");
        assert_eq!(message(|| Err::<(), _>(5).unwrap()), "called `Result::unwrap()` on an `Err` value […]");
    }

    #[test]
    fn a_panic_does_not_name_the_folders_of_the_build() {
        assert_eq!(short_path(r"C:\Users\x\.cargo\registry\src\index.crates.io-1949\ropey-1.6.1\src\rope.rs"), "ropey-1.6.1/src/rope.rs");
        assert_eq!(short_path(r"apps\omni-sql\src\main.rs"), "apps/omni-sql/src/main.rs");
    }
}
