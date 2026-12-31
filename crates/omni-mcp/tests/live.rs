//! MCP over its local endpoint against the databases of docker-compose.engines.yml.
//! Opt-in: `OMNI_SQL_LIVE=1 OMNI_SQL_LIVE_ENGINES=firestore cargo test --workspace --test live firestore`.

mod firestore {
    use std::io::{Read as _, Write as _};
    use std::sync::Arc;
    use std::time::Duration;

    use omni_core::{ConnectionConfig, Dialect, OptionValue, RunWarning};
    use omni_engine::Engine;
    use omni_engine::omni_store::Store;
    use omni_mcp::transport::{Endpoint, connect, start_local};
    use omni_mcp::{ActiveTab, ApprovalRequest, CallRecord, Host, ImportRequest, ImportSource, OmniSqlMcp, Proposal, ToolError};
    use parking_lot::Mutex;
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, CallToolResult};
    use serde_json::{Value, json};
    use tokio::io::AsyncWriteExt;

    #[derive(Default)]
    struct User {
        approves: Mutex<bool>,
        asked: Mutex<Vec<Vec<RunWarning>>>,
        auto: Mutex<Vec<bool>>,
    }

    #[async_trait::async_trait]
    impl Host for User {
        async fn active_tab(&self) -> Result<ActiveTab, ToolError> {
            Ok(ActiveTab::default())
        }
        async fn approve(&self, request: ApprovalRequest) -> Result<Option<String>, ToolError> {
            self.asked.lock().push(request.warnings);
            Ok(self.approves.lock().then_some(request.connection_id))
        }
        async fn propose(&self, _: Proposal) -> Result<bool, ToolError> {
            Ok(false)
        }
        async fn approve_import(&self, request: ImportRequest) -> Result<bool, ToolError> {
            if let ImportSource::Query { warnings, .. } = request.source {
                self.asked.lock().push(warnings);
            }
            Ok(*self.approves.lock())
        }
        fn datasets_changed(&self) {}
        fn analyses_changed(&self) {}
        fn record(&self, call: CallRecord) {
            if call.tool == "executeSql" {
                self.auto.lock().push(call.auto_approved);
            }
        }
    }

    fn seed(project: &str, count: usize) {
        let root = format!("projects/{project}/databases/(default)/documents");
        let writes: Vec<_> = (0..count)
            .map(|n| json!({ "update": { "name": format!("{root}/users/u{n:02}"), "fields": { "age": { "integerValue": n.to_string() }, "name": { "stringValue": format!("José {n}") } } } }))
            .collect();
        let body = json!({ "writes": writes }).to_string();
        let mut stream = std::net::TcpStream::connect("127.0.0.1:8087").expect("the Firestore emulator");
        write!(stream, "POST /v1/{root}:commit HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer owner\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        // The emulator keeps the connection open: the status line is enough.
        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut answer = [0; 512];
        let n = stream.read(&mut answer).unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&answer[..n]));
    }

    fn ok(r: &CallToolResult) -> Value {
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        r.structured_content.clone().expect("structured content")
    }

    fn refused(r: &CallToolResult) -> (String, String) {
        assert_eq!(r.is_error, Some(true), "expected an error: {:?}", r.structured_content);
        let v: Value = serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap();
        (v["code"].as_str().unwrap().into(), v["message"].as_str().unwrap().into())
    }

    #[test]
    fn firestore_tools_and_warnings_through_mcp() {
        let named = std::env::var("OMNI_SQL_LIVE_ENGINES").is_ok_and(|v| v.split(',').any(|e| e.trim() == "firestore"));
        if !named || std::env::var("OMNI_SQL_LIVE").as_deref() != Ok("1") {
            return;
        }
        let project = format!("omni-mcp-{}", std::process::id());
        seed(&project, 30);
        let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
        engine.runtime().block_on(tools(engine.clone(), project));
    }

    async fn tools(engine: Engine, project: String) {
        let mut c = ConnectionConfig::new(Dialect::Firestore);
        c.endpoint = project;
        // Write access and full permission: the driver only reads anyway.
        for (key, value) in [("apiEndpoint", "http://127.0.0.1:8087"), ("warnReads", "25"), ("mcpAccess", "write"), ("mcpApproval", "auto")] {
            c.options.insert(key.into(), OptionValue::Text(value.into()));
        }
        let id = c.id.clone();
        engine.save_connection(c, None).unwrap();
        let user = Arc::new(User::default());
        let file = std::env::temp_dir().join(format!("omni-mcp-live-{}", std::process::id())).join("endpoint.json");
        let local = start_local(OmniSqlMcp::new(engine, user.clone(), None, "test"), &file).await.unwrap();
        let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let (read, mut write) = tokio::io::split(connect(&endpoint.address).await.unwrap());
        write.write_all(format!("{}\n", endpoint.token).as_bytes()).await.unwrap();
        let client = ().serve((read, write)).await.unwrap();
        let call = async |tool: &'static str, mut args: Value| {
            args["connectionId"] = json!(id);
            client.call_tool(CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone())).await.unwrap()
        };

        let summary = ok(&call("getSchemaSummary", json!({})).await);
        assert_eq!(summary["schemas"][0]["relations"][0]["name"], "users", "{summary}");

        // A small read runs without asking.
        let r = ok(&call("executeSql", json!({ "sql": "SELECT __name__, name FROM users WHERE age >= 10 ORDER BY age", "limit": 2 })).await);
        assert_eq!(r["rows"], json!([["u10", "José 10"], ["u11", "José 11"]]));
        assert_eq!(r["rowsMoreAvailable"], true);
        let r = ok(&call("executeSql", json!({ "sql": "SELECT COUNT(*) AS n FROM users" })).await);
        assert_eq!(r["rows"], json!([[30]]));
        assert!(user.asked.lock().is_empty());

        // A large one asks, even with full permission, and the client is told.
        let large = json!({ "sql": "SELECT * FROM users", "limit": 100 });
        let (code, message) = refused(&call("executeSql", large.clone()).await);
        assert_eq!(code, "rejected");
        assert!(message.contains("25 billed documents"), "{message}");
        assert_eq!(user.asked.lock().as_slice(), [[RunWarning::ManyReads { at_least: 25 }]]);
        *user.approves.lock() = true;
        let r = ok(&call("executeSql", large).await);
        assert_eq!(r["rows"].as_array().unwrap().len(), 30);
        assert_eq!(user.auto.lock().as_slice(), [true, true, false, false]);

        let (code, message) = refused(&call("executeSql", json!({ "sql": "UPDATE users SET age = 1 WHERE __name__ = 'u01'" })).await);
        assert_eq!(code, "backend_error", "{message}");
        ok(&call("explainSql", json!({ "sql": "SELECT * FROM users WHERE age = 1" })).await);

        client.cancel().await.unwrap();
        local.stop();
    }
}
