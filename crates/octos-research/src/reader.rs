//! The polite page reader shared by the research tools (deep-search skill
//! and the built-in `search`): one implementation of the reading discipline.
//!
//! For each URL: SSRF check, robots.txt only when the operator enabled it
//! ([`ReaderConfig::respect_robots`], default off), per-host spacing (plus
//! `Crawl-delay` when robots is on), SSRF-safe GET with DNS pinning on every
//! hop, one backoff-and-retry on 429/503 honouring `Retry-After`,
//! content-type and size caps, readability extraction. When plain HTTP yields
//! no main text, an optional browser [`Renderer`] renders the page; the
//! rendered result is only accepted after the browser's final URL and every
//! navigation it reports pass the same SSRF check (and robots.txt when the
//! site changed). Anything that fails is discarded, never extracted.
//!
//! Every failure is a [`ReadError`] with a specific reason (see
//! [`crate::access`]): `blocked`, `robots`, `http_<status>`,
//! `bot_challenge`, `consent_page`, `stub_page`, `paywall`, `login_wall`,
//! `redirect_unresolved`, `render_failed`, `render_timeout`,
//! `no_main_text`, … and the final URL when it is known. A page blocked over
//! plain HTTP (a bot challenge, 401 or 403) gets one read in the browser,
//! which is often let through ([`ReaderConfig::render_blocked`]). Walls are
//! otherwise reported, never worked around: nothing is solved or clicked in a
//! rendered page, and a challenge in the browser is final.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::access::{self, ReadError, ReadFailure};
use crate::extract::{self, Extracted, PageMeta};
use crate::{HostThrottle, RobotsCache, net, urls};

/// What a browser renderer returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rendered {
    /// URL of the document whose HTML is returned (after JS redirects).
    pub final_url: String,
    pub html: String,
    /// Every document URL the browser navigated through, when it can report
    /// them (redirect chain, JS/meta redirects). All are SSRF-checked.
    pub navigations: Vec<String>,
    /// HTTP status of the final document, when the renderer reports it.
    /// A status of 400 or more fails the read as `http_<status>`.
    pub status: Option<u16>,
}

pub type RenderFuture = Pin<Box<dyn Future<Output = Result<Rendered, String>> + Send>>;
/// Browser renderer: URL in, rendered document out. Implementations should
/// also block private destinations inside the browser (request
/// interception); the reader re-validates regardless.
///
/// Prefer returning `Ok` with the page the browser ended on, even when it is
/// a bot challenge, consent wall or error page: the reader then classifies
/// it and reports the final URL. An `Err` message is classified by
/// [`ReadError::from_render_error`]; start it with a reason code
/// (`bot_challenge: …`) to be exact.
pub type Renderer = Arc<dyn Fn(String) -> RenderFuture + Send + Sync>;

/// Reader settings.
#[derive(Clone)]
pub struct ReaderConfig {
    pub host_interval: Duration,
    pub timeout: Duration,
    pub max_page_bytes: usize,
    /// Size cap for `application/pdf` documents (annual reports, filings, papers).
    pub max_pdf_bytes: usize,
    /// Fetch and obey robots.txt (and `Crawl-delay`). Default off: an
    /// operator setting ([`crate::RESPECT_ROBOTS_ENV`]). When off robots.txt
    /// is never requested.
    pub respect_robots: bool,
    /// Keep the page HTML in [`ReadPage::html`] (for link extraction).
    pub keep_html: bool,
    /// Plain-text fallback when readability finds no article (e.g. a
    /// boilerplate-stripping HTML→text converter).
    pub fallback_text: Option<fn(&str) -> String>,
    pub renderer: Option<Renderer>,
    /// Longest a render may take before the read fails as
    /// `render_timeout`.
    pub render_timeout: Duration,
    /// A page blocked over plain HTTP (a bot challenge, 401 or 403) gets one
    /// read in the [`Self::renderer`]: a real browser is often let through
    /// where a plain client is not. Nothing is solved or worked around: a
    /// challenge in the browser is final, and a failed browser read keeps
    /// the original block as the reason. Default from
    /// [`crate::READ_BLOCKED_IN_BROWSER_ENV`] (on unless turned off).
    pub render_blocked: bool,
}

impl Default for ReaderConfig {
    fn default() -> Self {
        Self {
            host_interval: Duration::from_secs(1),
            timeout: Duration::from_secs(15),
            max_page_bytes: 3 * 1024 * 1024,
            max_pdf_bytes: 35 * 1024 * 1024,
            respect_robots: false,
            keep_html: false,
            fallback_text: None,
            renderer: None,
            render_timeout: Duration::from_secs(60),
            render_blocked: crate::read_blocked_in_browser(|k| std::env::var(k).ok()),
        }
    }
}

/// A page read for citation.
#[derive(Debug, Clone, Default)]
pub struct ReadPage {
    pub final_url: String,
    pub text: String,
    pub meta: PageMeta,
    /// Page HTML when [`ReaderConfig::keep_html`] is set.
    pub html: String,
    pub rendered: bool,
    pub fetched_at: String,
}

impl ReadPage {
    /// Canonical URL: the page's own canonical link (same site), else the
    /// final URL, without tracking parameters.
    pub fn canonical_url(&self) -> String {
        urls::canonicalize(self.meta.canonical.as_deref().unwrap_or(&self.final_url))
    }
}

/// Polite reader. Cheap to share by reference across concurrent reads.
pub struct Reader {
    robots: RobotsCache,
    throttle: HostThrottle,
    cfg: ReaderConfig,
}

impl Reader {
    pub fn new(cfg: ReaderConfig) -> Self {
        Self {
            robots: RobotsCache::new(),
            throttle: HostThrottle::new(cfg.host_interval),
            cfg,
        }
    }

    /// robots.txt decision for `url`: `Ok(crawl_delay)` or `Err(reason)`
    /// (`robots`, `robots_unreachable`, `invalid_url`). Always `Ok(None)`
    /// without any request when robots is off.
    pub async fn robots_allows(&self, url: &str) -> Result<Option<Duration>, String> {
        if !self.cfg.respect_robots {
            return Ok(None);
        }
        let timeout = self.cfg.timeout;
        let d = self
            .robots
            .check(url, crate::AGENT_TOKEN, |robots_url| async move {
                match net::safe_get(&robots_url, timeout).await {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        let body = net::read_capped(resp, 512 * 1024).await.unwrap_or_default();
                        (Some(status), body)
                    }
                    Err(_) => (None, String::new()),
                }
            })
            .await;
        if d.allowed {
            Ok(d.crawl_delay)
        } else {
            Err(d.reason.to_string())
        }
    }

    /// Read one page. A failure is meant to be recorded as skipped, with
    /// its reason and final URL.
    pub async fn read(&self, url: &str) -> Result<ReadPage, ReadError> {
        net::check_url(url)
            .await
            .map_err(|e| ReadError::new(ReadFailure::Blocked, format!("ssrf: {e}")))?;
        let crawl_delay = self.robots_allows(url).await.map_err(robots_error)?;
        let host = urls::domain_of(url).unwrap_or_default();
        self.throttle.wait(&host, crawl_delay).await;

        let fetch_error = |e: String| ReadError::new(ReadFailure::FetchError, e);
        let mut resp = net::safe_get(url, self.cfg.timeout)
            .await
            .map_err(fetch_error)?;
        // Busy/rate-limited: back off (Retry-After, capped) and retry once;
        // the host's next slot is pushed out for concurrent readers too.
        if matches!(resp.status().as_u16(), 429 | 503) {
            let wait = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| net::parse_retry_after(v, chrono::Utc::now(), net::MAX_RETRY_AFTER))
                .unwrap_or(self.cfg.host_interval * 5)
                .min(net::MAX_RETRY_AFTER);
            self.throttle.defer(&host, wait);
            self.throttle.wait(&host, None).await;
            resp = net::safe_get(url, self.cfg.timeout)
                .await
                .map_err(fetch_error)?;
        }
        let status = resp.status();
        let final_url = resp.url().to_string();
        if !status.is_success() {
            // A challenge usually answers 403/503: say so rather than the
            // bare status.
            let body = net::read_capped(resp, 256 * 1024).await.unwrap_or_default();
            let err = if access::is_bot_challenge(&body) {
                ReadError::new(
                    ReadFailure::BotChallenge,
                    format!(
                        "HTTP {} with a bot challenge (not bypassed)",
                        status.as_u16()
                    ),
                )
                .at(final_url.clone())
            } else {
                ReadError::new(ReadFailure::Http(status.as_u16()), "").at(final_url.clone())
            };
            return self.read_blocked_in_browser(url, &final_url, err).await;
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if is_pdf_response(&ctype, &final_url) {
            let bytes = net::read_capped_bytes(resp, self.cfg.max_pdf_bytes)
                .await
                .map_err(|e| fetch_error(e).at(final_url.clone()))?;
            if !bytes.starts_with(b"%PDF-") {
                return Err(
                    ReadError::new(ReadFailure::UnsupportedContentType, ctype).at(final_url)
                );
            }
            let text = extract_pdf_bytes(bytes).await.map_err(|e| {
                ReadError::new(
                    ReadFailure::FetchError,
                    format!("pdf extraction failed: {e}"),
                )
                .at(final_url.clone())
            })?;
            if text.is_empty() {
                return Err(ReadError::new(
                    ReadFailure::NoMainText,
                    "PDF contained no extractable text",
                )
                .at(final_url));
            }
            let fetched_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let meta = PageMeta {
                title: pdf_title_from_url(&final_url),
                site_name: urls::domain_of(&final_url),
                ..Default::default()
            };
            return Ok(ReadPage {
                final_url,
                text,
                meta,
                fetched_at,
                ..Default::default()
            });
        }
        if !ctype.is_empty()
            && !ctype.contains("html")
            && !ctype.contains("xml")
            && !ctype.starts_with("text/")
        {
            return Err(ReadError::new(ReadFailure::UnsupportedContentType, ctype).at(final_url));
        }
        let body = net::read_capped(resp, self.cfg.max_page_bytes)
            .await
            .map_err(|e| fetch_error(e).at(final_url.clone()))?;
        let fetched_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        if ctype.starts_with("text/plain") {
            return Ok(ReadPage {
                final_url,
                text: body.trim().to_string(),
                fetched_at,
                ..Default::default()
            });
        }

        let ex = self.extract_with_fallback(&body, &final_url);
        let wall = access::diagnose(url, &final_url, &body, main_text(&ex));
        let mut page = ReadPage {
            final_url,
            html: body,
            fetched_at,
            ..Default::default()
        };
        // Plain HTTP found the article: done.
        let (ex, rendered) = match wall {
            None if !ex.is_empty_text() => (ex, None),
            // Blocked (a challenge, 401/403): one read in the browser, which
            // is often let through; any other stated error is final.
            Some(e) if matches!(e.reason, ReadFailure::BotChallenge | ReadFailure::Http(_)) => {
                let page_url = page.final_url.clone();
                return self.read_blocked_in_browser(url, &page_url, e).await;
            }
            // Script-built pages, Google News links, and walls a browser
            // may not show: render when a renderer is configured.
            wall => {
                let Some(render) = self.cfg.renderer.as_ref() else {
                    return Err(match wall {
                        Some(e) if e.reason == ReadFailure::RedirectUnresolved => ReadError {
                            detail: "Google News links reach the publisher only through a \
                                     script, and no browser renderer is configured"
                                .into(),
                            ..e
                        },
                        Some(e) => e,
                        None => ReadError::new(ReadFailure::NoMainText, "").at(&page.final_url),
                    });
                };
                let (rex, r) = self.render_and_accept(render, url, &page.final_url).await?;
                (rex, Some(r))
            }
        };
        if let Some(r) = rendered {
            page.final_url = r.final_url;
            page.html = r.html;
            page.rendered = true;
        }
        page.text = ex.text;
        page.meta = ex.meta;
        if !self.cfg.keep_html {
            page.html.clear();
        }
        Ok(page)
    }

    /// A page plain HTTP could not read because it was blocked: read it once
    /// in the renderer when [`ReaderConfig::render_blocked`] allows and one is
    /// configured; otherwise, and for any other failure, `blocked` stands.
    async fn read_blocked_in_browser(
        &self,
        url: &str,
        page_url: &str,
        blocked: ReadError,
    ) -> Result<ReadPage, ReadError> {
        let retry = matches!(
            blocked.reason,
            ReadFailure::BotChallenge | ReadFailure::Http(401) | ReadFailure::Http(403)
        );
        let render = match self.cfg.renderer.as_ref() {
            Some(r) if retry && self.cfg.render_blocked => r,
            _ => return Err(blocked),
        };
        // A browser that could not read it either: the block stands, with
        // what the browser said.
        let (ex, r) = self
            .render_and_accept(render, url, page_url)
            .await
            .map_err(|e| ReadError {
                detail: format!(
                    "{} (read in the browser too: {}: {})",
                    blocked.detail,
                    e.reason.code(),
                    e.detail
                ),
                ..blocked
            })?;
        let fetched_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        Ok(ReadPage {
            final_url: r.final_url,
            text: ex.text,
            meta: ex.meta,
            html: if self.cfg.keep_html {
                r.html
            } else {
                String::new()
            },
            rendered: true,
            fetched_at,
        })
    }

    /// Render `page_url` (bounded by [`ReaderConfig::render_timeout`]) and
    /// accept the result ([`Self::accept_rendered`]). `url` is the link the
    /// reader was given.
    async fn render_and_accept(
        &self,
        render: &Renderer,
        url: &str,
        page_url: &str,
    ) -> Result<(Extracted, Rendered), ReadError> {
        let rendered =
            match tokio::time::timeout(self.cfg.render_timeout, render(page_url.to_string())).await
            {
                Err(_) => {
                    return Err(ReadError::new(
                        ReadFailure::RenderTimeout,
                        format!("no page after {}s", self.cfg.render_timeout.as_secs()),
                    )
                    .at(page_url));
                }
                Ok(Err(message)) => return Err(ReadError::from_render_error(&message).at(page_url)),
                Ok(Ok(r)) => r,
            };
        self.accept_rendered(url, rendered).await
    }

    fn extract_with_fallback(&self, html: &str, url: &str) -> Extracted {
        let mut ex = extract::extract(html, url);
        if ex.is_empty_text() {
            if let Some(f) = self.cfg.fallback_text {
                let plain = f(html);
                if plain.chars().filter(|c| !c.is_whitespace()).count()
                    >= extract::MIN_MAIN_TEXT_CHARS
                {
                    ex.text = plain;
                }
            }
        }
        ex
    }

    /// Accept a browser rendering of `page_url` only if the browser's final
    /// URL and every reported navigation pass the SSRF check (private,
    /// loopback, link-local/metadata, fail-closed DNS) and, when the site
    /// changed, robots.txt. Rejected renders are discarded before any
    /// extraction. Then the page must not be an error page or a wall
    /// ([`access::diagnose`]) and must have main text. Failures: `blocked`,
    /// robots reasons, `http_<status>`, `bot_challenge`, `consent_page`, `stub_page`,
    /// `paywall`, `login_wall`, `redirect_unresolved`, `no_main_text`, each
    /// with the final URL.
    pub async fn accept_rendered(
        &self,
        page_url: &str,
        rendered: Rendered,
    ) -> Result<(Extracted, Rendered), ReadError> {
        let final_url = if rendered.final_url.is_empty() {
            page_url.to_string()
        } else {
            rendered.final_url.clone()
        };
        for u in rendered
            .navigations
            .iter()
            .chain(std::iter::once(&final_url))
        {
            if u.starts_with("about:") {
                continue;
            }
            net::check_url(u).await.map_err(|e| {
                ReadError::new(
                    ReadFailure::Blocked,
                    format!("ssrf: rendered page went to {u}: {e}"),
                )
            })?;
        }
        if self.cfg.respect_robots && urls::domain_of(&final_url) != urls::domain_of(page_url) {
            self.robots_allows(&final_url)
                .await
                .map_err(|r| robots_error(r).at(&final_url))?;
        }
        if let Some(status) = rendered.status.filter(|s| *s >= 400) {
            if access::is_bot_challenge(&rendered.html) {
                return Err(ReadError::new(
                    ReadFailure::BotChallenge,
                    format!("HTTP {status} with a bot challenge (not bypassed)"),
                )
                .at(&final_url));
            }
            return Err(ReadError::new(ReadFailure::Http(status), "").at(&final_url));
        }
        let ex = self.extract_with_fallback(&rendered.html, &final_url);
        if let Some(e) = access::diagnose(page_url, &final_url, &rendered.html, main_text(&ex)) {
            return Err(e);
        }
        if ex.is_empty_text() {
            return Err(ReadError::new(ReadFailure::NoMainText, "rendered").at(&final_url));
        }
        Ok((
            ex,
            Rendered {
                final_url,
                ..rendered
            },
        ))
    }
}

/// The extracted text, or `None` when extraction found no article.
fn main_text(ex: &Extracted) -> Option<&str> {
    (!ex.is_empty_text()).then_some(ex.text.as_str())
}

/// A robots.txt refusal as a read failure.
fn robots_error(reason: String) -> ReadError {
    match reason.as_str() {
        "robots" => ReadError::new(ReadFailure::Robots, ""),
        "robots_unreachable" => ReadError::new(ReadFailure::RobotsUnreachable, ""),
        other => ReadError::new(ReadFailure::Blocked, other.to_string()),
    }
}

/// Whether an HTTP response should be treated as a PDF document.
pub fn is_pdf_response(ctype: &str, url: &str) -> bool {
    if ctype.contains("application/pdf") {
        return true;
    }
    if ctype.is_empty() || ctype.contains("octet-stream") {
        let path = url::Url::parse(url)
            .map(|u| u.path().to_ascii_lowercase())
            .unwrap_or_else(|_| url.to_ascii_lowercase());
        return path.ends_with(".pdf");
    }
    false
}

/// Extract normalized plain text from raw PDF bytes on a blocking thread.
pub async fn extract_pdf_bytes(bytes: Vec<u8>) -> Result<String, String> {
    if !bytes.starts_with(b"%PDF-") {
        return Err("input does not start with %PDF- header".to_string());
    }
    #[cfg(feature = "pdf")]
    {
        let raw = tokio::task::spawn_blocking(move || {
            use pdf_extract::{Document, Object, PlainTextOutput, output_doc};

            let mut doc = Document::load_mem(&bytes).map_err(|e| e.to_string())?;
            if doc.is_encrypted() {
                doc.decrypt("").map_err(|e| e.to_string())?;
            }
            // pdf-extract 0.12 interprets every Do target as PDF operators.
            // Keep Form XObjects (which can hold text), but never parse image bytes as paths.
            for object in doc.objects.values_mut() {
                let Object::Stream(stream) = object else {
                    continue;
                };
                if matches!(stream.dict.get(b"Subtype"), Ok(Object::Name(name)) if name == b"Image")
                {
                    stream.set_plain_content(Vec::new());
                }
            }
            let mut text = String::new();
            output_doc(&doc, &mut PlainTextOutput::new(&mut text)).map_err(|e| e.to_string())?;
            Ok::<_, String>(text)
        })
        .await
        .map_err(|e| format!("pdf worker failed: {e}"))??;
        Ok(normalize_pdf_text(&raw))
    }
    #[cfg(not(feature = "pdf"))]
    {
        let _ = bytes;
        Err("octos-research built without the `pdf` feature".to_string())
    }
}

#[cfg(feature = "pdf")]
fn normalize_pdf_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut blank_run = 0usize;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 2 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            // An unmapped glyph can be a NUL. Keep adjacent fields separate
            // without losing the tabs and spaces that align financial tables.
            out.extend(trimmed.chars().map(|c| {
                if c.is_ascii_control() && c != '\t' {
                    ' '
                } else {
                    c
                }
            }));
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn pdf_title_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let leaf = parsed.path_segments()?.next_back()?.trim();
    if leaf.is_empty() {
        return None;
    }
    let clean = leaf
        .strip_suffix(".pdf")
        .or_else(|| leaf.strip_suffix(".PDF"))
        .unwrap_or(leaf)
        .replace(['-', '_'], " ");
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    (!clean.is_empty()).then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pdf_responses_by_content_type_or_extension() {
        assert!(is_pdf_response(
            "application/pdf; charset=binary",
            "https://example.com/doc"
        ));
        assert!(is_pdf_response(
            "application/octet-stream",
            "https://example.com/report.PDF?dl=1"
        ));
        assert!(!is_pdf_response(
            "text/html; charset=utf-8",
            "https://example.com/report.pdf"
        ));
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn pdf_text_preserves_columns_around_unmapped_glyphs() {
        let text = normalize_pdf_text("MULTI\0TARGET\n  Q3\t7,560  431\0(53)\r\n");
        assert_eq!(text, "MULTI TARGET\nQ3\t7,560  431 (53)");
    }

    #[cfg(feature = "pdf")]
    #[tokio::test]
    async fn extracts_text_from_valid_pdf_and_rejects_non_pdf() {
        assert!(
            extract_pdf_bytes(b"<html>not pdf</html>".to_vec())
                .await
                .is_err()
        );

        // These grayscale pixel values happen to spell PDF text operators.
        let pixels = "BT /F1 12 Tf (image data) Tj ET";
        let image = format!(
            "6 0 obj\n<< /Type /XObject /Subtype /Image /Width {0} /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {0} >>\nstream\n{pixels}\nendstream\nendobj\n",
            pixels.len()
        );
        let stream =
            b"/Im1 Do\nBT\n/F1 12 Tf\n72 720 Td\n(ASML Neways 2025 Revenue EUR 490M) Tj\nET\n";
        let obj4 = format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
            stream.len(),
            std::str::from_utf8(stream).unwrap()
        );
        let mut pdf = Vec::new();
        let mut offsets = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let objs: Vec<&[u8]> = vec![
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /XObject << /Im1 6 0 R >> >> >>\nendobj\n",
            obj4.as_bytes(),
            b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>\nendobj\n",
            image.as_bytes(),
        ];
        for obj in &objs {
            offsets.push(pdf.len());
            pdf.extend_from_slice(obj);
        }
        let xref_pos = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );

        let text = extract_pdf_bytes(pdf)
            .await
            .expect("valid PDF should extract");
        assert!(!text.contains("image data"));
        assert!(
            text.contains("ASML Neways 2025 Revenue EUR 490M"),
            "unexpected extracted text: {text:?}"
        );
    }
}
