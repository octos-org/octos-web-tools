use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use chromiumoxide::browser::Browser;
use eyre::Result;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::browser;
use crate::fetch::truncate_chars;
use crate::ssrf::check_url;
use crate::workspace;

const PAGE_SETTLE_MS: u64 = 1500;
const PAGE_SETTLE_RETRY_MS: u64 = 2000;
const MAX_EMPTY_RETRIES: usize = 2;
const MIN_USEFUL_TEXT_LEN: usize = 120;
const INTERSTITIAL_WAITS: usize = 5;
const MAX_PAGE_HTML_BYTES: usize = 2 * 1024 * 1024;
const PREVIEW_CHARS: usize = 1200;

#[derive(Debug, Deserialize)]
pub struct DeepCrawlArgs {
    pub url: String,
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    #[serde(default = "default_max_pages")]
    pub max_pages: usize,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub include_html: bool,
    #[serde(default)]
    pub output_dir: Option<String>,
}

fn default_max_depth() -> u32 {
    3
}

fn default_max_pages() -> usize {
    50
}

#[derive(Debug, Serialize)]
struct CrawledPage {
    url: String,
    final_url: String,
    depth: u32,
    file: Option<String>,
    text_preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    html: Option<String>,
}

/// Recursively crawl a same-origin website using headless Chrome over CDP (`chromiumoxide`),
/// enforcing in-browser CDP `Fetch` SSRF blocking, optional `robots.txt`, interstitial waits,
/// and account-link skipping.
pub async fn run_deep_crawl(
    workspace_root: &Path,
    args: DeepCrawlArgs,
    allow_private: bool,
) -> Result<String> {
    let seed = check_url(&args.url, allow_private).await?;
    let max_depth = args.max_depth.min(10);
    let max_pages = args.max_pages.clamp(1, 200);
    let seed_origin = seed.origin().ascii_serialization();

    let rel_dir = args
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("crawl-{}", workspace::host_slug(seed.as_str())));
    let out_dir = workspace::resolve_dir_inside(workspace_root, &rel_dir)?;

    let exe = browser::detect_browser_executable().ok_or_else(|| {
        eyre::eyre!("no Chrome/Chromium binary found; install chromium or set CHROME_PATH")
    })?;
    let _permit = browser::browser_semaphore()
        .acquire()
        .await
        .map_err(|e| eyre::eyre!("browser semaphore closed: {e}"))?;
    let (config, _temp_dir) = browser::headless_browser_config(&exe, "octos-deep-crawl-")?;

    let (mut br, mut handler) = Browser::launch(config)
        .await
        .map_err(|e| eyre::eyre!("failed to launch Chrome: {e}"))?;
    let handler_task = tokio::spawn(async move {
        while let Some(ev) = handler.next().await {
            if ev.is_err() {
                break;
            }
        }
    });

    let respect_robots = octos_research::respect_robots(|k| std::env::var(k).ok());
    let robots_cache = octos_research::RobotsCache::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, u32)> = VecDeque::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mut pages: Vec<CrawledPage> = Vec::new();

    if let Some(norm) = normalize_url(seed.as_str()) {
        visited.insert(norm.clone());
        queue.push_back((norm, 0));
    }

    let crawl_outcome: Result<()> = async {
        let page = br
            .new_page("about:blank")
            .await
            .map_err(|e| eyre::eyre!("failed to open tab: {e}"))?;
        browser::set_identifiable_user_agent(&page).await;
        let interception = browser::attach_page_interception(&page, allow_private).await?;

        while let Some((url, depth)) = queue.pop_front() {
            if pages.len() >= max_pages {
                break;
            }

            if respect_robots {
                let d = check_robots(&robots_cache, &url).await;
                if !d.allowed {
                    skipped.push((url, "robots".to_string()));
                    continue;
                }
                if let Some(delay) = d.crawl_delay {
                    tokio::time::sleep(delay.min(Duration::from_secs(10))).await;
                }
            }

            if !allow_private && let Err(err) = check_url(&url, false).await {
                skipped.push((url, format!("ssrf_blocked: {err}")));
                continue;
            }

            interception.clear_page_log();
            let crawled = crawl_one(
                &page,
                &interception,
                &url,
                depth,
                allow_private,
                args.include_html,
            )
            .await;

            match crawled {
                Ok((final_url, text, links, html)) => {
                    let idx = pages.len();
                    let filename = format!("{}.md", page_slug(&final_url, idx));
                    let rel_file = format!("{rel_dir}/{filename}");
                    let doc = format!(
                        "---\nurl: {url}\nfinal_url: {final_url}\ndepth: {depth}\n---\n\n{text}\n"
                    );
                    workspace::write_atomic(workspace_root, &rel_file, doc.as_bytes())?;

                    if depth < max_depth {
                        for link in links {
                            let Ok(parsed) = Url::parse(&link) else {
                                continue;
                            };
                            if !matches!(parsed.scheme(), "http" | "https") {
                                continue;
                            }
                            if parsed.origin().ascii_serialization() != seed_origin {
                                continue;
                            }
                            if let Some(prefix) = args.path_prefix.as_deref()
                                && !parsed.path().starts_with(prefix)
                            {
                                continue;
                            }
                            let explicit_prefix = args
                                .path_prefix
                                .as_deref()
                                .is_some_and(|p| !p.trim().is_empty());
                            if !explicit_prefix && octos_research::urls::is_account_link(&link) {
                                skipped.push((link, "account_link".to_string()));
                                continue;
                            }
                            if let Some(norm) = normalize_url(&link)
                                && visited.insert(norm.clone())
                            {
                                queue.push_back((norm, depth + 1));
                            }
                        }
                    }

                    pages.push(CrawledPage {
                        url,
                        final_url,
                        depth,
                        file: Some(rel_file),
                        text_preview: truncate_chars(&text, PREVIEW_CHARS),
                        error: None,
                        html,
                    });
                }
                Err(err) => {
                    pages.push(CrawledPage {
                        url,
                        final_url: String::new(),
                        depth,
                        file: None,
                        text_preview: String::new(),
                        error: Some(err),
                        html: None,
                    });
                }
            }
        }

        interception.abort();
        Ok(())
    }
    .await;

    let _ = br.close().await;
    handler_task.abort();
    crawl_outcome?;

    let ok_count = pages.iter().filter(|p| p.error.is_none()).count();
    let mut out = format!(
        "# Deep Crawl: {}\n\nCrawled {ok_count}/{} page(s) (max_depth={max_depth}, max_pages={max_pages}).\nSaved to: `{}` ({})\n\n## Sitemap\n",
        args.url,
        pages.len(),
        rel_dir,
        out_dir.display()
    );
    for (i, p) in pages.iter().enumerate() {
        match (&p.file, &p.error) {
            (Some(file), None) => out.push_str(&format!(
                "{}. [depth={}] {} -> `{file}` (OK)\n",
                i + 1,
                p.depth,
                p.final_url
            )),
            (_, Some(err)) => out.push_str(&format!(
                "{}. [depth={}] {} (ERROR: {err})\n",
                i + 1,
                p.depth,
                p.url
            )),
            _ => {}
        }
    }

    if !skipped.is_empty() {
        out.push_str(&format!("\n## Skipped ({})\n", skipped.len()));
        for (u, reason) in skipped.iter().take(20) {
            out.push_str(&format!("- {u} ({reason})\n"));
        }
        if skipped.len() > 20 {
            out.push_str(&format!("- ... (+{} more)\n", skipped.len() - 20));
        }
    }

    out.push_str("\n## Content Previews\n\n");
    for (i, p) in pages
        .iter()
        .filter(|p| p.error.is_none())
        .take(8)
        .enumerate()
    {
        out.push_str(&format!(
            "### {}. {} (`{}`)\n{}\n\n",
            i + 1,
            p.final_url,
            p.file.as_deref().unwrap_or(""),
            p.text_preview
        ));
    }

    if args.include_html {
        let manifest_path = format!("{rel_dir}/_crawl_pages.json");
        let json_bytes = serde_json::to_vec_pretty(&pages)?;
        workspace::write_atomic(workspace_root, &manifest_path, &json_bytes)?;
        out.push_str(&format!("Full page JSON (with HTML): `{manifest_path}`\n"));
    }

    Ok(out)
}

async fn crawl_one(
    page: &chromiumoxide::Page,
    interception: &browser::PageInterception,
    url: &str,
    _depth: u32,
    allow_private: bool,
    include_html: bool,
) -> std::result::Result<(String, String, Vec<String>, Option<String>), String> {
    page.goto(url)
        .await
        .map_err(|e| format!("navigation failed: {e}"))?;
    let _ = page.wait_for_navigation().await;
    tokio::time::sleep(Duration::from_millis(PAGE_SETTLE_MS)).await;

    let mut text = extract_body_text(page).await?;
    for _ in 0..INTERSTITIAL_WAITS {
        if !octos_research::access::interstitial_text(&text) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        if let Ok(t) = extract_body_text(page).await {
            text = t;
        }
    }
    if is_bot_blocked(&text) {
        return Err("blocked by a bot challenge (not bypassed)".to_string());
    }
    for _ in 0..MAX_EMPTY_RETRIES {
        if text.trim().len() >= MIN_USEFUL_TEXT_LEN {
            break;
        }
        tokio::time::sleep(Duration::from_millis(PAGE_SETTLE_RETRY_MS)).await;
        if let Ok(t) = extract_body_text(page).await {
            text = t;
        }
    }

    let links = extract_links(page).await.unwrap_or_default();
    let final_url = page
        .url()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| url.to_string());

    let blocked_docs = interception.take_blocked_documents();
    let navs = interception.take_navigations();
    if let Some(b) = blocked_docs.first() {
        return Err(format!("ssrf_blocked: page tried to navigate to {b}"));
    }
    if final_url.starts_with("chrome-error:") {
        return Err("browser error page (navigation failed or was refused)".to_string());
    }
    if !allow_private {
        for u in navs
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(final_url.as_str()))
        {
            if u.is_empty() || u.starts_with("about:") || u.starts_with("chrome-error:") {
                continue;
            }
            if let Err(err) = check_url(u, false).await {
                return Err(format!("ssrf_blocked: browser navigated to {u}: {err}"));
            }
        }
    }

    let html = if include_html {
        page.content().await.ok().map(|mut h| {
            if h.len() > MAX_PAGE_HTML_BYTES {
                let mut end = MAX_PAGE_HTML_BYTES;
                while end > 0 && !h.is_char_boundary(end) {
                    end -= 1;
                }
                h.truncate(end);
            }
            h
        })
    } else {
        None
    };

    Ok((final_url, text, links, html))
}

async fn extract_body_text(page: &chromiumoxide::Page) -> std::result::Result<String, String> {
    let val: serde_json::Value = page
        .evaluate("(() => (document.body && document.body.innerText ? document.body.innerText : '').trim())()")
        .await
        .map_err(|e| format!("failed to extract text: {e}"))?
        .into_value()
        .map_err(|e| format!("failed to decode text: {e}"))?;
    Ok(val.as_str().unwrap_or("").to_string())
}

async fn extract_links(page: &chromiumoxide::Page) -> std::result::Result<Vec<String>, String> {
    const LINKS_JS: &str = r#"(() => {
        const out = [];
        for (const a of document.querySelectorAll('a[href]')) {
            try {
                const u = new URL(a.getAttribute('href'), document.baseURI);
                if (u.protocol === 'http:' || u.protocol === 'https:') {
                    out.push(u.href);
                }
            } catch (_) {}
        }
        return out;
    })()"#;
    let val: serde_json::Value = page
        .evaluate(LINKS_JS)
        .await
        .map_err(|e| format!("failed to extract links: {e}"))?
        .into_value()
        .map_err(|e| format!("failed to decode links: {e}"))?;
    Ok(val
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect())
}

fn is_bot_blocked(text: &str) -> bool {
    let lower = text.to_lowercase();
    octos_research::access::challenge_text(text)
        || lower.contains("performing security verification")
        || lower.contains("press & hold to confirm you are")
        || lower.contains("please verify you are a human")
        || lower.contains("checking your browser")
        || lower.contains("just a moment...")
        || lower.contains("attention required! | cloudflare")
        || lower.contains("enable javascript and cookies to continue")
}

async fn check_robots(
    cache: &octos_research::RobotsCache,
    url: &str,
) -> octos_research::robots::RobotsDecision {
    cache
        .check(url, octos_research::AGENT_TOKEN, |robots_url| async move {
            match octos_research::net::safe_get(&robots_url, Duration::from_secs(10)).await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let body = octos_research::net::read_capped(resp, 512 * 1024)
                        .await
                        .unwrap_or_default();
                    (Some(status), body)
                }
                Err(_) => (None, String::new()),
            }
        })
        .await
}

pub fn normalize_url(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw).ok()?;
    parsed.set_fragment(None);
    let mut s = parsed.to_string();
    if s.ends_with('/') && s.len() > parsed.origin().ascii_serialization().len() + 1 {
        s.pop();
    }
    Some(s)
}

fn page_slug(raw_url: &str, index: usize) -> String {
    let path = Url::parse(raw_url)
        .ok()
        .map(|u| u.path().trim_matches('/').to_string())
        .unwrap_or_default();
    let slug = if path.is_empty() {
        "index".to_string()
    } else {
        path.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let short: String = slug.chars().take(72).collect();
    format!("{index:03}_{short}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_urls_and_slugs() {
        assert_eq!(
            normalize_url("https://example.com/docs/intro/#top").as_deref(),
            Some("https://example.com/docs/intro")
        );
        assert_eq!(page_slug("https://example.com/", 0), "000_index");
        assert_eq!(page_slug("https://example.com/docs/a-b", 3), "003_docs_a-b");
    }

    #[tokio::test]
    async fn refuses_private_seed_url() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_deep_crawl(
            dir.path(),
            DeepCrawlArgs {
                url: "http://127.0.0.1:8080/".into(),
                max_depth: 1,
                max_pages: 5,
                path_prefix: None,
                include_html: false,
                output_dir: None,
            },
            false,
        )
        .await
        .expect_err("private seed URL must be blocked");
        assert!(err.to_string().contains("blocked"));
    }
}
