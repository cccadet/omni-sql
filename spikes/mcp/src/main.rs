//! Spike 3: minimal omni-sql MCP server in Rust (rmcp): one tool with an
//! output schema, server instructions, SEP-2640 skills from a directory,
//! stdio (default) or Streamable HTTP on 127.0.0.1 with Bearer auth.
//! Usage: spike-mcp <skills-dir> [--http <port> <token>]
use std::sync::Arc;

use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};
use rmcp::{
    ErrorData, Json, RoleServer, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, skill_catalog::SkillCatalog},
    model::*,
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Connection {
    connection_id: String,
    label: String,
    dialect: String,
    mcp_access: String,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ListConnections {
    active_connection_id: Option<String>,
    connections: Vec<Connection>,
}

#[derive(Clone)]
struct OmniSql {
    tool_router: ToolRouter<Self>,
    skills: Arc<SkillCatalog>,
}

#[tool_router(router = tool_router)]
impl OmniSql {
    /// List the connections configured in the omni-sql desktop. Never returns credentials.
    #[tool(name = "listConnections", annotations(read_only_hint = true))]
    async fn list_connections(&self) -> Result<Json<ListConnections>, ErrorData> {
        Ok(Json(ListConnections {
            active_connection_id: Some("conn-1".into()),
            connections: vec![Connection {
                connection_id: "conn-1".into(),
                label: "Local".into(),
                dialect: "postgres".into(),
                mcp_access: "read".into(),
            }],
        }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OmniSql {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_skills_with_directory_read()
                .build(),
        )
        .with_server_info(Implementation::new("omni-sql", "0.0.0-spike"))
        .with_instructions("Local omni-sql desktop SQL IDE (Rust spike).")
    }

    async fn list_skills(
        &self,
        _r: Option<PaginatedRequestParams>,
        _c: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        Ok(self.skills.list_skills())
    }

    async fn get_skill(
        &self,
        r: GetSkillRequestParams,
        _c: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, ErrorData> {
        self.skills.get_skill(&r.uri)
    }

    async fn read_resource_directory(
        &self,
        r: ReadResourceDirectoryRequestParams,
        _c: RequestContext<RoleServer>,
    ) -> Result<ReadResourceDirectoryResult, ErrorData> {
        self.skills.read_resource_directory(&r.uri)
    }

    async fn list_resources(
        &self,
        _r: Option<PaginatedRequestParams>,
        _c: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(self.skills.resources()))
    }

    async fn read_resource(
        &self,
        r: ReadResourceRequestParams,
        _c: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.skills
            .read_resource(&r.uri)
            .map(Into::into)
            .ok_or_else(|| ErrorData::resource_not_found(r.uri, None))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let skills = Arc::new(SkillCatalog::from_dir(&args[1])?);
    let server = OmniSql { tool_router: OmniSql::tool_router(), skills };

    if args.get(2).map(String::as_str) != Some("--http") {
        server.serve(rmcp::transport::stdio()).await?.waiting().await?;
        return Ok(());
    }
    let port: u16 = args[3].parse()?;
    let token: &'static str = Box::leak(format!("Bearer {}", args[4]).into_boxed_str());
    let mut config = StreamableHttpServerConfig::default();
    config.legacy_session_mode = false;
    config.json_response = true;
    let service = StreamableHttpService::new(move || Ok(server.clone()), Arc::new(LocalSessionManager::default()), config);
    let auth = move |req: Request, next: Next| async move {
        let ok = req.headers().get("authorization").and_then(|v| v.to_str().ok()) == Some(token);
        if ok { Ok::<Response, StatusCode>(next.run(req).await) } else { Err(StatusCode::UNAUTHORIZED) }
    };
    let app = Router::new().nest_service("/mcp", service).layer(middleware::from_fn(auth));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    eprintln!("listening on 127.0.0.1:{port}");
    axum::serve(listener, app).await?;
    Ok(())
}
