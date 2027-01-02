//! `omni-sql-mcp --standalone`: the MCP server for introspection only, without
//! the window, for registries such as Glama (see `docs/MCP.md`). MCP clients
//! that use omni-sql launch `omni-sql mcp`, the app's bridge, not this.

use rmcp::ServiceExt;

const USAGE: &str = "omni-sql-mcp only serves MCP introspection (initialize, tools/list) over stdio, \
without the app: run it with --standalone or OMNI_SQL_MCP_STANDALONE=1. \
To use omni-sql from an MCP client, configure `omni-sql mcp` instead.";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let by_env = std::env::var("OMNI_SQL_MCP_STANDALONE").is_ok_and(|v| v == "1");
    let standalone = match args.as_slice() {
        [] => by_env,
        [flag] if flag == "--standalone" => true,
        _ => false,
    };
    if !standalone {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    let served = runtime.block_on(async {
        let service = omni_mcp::StandaloneMcp::new(env!("CARGO_PKG_VERSION")).serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        anyhow::Ok(())
    });
    if let Err(err) = served {
        eprintln!("omni-sql-mcp: {err:#}");
        std::process::exit(1);
    }
}
