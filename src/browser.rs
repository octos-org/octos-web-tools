use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use base64::Engine;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams, RequestPattern,
    RequestStage,
};
use chromiumoxide::cdp::browser_protocol::network::{
    ErrorReason, ResourceType, SetUserAgentOverrideParams,
};
use chromiumoxide::cdp::browser_protocol::page::{CaptureScreenshotFormat, EventFrameNavigated};
use chromiumoxide::page::{Page, ScreenshotParams};
use eyre::{Result, WrapErr, bail};
use futures::StreamExt;
use serde::Deserialize;
use tokio::sync::{Mutex, Semaphore};
use url::Url;

use crate::fetch::truncate_chars;
use crate::ssrf::check_url;

const DEFAULT_SESSION: &str = "default";
const DEFAULT_RENDER_BOUND_SECS: u64 = 18;

fn render_bound() -> Duration {
    let secs = std::env::var("DEEP_SEARCH_RENDER_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_RENDER_BOUND_SECS)
        .clamp(5, 60);
    Duration::from_secs(secs)
}

struct RenderRuntime {
    browser: Browser,
    _handler_task: tokio::task::JoinHandle<()>,
    _temp_dir: tempfile::TempDir,
}

fn render_runtime() -> &'static Mutex<Option<RenderRuntime>> {
    static RUNTIME: OnceLock<Mutex<Option<RenderRuntime>>> = OnceLock::new();
    RUNTIME.get_or_init(|| Mutex::new(None))
}

async fn launch_render_runtime() -> Result<RenderRuntime> {
    let executable = detect_browser_executable()
        .ok_or_else(|| eyre::eyre!("no Chrome/Chromium executable detected"))?;
    let (config, temp_dir) = headless_browser_config(&executable, "octos-research-render-")?;
    let (browser, mut handler) = Browser::launch(config)
        .await
        .map_err(|e| eyre::eyre!("failed to launch Chrome: {e}"))?;
    let handler_task = tokio::spawn(async move {
        while let Some(ev) = handler.next().await {
            if ev.is_err() {
                break;
            }
        }
    });
    Ok(RenderRuntime {
        browser,
        _handler_task: handler_task,
        _temp_dir: temp_dir,
    })
}

async fn open_render_tab() -> Result<Page> {
    let mut guard = render_runtime().lock().await;
    if let Some(rt) = guard.as_ref()
        && let Ok(page) = rt.browser.new_page("about:blank").await
    {
        return Ok(page);
    }
    // Launch on first use or recover if the pooled headless browser exited.
    *guard = None;
    let rt = launch_render_runtime().await?;
    let page = rt
        .browser
        .new_page("about:blank")
        .await
        .map_err(|e| eyre::eyre!("failed to open page: {e}"))?;
    *guard = Some(rt);
    Ok(page)
}

/// Env vars stripped when launching headless Chrome.
const BLOCKED_BROWSER_ENV_VARS: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
];

/// Bounded concurrency across simultaneous headless-Chrome renderers.
pub fn browser_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| {
        let max = std::env::var("DEEP_SEARCH_MAX_BROWSERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(3)
            .clamp(1, 10);
        Semaphore::new(max)
    })
}

/// Manages a lazily launched headless Chromium instance and named tab sessions.
pub struct BrowserManager {
    allow_private: bool,
    inner: Mutex<Option<BrowserRuntime>>,
}

struct BrowserRuntime {
    browser: Browser,
    _handler_task: tokio::task::JoinHandle<()>,
    _temp_dir: tempfile::TempDir,
    pages: HashMap<String, ManagedPage>,
}

struct ManagedPage {
    page: Page,
    _tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Deserialize)]
pub struct BrowserOpenArgs {
    pub url: String,
    #[serde(default = "default_session")]
    pub session_id: String,
    #[serde(default = "default_wait_ms")]
    pub wait_ms: u64,
}

#[derive(Debug, Deserialize)]
pub struct BrowserSnapshotArgs {
    #[serde(default = "default_session")]
    pub session_id: String,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default)]
    pub include_screenshot: bool,
}

#[derive(Debug, Deserialize)]
pub struct BrowserActArgs {
    #[serde(default = "default_session")]
    pub session_id: String,
    /// Action: click | type | press | scroll | eval | wait | back | close
    pub action: String,
    /// Element ref from browser_snapshot (e.g. "e3")
    #[serde(rename = "ref")]
    pub element_ref: Option<String>,
    /// CSS selector (alternative to `ref`)
    pub selector: Option<String>,
    /// Text to type or JS script to evaluate
    pub text: Option<String>,
    /// Keyboard key name (e.g. "Enter", "Escape", "Tab")
    pub key: Option<String>,
    /// Vertical scroll pixels (positive = down, negative = up)
    pub delta_y: Option<i64>,
    /// Milliseconds to wait
    pub wait_ms: Option<u64>,
}

fn default_session() -> String {
    DEFAULT_SESSION.to_string()
}

fn default_wait_ms() -> u64 {
    800
}

fn default_max_chars() -> usize {
    12_000
}

pub struct SnapshotOutput {
    pub text: String,
    pub screenshot_png_b64: Option<String>,
}

/// Active CDP Fetch SSRF interceptor + navigation recorder attached to one tab.
pub struct PageInterception {
    pub navigations: Arc<StdMutex<Vec<String>>>,
    pub blocked_documents: Arc<StdMutex<Vec<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl PageInterception {
    pub fn clear_page_log(&self) {
        self.navigations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.blocked_documents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    pub fn take_navigations(&self) -> Vec<String> {
        self.navigations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn take_blocked_documents(&self) -> Vec<String> {
        self.blocked_documents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn abort(self) {
        for t in self.tasks {
            t.abort();
        }
    }
}

/// Enable CDP `Fetch.requestPaused` SSRF blocking and main-frame navigation recording.
pub async fn attach_page_interception(
    page: &Page,
    allow_private: bool,
) -> Result<PageInterception> {
    let navigations: Arc<StdMutex<Vec<String>>> = Arc::default();
    let blocked_documents: Arc<StdMutex<Vec<String>>> = Arc::default();
    let host_cache: Arc<StdMutex<HashMap<String, bool>>> = Arc::default();
    let mut tasks = Vec::new();

    if !allow_private {
        let mut paused = page
            .event_listener::<EventRequestPaused>()
            .await
            .map_err(|e| eyre::eyre!("failed to listen for Fetch.requestPaused: {e}"))?;
        let guard_page = page.clone();
        let blocked = blocked_documents.clone();
        let cache = host_cache.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(ev) = paused.next().await {
                let url = ev.request.url.clone();
                let allowed = browser_request_allowed(&url, &cache).await;
                if allowed {
                    let _ = guard_page
                        .execute(ContinueRequestParams::new(ev.request_id.clone()))
                        .await;
                } else {
                    tracing::warn!(url = %url, "browser: blocked private/invalid request");
                    if ev.resource_type == ResourceType::Document {
                        blocked.lock().unwrap_or_else(|p| p.into_inner()).push(url);
                    }
                    let _ = guard_page
                        .execute(FailRequestParams::new(
                            ev.request_id.clone(),
                            ErrorReason::BlockedByClient,
                        ))
                        .await;
                }
            }
        }));

        page.execute(
            EnableParams::builder()
                .pattern(
                    RequestPattern::builder()
                        .url_pattern("*")
                        .request_stage(RequestStage::Request)
                        .build(),
                )
                .build(),
        )
        .await
        .map_err(|e| eyre::eyre!("failed to enable CDP Fetch interception: {e}"))?;
    }

    let mut navs = page
        .event_listener::<EventFrameNavigated>()
        .await
        .map_err(|e| eyre::eyre!("failed to listen for Page.frameNavigated: {e}"))?;
    let nav_log = navigations.clone();
    tasks.push(tokio::spawn(async move {
        while let Some(ev) = navs.next().await {
            if ev.frame.parent_id.is_none() {
                nav_log
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(ev.frame.url.clone());
            }
        }
    }));

    Ok(PageInterception {
        navigations,
        blocked_documents,
        tasks,
    })
}

async fn browser_request_allowed(
    raw_url: &str,
    cache: &Arc<StdMutex<HashMap<String, bool>>>,
) -> bool {
    let Ok(u) = Url::parse(raw_url) else {
        return false;
    };
    match u.scheme() {
        "data" | "blob" | "about" => return true,
        "http" | "https" => {}
        _ => return false,
    }
    let key = format!(
        "{}:{}",
        u.host_str().unwrap_or(""),
        u.port_or_known_default().unwrap_or(0)
    );
    if let Some(&cached) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return cached;
    }
    let ok = check_url(raw_url, false).await.is_ok();
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, ok);
    ok
}

/// Build a clean headless Chrome configuration in an isolated temp profile.
pub fn headless_browser_config(
    executable: &Path,
    prefix: &str,
) -> Result<(BrowserConfig, tempfile::TempDir)> {
    let temp_dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .wrap_err("failed to create temp dir for Chrome")?;
    let mut builder = BrowserConfig::builder()
        .chrome_executable(executable)
        .user_data_dir(temp_dir.path())
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-extensions")
        .arg("--disable-background-networking");
    for var in BLOCKED_BROWSER_ENV_VARS {
        builder = builder.env(*var, "");
    }
    let config = builder
        .build()
        .map_err(|e| eyre::eyre!("failed to build Chrome config: {e}"))?;
    Ok((config, temp_dir))
}

/// Keep Chrome's real HeadlessChrome User-Agent and append the honest `octos-research` token.
pub async fn set_identifiable_user_agent(page: &Page) {
    let base = page.user_agent().await.unwrap_or_default();
    let ua = if base.is_empty() {
        octos_research::USER_AGENT.to_string()
    } else {
        format!("{base} {}", octos_research::USER_AGENT)
    };
    let _ = page
        .set_user_agent(SetUserAgentOverrideParams::new(ua.trim().to_string()))
        .await;
}

/// Render a single page in a fresh tab of the pooled headless Chrome instance
/// for `octos_research::reader::Reader`.
///
/// Reuses one persistent headless browser across concurrent tabs (bounded by
/// `browser_semaphore`) instead of cold-launching Chrome per URL, while keeping
/// honest UA, per-tab CDP `Fetch` SSRF blocking, and guaranteed tab cleanup.
pub async fn render_page(
    url: &str,
    allow_private: bool,
) -> Result<octos_research::reader::Rendered> {
    let _permit = browser_semaphore()
        .acquire()
        .await
        .map_err(|e| eyre::eyre!("browser semaphore closed: {e}"))?;
    let bound = render_bound();
    let page = tokio::time::timeout(bound, open_render_tab())
        .await
        .map_err(|_| eyre::eyre!("render_timeout: browser launch timed out"))??;

    set_identifiable_user_agent(&page).await;
    let interception = match attach_page_interception(&page, allow_private).await {
        Ok(i) => i,
        Err(err) => {
            let _ = tokio::time::timeout(Duration::from_secs(3), page.close()).await;
            return Err(err);
        }
    };

    let nav_res = tokio::time::timeout(bound, async {
        page.goto(url)
            .await
            .map_err(|e| eyre::eyre!("navigation failed: {e}"))?;
        let _ = page.wait_for_navigation().await;
        tokio::time::sleep(Duration::from_millis(800)).await;

        let mut html = page
            .content()
            .await
            .map_err(|e| eyre::eyre!("failed to read HTML: {e}"))?;
        for _ in 0..3 {
            if !octos_research::access::is_interstitial(&html) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
            if let Ok(h) = page.content().await {
                html = h;
            }
        }
        let final_url = page
            .url()
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| url.to_string());
        Ok::<_, eyre::Report>((final_url, html))
    })
    .await;

    let navigations = interception.take_navigations();
    let blocked_documents = interception.take_blocked_documents();
    interception.abort();
    let _ = tokio::time::timeout(Duration::from_secs(3), page.close()).await;

    let (final_url, html) =
        nav_res.map_err(|_| eyre::eyre!("render_timeout: browser render timed out"))??;
    if let Some(b) = blocked_documents.first() {
        bail!("ssrf_blocked: page tried to navigate to {b}");
    }
    if final_url.starts_with("chrome-error:") {
        bail!("browser error page (navigation failed or was refused)");
    }
    Ok(octos_research::reader::Rendered {
        final_url,
        html,
        navigations,
        status: None,
    })
}

impl BrowserManager {
    pub fn new(allow_private: bool) -> Self {
        Self {
            allow_private,
            inner: Mutex::new(None),
        }
    }

    async fn ensure_runtime(guard: &mut Option<BrowserRuntime>) -> Result<&mut BrowserRuntime> {
        if guard.is_none() {
            let exe = detect_browser_executable().ok_or_else(|| {
                eyre::eyre!("no Chrome/Chromium binary found; install chromium or set CHROME_PATH")
            })?;
            let (config, temp_dir) = headless_browser_config(&exe, "octos-web-tools-")?;
            let (browser, mut handler) = Browser::launch(config)
                .await
                .wrap_err("failed to launch headless Chromium")?;
            let handler_task = tokio::spawn(async move {
                while let Some(ev) = handler.next().await {
                    if ev.is_err() {
                        break;
                    }
                }
            });
            *guard = Some(BrowserRuntime {
                browser,
                _handler_task: handler_task,
                _temp_dir: temp_dir,
                pages: HashMap::new(),
            });
        }
        Ok(guard.as_mut().unwrap())
    }

    pub async fn open(&self, args: BrowserOpenArgs) -> Result<String> {
        let url = check_url(&args.url, self.allow_private).await?;
        let page = {
            let mut guard = self.inner.lock().await;
            let rt = Self::ensure_runtime(&mut guard).await?;
            if let Some(existing) = rt.pages.get(&args.session_id) {
                existing.page.clone()
            } else {
                let page = rt.browser.new_page("about:blank").await?;
                set_identifiable_user_agent(&page).await;
                let interception = attach_page_interception(&page, self.allow_private).await?;
                rt.pages.insert(
                    args.session_id.clone(),
                    ManagedPage {
                        page: page.clone(),
                        _tasks: interception.tasks,
                    },
                );
                page
            }
        };

        page.goto(url.as_str()).await?;
        if args.wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(args.wait_ms.min(10_000))).await;
        }
        let snap = collect_snapshot(&page, 6_000, false).await?;
        Ok(format!("Session: {}\n{}", args.session_id, snap.text))
    }

    pub async fn snapshot(&self, args: BrowserSnapshotArgs) -> Result<SnapshotOutput> {
        let page = {
            let guard = self.inner.lock().await;
            let rt = guard
                .as_ref()
                .ok_or_else(|| eyre::eyre!("no browser running; call browser_open first"))?;
            rt.pages
                .get(&args.session_id)
                .map(|m| m.page.clone())
                .ok_or_else(|| {
                    eyre::eyre!(
                        "browser session '{}' not found; call browser_open first",
                        args.session_id
                    )
                })?
        };
        collect_snapshot(
            &page,
            args.max_chars.clamp(512, 60_000),
            args.include_screenshot,
        )
        .await
    }

    pub async fn act(&self, args: BrowserActArgs) -> Result<String> {
        let action = args.action.trim().to_ascii_lowercase();
        if action == "close" {
            let mut guard = self.inner.lock().await;
            if let Some(rt) = guard.as_mut()
                && let Some(managed) = rt.pages.remove(&args.session_id)
            {
                for t in managed._tasks {
                    t.abort();
                }
                let _ = managed.page.close().await;
            }
            return Ok(format!("Closed browser session '{}'.", args.session_id));
        }

        let page = {
            let guard = self.inner.lock().await;
            let rt = guard
                .as_ref()
                .ok_or_else(|| eyre::eyre!("no browser running; call browser_open first"))?;
            rt.pages
                .get(&args.session_id)
                .map(|m| m.page.clone())
                .ok_or_else(|| {
                    eyre::eyre!(
                        "browser session '{}' not found; call browser_open first",
                        args.session_id
                    )
                })?
        };

        let selector = resolve_selector(args.element_ref.as_deref(), args.selector.as_deref());

        let detail = match action.as_str() {
            "click" => {
                let sel =
                    selector.ok_or_else(|| eyre::eyre!("click requires `ref` or `selector`"))?;
                let el = page.find_element(&sel).await?;
                el.click().await?;
                format!("Clicked {sel}")
            }
            "type" => {
                let sel =
                    selector.ok_or_else(|| eyre::eyre!("type requires `ref` or `selector`"))?;
                let text = args.text.as_deref().unwrap_or("");
                let el = page.find_element(&sel).await?;
                el.click().await?;
                el.type_str(text).await?;
                format!("Typed {} chars into {sel}", text.chars().count())
            }
            "press" => {
                let key = args
                    .key
                    .as_deref()
                    .ok_or_else(|| eyre::eyre!("press requires `key`"))?;
                let js = format!(
                    "document.activeElement && document.activeElement.dispatchEvent(new KeyboardEvent('keydown', {{ key: {}, bubbles: true }}))",
                    serde_json::to_string(key)?
                );
                page.evaluate(js).await?;
                format!("Pressed key '{key}'")
            }
            "scroll" => {
                let dy = args.delta_y.unwrap_or(600);
                page.evaluate(format!("window.scrollBy(0, {dy})")).await?;
                format!("Scrolled by {dy}px")
            }
            "eval" => {
                let script = args.text.as_deref().ok_or_else(|| {
                    eyre::eyre!("eval requires `text` with JavaScript expression")
                })?;
                let val: serde_json::Value = page.evaluate(script).await?.into_value()?;
                format!("Eval result: {}", truncate_chars(&val.to_string(), 8_000))
            }
            "wait" => {
                let ms = args.wait_ms.unwrap_or(1000).min(15_000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                format!("Waited {ms}ms")
            }
            "back" => {
                page.evaluate("window.history.back()").await?;
                tokio::time::sleep(Duration::from_millis(500)).await;
                "Navigated back".to_string()
            }
            other => bail!(
                "unsupported browser_act action '{other}' (expected click|type|press|scroll|eval|wait|back|close)"
            ),
        };

        if let Some(ms) = args.wait_ms
            && action != "wait"
            && ms > 0
        {
            tokio::time::sleep(Duration::from_millis(ms.min(5_000))).await;
        }

        let final_url = page.url().await?.unwrap_or_default();
        let title = page.get_title().await?.unwrap_or_default();
        Ok(format!("{detail}\nURL: {final_url}\nTitle: {title}"))
    }
}

fn resolve_selector(element_ref: Option<&str>, selector: Option<&str>) -> Option<String> {
    if let Some(r) = element_ref.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("[data-octos-ref=\"{}\"]", r.replace('"', "")));
    }
    selector
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn collect_snapshot(
    page: &Page,
    max_chars: usize,
    include_screenshot: bool,
) -> Result<SnapshotOutput> {
    let url = page.url().await?.unwrap_or_default();
    let title = page.get_title().await?.unwrap_or_default();

    const SNAPSHOT_JS: &str = r#"(() => {
        const els = Array.from(document.querySelectorAll('a[href], button, input, textarea, select, [role="button"], [role="link"]'));
        const items = [];
        let idx = 0;
        for (const el of els) {
            if (idx >= 80) break;
            const rect = el.getBoundingClientRect();
            if (rect.width === 0 && rect.height === 0) continue;
            idx += 1;
            const ref = 'e' + idx;
            el.setAttribute('data-octos-ref', ref);
            const tag = el.tagName.toLowerCase();
            const label = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('placeholder') || el.getAttribute('name') || el.getAttribute('href') || '').trim().replace(/\s+/g, ' ').slice(0, 80);
            items.push(`[${ref}] <${tag}> ${label}`);
        }
        const text = (document.body && document.body.innerText ? document.body.innerText : '').trim();
        return { items, text };
    })()"#;

    let result: serde_json::Value = page.evaluate(SNAPSHOT_JS).await?.into_value()?;
    let items: Vec<String> = result
        .get("items")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let body_text = result
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");

    let mut out = format!("URL: {url}\nTitle: {title}\n\n");
    if !items.is_empty() {
        out.push_str("## Interactive Elements\n");
        for item in &items {
            out.push_str(item);
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str("## Page Text\n");
    out.push_str(&truncate_chars(body_text, max_chars));

    let screenshot_png_b64 = if include_screenshot {
        let params = ScreenshotParams::builder()
            .format(CaptureScreenshotFormat::Png)
            .build();
        let bytes = page.screenshot(params).await?;
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    } else {
        None
    };

    Ok(SnapshotOutput {
        text: out,
        screenshot_png_b64,
    })
}

pub fn detect_browser_executable() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("CHROME_PATH") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(detected) = chromiumoxide::detection::default_executable(
        chromiumoxide::detection::DetectionOptions::default(),
    ) && detected.is_file()
    {
        return Some(detected);
    }
    let candidates = [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/snap/bin/chromium",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}
