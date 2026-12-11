use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use eyre::Result;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{error, info};

use crate::browser::{BrowserActArgs, BrowserManager, BrowserOpenArgs, BrowserSnapshotArgs};
use crate::fetch::{FetchArgs, run_fetch};
use crate::search::{SearchArgs, run_search};

const PROTOCOL_VERSION: &str = "2025-03-26";

pub struct McpServer {
    allow_private: bool,
    browser: BrowserManager,
}

impl McpServer {
    pub fn new(allow_private: bool) -> Self {
        Self {
            allow_private,
            browser: BrowserManager::new(allow_private),
        }
    }

    pub fn tool_definitions() -> Value {
        json!([
            {
                "name": "web_fetch",
                "description": "Fetch a public HTTP/HTTPS webpage (SSRF-protected) and convert HTML to clean Markdown.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "HTTP or HTTPS URL to fetch" },
                        "max_chars": { "type": "integer", "description": "Maximum characters to return (default 20000)" },
                        "raw": { "type": "boolean", "description": "Return raw text without HTML-to-Markdown conversion" }
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "web_search",
                "description": "Search the web (uses Tavily/Brave/Serper when API keys are set, otherwise zero-key DuckDuckGo HTML search).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Search query" },
                        "limit": { "type": "integer", "description": "Maximum results to return (1-20, default 5)" }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "browser_open",
                "description": "Open a URL in a headless Chromium session (SSRF-protected) and return title, URL, and indexed interactive elements.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "HTTP or HTTPS URL to open" },
                        "session_id": { "type": "string", "description": "Named tab session id (default 'default')" },
                        "wait_ms": { "type": "integer", "description": "Optional settle delay in ms (default 800)" }
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "browser_snapshot",
                "description": "Capture current page URL, title, indexed interactive refs (e1..e80), readable text, and optional PNG screenshot.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "session_id": { "type": "string", "description": "Named tab session id (default 'default')" },
                        "max_chars": { "type": "integer", "description": "Maximum page text characters (default 12000)" },
                        "include_screenshot": { "type": "boolean", "description": "Attach base64 PNG screenshot image" }
                    }
                }
            },
            {
                "name": "browser_act",
                "description": "Interact with an open browser session: click, type, press, scroll, eval, wait, back, or close.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "session_id": { "type": "string", "description": "Named tab session id (default 'default')" },
                        "action": {
                            "type": "string",
                            "enum": ["click", "type", "press", "scroll", "eval", "wait", "back", "close"]
                        },
                        "ref": { "type": "string", "description": "Interactive element ref from browser_snapshot (e.g. 'e3')" },
                        "selector": { "type": "string", "description": "CSS selector (alternative to ref)" },
                        "text": { "type": "string", "description": "Text to type or JS expression for eval" },
                        "key": { "type": "string", "description": "Keyboard key name for press (e.g. 'Enter')" },
                        "delta_y": { "type": "integer", "description": "Vertical scroll pixels for scroll" },
                        "wait_ms": { "type": "integer", "description": "Milliseconds to wait" }
                    },
                    "required": ["action"]
                }
            }
        ])
    }

    /// Dispatch a single JSON-RPC 2.0 MCP message. Returns `None` for notifications.
    pub async fn handle_message(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications have no `id` and expect no response.
        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }
        let id = id.unwrap();

        match method {
            "initialize" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "octos-web-tools",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })),
            "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": Self::tool_definitions() }
            })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = self.call_tool(name, args).await;
                Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
            _ => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            })),
        }
    }

    async fn call_tool(&self, name: &str, args: Value) -> Value {
        match name {
            "web_fetch" => match serde_json::from_value::<FetchArgs>(args) {
                Ok(parsed) => text_result(run_fetch(parsed, self.allow_private).await),
                Err(e) => error_result(format!("invalid web_fetch arguments: {e}")),
            },
            "web_search" => match serde_json::from_value::<SearchArgs>(args) {
                Ok(parsed) => text_result(run_search(parsed).await),
                Err(e) => error_result(format!("invalid web_search arguments: {e}")),
            },
            "browser_open" => match serde_json::from_value::<BrowserOpenArgs>(args) {
                Ok(parsed) => text_result(self.browser.open(parsed).await),
                Err(e) => error_result(format!("invalid browser_open arguments: {e}")),
            },
            "browser_snapshot" => match serde_json::from_value::<BrowserSnapshotArgs>(args) {
                Ok(parsed) => match self.browser.snapshot(parsed).await {
                    Ok(snap) => {
                        let mut content = vec![json!({ "type": "text", "text": snap.text })];
                        if let Some(png) = snap.screenshot_png_b64 {
                            content.push(json!({
                                "type": "image",
                                "data": png,
                                "mimeType": "image/png"
                            }));
                        }
                        json!({ "content": content, "isError": false })
                    }
                    Err(e) => error_result(e.to_string()),
                },
                Err(e) => error_result(format!("invalid browser_snapshot arguments: {e}")),
            },
            "browser_act" => match serde_json::from_value::<BrowserActArgs>(args) {
                Ok(parsed) => text_result(self.browser.act(parsed).await),
                Err(e) => error_result(format!("invalid browser_act arguments: {e}")),
            },
            other => error_result(format!("unknown tool: {other}")),
        }
    }
}

fn text_result(res: Result<String>) -> Value {
    match res {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }),
        Err(e) => error_result(e.to_string()),
    }
}

fn error_result(msg: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": msg }],
        "isError": true
    })
}

/// Run MCP server over line-delimited JSON-RPC on stdin/stdout.
pub async fn serve_stdio(server: Arc<McpServer>) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                stdout.write_all(err.to_string().as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
                continue;
            }
        };
        if let Some(resp) = server.handle_message(msg).await {
            stdout.write_all(resp.to_string().as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

/// Run MCP server over HTTP (`POST /mcp` JSON-RPC 2.0 + `GET /health`).
pub async fn serve_http(server: Arc<McpServer>, bind: &str) -> Result<()> {
    let app = Router::new()
        .route("/mcp", post(http_mcp))
        .route("/health", get(|| async { "ok" }))
        .with_state(server);

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(bind = %bind, "octos-web-tools HTTP MCP server listening on POST /mcp");
    if let Err(e) = axum::serve(listener, app).await {
        error!(error = %e, "HTTP MCP server exited");
    }
    Ok(())
}

async fn http_mcp(
    State(server): State<Arc<McpServer>>,
    Json(msg): Json<Value>,
) -> (StatusCode, Json<Value>) {
    match server.handle_message(msg).await {
        Some(resp) => (StatusCode::OK, Json(resp)),
        None => (StatusCode::ACCEPTED, Json(json!({}))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initialize_and_list_tools() {
        let srv = McpServer::new(false);
        let init = srv
            .handle_message(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            )
            .await
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "octos-web-tools");

        let list = srv
            .handle_message(
                json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
            )
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "web_fetch",
                "web_search",
                "browser_open",
                "browser_snapshot",
                "browser_act"
            ]
        );
    }
}
