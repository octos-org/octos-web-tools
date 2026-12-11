mod browser;
mod fetch;
mod mcp;
mod search;
mod ssrf;

use std::sync::Arc;

use clap::Parser;
use eyre::Result;

#[derive(Parser)]
#[command(
    name = "octos-web-tools",
    version,
    about = "Standalone MCP server for browser automation, web fetch, and web search"
)]
struct Cli {
    /// Serve HTTP JSON-RPC MCP on this address (e.g. 127.0.0.1:8093) instead of stdio
    #[arg(long, env = "OCTOS_WEB_TOOLS_HTTP")]
    http: Option<String>,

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
    let server = Arc::new(mcp::McpServer::new(cli.allow_private));

    match cli.http {
        Some(bind) => mcp::serve_http(server, &bind).await,
        None => mcp::serve_stdio(server).await,
    }
}
