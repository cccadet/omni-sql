//! `omni-sql-mcp --standalone` as a registry runs it: the built binary over stdio.

use std::process::Stdio;

use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_omni-sql-mcp");

#[tokio::test(flavor = "multi_thread")]
async fn lists_the_tools_and_refuses_every_call() {
    let mut child = tokio::process::Command::new(BIN)
        .arg("--standalone")
        .env_remove("OMNI_SQL_MCP_STANDALONE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let client = ().serve((stdout, stdin)).await.unwrap();

    let info = client.peer_info().unwrap();
    assert_eq!(info.server_info.as_ref().map(|s| s.name.as_str()), Some("omni-sql"));
    assert!(info.instructions.as_deref().unwrap_or_default().contains("listConnections"));

    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort();
    assert_eq!(
        names,
        ["executeSql", "explainSql", "getActiveConnectionContext", "getActiveSql", "getAnalysis", "getLatestSqlExecutionError", "getSchemaSummary", "getTableIndexes", "importFile", "importQueryResult", "listAnalyses", "listConnections", "proposeSqlEdit", "saveAnalysis", "saveAnalysisQuery"]
    );
    assert!(tools.iter().all(|t| t.output_schema.is_some() && t.annotations.is_some()), "same schemas and annotations as the app's server");

    let mut call = CallToolRequestParams::new("executeSql").with_arguments(json!({ "sql": "drop table t" }).as_object().unwrap().clone());
    let r = client.call_tool(call.clone()).await.unwrap();
    assert_eq!(r.is_error, Some(true));
    let body: Value = serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(body["code"], "unavailable");
    assert_eq!(body["message"], omni_mcp::STANDALONE_MESSAGE);

    call.name = "noSuchTool".into();
    assert!(client.call_tool(call).await.is_err(), "an unknown tool is a protocol error");

    client.cancel().await.unwrap();
    let _ = child.wait().await;
}

#[test]
fn without_the_flag_it_explains_and_exits() {
    let out = std::process::Command::new(BIN).env_remove("OMNI_SQL_MCP_STANDALONE").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("omni-sql mcp"));
}
