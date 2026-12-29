use std::path::PathBuf;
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
use crate::crawl::{DeepCrawlArgs, run_deep_crawl};
use crate::deep_search::{DeepSearchArgs, run_deep_search};
use crate::fetch::{FetchArgs, run_fetch};
use crate::search::{SearchArgs, configured_search_engines, keenable_configured, run_search};
use crate::workflow;

const PROTOCOL_VERSION: &str = "2025-03-26";

pub struct McpServer {
    workspace: PathBuf,
    allow_private: bool,
    browser: BrowserManager,
}

impl McpServer {
    pub fn new(workspace: PathBuf, allow_private: bool) -> Self {
        Self {
            workspace,
            allow_private,
            browser: BrowserManager::new(allow_private),
        }
    }

    pub fn tool_definitions() -> Value {
        let engines = configured_search_engines();
        let engine_list = if engines.is_empty() {
            "all".to_string()
        } else {
            format!("{}, or all", engines.join(", "))
        };
        let has_searxng = engines.iter().any(|e| e == "searxng");
        let has_agent_reach = engines.iter().any(|e| e == "agent_reach");
        let paid_active: Vec<&str> = engines
            .iter()
            .filter(|e| {
                matches!(
                    e.as_str(),
                    "tavily" | "exa" | "brave" | "serper" | "you" | "keenable" | "perplexity"
                )
            })
            .map(String::as_str)
            .collect();
        let mut search_sources = vec![
            "key-less free metasearch (sandboxed OctoScript engines covering news, science, IT, social, and general web)".to_string(),
        ];
        if has_searxng {
            search_sources.push("self-hosted SearXNG (`searxng`)".to_string());
        }
        if has_agent_reach {
            search_sources.push(
                "self-hosted Agent Reach (`agent_reach`, `agent_reach:youtube`, or `agent_reach:<channel>`)".to_string(),
            );
        }
        if !paid_active.is_empty() {
            search_sources.push(format!("configured APIs ({})", paid_active.join(", ")));
        }
        let web_search_desc = format!(
            "Search the web using configured providers: {}. Leave `search_engine` unset for automatic routing; only pass one of the configured engines ({engine_list}). Supports lang, query_by_lang, region, since, and category.",
            search_sources.join(" + ")
        );
        let search_engine_desc = format!(
            "Optional specific configured provider to try first ({engine_list}). Omit for automatic routing."
        );
        let mut web_search_props = json!({
            "query": { "type": "string", "description": "Search query" },
            "limit": { "type": "integer", "description": "Maximum results to return (1-20, default 5)" },
            "count": { "type": "integer", "description": "Alias for limit" },
            "lang": {
                "description": "BCP-47 language(s), e.g. \"en\" or [\"en\", \"zh-CN\"]",
                "anyOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ]
            },
            "query_by_lang": {
                "type": "object",
                "additionalProperties": { "type": "string" },
                "description": "Per-language queries keyed by BCP-47 tag, e.g. {\"zh\": \"人工智能 监管\"}"
            },
            "region": { "type": "string", "description": "ISO 3166-1 alpha-2 region, e.g. US, TW" },
            "since": { "type": "string", "description": "ISO date or span: 24h, 7d, 2w, 3m, 1y" },
            "category": {
                "type": "string",
                "enum": ["auto", "news", "general", "science", "it", "social"],
                "description": "Search category (auto defaults to news when recent/news-ish, else general)"
            },
            "search_engine": {
                "type": "string",
                "description": search_engine_desc
            }
        });
        let mut deep_search_props = json!({
            "query": { "type": "string", "description": "Research query" },
            "depth": { "type": "integer", "minimum": 1, "maximum": 3, "description": "Research depth: 1 (10 pages), 2 (default, 30 pages), 3 (50 pages)" },
            "max_results": { "type": "integer", "description": "Results per provider per round (default 8)" },
            "max_chars_per_page": { "type": "integer", "description": "Max characters saved per page (default 20000)" },
            "output": { "type": "string", "enum": ["index", "report", "items"], "description": "index/report (default) or items (structured JSON)" },
            "lang": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ],
                "description": "BCP-47 language(s)"
            },
            "query_by_lang": { "type": "object", "additionalProperties": { "type": "string" } },
            "region": { "type": "string" },
            "since": { "type": "string", "description": "ISO date or 24h/7d/2w/3m/1y" },
            "category": { "type": "string", "enum": ["auto", "news", "general", "science", "it", "social"] },
            "max_per_domain": { "type": "integer" },
            "domains_allow": { "type": "array", "items": { "type": "string" } },
            "domains_deny": { "type": "array", "items": { "type": "string" } },
            "render": { "type": "string", "enum": ["auto", "off"] },
            "search_engine": { "type": "string", "description": format!("Optional configured provider ({engine_list})") },
            "output_dir": { "type": "string", "description": "Optional workspace-relative output directory" }
        });
        if keenable_configured() {
            web_search_props["objective"] = json!({
                "type": "string",
                "description": "Optional ranking objective (1-3 sentences, max 1000 chars; sent to Keenable only)"
            });
            deep_search_props["objective"] = json!({ "type": "string" });
        }
        json!([
            {
                "name": "web_fetch",
                "description": "Fetch a public HTTP/HTTPS webpage with DNS-pinned SSRF protection, per-host throttling, readability extraction (with Markdown/text modes), optional headless Chrome rendering for JS-heavy or blocked pages, and automatic YouTube video transcript extraction when `AGENT_REACH_URL` is configured.",
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "HTTP or HTTPS URL to fetch" },
                        "max_chars": { "type": "integer", "description": "Maximum characters to return (default 20000)" },
                        "raw": { "type": "boolean", "description": "Return raw text without HTML conversion" },
                        "extract_mode": {
                            "type": "string",
                            "enum": ["readability", "markdown", "text"],
                            "description": "Extraction mode: readability (default, main article text), markdown, or text"
                        },
                        "render": {
                            "type": "string",
                            "enum": ["auto", "off"],
                            "description": "auto (default): render JS-heavy/blocked pages in headless Chrome; off: plain HTTP only"
                        },
                        "lang": {
                            "type": "string",
                            "description": "Preferred subtitle language(s) for YouTube video URLs (e.g. \"en,zh-Hans\")"
                        }
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "web_search",
                "description": web_search_desc,
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": web_search_props,
                    "required": ["query"]
                }
            },
            {
                "name": "deep_search",
                "description": "Multi-round web search + parallel polite page reading + reference chasing + same-origin site crawl. Saves full source pages and structured items.json (octos.research.items.v1) under research/<slug>/ in the workspace and returns a compact index (or JSON items with output=\"items\").",
                "inputSchema": {
                    "type": "object",
                    "properties": deep_search_props,
                    "required": ["query"]
                }
            },
            {
                "name": "deep_crawl",
                "description": "Recursively crawl a same-origin website via headless Chrome (CDP) with in-browser SSRF blocking, optional robots.txt, interstitial waits, and account-link skipping. Saves numbered markdown pages under crawl-<host>/ in the workspace and returns a sitemap with previews.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "Seed http/https URL" },
                        "max_depth": { "type": "integer", "minimum": 0, "maximum": 10, "description": "Max BFS link depth (default 3)" },
                        "max_pages": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Max pages to crawl (default 50)" },
                        "path_prefix": { "type": "string", "description": "Only follow links whose path starts with this prefix" },
                        "include_html": { "type": "boolean", "description": "Save rendered HTML alongside markdown in _crawl_pages.json" },
                        "output_dir": { "type": "string", "description": "Optional workspace-relative output directory" }
                    },
                    "required": ["url"]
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
            },
            workflow::workflow_driver_definition()
        ])
    }

    /// Dispatch a single JSON-RPC 2.0 MCP message. Returns `None` for notifications.
    pub async fn handle_message(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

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
            "deep_search" => match serde_json::from_value::<DeepSearchArgs>(args) {
                Ok(parsed) => {
                    text_result(run_deep_search(&self.workspace, parsed, self.allow_private).await)
                }
                Err(e) => error_result(format!("invalid deep_search arguments: {e}")),
            },
            "deep_crawl" => match serde_json::from_value::<DeepCrawlArgs>(args) {
                Ok(parsed) => {
                    text_result(run_deep_crawl(&self.workspace, parsed, self.allow_private).await)
                }
                Err(e) => error_result(format!("invalid deep_crawl arguments: {e}")),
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
            "workflow_driver" => {
                workflow::call_workflow_driver(&self.workspace, args, self.allow_private).await
            }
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
        Err(e) => error_result(format!("{e:#}")),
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
        let dir = tempfile::tempdir().unwrap();
        let srv = McpServer::new(dir.path().to_path_buf(), false);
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
                "deep_search",
                "deep_crawl",
                "browser_open",
                "browser_snapshot",
                "browser_act",
                "workflow_driver"
            ]
        );
        let ws_tool = tools.iter().find(|t| t["name"] == "web_search").unwrap();
        let wf_tool = tools.iter().find(|t| t["name"] == "web_fetch").unwrap();
        assert_eq!(ws_tool["annotations"]["readOnlyHint"], true);
        assert_eq!(ws_tool["annotations"]["destructiveHint"], false);
        assert_eq!(wf_tool["annotations"]["readOnlyHint"], true);
        assert_eq!(wf_tool["annotations"]["destructiveHint"], false);
        let ws_desc = ws_tool["description"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase();
        let engine_desc = ws_tool["inputSchema"]["properties"]["search_engine"]["description"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase();
        for (name, env_key) in [
            ("serper", "SERPER_API_KEY"),
            ("tavily", "TAVILY_API_KEY"),
            ("exa", "EXA_API_KEY"),
            ("perplexity", "PERPLEXITY_API_KEY"),
            ("keenable", "KEENABLE_API_KEY"),
        ] {
            if std::env::var(env_key)
                .ok()
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
            {
                assert!(
                    !ws_desc.contains(name),
                    "unconfigured {name} leaked into web_search description"
                );
                assert!(
                    !engine_desc.contains(name),
                    "unconfigured {name} leaked into search_engine description"
                );
            }
        }
    }
}
