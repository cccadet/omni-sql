//! Generic JDBC: the user points at a driver `.jar`, and the JVM in
//! `services/jvm-sidecar` loads it. The app talks to that JVM over its
//! stdin/stdout, one JSON object per line each way, and starts it only when a
//! JDBC connection is first used. One JVM serves every JDBC connection;
//! requests carry an id and the JVM answers them in any order, so a cancel
//! reaches a running statement. Results come in pages the app asks for, so
//! the JVM never reads ahead of the grid.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine as _;
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, DefinitionKind, Driver, IndexMeta, Plan, RelationKind, RelationMeta,
    ResultSet, SchemaMeta,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};

/// Rows per page asked from the JVM.
const PAGE_ROWS: usize = 1000;
const JAVA_MAJOR: u32 = 21;
const JAR_NAME: &str = "omni-sql-sidecar.jar";
/// How long a cancelled statement may take to stop; under the engine's grace.
const CANCEL_TIMEOUT: Duration = Duration::from_millis(2200);
/// A cancel can reach the JVM before the statement it is for: it is repeated.
const CANCEL_RETRY: Duration = Duration::from_millis(500);

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

/// The running JVM: requests go through `tx` to a writer task; a reader task
/// hands each response to the request that waits for it.
struct Bridge {
    tx: mpsc::UnboundedSender<String>,
    pending: Pending,
    /// Cleared by the reader when the JVM stops.
    alive: Arc<AtomicBool>,
    next_id: AtomicU64,
}

impl Bridge {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.tx.is_closed()
    }

    /// Sends a request and waits for its answer. `ok: false` becomes an error
    /// carrying the JVM's message.
    async fn call(&self, mut request: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        request["id"] = json!(id);
        let (reply, answer) = oneshot::channel();
        self.pending.lock().map_err(|_| anyhow!("JDBC bridge state lost"))?.insert(id, reply);
        if self.tx.send(request.to_string()).is_err() {
            self.pending.lock().ok().map(|mut p| p.remove(&id));
            bail!("the JDBC process stopped");
        }
        let response = answer.await.map_err(|_| anyhow!("the JDBC process stopped"))??;
        if response["ok"].as_bool() == Some(true) {
            return Ok(response);
        }
        let message = response["message"].as_str().unwrap_or("JDBC request failed");
        Err(match response["sqlState"].as_str() {
            Some(state) => anyhow!("{message} (SQLSTATE {state})"),
            None => anyhow!("{message}"),
        })
    }

    /// Sends a request without waiting for its answer.
    fn notify(&self, mut request: Value) {
        request["id"] = json!(self.next_id.fetch_add(1, Ordering::Relaxed));
        let _ = self.tx.send(request.to_string());
    }
}

/// Process id of the running JVM (0: none).
static JVM_PID: AtomicU32 = AtomicU32::new(0);
/// Stops the running JVM.
static JVM_KILL: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);

/// The JVM sidecar's process id, while it runs.
pub fn jvm_pid() -> Option<u32> {
    Some(JVM_PID.load(Ordering::Acquire)).filter(|p| *p != 0)
}

/// Stops the JVM sidecar: open JDBC connections fail, and the next use
/// starts a new one.
pub fn stop_jvm() -> bool {
    JVM_KILL.lock().ok().and_then(|mut k| k.take()).is_some_and(|k| k.send(()).is_ok())
}

fn bridge_slot() -> &'static tokio::sync::Mutex<Option<Arc<Bridge>>> {
    static SLOT: OnceLock<tokio::sync::Mutex<Option<Arc<Bridge>>>> = OnceLock::new();
    SLOT.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// The JVM, started on first use and again after it stops.
async fn bridge() -> Result<Arc<Bridge>> {
    let mut slot = bridge_slot().lock().await;
    if let Some(b) = slot.as_ref().filter(|b| b.alive()) {
        return Ok(b.clone());
    }
    // The JVM's pipes live on the bridge's own runtime: connections are used
    // from several runtimes (the engine's, short-lived ones for analysis
    // streams), and the JVM must not stop when one of them does.
    let b = Arc::new(runtime()?.spawn(spawn_bridge()).await??);
    *slot = Some(b.clone());
    Ok(b)
}

fn runtime() -> Result<&'static tokio::runtime::Runtime> {
    static RT: OnceLock<std::result::Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("omni-jdbc")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(|e| anyhow!("could not start the JDBC runtime: {e}"))
}

async fn spawn_bridge() -> Result<Bridge> {
    let jar = sidecar_jar()?;
    let java = tokio::task::spawn_blocking(compatible_java).await??;
    let mut command = tokio::process::Command::new(&java);
    command
        .arg("-Dfile.encoding=UTF-8")
        .arg("-Dstdout.encoding=UTF-8")
        .arg("-jar")
        .arg(&jar)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn().map_err(|e| anyhow!("could not start Java ({}): {e}", java.display()))?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin for the JDBC process"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout for the JDBC process"))?;
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let pending: Pending = Arc::default();
    let alive = Arc::new(AtomicBool::new(true));

    // Writer: owns stdin and the child. When every sender is gone (the app
    // is closing) stdin closes and the JVM closes its connections and exits.
    JVM_PID.store(child.id().unwrap_or(0), Ordering::Release);
    let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
    if let Ok(mut k) = JVM_KILL.lock() {
        *k = Some(kill_tx);
    }
    tokio::spawn(async move {
        loop {
            let line = tokio::select! {
                line = rx.recv() => line,
                _ = &mut kill_rx => {
                    let _ = child.start_kill();
                    None
                }
            };
            let Some(line) = line else { break };
            if stdin.write_all(line.as_bytes()).await.is_err()
                || stdin.write_all(b"\n").await.is_err()
                || stdin.flush().await.is_err()
            {
                break;
            }
        }
        drop(stdin);
        let _ = child.wait().await;
    });

    let reader_pending = pending.clone();
    let reader_alive = alive.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(response) = serde_json::from_str::<Value>(&line) else {
                tracing::warn!("JDBC process wrote a line that is not JSON");
                continue;
            };
            let Some(id) = response["id"].as_u64() else { continue };
            if let Some(reply) = reader_pending.lock().ok().and_then(|mut p| p.remove(&id)) {
                let _ = reply.send(Ok(response));
            }
        }
        // The JVM stopped: fail every waiting request, and mark the bridge
        // dead so the next request starts a new JVM.
        reader_alive.store(false, Ordering::Release);
        JVM_PID.store(0, Ordering::Release);
        if let Ok(mut p) = reader_pending.lock() {
            for (_, reply) in p.drain() {
                let _ = reply.send(Err(anyhow!("the JDBC process stopped")));
            }
        }
    });
    Ok(Bridge { tx, pending, alive, next_id: AtomicU64::new(1) })
}

/// The sidecar jar: `OMNI_SQL_JDBC_JAR`, next to the executable, or the
/// Gradle build output in a source checkout.
fn sidecar_jar() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("OMNI_SQL_JDBC_JAR") {
        return Ok(PathBuf::from(path));
    }
    let mut candidates = vec![];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(JAR_NAME));
        candidates.push(dir.join("sidecar").join(JAR_NAME));
        // macOS bundle: Contents/MacOS/omni-sql → Contents/Resources.
        candidates.push(dir.join("../Resources").join(JAR_NAME));
    }
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../services/jvm-sidecar/build/libs").join(JAR_NAME));
    candidates.into_iter().find(|p| p.is_file()).ok_or_else(|| {
        anyhow!("The JDBC component ({JAR_NAME}) was not found. Build it with `gradlew jar` in services/jvm-sidecar.")
    })
}

fn java_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

/// Java executables to try, most specific first: the runtime shipped with
/// the app, `OMNI_SQL_JAVA_HOME`, `JAVA_HOME`, the usual install folders and
/// the `PATH`.
fn java_candidates() -> Vec<PathBuf> {
    let exe = java_name();
    let mut out = vec![];
    if let Ok(current) = std::env::current_exe()
        && let Some(dir) = current.parent()
    {
        out.push(dir.join("runtime/jre/bin").join(exe));
        out.push(dir.join("../Resources/runtime/jre/bin").join(exe));
    }
    for variable in ["OMNI_SQL_JAVA_HOME", "JAVA_HOME"] {
        if let Some(home) = std::env::var_os(variable) {
            out.push(PathBuf::from(home).join("bin").join(exe));
        }
    }
    #[cfg(windows)]
    for root in [r"C:\Program Files\Eclipse Adoptium", r"C:\Program Files\Microsoft", r"C:\Program Files\Java", r"C:\Program Files\Amazon Corretto"] {
        if let Ok(entries) = std::fs::read_dir(root) {
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            dirs.reverse(); // newest version first
            out.extend(dirs.into_iter().map(|d| d.join("bin").join(exe)));
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(entries) = std::fs::read_dir("/Library/Java/JavaVirtualMachines") {
        out.extend(entries.flatten().map(|e| e.path().join("Contents/Home/bin").join(exe)));
    }
    if let Some(path) = std::env::var_os("PATH") {
        out.extend(std::env::split_paths(&path).map(|d| d.join(exe)));
    }
    out.into_iter().filter(|p| p.is_file()).collect()
}

fn parse_java_major(output: &str) -> Option<u32> {
    let start = output.find("version \"")? + "version \"".len();
    let version = output.get(start..)?.split('"').next()?;
    let mut parts = version.split(['.', '-', '+']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 { parts.next()?.parse().ok() } else { Some(first) }
}

fn java_major(java: &Path) -> Option<u32> {
    let mut command = std::process::Command::new(java);
    command.arg("-version");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let output = command.output().ok()?;
    parse_java_major(&format!("{}\n{}", String::from_utf8_lossy(&output.stderr), String::from_utf8_lossy(&output.stdout)))
}

fn compatible_java() -> Result<PathBuf> {
    let mut found = vec![];
    for candidate in java_candidates() {
        match java_major(&candidate) {
            Some(v) if v >= JAVA_MAJOR => return Ok(candidate),
            Some(v) => found.push(format!("Java {v} at {}", candidate.display())),
            None => {}
        }
    }
    if found.is_empty() {
        bail!("JDBC needs Java {JAVA_MAJOR} or later, and none was found. Install a JDK or set JAVA_HOME.")
    }
    bail!("JDBC needs Java {JAVA_MAJOR} or later; found {}", found.join(", "))
}

pub struct JdbcDriver;

#[async_trait]
impl Driver for JdbcDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let config = &params.config;
        let url = config.endpoint.trim();
        if !url.starts_with("jdbc:") {
            bail!("A JDBC URL starts with jdbc:");
        }
        let jar = config.option_str("jarPath").ok_or_else(|| anyhow!("Choose the driver .jar"))?;
        let class = config.option_str("driverClassName").ok_or_else(|| anyhow!("Enter the driver class"))?;
        let request = json!({
            "jarPath": jar,
            "driverClassName": class,
            "jdbcUrl": url,
            "user": (!config.user.is_empty()).then_some(&config.user),
            "password": params.password,
        });
        Ok(Box::new(open(&config.id, request).await?))
    }
}

/// Opens a connection. `request` holds the fields of the `connect` operation
/// besides `op` and `connectionId`.
pub(crate) async fn open(config_id: &str, mut request: Value) -> Result<JdbcConnection> {
    let bridge = bridge().await?;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = format!("{config_id}-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    request["op"] = json!("connect");
    request["connectionId"] = json!(id);
    let (reply, answer) = oneshot::channel();
    // On its own task: a caller that gives up must not leave the connection
    // open in the JVM.
    runtime()?.spawn(async move {
        let result = bridge.call(request).await.map(|response| {
            let text = |key: &str| response[key].as_str().unwrap_or_default().to_string();
            JdbcConnection { product: text("product"), version: text("version"), bridge, id, binary: false, stuck: false }
        });
        let _ = reply.send(result);
    });
    answer.await.map_err(|_| anyhow!("the JDBC process stopped"))?
}

pub struct JdbcConnection {
    bridge: Arc<Bridge>,
    id: String,
    /// What `DatabaseMetaData` says the server is; empty when unknown.
    pub(crate) product: String,
    pub(crate) version: String,
    /// Binary values as bytes instead of the base64 the JVM sends them in.
    pub(crate) binary: bool,
    /// A cancelled statement did not stop: the session is still busy.
    pub(crate) stuck: bool,
}

impl Drop for JdbcConnection {
    fn drop(&mut self) {
        self.bridge.notify(json!({ "op": "close", "connectionId": self.id }));
    }
}

/// `java.sql.Types` codes mapped to Arrow storage. Exact numbers stay text
/// (the JVM sends them as text) so no digit is lost.
fn kind_of(jdbc_type: i64) -> Kind {
    match jdbc_type {
        -6 | 5 | 4 | -5 => Kind::Int,  // TINYINT, SMALLINT, INTEGER, BIGINT
        6..=8 => Kind::Float,          // FLOAT, REAL, DOUBLE
        -7 | 16 => Kind::Bool,         // BIT, BOOLEAN
        _ => Kind::Text,
    }
}

/// The driver's type name, with precision and scale for exact numbers so a
/// copy into DuckDB keeps them as decimals.
fn db_type(column: &Value) -> String {
    let name = column["dataType"].as_str().unwrap_or("unknown").to_string();
    let (precision, scale) = (column["precision"].as_i64().unwrap_or(0), column["scale"].as_i64().unwrap_or(0));
    match column["jdbcType"].as_i64() {
        Some(2 | 3) if precision > 0 && !name.contains('(') => format!("{name}({precision},{scale})"),
        _ => name,
    }
}

/// `java.sql.Types` the JVM sends as base64: BINARY, VARBINARY, LONGVARBINARY, BLOB.
fn is_binary(jdbc_type: i64) -> bool {
    matches!(jdbc_type, -4..=-2 | 2004)
}

fn value_of(v: &Value, kind: Kind) -> Val {
    match v {
        Value::String(s) if kind == Kind::Bytes => {
            base64::engine::general_purpose::STANDARD.decode(s).map_or_else(|_| Val::Text(s.clone()), Val::Bytes)
        }
        Value::Null => Val::Null,
        Value::Bool(b) => Val::Bool(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Val::Int(i),
            None => n.as_f64().map_or(Val::Text(n.to_string()), Val::Float),
        },
        Value::String(s) => Val::Text(s.clone()),
        other => Val::Text(other.to_string()),
    }
}

impl JdbcConnection {
    /// Whether the JVM that holds this connection still runs.
    pub(crate) fn alive(&self) -> bool {
        self.bridge.alive()
    }

    /// `begin` turns autocommit off; `commit` and `rollback` end the
    /// transaction and turn it on again.
    pub(crate) async fn transaction(&self, action: &str) -> Result<()> {
        self.bridge.call(json!({ "op": "transaction", "connectionId": self.id, "action": action })).await.map(|_| ())
    }

    /// Runs one request; when `cancel` fires first, asks the JVM to stop the
    /// statement, waits for it to stop and fails the run. The wait keeps the
    /// cancel from reaching the next statement.
    async fn call_cancellable(&mut self, request: Value, cancel: &CancellationToken) -> Result<Value> {
        if cancel.is_cancelled() {
            self.release().await;
            bail!("query cancelled");
        }
        let (bridge, id) = (self.bridge.clone(), self.id.clone());
        let call = bridge.call(request);
        tokio::pin!(call);
        tokio::select! {
            biased;
            response = &mut call => return response,
            _ = cancel.cancelled() => {}
        }
        let deadline = tokio::time::Instant::now() + CANCEL_TIMEOUT;
        let mut stopped = false;
        while tokio::time::Instant::now() < deadline {
            let step = deadline.min(tokio::time::Instant::now() + CANCEL_RETRY);
            let asked = async {
                if let Err(e) = bridge.call(json!({ "op": "cancel", "connectionId": id })).await {
                    tracing::debug!("JDBC cancel refused: {e}");
                }
            };
            tokio::pin!(asked);
            // A cancel without an answer may still strike: wait for it too.
            let answered = tokio::time::timeout_at(step, &mut asked).await.is_ok();
            if !stopped {
                stopped = tokio::time::timeout_at(step, &mut call).await.is_ok();
            }
            if stopped && (answered || tokio::time::timeout_at(deadline, &mut asked).await.is_ok()) {
                self.release().await;
                bail!("query cancelled");
            }
        }
        self.stuck = true;
        bail!("query cancelled (the database did not stop the statement in time)")
    }

    /// Closes the open result, if any, before another statement runs.
    async fn release(&mut self) {
        let closed = tokio::time::timeout(CANCEL_RETRY, self.bridge.call(json!({ "op": "release", "connectionId": self.id }))).await;
        if closed.is_err() {
            self.stuck = true;
        }
    }
}

#[async_trait]
impl Connection for JdbcConnection {
    async fn ping(&mut self) -> Result<()> {
        self.bridge.call(json!({ "op": "ping", "connectionId": self.id })).await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let mut page = self
            .call_cancellable(json!({ "op": "execute", "connectionId": self.id, "sql": sql, "pageRows": PAGE_ROWS }), cancel)
            .await?;
        let columns = page["columns"].as_array().cloned().unwrap_or_default();
        if columns.is_empty() {
            if let Some(n) = page["rowsAffected"].as_i64().filter(|n| *n >= 0) {
                out.set_rows_affected(n as u64);
            }
            return Ok(());
        }
        let specs: Vec<ColSpec> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| ColSpec {
                name: c["name"].as_str().filter(|n| !n.is_empty()).map_or_else(|| format!("column_{}", i + 1), str::to_string),
                db_type: db_type(c),
                kind: match c["jdbcType"].as_i64().unwrap_or(12) {
                    t if self.binary && is_binary(t) => Kind::Bytes,
                    t => kind_of(t),
                },
            })
            .collect();
        let mut writer = BatchWriter::new(out, &specs);
        loop {
            for row in page["rows"].as_array().map(Vec::as_slice).unwrap_or_default() {
                let values = row.as_array().map(|r| r.iter().zip(&specs).map(|(v, s)| value_of(v, s.kind)).collect::<Vec<_>>()).unwrap_or_default();
                if !writer.push_row(values) {
                    // The result is full: drop the rest of the cursor.
                    if page["done"].as_bool() == Some(false) {
                        self.release().await;
                    }
                    return Ok(());
                }
            }
            if page["done"].as_bool() != Some(false) {
                return Ok(());
            }
            page = self.call_cancellable(json!({ "op": "fetch", "connectionId": self.id, "pageRows": PAGE_ROWS }), cancel).await?;
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let response = self.bridge.call(json!({ "op": "schemas", "connectionId": self.id })).await?;
        Ok(response["schemas"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_string)).collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let response = self.bridge.call(json!({ "op": "introspect", "connectionId": self.id, "schemas": schemas })).await?;
        let text = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        Ok(response["schemas"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|schema| SchemaMeta {
                name: text(&schema["name"]).unwrap_or_else(|| "default".into()),
                relations: schema["tables"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|table| RelationMeta {
                        name: text(&table["name"]).unwrap_or_default(),
                        kind: if table["kind"] == "view" { RelationKind::View } else { RelationKind::Table },
                        description: text(&table["description"]),
                        columns: table["columns"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|c| ColumnMeta {
                                name: text(&c["name"]).unwrap_or_default(),
                                data_type: text(&c["dataType"]).unwrap_or_else(|| "unknown".into()),
                                nullable: c["nullable"].as_bool().unwrap_or(true),
                                is_primary_key: c["isPrimaryKey"].as_bool().unwrap_or(false),
                                default_value: None,
                                description: text(&c["description"]),
                                foreign_key_to: None,
                                fields: vec![],
                            })
                            .collect(),
                        constraints: vec![],
                        stats: None,
                    })
                    .collect(),
                functions: vec![],
            })
            .collect())
    }

    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(vec![])
    }

    async fn definition(&mut self, _kind: DefinitionKind, _schema: &str, _name: &str) -> Result<String> {
        bail!("Object definitions are not portable over JDBC")
    }

    async fn explain(&mut self, _sql: &str) -> Result<Plan> {
        bail!("EXPLAIN is not portable over JDBC")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_java_versions() {
        assert_eq!(parse_java_major(r#"openjdk version "21.0.5" 2024-10-15"#), Some(21));
        assert_eq!(parse_java_major(r#"java version "1.8.0_451""#), Some(8));
        assert_eq!(parse_java_major(r#"openjdk version "25-ea" 2025"#), Some(25));
        assert_eq!(parse_java_major("garbage"), None);
    }

    #[test]
    fn keeps_decimal_precision_in_the_type() {
        assert_eq!(db_type(&json!({"dataType": "DECIMAL", "jdbcType": 3, "precision": 12, "scale": 2})), "DECIMAL(12,2)");
        assert_eq!(db_type(&json!({"dataType": "INTEGER", "jdbcType": 4, "precision": 32, "scale": 0})), "INTEGER");
        assert_eq!(kind_of(-5), Kind::Int);
        assert_eq!(kind_of(2), Kind::Text);
    }

    #[test]
    fn binary_columns_are_decoded() {
        assert_eq!(value_of(&json!("AP8="), Kind::Bytes), Val::Bytes(vec![0, 255]));
        assert_eq!(value_of(&json!("AP8="), Kind::Text), Val::Text("AP8=".into()));
        assert_eq!(value_of(&json!("NaN"), Kind::Float), Val::Text("NaN".into()));
        assert!(is_binary(-3) && is_binary(2004) && !is_binary(12) && !is_binary(-1));
    }
}
