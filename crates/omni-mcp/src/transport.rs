//! How clients reach the server.
//!
//! - **Local pipe** (always on while the app runs): a named pipe on Windows,
//!   a Unix socket elsewhere, with a random name and token for each run,
//!   written to `mcp-endpoint.json` in the app's data folder (readable only
//!   by the user). `omni-sql mcp` reads that file, connects, sends the token
//!   and then copies stdin/stdout both ways, so a client's configuration is
//!   just the app's executable and `mcp`, and survives restarts.
//! - **Streamable HTTP** (opt-in from the MCP panel): loopback only, Bearer
//!   token, stateless, at most 16 requests at once.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result, anyhow, bail};
use axum::Router;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt as _, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::OmniSqlMcp;

pub const DEFAULT_HTTP_PORT: u16 = 41922;
pub const HTTP_PATH: &str = "/mcp";
pub const MAX_HTTP_REQUESTS: usize = 16;
pub const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
const MAX_TOKEN_LINE: usize = 256;
const MAX_PIPE_CLIENTS: usize = 8;

/// Compares without stopping at the first different byte.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

// ───────── HTTP

/// A running HTTP listener; dropping it does not stop it, [`HttpServer::stop`] does.
pub struct HttpServer {
    pub port: u16,
    active: Arc<AtomicUsize>,
    stop: CancellationToken,
}

impl HttpServer {
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}{HTTP_PATH}", self.port)
    }
    pub fn active_requests(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }
    /// Stops listening and ends the requests in progress.
    pub fn stop(&self) {
        self.stop.cancel();
    }
}

/// Checks the settings the MCP panel accepts.
pub fn validate_http_settings(token: &str, allowed_origins: &[String]) -> Result<()> {
    if token.len() < 16 || token.len() > 4096 || token.chars().any(char::is_whitespace) {
        bail!("Use an HTTP token with at least 16 characters and no spaces");
    }
    if allowed_origins.len() > 16 {
        bail!("At most 16 allowed origins");
    }
    for origin in allowed_origins {
        let ok = (origin.starts_with("https://") || origin.starts_with("http://"))
            && !origin.contains('@')
            && !origin.trim_end_matches('/').split("://").nth(1).unwrap_or("").contains('/');
        if !ok {
            bail!("{origin} is not an origin such as https://tunnel.example.com");
        }
    }
    Ok(())
}

/// Starts Streamable HTTP on 127.0.0.1:`port` (0 picks a free port).
/// Must be called inside a Tokio runtime.
pub async fn start_http(server: OmniSqlMcp, port: u16, token: &str, allowed_origins: Vec<String>) -> Result<HttpServer> {
    validate_http_settings(token, &allowed_origins)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
    let port = listener.local_addr()?.port();
    let stop = CancellationToken::new();
    let mut hosts = vec![format!("127.0.0.1:{port}"), format!("localhost:{port}"), "127.0.0.1".into(), "localhost".into()];
    hosts.extend(allowed_origins.iter().filter_map(|o| o.split("://").nth(1)).map(|h| h.trim_end_matches('/').to_string()));
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_cancellation_token(stop.child_token())
        .with_max_request_body_bytes(MAX_HTTP_BODY_BYTES)
        .with_allowed_hosts(hosts)
        .with_allowed_origins(allowed_origins)
        .enforce_origin_validation();
    let service = StreamableHttpService::new(move || Ok(server.clone()), Arc::new(LocalSessionManager::default()), config);

    let expected: Arc<str> = format!("Bearer {token}").into();
    let active = Arc::new(AtomicUsize::new(0));
    let gate = active.clone();
    let guard = move |req: Request, next: Next| {
        let (expected, active) = (expected.clone(), gate.clone());
        async move {
            let supplied = req.headers().get(header::AUTHORIZATION).map(|v| v.as_bytes()).unwrap_or_default();
            if !same_secret(supplied, expected.as_bytes()) {
                return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "unauthorized").into_response();
            }
            if active.fetch_add(1, Ordering::AcqRel) >= MAX_HTTP_REQUESTS {
                active.fetch_sub(1, Ordering::AcqRel);
                return (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "1")], "too many requests").into_response();
            }
            let response: Response = next.run(req).await;
            active.fetch_sub(1, Ordering::AcqRel);
            response
        }
    };
    let app = Router::new().nest_service(HTTP_PATH, service).layer(middleware::from_fn(guard));
    let shutdown = stop.clone();
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).with_graceful_shutdown(async move { shutdown.cancelled().await }).await {
            tracing::warn!("MCP HTTP stopped: {e}");
        }
    });
    Ok(HttpServer { port, active, stop })
}

// ───────── local pipe

/// What `omni-sql mcp` needs to reach the running app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub address: String,
    pub token: String,
    pub pid: u32,
}

/// `<data>/omni-sql/mcp-endpoint.json`, or `OMNI_SQL_MCP_ENDPOINT`.
pub fn default_endpoint_file() -> PathBuf {
    if let Some(path) = std::env::var_os("OMNI_SQL_MCP_ENDPOINT") {
        return PathBuf::from(path);
    }
    omni_core::paths::data_dir().unwrap_or_else(std::env::temp_dir).join("omni-sql").join("mcp-endpoint.json")
}

fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        std::io::Write::write_all(&mut f, contents)?;
    }
    #[cfg(not(unix))]
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// How often a running app checks that the endpoint file names a live app.
const REPUBLISH: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

fn read_endpoint(file: &Path) -> Option<Endpoint> {
    std::fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// A second copy of the app takes the file over; once that copy is gone,
/// this one publishes itself again.
async fn keep_published(file: PathBuf, endpoint: Endpoint, stop: CancellationToken) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(REPUBLISH) => {}
            _ = stop.cancelled() => return,
        }
        if let Some(current) = read_endpoint(&file)
            && (current == endpoint || connect(&current.address).await.is_ok())
        {
            continue;
        }
        if stop.is_cancelled() {
            return;
        }
        let written = serde_json::to_vec_pretty(&endpoint).map_err(anyhow::Error::from).and_then(|bytes| write_private(&file, &bytes));
        if let Err(e) = written {
            tracing::warn!("MCP endpoint file: {e:#}");
        }
    }
}

/// The running local endpoint; [`LocalServer::stop`] removes its file,
/// unless another copy of the app took it over.
pub struct LocalServer {
    file: PathBuf,
    endpoint: Endpoint,
    stop: CancellationToken,
    clients: watch::Sender<usize>,
}

impl LocalServer {
    pub fn connected_clients(&self) -> usize {
        *self.clients.borrow()
    }
    /// Changes each time a client connects or leaves.
    pub fn client_changes(&self) -> watch::Receiver<usize> {
        self.clients.subscribe()
    }
    pub fn stop(&self) {
        self.stop.cancel();
        if read_endpoint(&self.file).as_ref() == Some(&self.endpoint) {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

/// Serves one client: the first line must be the token; then MCP over the rest.
async fn serve_client<S>(stream: S, token: Arc<str>, server: OmniSqlMcp, stop: CancellationToken) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let (read, write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut line = Vec::new();
    let n = (&mut reader).take(MAX_TOKEN_LINE as u64).read_until(b'\n', &mut line).await?;
    if n == 0 || !same_secret(line.trim_ascii_end(), token.as_bytes()) {
        bail!("a local MCP client sent a wrong token");
    }
    let running = server.serve((reader, write)).await?;
    tokio::select! {
        r = running.waiting() => { r?; }
        _ = stop.cancelled() => {}
    }
    Ok(())
}

/// Starts the local endpoint and writes its file. Must be called inside a
/// Tokio runtime.
pub async fn start_local(server: OmniSqlMcp, file: &Path) -> Result<LocalServer> {
    let token: Arc<str> = random_token().into();
    let stop = CancellationToken::new();
    let clients = watch::Sender::new(0);
    let address = listen(server, token.clone(), stop.clone(), clients.clone())?;
    let endpoint = Endpoint { address, token: token.to_string(), pid: std::process::id() };
    write_private(file, &serde_json::to_vec_pretty(&endpoint)?)?;
    tokio::spawn(keep_published(file.to_path_buf(), endpoint.clone(), stop.clone()));
    Ok(LocalServer { file: file.to_path_buf(), endpoint, stop, clients })
}

fn spawn_client<S>(stream: S, token: Arc<str>, server: OmniSqlMcp, stop: CancellationToken, clients: watch::Sender<usize>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let accepted = clients.send_if_modified(|n| {
        let room = *n < MAX_PIPE_CLIENTS;
        *n += room as usize;
        room
    });
    if !accepted {
        return;
    }
    tokio::spawn(async move {
        if let Err(e) = serve_client(stream, token, server, stop).await {
            tracing::debug!("local MCP client: {e:#}");
        }
        clients.send_modify(|n| *n -= 1);
    });
}

#[cfg(windows)]
fn listen(server: OmniSqlMcp, token: Arc<str>, stop: CancellationToken, clients: watch::Sender<usize>) -> Result<String> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let address = format!(r"\\.\pipe\omni-sql-mcp-{}", uuid::Uuid::new_v4().simple());
    let mut next = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&address)?;
    let name = address.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                r = next.connect() => {
                    if let Err(e) = r {
                        tracing::warn!("MCP pipe: {e}");
                        break;
                    }
                }
                _ = stop.cancelled() => break,
            }
            let connected = next;
            next = match ServerOptions::new().reject_remote_clients(true).create(&name) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("MCP pipe: {e}");
                    break;
                }
            };
            spawn_client(connected, token.clone(), server.clone(), stop.clone(), clients.clone());
        }
    });
    Ok(address)
}

#[cfg(unix)]
fn listen(server: OmniSqlMcp, token: Arc<str>, stop: CancellationToken, clients: watch::Sender<usize>) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("omni-sql-mcp-{}.sock", uuid::Uuid::new_v4().simple()));
    let listener = tokio::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let socket = path.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                r = listener.accept() => match r {
                    Ok((stream, _)) => spawn_client(stream, token.clone(), server.clone(), stop.clone(), clients.clone()),
                    Err(e) => {
                        tracing::warn!("MCP socket: {e}");
                        break;
                    }
                },
                _ = stop.cancelled() => break,
            }
        }
        let _ = std::fs::remove_file(socket);
    });
    Ok(path.display().to_string())
}

// ───────── `omni-sql mcp`

#[cfg(windows)]
pub(crate) async fn connect(address: &str) -> Result<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + use<>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    const ERROR_PIPE_BUSY: i32 = 231;
    for _ in 0..50 {
        match ClientOptions::new().open(address) {
            Ok(c) => return Ok(c),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("the omni-sql MCP pipe stayed busy")
}

#[cfg(unix)]
pub(crate) async fn connect(address: &str) -> Result<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + use<>> {
    Ok(tokio::net::UnixStream::connect(address).await?)
}

/// Bridges this process's stdin/stdout to the running app, until either
/// side closes.
pub fn bridge_stdio(file: &Path) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(bridge(file, std::io::stdin(), tokio::io::stdout()))
}

pub(crate) async fn bridge(
    file: &Path,
    input: impl std::io::Read + Send + 'static,
    mut output: impl tokio::io::AsyncWrite + Unpin,
) -> Result<()> {
    let endpoint = read_endpoint(file)
        .ok_or_else(|| anyhow!("omni-sql is not running: start the omni-sql app, then reconnect this MCP client"))?;
    let stream = connect(&endpoint.address)
        .await
        .map_err(|e| anyhow!("omni-sql is not running ({e}): start the omni-sql app, then reconnect this MCP client"))?;
    let (from_app, mut to_app) = tokio::io::split(stream);
    to_app.write_all(format!("{}\n", endpoint.token).as_bytes()).await?;

    // A named pipe cannot be half-closed, so the app never sees stdin end.
    // The bridge keeps the ids of requests still unanswered and stops once
    // stdin has ended and all of them are answered, or when the app closes.
    let pending: Arc<parking_lot::Mutex<std::collections::HashSet<String>>> = Arc::default();
    let stdin_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let finished = {
        let (pending, stdin_done) = (pending.clone(), stdin_done.clone());
        move || stdin_done.load(Ordering::Acquire) && pending.lock().is_empty()
    };
    // A thread of its own reads stdin: Tokio's stdin would keep the runtime, and
    // so the process, alive after the app closes, until the client's next line.
    let (typed, mut input_lines) = tokio::sync::mpsc::channel::<String>(16);
    std::thread::spawn(move || {
        for line in std::io::BufRead::lines(std::io::BufReader::new(input)) {
            let Ok(line) = line else { break };
            if typed.blocking_send(line).is_err() {
                break;
            }
        }
    });
    {
        let (pending, stdin_done, wake) = (pending.clone(), stdin_done.clone(), wake.clone());
        tokio::spawn(async move {
            while let Some(line) = input_lines.recv().await {
                if let Some(id) = request_id(&line) {
                    pending.lock().insert(id);
                }
                if to_app.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
            stdin_done.store(true, Ordering::Release);
            wake.notify_one();
        });
    }
    let mut lines = BufReader::new(from_app).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let line = match line {
                    // Closed with a message of the client still unread: on
                    // Linux that is a reset, and as normal as any other close.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
                    line => line?,
                };
                let Some(line) = line else { break };
                if let Some(id) = response_id(&line) {
                    pending.lock().remove(&id);
                }
                output.write_all(format!("{line}\n").as_bytes()).await?;
                output.flush().await?;
                if finished() {
                    break;
                }
            }
            _ = wake.notified() => {
                if finished() {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// The id of a JSON-RPC request (it has a method and an id).
fn request_id(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v.get("method")?;
    Some(v.get("id")?.to_string())
}

/// The id of a JSON-RPC response (an id without a method).
fn response_id(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("method").is_some() {
        return None;
    }
    Some(v.get("id")?.to_string())
}
