mod browser;
mod crawl;
mod deep_search;
mod fetch;
mod mcp;
mod search;
mod ssrf;
mod workflow;
mod workspace;
mod youtube;

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use eyre::Result;

#[derive(Parser)]
#[command(
    name = "octos-web-tools",
    version,
    about = "Standalone MCP server for metasearch, deep research workflows, recursive crawling, web fetch, and browser automation"
)]
struct Cli {
    /// Serve HTTP JSON-RPC MCP on this address (e.g. 127.0.0.1:8093) instead of stdio
    #[arg(long, env = "OCTOS_WEB_TOOLS_HTTP")]
    http: Option<String>,

    /// Workspace directory where research/ and crawl-*/ artifacts are confined
    #[arg(long, env = "OCTOS_SESSION_WORKSPACE")]
    workspace: Option<PathBuf>,

    /// Allow fetching localhost / private IPs (disabled by default for SSRF protection)
    #[arg(long, env = "OCTOS_WEB_ALLOW_PRIVATE", default_value_t = false)]
    allow_private: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Log strictly to stderr so stdout remains clean JSON-RPC in stdio MCP mode.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "octos_web_tools=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let ws = workspace::resolve_workspace(cli.workspace);
    let server = Arc::new(mcp::McpServer::new(ws, cli.allow_private));

    match cli.http {
        Some(bind) => mcp::serve_http(server, &bind).await,
        None => mcp::serve_stdio(server).await,
    }
}
