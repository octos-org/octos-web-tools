use std::time::Duration;

use eyre::{Result, bail};
use reqwest::redirect::Policy;
use serde::Deserialize;

use crate::ssrf::check_url;

const MAX_REDIRECTS: usize = 5;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_CHARS: usize = 20_000;
const USER_AGENT: &str = "octos-web-tools/0.1 (+https://github.com/octos-org/octos-web-tools)";

#[derive(Debug, Deserialize)]
pub struct FetchArgs {
    pub url: String,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default)]
    pub raw: bool,
}

fn default_max_chars() -> usize {
    DEFAULT_MAX_CHARS
}

pub async fn run_fetch(args: FetchArgs, allow_private: bool) -> Result<String> {
    run_fetch_with_policy(args, allow_private, allow_private).await
}

async fn run_fetch_with_policy(
    args: FetchArgs,
    allow_initial_private: bool,
    allow_redirect_private: bool,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(25))
        .user_agent(USER_AGENT)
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

    let mut bytes = Vec::new();
    let mut stream = resp;
    while let Some(chunk) = stream.chunk().await? {
        let remaining = MAX_BODY_BYTES.saturating_sub(bytes.len());
        if remaining == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }

    let text = String::from_utf8_lossy(&bytes).into_owned();
    let body = if !args.raw && (content_type.contains("html") || looks_like_html(&text)) {
        html_to_markdown(&text)
    } else {
        text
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
        .skip_tags(vec!["script", "style", "noscript", "svg"])
        .build();
    let md = converter.convert(html).unwrap_or_else(|_| html.to_string());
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
