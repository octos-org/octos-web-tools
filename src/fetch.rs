use std::sync::{Arc, OnceLock};
use std::time::Duration;

use eyre::{Result, bail};
use octos_research::reader::{self, Reader, ReaderConfig};
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::browser;
use crate::search;
use crate::ssrf::check_url;

const MAX_REDIRECTS: usize = 5;
const MAX_BODY_BYTES: usize = 3 * 1024 * 1024;
const MAX_PDF_BYTES: usize = 35 * 1024 * 1024;
const DEFAULT_MAX_CHARS: usize = 20_000;

#[derive(Debug, Deserialize)]
pub struct FetchArgs {
    pub url: String,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default)]
    pub raw: bool,
    /// `readability` (default), `markdown`, or `text`.
    #[serde(default)]
    pub extract_mode: Option<String>,
    /// `auto` (default): render JS/blocked pages in headless Chrome when plain HTTP has no main text. `off`: plain HTTP only.
    #[serde(default)]
    pub render: Option<String>,
    /// Preferred subtitle language(s) for YouTube video URLs (e.g. `"en,zh-Hans"`).
    #[serde(default)]
    pub lang: Option<String>,
}

fn default_max_chars() -> usize {
    DEFAULT_MAX_CHARS
}

/// Build the shared polite `octos_research::reader::Reader`.
///
/// Uses DNS-pinned SSRF checks on every hop, per-host spacing, 429/503 backoff,
/// readability extraction with HTML-to-Markdown fallback, opt-in robots.txt, and
/// when `render == true`, tries self-hosted Agent Reach (`/v1/read`) first before
/// falling back to the pooled headless-Chrome tab renderer.
pub fn build_reader(render: bool, keep_html: bool, allow_private: bool) -> Reader {
    let interval_ms = std::env::var("DEEP_SEARCH_HOST_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1000)
        .clamp(200, 30_000);
    let renderer: Option<reader::Renderer> = render.then(|| {
        Arc::new(move |url: String| {
            Box::pin(async move {
                if !allow_private && let Ok(rendered) = fetch_via_agent_reach(&url).await {
                    return Ok(rendered);
                }
                browser::render_page(&url, allow_private)
                    .await
                    .map_err(|e| e.to_string())
            }) as reader::RenderFuture
        }) as reader::Renderer
    });
    Reader::new(ReaderConfig {
        host_interval: Duration::from_millis(interval_ms),
        timeout: Duration::from_secs(15),
        render_timeout: Duration::from_secs(28),
        max_page_bytes: MAX_BODY_BYTES,
        respect_robots: octos_research::respect_robots(|k| std::env::var(k).ok()),
        keep_html,
        fallback_text: Some(html_to_markdown),
        renderer,
        ..Default::default()
    })
}

fn agent_reach_read_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(16))
            .connect_timeout(Duration::from_secs(5))
            .user_agent(octos_research::USER_AGENT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn agent_reach_read_url(base: &str) -> std::result::Result<String, String> {
    let trimmed = base.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("invalid AGENT_REACH_URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("AGENT_REACH_URL must use http:// or https://".to_string());
    }
    let root = trimmed
        .strip_suffix("/v1/search")
        .or_else(|| trimmed.strip_suffix("/v1/read"))
        .unwrap_or(trimmed);
    Ok(format!("{root}/v1/read"))
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn parse_agent_reach_read(
    body: &str,
    requested_url: &str,
) -> std::result::Result<reader::Rendered, String> {
    let data: Value =
        serde_json::from_str(body).map_err(|e| format!("AgentReach read invalid JSON: {e}"))?;
    if data.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = data["error"]["message"]
            .as_str()
            .unwrap_or("Agent Reach read failed");
        return Err(msg.to_string());
    }
    let item = data["items"]
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| "Agent Reach read returned no items".to_string())?;
    let text = item["text"].as_str().unwrap_or("").trim();
    if text.chars().filter(|c| !c.is_whitespace()).count()
        < octos_research::extract::MIN_MAIN_TEXT_CHARS
    {
        return Err("Agent Reach read returned too little text".to_string());
    }
    let title = item["title"].as_str().unwrap_or("").trim();
    let author = item["author"].as_str().unwrap_or("").trim();
    let published = item["published_at"].as_str().unwrap_or("").trim();
    let final_url = item["url"]
        .as_str()
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .unwrap_or(requested_url)
        .to_string();

    let mut html = String::with_capacity(text.len() + 512);
    html.push_str("<!doctype html><html><head><meta charset=\"utf-8\">");
    if !title.is_empty() {
        html.push_str(&format!("<title>{}</title>", escape_html(title)));
    }
    if !author.is_empty() {
        html.push_str(&format!(
            "<meta name=\"author\" content=\"{}\">",
            escape_html(author)
        ));
    }
    if !published.is_empty() {
        html.push_str(&format!(
            "<meta property=\"article:published_time\" content=\"{}\">",
            escape_html(published)
        ));
    }
    html.push_str("</head><body><article>");
    if !title.is_empty() {
        html.push_str(&format!("<h1>{}</h1>", escape_html(title)));
    }
    for para in text.split("\n\n") {
        let p = para.trim();
        if !p.is_empty() {
            html.push_str(&format!("<p>{}</p>", escape_html(p)));
        }
    }
    html.push_str("</article></body></html>");

    Ok(reader::Rendered {
        final_url,
        html,
        navigations: Vec::new(),
        status: Some(200),
    })
}

async fn fetch_via_agent_reach(url: &str) -> std::result::Result<reader::Rendered, String> {
    let base = std::env::var(octos_research::AGENT_REACH_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "AGENT_REACH_URL not set".to_string())?;
    if search::agent_reach_cooldown_remaining().is_some() {
        return Err("AgentReach in cooldown".to_string());
    }
    let endpoint = agent_reach_read_url(&base)?;
    let mut req = agent_reach_read_client().post(endpoint).json(&json!({
        "url": url,
        "timeout": 14,
    }));
    if let Ok(token) = std::env::var(octos_research::AGENT_REACH_API_KEY_ENV)
        && !token.trim().is_empty()
    {
        req = req.bearer_auth(token.trim());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("AgentReach read error: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if status.as_u16() == 429 {
        search::set_agent_reach_cooldown(Duration::from_secs(30));
    }
    if !status.is_success() {
        return Err(format!("AgentReach read HTTP {status}"));
    }
    parse_agent_reach_read(&body, url)
}

pub async fn run_fetch(args: FetchArgs, allow_private: bool) -> Result<String> {
    let max_chars = args.max_chars.clamp(256, 100_000);
    let extract_mode = args
        .extract_mode
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "readability".to_string());
    let render = !matches!(
        args.render
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("off" | "never" | "false" | "0")
    );

    // YouTube video URLs: fetch clean subtitles via Agent Reach when configured.
    if !args.raw
        && crate::youtube::is_youtube_video_url(&args.url)
        && crate::youtube::configured_agent_reach_url().is_some()
    {
        let page = crate::youtube::fetch_transcript(&args.url, args.lang.as_deref())
            .await
            .map_err(|e| eyre::eyre!("{e}"))?;
        return Ok(format_read_page(&page, max_chars));
    }

    // Local dev (`allow_private`) or explicit raw/markdown/text mode uses the direct
    // hop-by-hop SSRF-checked fetch path.
    if allow_private || args.raw || matches!(extract_mode.as_str(), "markdown" | "text") {
        return run_fetch_with_policy(args, allow_private, allow_private).await;
    }

    // Standard public-web fetch: polite `octos_research::reader::Reader` with
    // DNS pinning, per-host throttling, readability, and optional browser render.
    let reader = build_reader(render, false, false);
    let page = reader
        .read(&args.url)
        .await
        .map_err(|e| eyre::eyre!("{e}"))?;

    Ok(format_read_page(&page, max_chars))
}

fn format_read_page(page: &reader::ReadPage, max_chars: usize) -> String {
    let mut header = format!("URL: {}\n", page.final_url);
    if let Some(title) = page.meta.title.as_deref().filter(|s| !s.is_empty()) {
        header.push_str(&format!("Title: {title}\n"));
    }
    if let Some(source) = page.meta.site_name.as_deref().filter(|s| !s.is_empty()) {
        header.push_str(&format!("Source: {source}\n"));
    }
    if let Some(published) = page.meta.published.as_deref().filter(|s| !s.is_empty()) {
        header.push_str(&format!("Published: {published}\n"));
    }
    if let Some(lang) = page.meta.lang.as_deref().filter(|s| !s.is_empty()) {
        header.push_str(&format!("Lang: {lang}\n"));
    }
    if page.rendered {
        header.push_str("Rendered: browser\n");
    }

    let trimmed = truncate_chars(&page.text, max_chars);
    format!("{header}\n{trimmed}")
}

async fn run_fetch_with_policy(
    args: FetchArgs,
    allow_initial_private: bool,
    allow_redirect_private: bool,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(25))
        .user_agent(octos_research::USER_AGENT)
        .build()?;

    let mut current = check_url(&args.url, allow_initial_private).await?;
    let mut hops = 0;

    let resp = loop {
        let resp = client.get(current.clone()).send().await?;
        if resp.status().is_redirection() {
            hops += 1;
            if hops > MAX_REDIRECTS {
                bail!("too many redirects (max {MAX_REDIRECTS})");
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| eyre::eyre!("redirect missing Location header"))?;
            let next = current.join(loc)?;
            current = check_url(next.as_str(), allow_redirect_private).await?;
            continue;
        }
        break resp;
    };

    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_pdf = reader::is_pdf_response(&content_type, current.as_str());
    let byte_cap = if is_pdf {
        MAX_PDF_BYTES
    } else {
        MAX_BODY_BYTES
    };
    let mut bytes = Vec::new();
    let mut stream = resp;
    while let Some(chunk) = stream.chunk().await? {
        let remaining = byte_cap.saturating_sub(bytes.len());
        if remaining == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }

    let mode = args
        .extract_mode
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let body = if !args.raw && (is_pdf || bytes.starts_with(b"%PDF-")) {
        reader::extract_pdf_bytes(bytes)
            .await
            .map_err(|e| eyre::eyre!("PDF extraction failed: {e}"))?
    } else {
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if !args.raw && (content_type.contains("html") || looks_like_html(&text)) {
            if mode == "text" {
                octos_research::providers::html_to_text(&text)
            } else {
                html_to_markdown(&text)
            }
        } else {
            text
        }
    };

    let max_chars = args.max_chars.clamp(256, 100_000);
    let trimmed = truncate_chars(&body, max_chars);
    Ok(format!("URL: {current}\nStatus: {status}\n\n{trimmed}"))
}

fn looks_like_html(s: &str) -> bool {
    let head = s.trim_start();
    head.starts_with("<!DOCTYPE")
        || head.starts_with("<!doctype")
        || head.starts_with("<html")
        || head.starts_with("<HTML")
}

pub fn html_to_markdown(html: &str) -> String {
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "noscript", "svg", "template"])
        .build();
    let md = converter
        .convert(html)
        .unwrap_or_else(|_| octos_research::providers::html_to_text(html));
    collapse_blank_lines(&md)
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank_run = 0usize;
    for line in s.lines() {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 2 {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out.trim().to_string()
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let end = s
        .char_indices()
        .nth(max_chars)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    format!(
        "{}\n\n[truncated; {} chars omitted]",
        &s[..end],
        count - max_chars
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_html_and_strips_scripts() {
        let html = "<html><head><script>alert(1)</script></head><body><h1>Title</h1><p>Hello <b>world</b>.</p></body></html>";
        let md = html_to_markdown(html);
        assert!(md.contains("Title"));
        assert!(md.contains("Hello"));
        assert!(!md.contains("alert(1)"));
    }

    #[test]
    fn agent_reach_read_url_and_payload_parsing() {
        assert_eq!(
            agent_reach_read_url("http://100.119.99.27:8024/").unwrap(),
            "http://100.119.99.27:8024/v1/read"
        );
        assert_eq!(
            agent_reach_read_url("http://100.119.99.27:8024/v1/search").unwrap(),
            "http://100.119.99.27:8024/v1/read"
        );
        assert!(agent_reach_read_url("ftp://100.119.99.27:8024").is_err());

        let long_body = "Offshore trust tax filings and Beijing tax notice details. ".repeat(8);
        let payload = json!({
            "ok": true,
            "items": [{
                "title": "Tax Notice <2026>",
                "url": "https://example.com/article",
                "author": "Reporter",
                "published_at": "2026-12-23T08:00:00Z",
                "text": long_body
            }]
        })
        .to_string();
        let rendered = parse_agent_reach_read(&payload, "https://example.com/orig").unwrap();
        assert_eq!(rendered.final_url, "https://example.com/article");
        assert!(rendered.html.contains("Tax Notice &lt;2026&gt;"));
        assert!(rendered.html.contains("article:published_time"));
        assert!(rendered.html.contains("Offshore trust tax filings"));

        let short_payload = json!({
            "ok": true,
            "items": [{"title": "Short", "url": "https://example.com", "text": "too short"}]
        })
        .to_string();
        assert!(parse_agent_reach_read(&short_payload, "https://example.com").is_err());

        let err_payload = json!({"ok": false, "error": {"message": "blocked"}}).to_string();
        assert!(parse_agent_reach_read(&err_payload, "https://example.com").is_err());
    }

    #[tokio::test]
    async fn blocks_302_redirect_to_loopback_hop_by_hop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use axum::Router;
        use axum::response::Redirect;
        use axum::routing::get;

        let secret_hit = Arc::new(AtomicBool::new(false));
        let secret_flag = secret_hit.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let target = format!("http://{addr}/secret");

        let app = Router::new()
            .route(
                "/start",
                get(move || {
                    let loc = target.clone();
                    async move { Redirect::temporary(&loc) }
                }),
            )
            .route(
                "/secret",
                get(move || {
                    let flag = secret_flag.clone();
                    async move {
                        flag.store(true, Ordering::SeqCst);
                        "TOP_SECRET"
                    }
                }),
            );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Allow only the initial local mock endpoint; redirect hops enforce strict SSRF (allow_private=false).
        let err = run_fetch_with_policy(
            FetchArgs {
                url: format!("http://{addr}/start"),
                max_chars: 1024,
                raw: true,
                extract_mode: None,
                render: None,
                lang: None,
            },
            true,
            false,
        )
        .await
        .expect_err("302 redirect to loopback must be blocked");
        srv.abort();

        assert!(
            err.to_string().contains("blocked"),
            "unexpected error: {err}"
        );
        assert!(
            !secret_hit.load(Ordering::SeqCst),
            "redirect target /secret should never be reached"
        );
    }
}
