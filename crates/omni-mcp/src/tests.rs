//! Through the real local endpoint: pipe (or socket), token, MCP client.

use std::sync::Arc;

use omni_core::{ConnectionConfig, Dialect, OptionValue};
use omni_engine::Engine;
use omni_engine::omni_store::Store;
use parking_lot::Mutex;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::*;
use crate::transport::{Endpoint, start_local};

#[derive(Default)]
struct FakeHost {
    tab: Mutex<ActiveTab>,
    /// What the "user" answers to an approval.
    answer: Mutex<Option<String>>,
    approvals: Mutex<Vec<ApprovalRequest>>,
    proposals: Mutex<Vec<String>>,
    calls: Mutex<Vec<CallRecord>>,
}

#[async_trait]
impl Host for FakeHost {
    async fn active_tab(&self) -> Result<ActiveTab, ToolError> {
        Ok(self.tab.lock().clone())
    }
    async fn approve(&self, request: ApprovalRequest) -> Result<Option<String>, ToolError> {
        self.approvals.lock().push(request);
        Ok(self.answer.lock().clone())
    }
    async fn propose(&self, proposal: Proposal) -> Result<bool, ToolError> {
        self.proposals.lock().push(proposal.sql);
        Ok(true)
    }
    fn record(&self, call: CallRecord) {
        self.calls.lock().push(call);
    }
}

fn sqlite(engine: &Engine, dir: &std::path::Path, name: &str, access: &str, approval: Option<&str>, environment: Option<&str>) -> String {
    let mut c = ConnectionConfig::new(Dialect::Sqlite);
    c.label = name.into();
    c.endpoint = dir.join(format!("{name}.db")).display().to_string();
    std::fs::OpenOptions::new().create(true).append(true).open(&c.endpoint).unwrap();
    c.options.insert("mcpAccess".into(), OptionValue::Text(access.into()));
    if let Some(a) = approval {
        c.options.insert("mcpApproval".into(), OptionValue::Text(a.into()));
    }
    if let Some(e) = environment {
        c.options.insert("environment".into(), OptionValue::Text(e.into()));
    }
    engine.save_connection(c.clone(), None).unwrap();
    c.id
}

fn structured(r: &CallToolResult) -> Value {
    assert_ne!(r.is_error, Some(true), "{:?}", r.content);
    r.structured_content.clone().expect("structured content")
}

fn error_code(r: &CallToolResult) -> String {
    assert_eq!(r.is_error, Some(true), "expected an error: {:?}", r.structured_content);
    let text = r.content[0].as_text().expect("text").text.clone();
    serde_json::from_str::<Value>(&text).unwrap()["code"].as_str().unwrap().to_string()
}

fn args(v: Value) -> CallToolRequestParams {
    CallToolRequestParams::new("").with_arguments(v.as_object().unwrap().clone())
}

async fn call(client: &rmcp::service::RunningService<rmcp::RoleClient, ()>, tool: &'static str, a: Value) -> CallToolResult {
    let mut p = args(a);
    p.name = tool.into();
    client.call_tool(p).await.unwrap()
}

/// On the engine's runtime, as in the app (an engine must not be dropped inside async code).
#[test]
fn serves_tools_skills_and_enforces_access_over_the_local_pipe() {
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    engine.runtime().block_on(serves_tools(engine.clone()));
}

async fn serves_tools(engine: Engine) {
    let dir = std::env::temp_dir().join(format!("omni-mcp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let dev = sqlite(&engine, &dir, "dev", "write", Some("auto"), Some("development"));
    let reader = sqlite(&engine, &dir, "reader", "read", None, Some("production"));
    let hidden = sqlite(&engine, &dir, "hidden", "off", None, None);
    // Seed the databases (not through MCP).
    for id in [&dev, &reader] {
        engine
            .run_bounded(id, "create table t (id integer primary key, name text)", 10, false, CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        engine
            .run_bounded(id, "insert into t (name) values ('a'), ('b'), ('c')", 10, false, CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
    }

    let host = Arc::new(FakeHost::default());
    *host.tab.lock() = ActiveTab { sql: "select 1".into(), connection_id: Some(dev.clone()), error: None };
    let skills = Arc::new(install_skills(&dir.join("skills")).unwrap());
    let server = OmniSqlMcp::new(engine.clone(), host.clone(), Some(skills), "test");
    let file = dir.join("endpoint.json");
    let local = start_local(server, &file).await.unwrap();

    // Connect as `omni-sql mcp` does, then speak MCP.
    let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let stream = crate::transport::connect(&endpoint.address).await.unwrap();
    let (read, mut write) = tokio::io::split(stream);
    write.write_all(format!("{}\n", endpoint.token).as_bytes()).await.unwrap();
    let client = ().serve((read, write)).await.unwrap();

    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort();
    assert_eq!(
        names,
        ["executeSql", "explainSql", "getActiveConnectionContext", "getActiveSql", "getLatestSqlExecutionError", "getSchemaSummary", "getTableIndexes", "listConnections", "proposeSqlEdit"]
    );
    assert!(tools.iter().all(|t| t.output_schema.is_some()), "every tool declares an output schema");
    let execute = tools.iter().find(|t| t.name == "executeSql").unwrap();
    assert_eq!(execute.annotations.as_ref().unwrap().destructive_hint, Some(true));
    let skill_names: Vec<String> = client.list_all_skills().await.unwrap().into_iter().map(|s| s.name().to_string()).collect();
    assert_eq!(skill_names.len(), 4, "{skill_names:?}");

    // Connections: Off is hidden, environment is reported, nothing secret.
    let list = structured(&call(&client, "listConnections", json!({})).await);
    let ids: Vec<&str> = list["connections"].as_array().unwrap().iter().map(|c| c["connectionId"].as_str().unwrap()).collect();
    assert!(ids.contains(&dev.as_str()) && ids.contains(&reader.as_str()) && !ids.contains(&hidden.as_str()));
    assert_eq!(list["activeConnectionId"], json!(dev));
    assert!(!list.to_string().contains(".db"), "no endpoints");
    assert_eq!(error_code(&call(&client, "getSchemaSummary", json!({ "connectionId": hidden })).await), "rejected");
    let mut unknown = args(json!({ "unknown": 1 }));
    unknown.name = "getSchemaSummary".into();
    // Refused either as a protocol error or as a tool error, never run.
    match client.call_tool(unknown).await {
        Err(_) => {}
        Ok(r) => assert_eq!(r.is_error, Some(true), "unknown arguments are refused"),
    }

    // Schema summary pages.
    let summary = structured(&call(&client, "getSchemaSummary", json!({ "connectionId": reader, "limit": 1 })).await);
    assert_eq!(summary["schemas"][0]["relations"][0]["name"], "t");
    assert_eq!(summary["schemas"][0]["relations"][0]["primaryKey"], json!(["id"]));
    assert!(summary.get("nextOffset").is_none());

    // Auto-approved read on the dev connection (mode auto, write access).
    let r = structured(&call(&client, "executeSql", json!({ "sql": "select id, name from t order by id", "limit": 2 })).await);
    assert_eq!(r["rows"], json!([[1, "a"], [2, "b"]]));
    assert_eq!(r["rowsMoreAvailable"], true);
    assert_eq!(r["truncated"], true);
    assert!(host.approvals.lock().is_empty(), "auto mode runs reads without the dialog");

    // Destructive SQL always asks; the user rejects.
    *host.answer.lock() = None;
    assert_eq!(error_code(&call(&client, "executeSql", json!({ "sql": "delete from t" })).await), "rejected");
    assert_eq!(host.approvals.lock().len(), 1);

    // Read access refuses writes before any dialog.
    let before = host.approvals.lock().len();
    let refused = call(&client, "executeSql", json!({ "connectionId": reader, "sql": "update t set name = 'x' where id = 1" })).await;
    assert_eq!(error_code(&refused), "read_only");
    assert_eq!(host.approvals.lock().len(), before);

    // A read on the read-only connection asks (mode ask); the user approves on
    // another connection, and the result says which one ran it.
    *host.answer.lock() = Some(dev.clone());
    let moved = structured(&call(&client, "executeSql", json!({ "connectionId": reader, "sql": "select id from t where name = 'c'" })).await);
    assert_eq!(moved["connectionId"], json!(dev));
    assert_eq!(moved["rows"], json!([[3]]));

    // Approved write on the dev connection.
    *host.answer.lock() = Some(dev.clone());
    let w = structured(&call(&client, "executeSql", json!({ "sql": "update t set name = 'z' where id = 3" })).await);
    assert_eq!(w["rowsAffected"], 1);

    // Proposal and the active SQL.
    assert_eq!(structured(&call(&client, "proposeSqlEdit", json!({ "sql": "select 2", "rationale": "why" })).await)["approved"], true);
    assert_eq!(host.proposals.lock().as_slice(), ["select 2"]);
    assert_eq!(structured(&call(&client, "getActiveSql", json!({})).await)["dialect"], "sqlite");

    // A tab on an Off connection answers nothing.
    host.tab.lock().connection_id = Some(hidden.clone());
    assert_eq!(error_code(&call(&client, "getActiveSql", json!({})).await), "rejected");

    assert!(host.calls.lock().iter().any(|c| c.tool == "executeSql" && c.auto_approved));
    // The window learns when a client comes and goes.
    let mut changes = local.client_changes();
    assert_eq!(*changes.borrow_and_update(), 1);
    client.cancel().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), changes.wait_for(|n| *n == 0)).await.unwrap().unwrap();
    local.stop();
    assert!(!file.exists(), "the endpoint file goes away with the server");
}

#[test]
fn a_wrong_token_gets_no_server() {
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    engine.runtime().block_on(wrong_token(engine.clone()));
}

async fn wrong_token(engine: Engine) {
    let dir = std::env::temp_dir().join(format!("omni-mcp-{}", uuid::Uuid::new_v4().simple()));
    let server = OmniSqlMcp::new(engine, Arc::new(FakeHost::default()), None, "test");
    let file = dir.join("endpoint.json");
    let local = start_local(server, &file).await.unwrap();
    let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let stream = crate::transport::connect(&endpoint.address).await.unwrap();
    let (read, mut write) = tokio::io::split(stream);
    write.write_all(b"not-the-token\n").await.unwrap();
    assert!(().serve((read, write)).await.is_err(), "the connection is closed without an MCP handshake");
    local.stop();
}

/// A client that keeps its end open and says nothing more.
struct QuietClient(std::sync::mpsc::Receiver<Vec<u8>>);

impl std::io::Read for QuietClient {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Ok(line) = self.0.recv() else { return Ok(0) };
        buf[..line.len()].copy_from_slice(&line);
        Ok(line.len())
    }
}

#[test]
fn the_bridge_ends_with_the_app_while_the_client_is_quiet() {
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    let file = std::env::temp_dir().join(format!("omni-mcp-{}", uuid::Uuid::new_v4().simple())).join("endpoint.json");
    let server = OmniSqlMcp::new(engine.clone(), Arc::new(FakeHost::default()), None, "test");
    let local = engine.runtime().block_on(start_local(server, &file)).unwrap();

    let (say, said) = std::sync::mpsc::channel();
    let (output, answers) = tokio::io::duplex(64 * 1024);
    let (ended, end) = std::sync::mpsc::channel();
    // As `omni-sql mcp` runs it: the process ends once its runtime is gone.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let result = runtime.block_on(crate::transport::bridge(&file, QuietClient(said), output));
        drop(runtime);
        ended.send(result.map_err(|e| format!("{e:#}"))).unwrap();
    });
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    say.send(format!("{init}\n").into_bytes()).unwrap();
    let answer = engine.runtime().block_on(async {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(answers).lines();
        tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line()).await.unwrap().unwrap().unwrap()
    });
    assert!(answer.contains("\"omni-sql\""), "{answer}");
    say.send(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n".to_vec()).unwrap();

    local.stop();
    assert_eq!(end.recv_timeout(std::time::Duration::from_secs(10)), Ok(Ok(())), "still waiting for the client");
    drop(say);
}

/// The app closes with a message of the client still in the socket.
#[cfg(unix)]
#[test]
fn the_bridge_ends_well_when_the_app_leaves_a_message_unread() {
    use std::io::Read as _;
    let dir = std::env::temp_dir().join(format!("omni-mcp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let address = dir.join("app.sock");
    let app = std::os::unix::net::UnixListener::bind(&address).unwrap();
    let file = dir.join("endpoint.json");
    let endpoint = json!({ "address": address, "token": "t", "pid": 1 });
    std::fs::write(&file, endpoint.to_string()).unwrap();
    let (say, said) = std::sync::mpsc::channel();
    say.send(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".to_vec()).unwrap();
    let bridge = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(crate::transport::bridge(&file, QuietClient(said), tokio::io::sink())).map_err(|e| format!("{e:#}"))
    });
    let (mut client, _) = app.accept().unwrap();
    client.read_exact(&mut [0; 3]).unwrap(); // the token's line, and then the "{" of the message
    drop(client);
    assert_eq!(bridge.join().unwrap(), Ok(()));
    drop(say);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_app_publishes_itself_again_when_a_second_copy_closes() {
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    engine.runtime().block_on(async {
        let file = std::env::temp_dir().join(format!("omni-mcp-{}", uuid::Uuid::new_v4().simple())).join("endpoint.json");
        let read = || serde_json::from_slice::<Endpoint>(&std::fs::read(&file).unwrap_or_default()).ok().map(|e| e.address);
        let start = || start_local(OmniSqlMcp::new(engine.clone(), Arc::new(FakeHost::default()), None, "test"), &file);
        let first = start().await.unwrap();
        let address = read();
        let second = start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_ne!(read(), address, "a live second copy keeps the file");
        second.stop();
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_eq!(read(), address);
        first.stop();
        assert!(!file.exists());
    });
}

/// Raw HTTP/1.1 so the test needs no HTTP client library.
async fn post(port: u16, host: &str, auth: Option<&str>, body: &str) -> String {
    use tokio::io::AsyncReadExt;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let auth = auth.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {host}\r\n{auth}Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[test]
fn http_needs_the_bearer_token_and_a_loopback_host() {
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    engine.runtime().block_on(async {
        let server = OmniSqlMcp::new(engine.clone(), Arc::new(FakeHost::default()), None, "test");
        let http = crate::transport::start_http(server, 0, "0123456789abcdef-token", vec![]).await.unwrap();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
        let host = format!("127.0.0.1:{}", http.port);
        assert!(post(http.port, &host, None, init).await.starts_with("HTTP/1.1 401"));
        assert!(post(http.port, &host, Some("wrong-token-0123456789"), init).await.starts_with("HTTP/1.1 401"));
        let ok = post(http.port, &host, Some("0123456789abcdef-token"), init).await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.contains("\"omni-sql\""), "{ok}");
        // DNS rebinding: a page on another host name is refused even with the token.
        let rebound = post(http.port, "evil.example:80", Some("0123456789abcdef-token"), init).await;
        assert!(!rebound.starts_with("HTTP/1.1 200"), "{rebound}");
        http.stop();
    });
}

#[test]
fn http_settings_need_a_real_token_and_plain_origins() {
    use crate::transport::validate_http_settings;
    assert!(validate_http_settings("short", &[]).is_err());
    assert!(validate_http_settings("has a space in it ok", &[]).is_err());
    assert!(validate_http_settings("0123456789abcdef", &[]).is_ok());
    assert!(validate_http_settings("0123456789abcdef", &["https://tunnel.example.com".into()]).is_ok());
    assert!(validate_http_settings("0123456789abcdef", &["https://x.com/path".into()]).is_err());
    assert!(validate_http_settings("0123456789abcdef", &["ftp://x.com".into()]).is_err());
}

/// A server that answers every request as Firestore does without the index.
async fn firestore_without_index() -> String {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 16 * 1024];
                let _ = s.read(&mut request).await;
                let message = "The query requires an index. You can create it here: https://console.firebase.google.com/v1/r/project/p/firestore/indexes?create_composite=abc";
                let body = json!([{ "error": { "code": 400, "status": "FAILED_PRECONDITION", "message": message } }]).to_string();
                let _ = s.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    address
}

#[test]
fn a_firestore_query_without_its_index_asks_even_when_reads_are_approved() {
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    engine.runtime().block_on(async {
        let mut c = ConnectionConfig::new(Dialect::Firestore);
        c.endpoint = "p".into();
        for (key, value) in [("mcpAccess", "read".to_string()), ("mcpApproval", "autoRead".into()), ("apiEndpoint", firestore_without_index().await)] {
            c.options.insert(key.into(), OptionValue::Text(value));
        }
        engine.save_connection(c.clone(), None).unwrap();
        let host = Arc::new(FakeHost::default());
        let file = std::env::temp_dir().join(format!("omni-mcp-{}", uuid::Uuid::new_v4().simple())).join("endpoint.json");
        let local = start_local(OmniSqlMcp::new(engine.clone(), host.clone(), None, "test"), &file).await.unwrap();
        let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let (read, mut write) = tokio::io::split(crate::transport::connect(&endpoint.address).await.unwrap());
        write.write_all(format!("{}\n", endpoint.token).as_bytes()).await.unwrap();
        let client = ().serve((read, write)).await.unwrap();

        let r = call(&client, "executeSql", json!({ "connectionId": c.id, "sql": "SELECT * FROM t WHERE a = 1 ORDER BY b" })).await;
        assert_eq!(error_code(&r), "rejected");
        assert!(r.content[0].as_text().unwrap().text.contains("requires an index"), "the client learns why: {:?}", r.content);
        let asked = std::mem::take(&mut *host.approvals.lock());
        assert_eq!(asked.len(), 1);
        assert!(matches!(&asked[0].warnings[..], [RunWarning::MissingIndex { create_url: Some(_), .. }]), "{:?}", asked[0].warnings);
        client.cancel().await.unwrap();
        local.stop();
    });
}
