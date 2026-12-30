use std::collections::{BTreeMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chromiumoxide::browser::Browser;
use chrono::{DateTime, Utc};
use eyre::{Result, bail};
use futures::StreamExt;
use octos_research::date::Since;
use octos_research::plan::{self, Category, PlanInput, Provider};
use octos_research::providers as free;
use octos_research::serp::{extract_attr, parse_ddg_results, strip_tags};
use octos_research::{Filters, HostThrottle, OneOrMany, SearchHit};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::browser;

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    pub query: String,
    #[serde(default = "default_limit", alias = "count")]
    pub limit: usize,
    #[serde(default)]
    pub lang: OneOrMany,
    #[serde(default)]
    pub query_by_lang: BTreeMap<String, String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub search_engine: Option<String>,
    /// Optional ranking objective (sent to Keenable only).
    #[serde(default)]
    pub objective: Option<String>,
}

fn default_limit() -> usize {
    5
}

/// Parsed search controls shared across `web_search`, `deep_search`, and `workflow`.
pub struct SearchOptions {
    pub filters: Filters,
    pub query_by_lang: BTreeMap<String, String>,
    pub region: Option<String>,
    pub category: Category,
    pub allow_serp_scrape: bool,
    pub now: DateTime<Utc>,
}

impl SearchOptions {
    #[allow(clippy::too_many_arguments)]
    pub fn parse(
        lang: &OneOrMany,
        query_by_lang: &BTreeMap<String, String>,
        region: Option<&str>,
        since: Option<&str>,
        category: Option<&str>,
        domains_allow: Vec<String>,
        domains_deny: Vec<String>,
        max_per_domain: Option<usize>,
    ) -> Result<Self> {
        let now = Utc::now();
        let since_parsed = match since.map(str::trim) {
            None | Some("") => None,
            Some(s) => Some(Since::parse(s, now).map_err(|e| eyre::eyre!("{e}"))?),
        };
        let qbl = octos_research::lang::parse_query_by_lang(query_by_lang)
            .map_err(|e| eyre::eyre!("{e}"))?;
        let mut langs = lang.clone().into_vec();
        if !langs.is_empty() {
            langs.extend(qbl.keys().cloned());
        }
        let filters = Filters::new(
            langs,
            since_parsed,
            domains_allow,
            domains_deny,
            max_per_domain,
        )
        .map_err(|e| eyre::eyre!("{e}"))?;
        let region = region
            .map(|r| r.trim().to_ascii_uppercase())
            .filter(|r| !r.is_empty());
        if let Some(r) = &region
            && (r.len() != 2 || !r.chars().all(|c| c.is_ascii_alphabetic()))
        {
            bail!("invalid region `{r}` (use ISO 3166-1 alpha-2, e.g. US)");
        }
        let cat = Category::parse(category).map_err(|e| eyre::eyre!("{e}"))?;
        Ok(Self {
            filters,
            query_by_lang: qbl,
            region,
            category: cat,
            allow_serp_scrape: octos_research::serp_scrape_allowed(|k| std::env::var(k).ok()),
            now,
        })
    }

    pub fn search_langs(&self, query: &str) -> Vec<Option<String>> {
        octos_research::lang::search_langs(&self.filters.langs, &self.query_by_lang, query)
    }

    pub fn query_for<'a>(&'a self, query: &'a str, lang: Option<&str>) -> &'a str {
        octos_research::lang::query_for(query, &self.query_by_lang, lang)
    }

    pub fn is_news(&self, query: &str) -> bool {
        self.category
            .is_news(query, self.filters.since.as_ref(), self.now)
    }

    pub fn controls_json(&self, render: bool) -> Value {
        let mut v = self.filters.to_json();
        v["region"] = json!(self.region);
        v["category"] = json!(self.category);
        v["render"] = json!(if render { "auto" } else { "off" });
        v["respect_robots"] = json!(octos_research::respect_robots(|k| std::env::var(k).ok()));
        v
    }
}

#[derive(Default)]
pub struct ProviderOut {
    pub hits: Vec<SearchHit>,
    pub answer: String,
    pub notes: Vec<String>,
}

#[derive(Default)]
pub struct RoundOut {
    pub hits: Vec<SearchHit>,
    pub answer: String,
    pub providers: Vec<String>,
    pub tried: Vec<String>,
    pub errors: Vec<String>,
    pub notes: Vec<String>,
}

pub fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn api_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .user_agent(octos_research::USER_AGENT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn gdelt_throttle() -> &'static HostThrottle {
    static T: OnceLock<HostThrottle> = OnceLock::new();
    T.get_or_init(|| HostThrottle::new(free::GDELT_MIN_INTERVAL))
}

fn metasearch() -> &'static octos_research::metasearch::Metasearch {
    static M: OnceLock<octos_research::metasearch::Metasearch> = OnceLock::new();
    M.get_or_init(|| {
        octos_research::metasearch::Metasearch::from_env(
            octos_research::metasearch::default_fetch(),
            &BTreeMap::new(),
        )
    })
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn keyed_available() -> Vec<Provider> {
    [
        (Provider::Tavily, "TAVILY_API_KEY"),
        (Provider::Exa, "EXA_API_KEY"),
        (Provider::Brave, "BRAVE_API_KEY"),
        (Provider::Serper, "SERPER_API_KEY"),
        (Provider::You, "YDC_API_KEY"),
        (Provider::Keenable, "KEENABLE_API_KEY"),
        (Provider::Perplexity, "PERPLEXITY_API_KEY"),
    ]
    .into_iter()
    .filter(|(_, env)| env_nonempty(env).is_some())
    .map(|(p, _)| p)
    .collect()
}

pub fn keenable_configured() -> bool {
    env_nonempty("KEENABLE_API_KEY").is_some()
}

/// Whether `provider` is configured and usable in the current environment.
/// Unconfigured paid API providers return `false` so they are neither advertised
/// in MCP tool schemas nor invoked when hallucinated by a model.
pub fn is_provider_configured(p: Provider) -> bool {
    match p {
        Provider::Metasearch => octos_research::metasearch::enabled(|k| std::env::var(k).ok()),
        Provider::Gdelt | Provider::GoogleNewsRss => true,
        Provider::Searxng => env_nonempty(octos_research::SEARXNG_URL_ENV).is_some(),
        Provider::AgentReach => env_nonempty(octos_research::AGENT_REACH_URL_ENV).is_some(),
        Provider::Tavily => env_nonempty("TAVILY_API_KEY").is_some(),
        Provider::Exa => env_nonempty("EXA_API_KEY").is_some(),
        Provider::Brave => env_nonempty("BRAVE_API_KEY").is_some(),
        Provider::Serper => env_nonempty("SERPER_API_KEY").is_some(),
        Provider::You => env_nonempty("YDC_API_KEY").is_some(),
        Provider::Keenable => env_nonempty("KEENABLE_API_KEY").is_some(),
        Provider::Perplexity => env_nonempty("PERPLEXITY_API_KEY").is_some(),
        Provider::DuckDuckGo | Provider::BingBrowser => {
            octos_research::serp_scrape_allowed(|k| std::env::var(k).ok())
        }
    }
}

/// Search engine identifiers actually configured in the current environment,
/// used to render honest MCP tool descriptions without advertising unconfigured
/// paid search APIs.
pub fn configured_search_engines() -> Vec<String> {
    let mut engines = Vec::new();
    let ms_enabled = octos_research::metasearch::enabled(|k| std::env::var(k).ok());
    if ms_enabled {
        engines.push("metasearch".to_string());
    }
    engines.push("gdelt".to_string());
    engines.push("google_news_rss".to_string());
    if env_nonempty(octos_research::SEARXNG_URL_ENV).is_some() {
        engines.push("searxng".to_string());
    }
    if env_nonempty(octos_research::AGENT_REACH_URL_ENV).is_some() {
        engines.push("agent_reach".to_string());
        engines.push("agent_reach:<channel>".to_string());
    }
    for p in keyed_available() {
        engines.push(p.id().to_string());
    }
    if !ms_enabled && octos_research::serp_scrape_allowed(|k| std::env::var(k).ok()) {
        engines.push("duckduckgo".to_string());
        engines.push("bing_cdp".to_string());
    }
    engines
}

pub fn auto_plan(news: bool, allow_serp_scrape: bool) -> Vec<Provider> {
    plan::plan(&PlanInput {
        news,
        metasearch: octos_research::metasearch::enabled(|k| std::env::var(k).ok()),
        searxng_configured: env_nonempty(octos_research::SEARXNG_URL_ENV).is_some(),
        agent_reach_configured: env_nonempty(octos_research::AGENT_REACH_URL_ENV).is_some(),
        keyed: keyed_available(),
        allow_serp_scrape,
    })
}

/// Parse an explicit `search_engine` string, supporting `agent_reach:<channel>`
/// (e.g. `agent_reach:github`, `agent_reach:web`, `agent_reach:reddit`).
pub fn parse_explicit_engine(raw: &str) -> Option<(Provider, Option<String>)> {
    let trimmed = raw.trim();
    if let Some((prefix, channel)) = trimmed.split_once(':') {
        let p = Provider::from_id(prefix)?;
        if p == Provider::AgentReach {
            let ch = channel.trim().to_ascii_lowercase();
            if !ch.is_empty()
                && ch.len() <= 32
                && ch.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
            {
                return Some((Provider::AgentReach, Some(ch)));
            }
            return None;
        }
        return None;
    }
    Provider::from_id(trimmed).map(|p| (p, None))
}

const REFERENCE_ENGINES: &[&str] = &["wikipedia", "wikidata"];

fn is_reference_hit(hit: &SearchHit) -> bool {
    hit.provider == octos_research::metasearch::PROVIDER_ID
        && !hit.engines.is_empty()
        && hit
            .engines
            .iter()
            .all(|e| REFERENCE_ENGINES.contains(&e.as_str()))
}

/// Detect quota / rate-limit errors so keyed provider rotation skips exhausted keys.
pub fn is_quota_or_rate_limit_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    const ENGLISH: &[&str] = &[
        "429",
        "quota",
        "rate limit",
        "rate_limit",
        "rate-limit",
        "too many requests",
        "usage limit",
        "credit",
        "insufficient",
        "exhausted",
    ];
    if ENGLISH.iter().any(|kw| lower.contains(kw)) {
        return true;
    }
    const CHINESE: &[&str] = &["配额", "耗尽", "限流", "超出"];
    CHINESE.iter().any(|kw| msg.contains(kw))
}

/// Entrypoint for the `web_search` MCP tool.
pub async fn run_search(args: SearchArgs) -> Result<String> {
    let query = args.query.trim();
    if query.is_empty() {
        bail!("query must not be empty");
    }
    let count = args.limit.clamp(1, 20) as u8;
    let opts = SearchOptions::parse(
        &args.lang,
        &args.query_by_lang,
        args.region.as_deref(),
        args.since.as_deref(),
        args.category.as_deref(),
        Vec::new(),
        Vec::new(),
        None,
    )?;

    let langs = opts.search_langs(query);
    let mut hits = Vec::new();
    let mut answer = String::new();
    let mut providers = Vec::new();
    let mut tried = Vec::new();
    let mut notes = Vec::new();

    for lang in &langs {
        let q = opts.query_for(query, lang.as_deref());
        let round = search_round(
            &opts,
            args.search_engine.as_deref(),
            q,
            lang.as_deref(),
            count,
            args.objective.as_deref(),
        )
        .await;
        for p in round.providers {
            push_unique(&mut providers, p);
        }
        for t in round.tried {
            push_unique(&mut tried, t);
        }
        for n in round.notes {
            push_unique(&mut notes, n);
        }
        if !round.answer.is_empty() {
            if !answer.is_empty() {
                answer.push_str("\n\n");
            }
            answer.push_str(&round.answer);
        }
        hits.extend(round.hits);
    }

    let (kept, _skipped) = opts.filters.apply(hits);
    let mut kept = octos_research::filter::interleave_by(kept, |h| {
        h.lang
            .as_deref()
            .map(octos_research::lang::primary)
            .unwrap_or_default()
    });
    let total_limit = count as usize * langs.len().max(1);
    kept.truncate(total_limit);

    if kept.is_empty() && answer.is_empty() {
        let mut out = octos_research::no_results_message(query, &tried);
        for n in &notes {
            out.push_str(&format!("Note: {n}\n"));
        }
        return Ok(out);
    }

    let mut out = if kept.is_empty() {
        format!("Search: {query}\n\n{answer}\n")
    } else {
        let mut body = free::format_hits(query, &kept);
        if !answer.is_empty() {
            body.push_str(&format!("\n{answer}\n"));
        }
        body
    };
    if !providers.is_empty() {
        out.push_str(&format!("Providers: {}\n", providers.join(", ")));
    }
    for n in &notes {
        out.push_str(&format!("Note: {n}\n"));
    }
    Ok(out.trim_end().to_string())
}

/// Execute one structured search round across the ADR 0002 §6 provider chain.
///
/// Order:
/// 1. Explicit `engine` (`all` or single provider id) if requested.
/// 2. Free structured sources (`metasearch`, or `gdelt` + `google_news_rss` when metasearch is off) + `searxng`.
/// 3. Keyed APIs in rotation order (`tavily`, `exa`, `brave`, `serper`, `you`, `keenable`, `perplexity`) until `count` is filled.
/// 4. Legacy SERP fallback (`duckduckgo`, `bing_cdp`) only when metasearch is off and `OCTOS_ALLOW_SERP_SCRAPE` is on.
pub async fn search_round(
    opts: &SearchOptions,
    engine: Option<&str>,
    query: &str,
    lang: Option<&str>,
    count: u8,
    objective: Option<&str>,
) -> RoundOut {
    let news = opts.is_news(query);
    let mut out = RoundOut::default();
    let plan = auto_plan(news, opts.allow_serp_scrape);
    let ms_enabled = octos_research::metasearch::enabled(|k| std::env::var(k).ok());

    let explicit = engine
        .map(str::trim)
        .filter(|e| !e.is_empty() && *e != "auto");
    if let Some("all") = explicit {
        run_parallel(
            opts, &plan, query, lang, count, objective, None, false, &mut out,
        )
        .await;
        return out;
    }
    if let Some(id) = explicit {
        match parse_explicit_engine(id) {
            Some((p, _)) if p.is_serp_scrape() && !opts.allow_serp_scrape => {
                out.errors.push(format!(
                    "{}: disabled (set {}=1 to enable results-page search)",
                    p.id(),
                    octos_research::SERP_SCRAPE_ENV
                ));
                return out;
            }
            Some((p, _)) if !is_provider_configured(p) => {
                out.notes.push(format!(
                    "search_engine `{}` is not configured in this environment; using configured free/self-hosted providers instead.",
                    p.id()
                ));
            }
            Some((p, ar_channel)) => {
                run_parallel(
                    opts,
                    &[p],
                    query,
                    lang,
                    count,
                    objective,
                    ar_channel.as_deref(),
                    false,
                    &mut out,
                )
                .await;
                if out.hits.is_empty() && out.answer.is_empty() && out.errors.is_empty() {
                    out.notes.push(format!(
                        "explicit search_engine `{id}` returned no results (no fallback to other providers)."
                    ));
                }
                return out;
            }
            None => {
                out.errors.push(format!("unknown search_engine `{id}`"));
                return out;
            }
        }
    }

    // Tier 1 + 2: free structured sources + self-hosted SearXNG & Agent Reach in parallel.
    let first: Vec<Provider> = plan
        .iter()
        .copied()
        .filter(|p| p.is_free_structured() || matches!(p, Provider::Searxng | Provider::AgentReach))
        .collect();
    if !first.is_empty() {
        run_parallel(
            opts, &first, query, lang, count, objective, None, true, &mut out,
        )
        .await;
    }
    // If metasearch returned empty on a news query, try direct GDELT + Google News RSS.
    if news && out.hits.is_empty() && first.contains(&Provider::Metasearch) {
        let direct: Vec<Provider> = [Provider::Gdelt, Provider::GoogleNewsRss]
            .into_iter()
            .filter(|p| !first.contains(p))
            .collect();
        run_parallel(
            opts, &direct, query, lang, count, objective, None, false, &mut out,
        )
        .await;
    }

    // If free tier returned only reference entries (Wikipedia/Wikidata) and metasearch is off,
    // allow downstream keyed/SERP tiers to supply web hits.
    if has_enough_hits(&out.hits, count, news) {
        return out;
    }

    // Tier 3: keyed APIs with sequential rotation on quota/rate-limit/error until `count` is filled.
    let keyed: Vec<Provider> = plan
        .iter()
        .copied()
        .filter(|p| {
            !p.is_free_structured()
                && !matches!(p, Provider::Searxng | Provider::AgentReach)
                && !p.is_serp_scrape()
        })
        .collect();
    for p in keyed {
        if has_enough_hits(&out.hits, count, news) {
            break;
        }
        run_parallel(
            opts,
            &[p],
            query,
            lang,
            count,
            objective,
            None,
            false,
            &mut out,
        )
        .await;
    }
    let only_reference = !news && !out.hits.is_empty() && out.hits.iter().all(is_reference_hit);

    // Tier 4: legacy SERP fallback only when metasearch is off (metasearch already runs its own
    // DuckDuckGo/Bing/Brave/Google results-page engines when enabled).
    if opts.allow_serp_scrape && !ms_enabled && (out.hits.is_empty() || only_reference) {
        for p in [Provider::DuckDuckGo, Provider::BingBrowser] {
            if !out.hits.is_empty() && !out.hits.iter().all(is_reference_hit) {
                break;
            }
            let before = out.hits.len();
            run_parallel(
                opts,
                &[p],
                query,
                lang,
                count,
                objective,
                None,
                false,
                &mut out,
            )
            .await;
            if out.hits.len() > before {
                break;
            }
        }
    }

    out
}

fn has_enough_hits(hits: &[SearchHit], count: u8, news: bool) -> bool {
    let only_reference = !news && !hits.is_empty() && hits.iter().all(is_reference_hit);
    hits.len() >= count as usize && !only_reference
}

#[allow(clippy::too_many_arguments)]
async fn run_parallel(
    opts: &SearchOptions,
    providers: &[Provider],
    query: &str,
    lang: Option<&str>,
    count: u8,
    objective: Option<&str>,
    agent_reach_channel: Option<&str>,
    stop_when_filled: bool,
    out: &mut RoundOut,
) {
    let news = opts.is_news(query);
    let futs = providers.iter().map(|p| async move {
        let r = tokio::time::timeout(
            Duration::from_secs(40),
            run_provider(opts, *p, query, lang, count, objective, agent_reach_channel),
        )
        .await
        .unwrap_or_else(|_| Err("timed out".to_string()));
        (*p, r)
    });
    for p in providers {
        push_unique(&mut out.tried, p.id().to_string());
    }
    let stop = stop_when_filled.then_some((count, news));
    collect_finished(futs, stop, out).await;
}

/// Merge provider results in completion order. With `stop` set, once enough
/// non-reference hits are in, drop (cancel) the remaining straggler futures
/// instead of blocking until every provider finishes or times out.
async fn collect_finished<F>(
    futs: impl IntoIterator<Item = F>,
    stop: Option<(u8, bool)>,
    out: &mut RoundOut,
) where
    F: std::future::Future<Output = (Provider, std::result::Result<ProviderOut, String>)>,
{
    let mut pending: futures::stream::FuturesUnordered<_> = futs.into_iter().collect();
    let mut seen: HashSet<String> = out
        .hits
        .iter()
        .map(|h| octos_research::urls::dedup_key(&h.url))
        .collect();
    while let Some((p, r)) = pending.next().await {
        match r {
            Ok(po) => {
                if po.hits.is_empty() && po.answer.is_empty() {
                    out.errors.push(format!("{}: no results", p.id()));
                } else {
                    push_unique(&mut out.providers, p.id().to_string());
                    for n in po.notes {
                        push_unique(&mut out.notes, n);
                    }
                    if !po.answer.trim().is_empty() {
                        if !out.answer.is_empty() {
                            out.answer.push_str("\n\n");
                        }
                        out.answer.push_str(po.answer.trim());
                    }
                    for h in po.hits {
                        if seen.insert(octos_research::urls::dedup_key(&h.url)) {
                            out.hits.push(h);
                        }
                    }
                }
            }
            Err(e) => {
                if is_quota_or_rate_limit_error(&e) {
                    warn!(provider = p.id(), error = %e, "search provider quota/rate-limited; rotating");
                } else {
                    info!(provider = p.id(), error = %e, "search provider error");
                }
                out.errors.push(format!("{}: {e}", p.id()));
            }
        }
        if let Some((count, news)) = stop
            && has_enough_hits(&out.hits, count, news)
        {
            break;
        }
    }
}

async fn send_text(
    req: reqwest::RequestBuilder,
    label: &str,
) -> std::result::Result<String, String> {
    let resp = req
        .send()
        .await
        .map_err(|e| format!("{label} error: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let head: String = text.chars().take(200).collect();
        return Err(format!("{label} HTTP {status}: {head}"));
    }
    Ok(text)
}

async fn run_provider(
    opts: &SearchOptions,
    p: Provider,
    query: &str,
    lang: Option<&str>,
    count: u8,
    objective: Option<&str>,
    agent_reach_channel: Option<&str>,
) -> std::result::Result<ProviderOut, String> {
    let client = api_client();
    let since = opts.filters.since.as_ref();
    let bucket = since.map(|s| s.bucket(opts.now));
    let news = opts.is_news(query);
    let lang_primary = lang.map(octos_research::lang::primary);
    let key = |k: &str| env_nonempty(k).ok_or_else(|| format!("{k} not set"));

    match p {
        Provider::Metasearch => metasearch_round(opts, query, lang, count).await,
        Provider::Gdelt => {
            gdelt_throttle().wait("api.gdeltproject.org", None).await;
            let url = free::gdelt_request_url(query, lang, since, count as usize, opts.now);
            let body = send_text(client.get(url), "GDELT").await?;
            Ok(ProviderOut {
                hits: free::parse_gdelt(&body)?,
                ..Default::default()
            })
        }
        Provider::GoogleNewsRss => {
            let url = free::google_news_rss_url(query, lang, opts.region.as_deref(), since);
            let body = send_text(client.get(url), "Google News RSS").await?;
            let default_lang = free::google_news_lang(lang, opts.region.as_deref());
            let mut hits = free::parse_feed(&body, "google_news_rss", Some(&default_lang))?;
            hits.truncate(count as usize);
            Ok(ProviderOut {
                hits,
                ..Default::default()
            })
        }
        Provider::Searxng => {
            let base = key(octos_research::SEARXNG_URL_ENV)?;
            let url = free::searxng_request_url(&base, query, lang, since, news, opts.now)?;
            let body = send_text(client.get(url), "SearXNG").await?;
            let mut hits = free::parse_searxng(&body)?;
            hits.truncate(count as usize);
            Ok(ProviderOut {
                hits,
                ..Default::default()
            })
        }
        Provider::AgentReach => {
            if let Some(rem) = agent_reach_cooldown_remaining() {
                return Err(format!(
                    "AgentReach rate-limited cooldown ({}s remaining)",
                    rem.as_secs().max(1)
                ));
            }
            let base = key(octos_research::AGENT_REACH_URL_ENV)?;
            let url = agent_reach_search_url(&base)?;
            let channel = agent_reach_channel
                .map(str::to_string)
                .or_else(|| env_nonempty(octos_research::AGENT_REACH_CHANNEL_ENV))
                .unwrap_or_else(|| "web".to_string());
            let mut req = client.post(url).json(&json!({
                "query": query,
                "channel": channel,
                "limit": count.min(20),
                "timeout": 30
            }));
            if let Some(token) = env_nonempty(octos_research::AGENT_REACH_API_KEY_ENV) {
                req = req.bearer_auth(token);
            }
            let text = match send_text(req, "AgentReach").await {
                Ok(t) => t,
                Err(err) => {
                    if is_quota_or_rate_limit_error(&err) {
                        set_agent_reach_cooldown(Duration::from_secs(60));
                    }
                    return Err(err);
                }
            };
            parse_agent_reach(&text, &channel)
        }
        Provider::Tavily => {
            let mut body = json!({
                "query": query,
                "max_results": count.min(20),
                "include_answer": true,
                "include_raw_content": false,
            });
            if news {
                body["topic"] = json!("news");
            }
            if let Some(b) = bucket {
                body["time_range"] = json!(b.as_word());
            }
            let text = send_text(
                client
                    .post("https://api.tavily.com/search")
                    .bearer_auth(key("TAVILY_API_KEY")?)
                    .json(&body),
                "Tavily",
            )
            .await?;
            parse_tavily(&text)
        }
        Provider::Exa => {
            let mut body = json!({
                "query": query,
                "type": "auto",
                "numResults": count.min(20),
                "contents": { "highlights": { "numSentences": 3 } },
            });
            if let Some(s) = since {
                body["startPublishedDate"] =
                    json!(s.cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            }
            let text = send_text(
                client
                    .post("https://api.exa.ai/search")
                    .header("x-api-key", key("EXA_API_KEY")?)
                    .json(&body),
                "Exa",
            )
            .await?;
            parse_exa(&text)
        }
        Provider::Brave => {
            let mut params = vec![
                ("q".to_string(), query.to_string()),
                ("count".to_string(), count.min(20).to_string()),
            ];
            if let Some(l) = &lang_primary {
                params.push(("search_lang".into(), l.clone()));
            }
            if let Some(r) = &opts.region {
                params.push(("country".into(), r.clone()));
            }
            if let Some(b) = bucket {
                params.push(("freshness".into(), b.brave().to_string()));
            }
            let text = send_text(
                client
                    .get("https://api.search.brave.com/res/v1/web/search")
                    .header("X-Subscription-Token", key("BRAVE_API_KEY")?)
                    .header("Accept", "application/json")
                    .query(&params),
                "Brave",
            )
            .await?;
            parse_brave(&text)
        }
        Provider::Serper => {
            let mut body = json!({ "q": query, "num": count.min(20) });
            if let Some(l) = &lang_primary {
                body["hl"] = json!(l);
            }
            if let Some(r) = &opts.region {
                body["gl"] = json!(r.to_ascii_lowercase());
            }
            if let Some(b) = bucket {
                body["tbs"] = json!(b.qdr());
            }
            let text = send_text(
                client
                    .post("https://google.serper.dev/search")
                    .header("X-API-KEY", key("SERPER_API_KEY")?)
                    .json(&body),
                "Serper",
            )
            .await?;
            parse_serper(&text)
        }
        Provider::You => {
            let text = send_text(
                client
                    .get("https://ydc-index.io/v1/search")
                    .header("X-API-Key", key("YDC_API_KEY")?)
                    .query(&[("query", query), ("count", &count.to_string())]),
                "You.com",
            )
            .await?;
            parse_you(&text)
        }
        Provider::Keenable => {
            if octos_research::serp::is_bare_url_query(query) {
                return Err("Keenable skipped: bare-URL query".to_string());
            }
            let text = send_text(
                client
                    .post("https://api.keenable.ai/v1/search")
                    .header("X-API-Key", key("KEENABLE_API_KEY")?)
                    .json(&keenable_body(query, count, since, objective)),
                "Keenable",
            )
            .await?;
            parse_keenable(&text)
        }
        Provider::Perplexity => {
            let mut body = json!({
                "model": "sonar",
                "messages": [{ "role": "user", "content": query }],
            });
            if let Some(b) = bucket {
                body["search_recency_filter"] = json!(b.as_word());
            }
            let text = send_text(
                client
                    .post("https://api.perplexity.ai/chat/completions")
                    .bearer_auth(key("PERPLEXITY_API_KEY")?)
                    .json(&body),
                "Perplexity",
            )
            .await?;
            parse_perplexity(&text)
        }
        Provider::DuckDuckGo => {
            if !opts.allow_serp_scrape {
                return Err("disabled".to_string());
            }
            let hits = ddg_hits(client, query, count).await?;
            Ok(ProviderOut {
                hits,
                ..Default::default()
            })
        }
        Provider::BingBrowser => {
            if !opts.allow_serp_scrape {
                return Err("disabled".to_string());
            }
            let hits = bing_cdp_hits(query, count).await?;
            if !hits.is_empty() && !octos_research::metasearch::results_match_query(query, &hits) {
                return Err(
                    "bing_cdp results unrelated to query (anti-bot/honeypot response)".to_string(),
                );
            }
            Ok(ProviderOut {
                hits,
                ..Default::default()
            })
        }
    }
}

async fn metasearch_round(
    opts: &SearchOptions,
    query: &str,
    lang: Option<&str>,
    count: u8,
) -> std::result::Result<ProviderOut, String> {
    let since = opts.filters.since.as_ref();
    let mut req = octos_research::metasearch::SearchRequest::new(
        query,
        opts.category.metasearch_category(query, since, opts.now),
    );
    req.langs = lang.map(|l| vec![l.to_string()]).unwrap_or_default();
    req.region = opts.region.clone();
    req.since = opts.filters.since.clone();
    req.count = count as usize;
    req.limit = count as usize * 2;
    req.filters = opts.filters.clone();
    req.now = opts.now;
    req.results_pages = opts.allow_serp_scrape;

    let resp = metasearch().search(&req).await;
    if resp.items.is_empty() {
        let engines: Vec<String> = resp
            .engines
            .iter()
            .map(|e| match &e.error {
                Some(err) => format!("{} {:?}: {err}", e.engine, e.status),
                None => format!("{} {:?}", e.engine, e.status),
            })
            .collect();
        let mut msg = format!("no results ({})", engines.join("; "));
        if let Some(note) = resp.note {
            msg.push_str(&format!(". {note}"));
        }
        return Err(msg);
    }
    Ok(ProviderOut {
        hits: resp.hits(),
        answer: String::new(),
        notes: resp
            .note
            .iter()
            .cloned()
            .chain(resp.challenges())
            .chain(resp.browser_notice().map(String::from))
            .collect(),
    })
}

async fn ddg_hits(
    client: &reqwest::Client,
    query: &str,
    count: u8,
) -> std::result::Result<Vec<SearchHit>, String> {
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        octos_research::serp::urlencoded(query)
    );
    let html = send_text(client.get(&url), "DuckDuckGo").await?;
    if octos_research::access::is_bot_challenge(&html) {
        return Err("DuckDuckGo answered with a bot check (not solved)".to_string());
    }
    Ok(parse_ddg_results(&html, count as usize)
        .into_iter()
        .map(|(title, url, snippet)| SearchHit {
            url,
            title,
            snippet,
            provider: "duckduckgo".to_string(),
            ..Default::default()
        })
        .collect())
}

async fn bing_cdp_hits(query: &str, count: u8) -> std::result::Result<Vec<SearchHit>, String> {
    let Some(exe) = browser::detect_browser_executable() else {
        return Err("browser unavailable: no Chrome/Chromium executable detected".to_string());
    };
    let _permit = browser::browser_semaphore()
        .acquire()
        .await
        .map_err(|e| format!("browser semaphore closed: {e}"))?;
    let (config, _temp_dir) = browser::headless_browser_config(&exe, "octos-bing-cdp-")
        .map_err(|e| format!("browser config failed: {e}"))?;

    let fut = async {
        let (mut br, mut handler) = Browser::launch(config)
            .await
            .map_err(|e| format!("failed to launch Chrome: {e}"))?;
        let handler_task = tokio::spawn(async move {
            while let Some(ev) = handler.next().await {
                if ev.is_err() {
                    break;
                }
            }
        });
        let search_url = format!(
            "https://www.bing.com/search?q={}&count={}",
            octos_research::serp::urlencoded(query),
            count.min(10)
        );
        let outcome = async {
            let page = br
                .new_page("about:blank")
                .await
                .map_err(|e| format!("failed to open Bing page: {e}"))?;
            browser::set_identifiable_user_agent(&page).await;
            page.goto(search_url.as_str())
                .await
                .map_err(|e| format!("Bing navigation failed: {e}"))?;
            let _ = page.wait_for_navigation().await;
            let html = page
                .content()
                .await
                .map_err(|e| format!("failed to read Bing HTML: {e}"))?;
            if octos_research::access::is_bot_challenge(&html) {
                return Err("Bing answered with a challenge (not solved)".to_string());
            }
            Ok(parse_bing_results(&html, count as usize))
        }
        .await;
        let _ = br.close().await;
        handler_task.abort();
        outcome
    };

    let rows = tokio::time::timeout(Duration::from_secs(45), fut)
        .await
        .map_err(|_| "Bing browser search timed out".to_string())??;
    Ok(rows
        .into_iter()
        .map(|(title, url, snippet)| SearchHit {
            url,
            title,
            snippet,
            provider: "bing_cdp".to_string(),
            ..Default::default()
        })
        .collect())
}

fn parse_bing_results(html: &str, max: usize) -> Vec<(String, String, String)> {
    let mut results = Vec::new();
    let marker = "class=\"b_algo\"";
    let mut search_from = 0;
    while results.len() < max {
        let Some(p) = html[search_from..].find(marker) else {
            break;
        };
        let li_pos = search_from + p + marker.len();
        let rest = &html[li_pos..];
        let chunk_end = rest.find(marker).unwrap_or(rest.len());
        let chunk = &rest[..chunk_end];
        search_from = li_pos;

        let Some(href) = extract_attr(chunk, "href=\"") else {
            continue;
        };
        if !href.starts_with("http") {
            continue;
        }
        let Some(h) = chunk.find("href=\"") else {
            continue;
        };
        let Some(gt) = chunk[h..].find('>') else {
            continue;
        };
        let anchor_open = h + gt + 1;
        let Some(end) = chunk[anchor_open..].find("</a>") else {
            continue;
        };
        let title = strip_tags(&chunk[anchor_open..anchor_open + end]);
        if title.is_empty() {
            continue;
        }
        let snippet = if let Some(p_idx) = chunk.find("<p") {
            match chunk[p_idx..].find('>') {
                Some(pgt) => {
                    let body = &chunk[p_idx + pgt + 1..];
                    match body.find("</p>") {
                        Some(pend) => strip_tags(&body[..pend]),
                        None => String::new(),
                    }
                }
                None => String::new(),
            }
        } else {
            String::new()
        };
        results.push((title, href, snippet));
    }
    results
}

fn hit(url: &str, title: &str, snippet: &str, provider: &str) -> Option<SearchHit> {
    let url = url.trim();
    if !url.starts_with("http") {
        return None;
    }
    Some(SearchHit {
        url: url.to_string(),
        title: title.trim().to_string(),
        snippet: snippet.trim().to_string(),
        provider: provider.to_string(),
        ..Default::default()
    })
}

fn parse_json(text: &str, label: &str) -> std::result::Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("{label} parse error: {e}"))
}

fn field<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn keenable_body(
    query: &str,
    count: u8,
    since: Option<&Since>,
    objective: Option<&str>,
) -> Value {
    let mut body = json!({
        "query": query,
        "max_results": count.min(20),
        "snippet_max_length": 500,
    });
    if let Some(s) = since {
        body["published_after"] =
            json!(s.cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    }
    let obj: String = objective
        .unwrap_or_default()
        .trim()
        .chars()
        .take(1_000)
        .collect();
    if !obj.is_empty() {
        body["objective"] = json!(obj);
    }
    body
}

fn parse_tavily(text: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "Tavily")?;
    let answer = match field(&data, "answer") {
        "" => String::new(),
        a => format!("**AI Summary:**\n{a}"),
    };
    let hits = data["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let mut h = hit(
                field(r, "url"),
                field(r, "title"),
                field(r, "content"),
                "tavily",
            )?;
            h.published = octos_research::date::to_iso(field(r, "published_date"));
            Some(h)
        })
        .collect();
    Ok(ProviderOut {
        hits,
        answer,
        ..Default::default()
    })
}

fn parse_exa(text: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "Exa")?;
    let hits = data["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let highlights: Vec<&str> = r["highlights"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let snippet = highlights.join(" ");
            let mut h = hit(field(r, "url"), field(r, "title"), &snippet, "exa")?;
            h.published = octos_research::date::to_iso(field(r, "publishedDate"));
            Some(h)
        })
        .collect();
    Ok(ProviderOut {
        hits,
        ..Default::default()
    })
}

fn parse_brave(text: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "Brave")?;
    let hits = data["web"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let mut h = hit(
                field(r, "url"),
                field(r, "title"),
                field(r, "description"),
                "brave",
            )?;
            h.published = octos_research::date::to_iso(field(r, "page_age"));
            h.lang = octos_research::lang::normalize(field(r, "language"));
            Some(h)
        })
        .collect();
    Ok(ProviderOut {
        hits,
        ..Default::default()
    })
}

fn parse_serper(text: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "Serper")?;
    let mut answer = String::new();
    if let Some(kg) = data.get("knowledgeGraph")
        && !field(kg, "title").is_empty()
    {
        answer = format!("**{}**: {}", field(kg, "title"), field(kg, "description"));
    }
    let hits = data["organic"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let mut h = hit(
                field(r, "link"),
                field(r, "title"),
                field(r, "snippet"),
                "serper",
            )?;
            h.published = octos_research::date::to_iso(field(r, "date"));
            Some(h)
        })
        .collect();
    Ok(ProviderOut {
        hits,
        answer,
        ..Default::default()
    })
}

fn parse_you(text: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "You.com")?;
    let hits = data["results"]["web"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let snippet = match field(r, "description") {
                "" => r["snippets"][0].as_str().unwrap_or(""),
                d => d,
            };
            hit(field(r, "url"), field(r, "title"), snippet, "you")
        })
        .collect();
    Ok(ProviderOut {
        hits,
        ..Default::default()
    })
}

fn parse_keenable(text: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "Keenable")?;
    let hits = data["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let snippet = match field(r, "snippet") {
                "" => field(r, "description"),
                s => s,
            };
            let mut h = hit(field(r, "url"), field(r, "title"), snippet, "keenable")?;
            h.published = octos_research::date::to_iso(field(r, "published_at"));
            Some(h)
        })
        .collect();
    Ok(ProviderOut {
        hits,
        ..Default::default()
    })
}

fn agent_reach_cooldown() -> &'static Mutex<Option<Instant>> {
    static COOLDOWN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    COOLDOWN.get_or_init(|| Mutex::new(None))
}

pub(crate) fn agent_reach_cooldown_remaining() -> Option<Duration> {
    let mut guard = agent_reach_cooldown().lock().ok()?;
    let until = (*guard)?;
    let now = Instant::now();
    if until > now {
        Some(until - now)
    } else {
        *guard = None;
        None
    }
}

pub(crate) fn set_agent_reach_cooldown(duration: Duration) {
    if let Ok(mut guard) = agent_reach_cooldown().lock() {
        *guard = Some(Instant::now() + duration);
    }
}

fn agent_reach_search_url(base: &str) -> std::result::Result<String, String> {
    let trimmed = base.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("invalid AGENT_REACH_URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("AGENT_REACH_URL must use http:// or https://".to_string());
    }
    if trimmed.ends_with("/v1/search") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}/v1/search"))
    }
}

fn parse_agent_reach(text: &str, channel: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "AgentReach")?;
    if data.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = data["error"]["code"].as_str().unwrap_or("UPSTREAM_BROKEN");
        let msg = data["error"]["message"]
            .as_str()
            .unwrap_or("Agent Reach search failed");
        return Err(format!("{code}: {msg}"));
    }
    let backend = data
        .get("backend")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(channel);
    let hits = data["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let raw_text = field(item, "text");
            let snippet = octos_research::text::truncate_chars(raw_text, 500, "...");
            let mut h = hit(
                field(item, "url"),
                field(item, "title"),
                &snippet,
                "agent_reach",
            )?;
            h.published = octos_research::date::to_iso(field(item, "published_at"));
            let author = field(item, "author").trim();
            if !author.is_empty() {
                h.source = Some(author.to_string());
            } else {
                h.source = Some(channel.to_string());
            }
            h.engines = vec![format!("{channel}:{backend}")];
            Some(h)
        })
        .collect();
    Ok(ProviderOut {
        hits,
        ..Default::default()
    })
}

fn parse_perplexity(text: &str) -> std::result::Result<ProviderOut, String> {
    let data = parse_json(text, "Perplexity")?;
    let answer = data["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let mut hits: Vec<SearchHit> = data["search_results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let mut h = hit(field(r, "url"), field(r, "title"), "", "perplexity")?;
            h.published = octos_research::date::to_iso(field(r, "date"));
            Some(h)
        })
        .collect();
    if hits.is_empty() {
        hits = data["citations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| hit(c.as_str()?, "", "", "perplexity"))
            .collect();
    }
    Ok(ProviderOut {
        hits,
        answer,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ddg_html_results() {
        let html = r##"
        <div class="result">
          <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fdocs">Example &amp; Docs</a>
          <a class="result__snippet" href="#">Fast <b>Rust</b> documentation.</a>
        </div>
        "##;
        let hits = parse_ddg_results(html, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "Example & Docs");
        assert_eq!(hits[0].1, "https://example.com/docs");
        assert_eq!(hits[0].2, "Fast Rust documentation.");
    }

    #[test]
    fn quota_and_keenable_objective_helpers() {
        assert!(is_quota_or_rate_limit_error(
            "Tavily HTTP 429: rate limit exceeded"
        ));
        assert!(is_quota_or_rate_limit_error("配额已耗尽"));
        assert!(!is_quota_or_rate_limit_error("connection reset"));

        let body = keenable_body("rust async", 5, None, Some("  Find tokio runtime docs  "));
        assert_eq!(body["objective"], "Find tokio runtime docs");
        let no_obj = keenable_body("rust async", 5, None, Some("   "));
        assert!(no_obj.get("objective").is_none());
    }

    #[test]
    fn agent_reach_url_channel_parsing_and_response_decoding() {
        assert_eq!(
            agent_reach_search_url("http://10.145.201.210:8024/").unwrap(),
            "http://10.145.201.210:8024/v1/search"
        );
        assert_eq!(
            agent_reach_search_url("http://10.145.201.210:8024/v1/search").unwrap(),
            "http://10.145.201.210:8024/v1/search"
        );
        assert!(agent_reach_search_url("ftp://10.145.201.210:8024").is_err());

        assert_eq!(
            parse_explicit_engine("agent_reach"),
            Some((Provider::AgentReach, None))
        );
        assert_eq!(
            parse_explicit_engine("agent_reach:github"),
            Some((Provider::AgentReach, Some("github".into())))
        );
        assert_eq!(parse_explicit_engine("agent_reach:bad/ch"), None);

        let payload = r#"{
            "schema_version": 1,
            "ok": true,
            "channel": "web",
            "action": "search",
            "backend": "exa",
            "items": [{
                "title": "Tokio Runtime",
                "url": "https://docs.rs/tokio/latest/tokio/runtime/",
                "author": "tokio-rs",
                "published_at": "2026-10-01T00:00:00Z",
                "text": "Asynchronous runtime for Rust."
            }]
        }"#;
        let out = parse_agent_reach(payload, "web").unwrap();
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].provider, "agent_reach");
        assert_eq!(out.hits[0].title, "Tokio Runtime");
        assert_eq!(out.hits[0].engines, vec!["web:exa"]);
        assert_eq!(out.hits[0].source.as_deref(), Some("tokio-rs"));

        let err_payload =
            r#"{"ok":false,"error":{"code":"RATE_LIMITED","message":"429 too many requests"}}"#;
        let err = parse_agent_reach(err_payload, "web").err().unwrap();
        assert!(is_quota_or_rate_limit_error(&err));

        let planned = plan::plan(&PlanInput {
            metasearch: true,
            searxng_configured: true,
            agent_reach_configured: true,
            keyed: vec![Provider::Tavily],
            ..Default::default()
        });
        assert_eq!(
            planned,
            vec![
                Provider::Metasearch,
                Provider::Searxng,
                Provider::AgentReach,
                Provider::Tavily
            ]
        );
    }

    #[test]
    fn configured_search_engines_excludes_unconfigured_paid_providers() {
        let engines = configured_search_engines();
        for paid in [
            (Provider::Serper, "SERPER_API_KEY"),
            (Provider::Tavily, "TAVILY_API_KEY"),
            (Provider::Exa, "EXA_API_KEY"),
            (Provider::Brave, "BRAVE_API_KEY"),
            (Provider::You, "YDC_API_KEY"),
            (Provider::Keenable, "KEENABLE_API_KEY"),
            (Provider::Perplexity, "PERPLEXITY_API_KEY"),
        ] {
            if env_nonempty(paid.1).is_none() {
                assert!(
                    !is_provider_configured(paid.0),
                    "unconfigured {} must not report configured",
                    paid.0.id()
                );
                assert!(
                    !engines.iter().any(|e| e == paid.0.id()),
                    "unconfigured {} must not appear in configured_search_engines()",
                    paid.0.id()
                );
            }
        }
        assert!(engines.iter().any(|e| e == "gdelt"));
        assert!(engines.iter().any(|e| e == "google_news_rss"));
    }

    #[tokio::test]
    async fn explicit_engine_error_or_empty_never_switches_to_other_providers() {
        let make_opts = |allow_serp: bool| SearchOptions {
            filters: Filters::new(Vec::new(), None, Vec::new(), Vec::new(), None).unwrap(),
            query_by_lang: BTreeMap::new(),
            region: None,
            category: Category::Auto,
            allow_serp_scrape: allow_serp,
            now: Utc::now(),
        };
        let opts = make_opts(true);
        // Unknown explicit engine must return an error without falling through to metasearch/searxng.
        let unknown = search_round(&opts, Some("nonexistent_engine"), "rust", None, 3, None).await;
        assert!(unknown.tried.is_empty());
        assert!(unknown.hits.is_empty());
        assert!(
            unknown
                .errors
                .iter()
                .any(|e| e.contains("unknown search_engine"))
        );

        // Disabled explicit SERP engine must also return immediately without falling through.
        let no_serp = make_opts(false);
        let disabled = search_round(&no_serp, Some("duckduckgo"), "rust", None, 3, None).await;
        assert!(disabled.tried.is_empty());
        assert!(disabled.hits.is_empty());
        assert!(disabled.errors.iter().any(|e| e.contains("disabled")));

        // Configured explicit `agent_reach` in cooldown must NEVER fall through to `searxng` or `metasearch`.
        set_agent_reach_cooldown(Duration::from_secs(5));
        if is_provider_configured(Provider::AgentReach) {
            let ar = search_round(&opts, Some("agent_reach"), "rust", None, 3, None).await;
            assert!(!ar.tried.iter().any(|p| p == "searxng" || p == "metasearch"));
        }
        set_agent_reach_cooldown(Duration::from_secs(0));
    }

    fn mock_hits(prefix: &str, n: usize) -> Vec<SearchHit> {
        (0..n)
            .map(|i| SearchHit {
                url: format!("https://example.com/{prefix}/{i}"),
                title: format!("{prefix} {i}"),
                provider: "searxng".to_string(),
                ..Default::default()
            })
            .collect()
    }

    fn boxed<F>(
        f: F,
    ) -> futures::future::BoxFuture<'static, (Provider, std::result::Result<ProviderOut, String>)>
    where
        F: std::future::Future<Output = (Provider, std::result::Result<ProviderOut, String>)>
            + Send
            + 'static,
    {
        Box::pin(f)
    }

    #[tokio::test]
    async fn filled_batch_cancels_slow_stragglers_once_count_is_met() {
        struct DropProbe(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = dropped.clone();
        let slow = async move {
            let _probe = DropProbe(flag);
            tokio::time::sleep(Duration::from_secs(30)).await;
            (
                Provider::Metasearch,
                Ok(ProviderOut {
                    hits: mock_hits("meta", 5),
                    ..Default::default()
                }),
            )
        };
        let fast = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            (
                Provider::Searxng,
                Ok(ProviderOut {
                    hits: mock_hits("sx", 5),
                    ..Default::default()
                }),
            )
        };

        let mut out = RoundOut::default();
        tokio::time::timeout(
            Duration::from_secs(2),
            collect_finished(vec![boxed(slow), boxed(fast)], Some((5, false)), &mut out),
        )
        .await
        .expect("batch must not wait for the 30s straggler once 5 hits arrive");

        assert_eq!(out.hits.len(), 5);
        assert_eq!(out.providers, vec!["searxng"]);
        assert_eq!(out.errors.len(), 0);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn partial_batch_keeps_awaiting_and_unlimited_waits_for_all() {
        let fast = async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            (
                Provider::Searxng,
                Ok(ProviderOut {
                    hits: mock_hits("sx", 2),
                    ..Default::default()
                }),
            )
        };
        let slow = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            (
                Provider::Metasearch,
                Ok(ProviderOut {
                    hits: mock_hits("meta", 3),
                    ..Default::default()
                }),
            )
        };

        let mut partial = RoundOut::default();
        collect_finished(
            vec![boxed(fast), boxed(slow)],
            Some((5, false)),
            &mut partial,
        )
        .await;
        assert_eq!(partial.hits.len(), 5);
        assert_eq!(partial.providers.len(), 2);

        let fast_again = async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            (
                Provider::Searxng,
                Ok(ProviderOut {
                    hits: mock_hits("sx2", 5),
                    ..Default::default()
                }),
            )
        };
        let slow_again = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            (
                Provider::Metasearch,
                Ok(ProviderOut {
                    hits: mock_hits("meta2", 3),
                    ..Default::default()
                }),
            )
        };
        let mut all = RoundOut::default();
        collect_finished(vec![boxed(fast_again), boxed(slow_again)], None, &mut all).await;
        assert_eq!(all.hits.len(), 8);
        assert_eq!(all.providers.len(), 2);
    }

    #[test]
    fn enough_hits_requires_non_reference_results_for_general_queries() {
        let mut reference: Vec<SearchHit> = mock_hits("ref", 5)
            .into_iter()
            .map(|mut h| {
                h.provider = octos_research::metasearch::PROVIDER_ID.to_string();
                h.engines = vec!["wikipedia".to_string()];
                h
            })
            .collect();
        assert!(!has_enough_hits(&reference, 5, false));
        assert!(has_enough_hits(&reference, 5, true));
        reference.push(mock_hits("web", 1).pop().unwrap());
        assert!(has_enough_hits(&reference, 5, false));
        assert!(!has_enough_hits(&mock_hits("few", 4), 5, true));
    }
}
