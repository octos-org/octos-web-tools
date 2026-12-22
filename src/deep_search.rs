use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use eyre::{Result, bail};
use futures::stream::{self, StreamExt};
use octos_research::extract::PageMeta;
use octos_research::item::{ItemsDocument, ResearchItem, SkippedUrl, SummaryKind};
use octos_research::{DomainCap, OneOrMany, SearchHit};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::crawl::normalize_url;
use crate::fetch;
use crate::search::{self, SearchOptions, push_unique};
use crate::workspace;

const READ_CONCURRENCY: usize = 8;
const MAX_HEADLINE_SOURCES: usize = 12;
const INLINE_PREVIEW_CHARS: usize = 2_000;

#[derive(Debug, Clone, Deserialize)]
pub struct DeepSearchArgs {
    pub query: String,
    #[serde(default = "default_depth")]
    pub depth: u8,
    #[serde(default = "default_max_results", alias = "count")]
    pub max_results: u8,
    #[serde(default = "default_max_chars_per_page")]
    pub max_chars_per_page: usize,
    /// `index` (default), `report`, or `items`.
    #[serde(default)]
    pub output: Option<String>,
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
    pub max_per_domain: Option<usize>,
    #[serde(default)]
    pub domains_allow: Vec<String>,
    #[serde(default)]
    pub domains_deny: Vec<String>,
    /// `auto` (default) or `off`.
    #[serde(default)]
    pub render: Option<String>,
    #[serde(default)]
    pub search_engine: Option<String>,
    #[serde(default)]
    pub objective: Option<String>,
    /// Optional explicit follow-up queries (used by `workflow_driver` after `plan` phase).
    #[serde(default)]
    pub extra_queries: Vec<String>,
    /// Optional workspace-relative output directory (default: `research/<slug>`).
    #[serde(default)]
    pub output_dir: Option<String>,
}

fn default_depth() -> u8 {
    2
}

fn default_max_results() -> u8 {
    8
}

fn default_max_chars_per_page() -> usize {
    20_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSource {
    pub index: usize,
    pub url: String,
    pub title: String,
    pub source: String,
    pub lang: Option<String>,
    pub published: Option<String>,
    pub file: Option<String>,
    pub headline_only: bool,
    pub preview: String,
    pub full_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepSearchCorpus {
    pub query: String,
    pub slug: String,
    pub rel_dir: String,
    pub items_rel_path: String,
    pub queries_used: Vec<String>,
    pub providers: Vec<String>,
    pub tried: Vec<String>,
    pub notes: Vec<String>,
    pub initial_answer: String,
    pub sources: Vec<SavedSource>,
    pub failed_files: Vec<String>,
    pub skipped_count: usize,
}

#[derive(Debug, Clone)]
struct ExtractedLink {
    url: String,
    anchor: String,
}

struct ReadPage {
    final_url: String,
    text: String,
    meta: PageMeta,
    links: Vec<ExtractedLink>,
    rendered: bool,
    fetched_at: String,
}

impl ReadPage {
    fn canonical_url(&self) -> String {
        octos_research::urls::canonicalize(
            self.meta.canonical.as_deref().unwrap_or(&self.final_url),
        )
    }

    fn from_shared(p: octos_research::reader::ReadPage) -> Self {
        let links = if p.html.is_empty() {
            Vec::new()
        } else {
            extract_links_from_html(&p.html, &p.final_url)
        };
        Self {
            final_url: p.final_url,
            text: p.text,
            meta: p.meta,
            links,
            rendered: p.rendered,
            fetched_at: p.fetched_at,
        }
    }
}

struct CitedSource {
    hit: SearchHit,
    page: ReadPage,
}

struct SearchLog {
    hits: Vec<SearchHit>,
    queries_used: Vec<String>,
    providers: Vec<String>,
    tried: Vec<String>,
    notes: Vec<String>,
    errors: Vec<String>,
    initial_answer: String,
    dump: String,
}

impl SearchLog {
    fn new(query: &str) -> Self {
        Self {
            hits: Vec::new(),
            queries_used: Vec::new(),
            providers: Vec::new(),
            tried: Vec::new(),
            notes: Vec::new(),
            errors: Vec::new(),
            initial_answer: String::new(),
            dump: format!("# Search Results: {query}\n\n"),
        }
    }

    fn record(&mut self, q: &str, lang: Option<&str>, r: search::RoundOut) {
        let label = match lang {
            Some(l) => format!("{q} [{l}]"),
            None => q.to_string(),
        };
        push_unique(&mut self.queries_used, label.clone());
        for p in r.providers {
            push_unique(&mut self.providers, p);
        }
        for t in r.tried {
            push_unique(&mut self.tried, t);
        }
        for n in r.notes {
            push_unique(&mut self.notes, n);
        }
        self.errors.extend(r.errors);
        if !r.answer.is_empty() {
            if !self.initial_answer.is_empty() {
                self.initial_answer.push_str("\n\n");
            }
            self.initial_answer.push_str(&r.answer);
        }
        self.dump.push_str(&format!("## Query: {label}\n\n"));
        for (idx, h) in r.hits.iter().enumerate() {
            self.dump
                .push_str(&format!("{}. **{}**\n   {}\n", idx + 1, h.title, h.url));
            if !h.snippet.is_empty() {
                self.dump.push_str(&format!("   {}\n", h.snippet));
            }
            self.dump.push('\n');
        }
        self.hits.extend(r.hits);
    }
}

struct ReadState {
    sources: Vec<CitedSource>,
    unread: Vec<SearchHit>,
    failed: Vec<(String, octos_research::ReadError)>,
    skipped: Vec<SkippedUrl>,
    cap: DomainCap,
    seen_canonical: HashSet<String>,
}

/// Execute multi-round search + parallel polite page reading + reference chasing + site crawl,
/// saving full artifacts under `<workspace>/<rel_dir>/` and returning the structured corpus.
pub async fn collect_corpus(
    workspace_root: &Path,
    args: &DeepSearchArgs,
    allow_private: bool,
) -> Result<DeepSearchCorpus> {
    let query = args.query.trim();
    if query.is_empty() {
        bail!("query must not be empty");
    }
    let depth = args.depth.clamp(1, 3);
    let max_results = args.max_results.clamp(1, 20);
    let max_chars = args.max_chars_per_page.clamp(1_000, 200_000);
    let max_rounds: usize = match depth {
        1 => 1,
        2 => 3,
        _ => 5,
    };
    let max_pages = match depth {
        1 => 10usize,
        2 => 30usize,
        _ => 50usize,
    };
    let render = !matches!(
        args.render
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("off" | "never" | "false" | "0")
    );

    let opts = SearchOptions::parse(
        &args.lang,
        &args.query_by_lang,
        args.region.as_deref(),
        args.since.as_deref(),
        args.category.as_deref(),
        args.domains_allow.clone(),
        args.domains_deny.clone(),
        args.max_per_domain,
    )?;

    let slug = workspace::slugify(query);
    let rel_dir = args
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("research/{slug}"));
    workspace::resolve_dir_inside(workspace_root, &rel_dir)?;

    let langs = opts.search_langs(query);
    let mut log = SearchLog::new(query);

    // Round 1: initial query across requested languages.
    for lang in &langs {
        let q = opts.query_for(query, lang.as_deref());
        let round = search::search_round(
            &opts,
            args.search_engine.as_deref(),
            q,
            lang.as_deref(),
            max_results,
            args.objective.as_deref(),
        )
        .await;
        log.record(q, lang.as_deref(), round);
    }

    // Rounds 2+: explicit extra_queries (from workflow plan) or heuristic follow-up angles.
    let follow_ups: Vec<String> = if !args.extra_queries.is_empty() {
        args.extra_queries
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .take(
                max_rounds
                    .saturating_sub(1)
                    .max(args.extra_queries.len().min(8)),
            )
            .collect()
    } else if depth >= 2 && !log.hits.is_empty() {
        generate_follow_up_queries(query, &log.initial_answer, depth)
            .into_iter()
            .take(max_rounds.saturating_sub(1))
            .collect()
    } else {
        Vec::new()
    };

    let mut topic_seed_texts: Vec<String> = vec![query.to_string()];
    topic_seed_texts.extend(args.query_by_lang.values().cloned());
    topic_seed_texts.extend(follow_ups.iter().cloned());
    let topic_tokens = extract_topic_tokens(&topic_seed_texts);

    for fq in follow_ups {
        for lang in select_langs_for_query(&fq, &langs) {
            let round = search::search_round(
                &opts,
                args.search_engine.as_deref(),
                &fq,
                lang.as_deref(),
                max_results,
                args.objective.as_deref(),
            )
            .await;
            log.record(&fq, lang.as_deref(), round);
        }
    }

    if !log.errors.is_empty() {
        log.dump.push_str("## Provider notes\n\n");
        for e in &log.errors {
            log.dump.push_str(&format!("- {e}\n"));
        }
    }
    workspace::write_atomic(
        workspace_root,
        &format!("{rel_dir}/_search_results.md"),
        log.dump.as_bytes(),
    )?;

    if log.hits.is_empty() {
        return Ok(DeepSearchCorpus {
            query: query.to_string(),
            slug,
            rel_dir: rel_dir.clone(),
            items_rel_path: format!("{rel_dir}/items.json"),
            queries_used: log.queries_used,
            providers: log.providers,
            tried: log.tried,
            notes: log.notes,
            initial_answer: log.initial_answer,
            sources: Vec::new(),
            failed_files: Vec::new(),
            skipped_count: 0,
        });
    }

    // Apply filters + interleave languages so every requested language gets page budget.
    let (kept, skipped) = opts.filters.apply(log.hits);
    let kept = octos_research::filter::interleave_by(kept, |h| {
        h.lang
            .as_deref()
            .map(octos_research::lang::primary)
            .unwrap_or_default()
    });

    let reader = fetch::build_reader(render, true, allow_private);
    let mut st = ReadState {
        sources: Vec::new(),
        unread: Vec::new(),
        failed: Vec::new(),
        skipped,
        cap: DomainCap::new(opts.filters.max_per_domain),
        seen_canonical: HashSet::new(),
    };

    // Optional robots.txt pre-partition so disallowed links become headline-only sources.
    let robots_futs: Vec<_> = kept.iter().map(|h| reader.robots_allows(&h.url)).collect();
    let decisions: Vec<std::result::Result<Option<std::time::Duration>, String>> =
        stream::iter(robots_futs)
            .buffered(READ_CONCURRENCY)
            .collect()
            .await;
    let mut readable = Vec::new();
    for (h, d) in kept.into_iter().zip(decisions) {
        match d {
            Ok(_) => readable.push(h),
            Err(reason) => {
                st.skipped.push(SkippedUrl::new(h.url.clone(), reason));
                st.unread.push(h);
            }
        }
    }

    let to_read: Vec<SearchHit> = readable.into_iter().take(max_pages).collect();
    let mut seen_urls: HashSet<String> = to_read
        .iter()
        .filter_map(|h| normalize_url(&h.url))
        .collect();
    read_into(&reader, &opts, to_read, &mut st).await;

    // Reference chasing (depth >= 2): topic-relevant links cited by >= 2 read pages.
    if depth >= 2 {
        let mut link_counts: HashMap<String, (u32, String)> = HashMap::new();
        for s in &st.sources {
            for link in &s.page.links {
                if let Some(norm) = normalize_url(&link.url)
                    && !seen_urls.contains(&norm)
                {
                    let entry = link_counts
                        .entry(link.url.clone())
                        .or_insert_with(|| (0, link.anchor.clone()));
                    entry.0 += 1;
                    if entry.1.is_empty() && !link.anchor.is_empty() {
                        entry.1.clone_from(&link.anchor);
                    }
                }
            }
        }
        let chase_limit = if depth == 2 { 5 } else { 10 };
        let mut ranked: Vec<(String, u32, String)> = link_counts
            .into_iter()
            .map(|(u, (c, a))| (u, c, a))
            .collect();
        ranked.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        let chase_urls: Vec<String> = ranked
            .into_iter()
            .filter(|(u, c, anchor)| {
                *c >= 2
                    && !is_non_content_url(u)
                    && !is_portal_crawl_host(u)
                    && link_matches_topic(u, anchor, &topic_tokens)
                    && opts.filters.check_domain(u).is_ok()
            })
            .take(chase_limit)
            .map(|(u, _, _)| u)
            .collect();
        if !chase_urls.is_empty() {
            for u in &chase_urls {
                if let Some(n) = normalize_url(u) {
                    seen_urls.insert(n);
                }
            }
            let chase_hits = chase_urls
                .into_iter()
                .map(|u| link_hit(u, "reference"))
                .collect();
            read_into(&reader, &opts, chase_hits, &mut st).await;
        }
    }

    // Site crawl on topic-relevant non-portal domains (depth >= 2).
    if depth >= 2 {
        let mut domain_links: HashMap<String, Vec<String>> = HashMap::new();
        for s in &st.sources {
            if is_portal_crawl_host(&s.page.final_url) {
                continue;
            }
            let internal =
                same_origin_links(&s.page.final_url, &s.page.links, &seen_urls, &topic_tokens);
            if internal.is_empty() {
                continue;
            }
            if let Ok(u) = Url::parse(&s.page.final_url) {
                let origin = u.origin().ascii_serialization();
                domain_links.entry(origin).or_default().extend(internal);
            }
        }
        for links in domain_links.values_mut() {
            let mut dedup = HashSet::new();
            links.retain(|l| normalize_url(l).is_some_and(|n| dedup.insert(n)));
        }
        let crawl_domains = if depth == 2 { 3 } else { 4 };
        let pages_per_domain = if depth == 2 { 3 } else { 4 };
        let mut ranked_domains: Vec<(String, Vec<String>)> = domain_links.into_iter().collect();
        ranked_domains.sort_by_key(|entry| std::cmp::Reverse(entry.1.len()));
        let to_crawl: Vec<String> = ranked_domains
            .into_iter()
            .take(crawl_domains)
            .flat_map(|(_, links)| links.into_iter().take(pages_per_domain))
            .filter(|u| opts.filters.check_domain(u).is_ok())
            .collect();
        if !to_crawl.is_empty() {
            for u in &to_crawl {
                if let Some(n) = normalize_url(u) {
                    seen_urls.insert(n);
                }
            }
            let crawl_hits = to_crawl
                .into_iter()
                .map(|u| link_hit(u, "site_crawl"))
                .collect();
            read_into(&reader, &opts, crawl_hits, &mut st).await;
        }
    }

    // Save read pages to disk with YAML front matter.
    let mut saved_sources: Vec<SavedSource> = Vec::new();
    let mut items: Vec<ResearchItem> = Vec::new();

    for (i, s) in st.sources.iter().enumerate() {
        let idx = i + 1;
        let filename = format!("{idx:02}_{}.md", workspace::host_slug(&s.page.final_url));
        let rel_file = format!("{rel_dir}/{filename}");
        let item = source_item(s, idx, false, &filename);
        let trimmed_text =
            octos_research::text::truncate_chars(&s.page.text, max_chars, "\n... (truncated)");
        let page_content = format!(
            "---\nurl: {}\nfetched_url: {}\ntitle: {}\nsource: {}\nlang: {}\npublished: {}\nrendered: {}\n---\n\n{}",
            item.url,
            one_line(&s.page.final_url),
            one_line(&item.title),
            one_line(&item.source),
            item.lang.as_deref().unwrap_or(""),
            item.published.as_deref().unwrap_or(""),
            item.rendered,
            trimmed_text
        );
        workspace::write_atomic(workspace_root, &rel_file, page_content.as_bytes())?;

        let meta_line = source_meta_line(&item);
        let preview = format!(
            "{meta_line}\n\n{}",
            octos_research::text::truncate_chars(
                &trimmed_text,
                INLINE_PREVIEW_CHARS,
                "\n... (truncated)"
            )
        );
        saved_sources.push(SavedSource {
            index: idx,
            url: item.url.clone(),
            title: item.title.clone(),
            source: item.source.clone(),
            lang: item.lang.clone(),
            published: item.published.clone(),
            file: Some(rel_file),
            headline_only: false,
            preview,
            full_text: format!("{meta_line}\n\n{trimmed_text}"),
        });
        items.push(item);
    }

    // Save error artifacts for failed fetches so failures are inspectable, not silently dropped.
    let mut failed_files = Vec::new();
    for (j, (url, err)) in st.failed.iter().enumerate() {
        let filename = format!("_err_{:02}_{}.md", j + 1, workspace::host_slug(url));
        let rel_file = format!("{rel_dir}/{filename}");
        let content = format!("---\nurl: {url}\nerror: {err}\n---\n");
        workspace::write_atomic(workspace_root, &rel_file, content.as_bytes())?;
        failed_files.push(format!("  - `{rel_file}` ({url}): {err}"));
    }

    // Headline-only sources for unread hits (robots or fetch failure).
    let headline_hits: Vec<SearchHit> = st
        .unread
        .iter()
        .filter(|h| !h.title.is_empty())
        .take(MAX_HEADLINE_SOURCES)
        .cloned()
        .collect();
    let read_count = saved_sources.len();
    for (j, hit) in headline_hits.iter().enumerate() {
        let idx = read_count + j + 1;
        let item = unread_item(hit, Some(idx), false);
        let mut preview = headline_meta_line(hit);
        if !hit.snippet.is_empty() {
            preview.push_str("\n\n");
            preview.push_str(&hit.snippet);
        }
        saved_sources.push(SavedSource {
            index: idx,
            url: item.url.clone(),
            title: item.title.clone(),
            source: item.source.clone(),
            lang: item.lang.clone(),
            published: item.published.clone(),
            file: None,
            headline_only: true,
            preview: preview.clone(),
            full_text: preview,
        });
        items.push(item);
    }

    // Write structured `items.json` (`octos.research.items.v1`).
    let items_rel_path = format!("{rel_dir}/items.json");
    let mut doc = ItemsDocument::new(query, opts.controls_json(render));
    if !log.notes.is_empty() {
        doc.note = Some(log.notes.join(" "));
    }
    doc.items = items;
    doc.skipped = st.skipped;
    doc.providers = log.providers.clone();
    doc.items_file = Some(items_rel_path.clone());
    let skipped_count = doc.skipped.len();
    let items_json = serde_json::to_string_pretty(&doc)?;
    workspace::write_atomic(workspace_root, &items_rel_path, items_json.as_bytes())?;

    Ok(DeepSearchCorpus {
        query: query.to_string(),
        slug,
        rel_dir,
        items_rel_path,
        queries_used: log.queries_used,
        providers: log.providers,
        tried: log.tried,
        notes: log.notes,
        initial_answer: log.initial_answer,
        sources: saved_sources,
        failed_files,
        skipped_count,
    })
}

/// Run a targeted follow-up search round for `follow_up_queries` and append any newly
/// read sources into `corpus` (preserving existing `[1..=N]` indices and files untouched).
/// Returns the number of newly added full-text sources.
pub async fn append_follow_up_corpus(
    workspace_root: &Path,
    corpus: &mut DeepSearchCorpus,
    args: &DeepSearchArgs,
    follow_up_queries: &[String],
    max_new_pages: usize,
    allow_private: bool,
) -> Result<usize> {
    if follow_up_queries.is_empty() || max_new_pages == 0 {
        return Ok(0);
    }
    let max_results = args.max_results.clamp(1, 20);
    let max_chars = args.max_chars_per_page.clamp(1_000, 200_000);
    let render = !matches!(
        args.render
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("off" | "never" | "false" | "0")
    );
    let opts = SearchOptions::parse(
        &args.lang,
        &args.query_by_lang,
        args.region.as_deref(),
        args.since.as_deref(),
        args.category.as_deref(),
        args.domains_allow.clone(),
        args.domains_deny.clone(),
        args.max_per_domain,
    )?;

    let langs = opts.search_langs(&corpus.query);
    let mut log = SearchLog::new(&corpus.query);
    for fq in follow_up_queries.iter().take(4) {
        let q = fq.trim();
        if q.is_empty() {
            continue;
        }
        for lang in select_langs_for_query(q, &langs) {
            let round = search::search_round(
                &opts,
                args.search_engine.as_deref(),
                q,
                lang.as_deref(),
                max_results,
                args.objective.as_deref(),
            )
            .await;
            log.record(q, lang.as_deref(), round);
        }
    }

    for q in log.queries_used {
        push_unique(&mut corpus.queries_used, q);
    }
    for p in log.providers {
        push_unique(&mut corpus.providers, p);
    }
    for t in log.tried {
        push_unique(&mut corpus.tried, t);
    }
    for n in log.notes {
        push_unique(&mut corpus.notes, n);
    }

    if log.hits.is_empty() {
        return Ok(0);
    }

    let (kept, skipped) = opts.filters.apply(log.hits);
    let kept = octos_research::filter::interleave_by(kept, |h| {
        h.lang
            .as_deref()
            .map(octos_research::lang::primary)
            .unwrap_or_default()
    });

    // Skip URLs already present in Round 1 so existing [1..=N] citations stay stable.
    let mut seen_canonical: HashSet<String> = corpus
        .sources
        .iter()
        .map(|s| octos_research::urls::dedup_key(&s.url))
        .collect();
    let mut fresh_hits = Vec::new();
    for h in kept {
        let key = octos_research::urls::dedup_key(&h.url);
        if seen_canonical.insert(key) {
            fresh_hits.push(h);
        }
    }
    if fresh_hits.is_empty() {
        return Ok(0);
    }

    let reader = fetch::build_reader(render, false, allow_private);
    let mut st = ReadState {
        sources: Vec::new(),
        unread: Vec::new(),
        failed: Vec::new(),
        skipped,
        cap: DomainCap::new(opts.filters.max_per_domain),
        seen_canonical: corpus
            .sources
            .iter()
            .map(|s| octos_research::urls::dedup_key(&s.url))
            .collect(),
    };

    let to_read: Vec<SearchHit> = fresh_hits.into_iter().take(max_new_pages).collect();
    read_into(&reader, &opts, to_read, &mut st).await;

    let mut new_items: Vec<ResearchItem> = Vec::new();
    let base_idx = corpus.sources.len();
    for (i, s) in st.sources.iter().enumerate() {
        let idx = base_idx + i + 1;
        let filename = format!("{idx:02}_{}.md", workspace::host_slug(&s.page.final_url));
        let rel_file = format!("{}/{filename}", corpus.rel_dir);
        let item = source_item(s, idx, false, &filename);
        let trimmed_text =
            octos_research::text::truncate_chars(&s.page.text, max_chars, "\n... (truncated)");
        let page_content = format!(
            "---\nurl: {}\nfetched_url: {}\ntitle: {}\nsource: {}\nlang: {}\npublished: {}\nrendered: {}\n---\n\n{}",
            item.url,
            one_line(&s.page.final_url),
            one_line(&item.title),
            one_line(&item.source),
            item.lang.as_deref().unwrap_or(""),
            item.published.as_deref().unwrap_or(""),
            item.rendered,
            trimmed_text
        );
        workspace::write_atomic(workspace_root, &rel_file, page_content.as_bytes())?;

        let meta_line = source_meta_line(&item);
        let preview = format!(
            "{meta_line}\n\n{}",
            octos_research::text::truncate_chars(
                &trimmed_text,
                INLINE_PREVIEW_CHARS,
                "\n... (truncated)"
            )
        );
        corpus.sources.push(SavedSource {
            index: idx,
            url: item.url.clone(),
            title: item.title.clone(),
            source: item.source.clone(),
            lang: item.lang.clone(),
            published: item.published.clone(),
            file: Some(rel_file),
            headline_only: false,
            preview,
            full_text: format!("{meta_line}\n\n{trimmed_text}"),
        });
        new_items.push(item);
    }

    corpus.skipped_count += st.skipped.len();
    if let Ok(full_items) = workspace::resolve_existing_file(workspace_root, &corpus.items_rel_path)
        && let Ok(text) = std::fs::read_to_string(&full_items)
        && let Ok(mut doc) = serde_json::from_str::<ItemsDocument>(&text)
    {
        doc.items.extend(new_items);
        doc.skipped.extend(st.skipped);
        doc.providers = corpus.providers.clone();
        if let Ok(updated) = serde_json::to_vec_pretty(&doc) {
            let _ = workspace::write_atomic(workspace_root, &corpus.items_rel_path, &updated);
        }
    }

    Ok(st.sources.len())
}

/// Entrypoint for the deterministic `deep_search` MCP tool.
pub async fn run_deep_search(
    workspace_root: &Path,
    args: DeepSearchArgs,
    allow_private: bool,
) -> Result<String> {
    let items_mode = match args.output.as_deref().map(str::trim) {
        None | Some("") | Some("index") | Some("report") => false,
        Some("items") => true,
        Some(other) => bail!("invalid output `{other}` (use `index`, `report`, or `items`)"),
    };

    let corpus = collect_corpus(workspace_root, &args, allow_private).await?;
    if corpus.sources.is_empty() {
        let mut msg = octos_research::no_results_message(&corpus.query, &corpus.tried);
        for n in &corpus.notes {
            msg.push_str(&format!("Note: {n}\n"));
        }
        if !corpus.failed_files.is_empty() {
            msg.push_str(&format!(
                "\nFailed fetches ({}):\n{}\n",
                corpus.failed_files.len(),
                corpus.failed_files.join("\n")
            ));
        }
        return Ok(msg);
    }

    if items_mode {
        let full = workspace::resolve_existing_file(workspace_root, &corpus.items_rel_path)?;
        return Ok(std::fs::read_to_string(full)?);
    }

    let read_count = corpus.sources.iter().filter(|s| !s.headline_only).count();
    let mut out = format!(
        "# Deep Search: {}\n\nSaved {read_count} read source(s) (+ {} headline-only) across {} search round(s) to `{}/`.\nStructured items: `{}`\nProviders: {}\n\n",
        corpus.query,
        corpus.sources.len() - read_count,
        corpus.queries_used.len(),
        corpus.rel_dir,
        corpus.items_rel_path,
        corpus.providers.join(", ")
    );
    if !corpus.initial_answer.is_empty() {
        out.push_str(&format!(
            "## Provider Overview\n\n{}\n\n",
            corpus.initial_answer
        ));
    }
    out.push_str("## Sources\n\n");
    for s in &corpus.sources {
        let loc = match &s.file {
            Some(f) => format!("`{f}`"),
            None => "_headline only_".to_string(),
        };
        out.push_str(&format!(
            "### [{}] {} ({loc})\n{}\n\n---\n\n",
            s.index, s.url, s.preview
        ));
    }
    if !corpus.failed_files.is_empty() {
        out.push_str(&format!(
            "{} source(s) failed to fetch (error artifacts saved):\n{}\n\n",
            corpus.failed_files.len(),
            corpus.failed_files.join("\n")
        ));
    }
    for n in &corpus.notes {
        out.push_str(&format!("Note: {n}\n"));
    }
    out.push_str(
        "Use `read_file` on specific saved `.md` files, or call `workflow_run` (`driver: \"web-tools\"`, `workflow: \"synthesize_research\"`) for map-reduce synthesis.\n",
    );
    Ok(out)
}

async fn read_into(
    reader: &octos_research::reader::Reader,
    opts: &SearchOptions,
    hits: Vec<SearchHit>,
    st: &mut ReadState,
) {
    let yt_via_agent_reach = crate::youtube::configured_agent_reach_url().is_some();
    let urls: Vec<String> = hits.iter().map(|h| h.url.clone()).collect();
    let read_futs: Vec<_> = urls
        .iter()
        .map(|u| async move {
            if yt_via_agent_reach && crate::youtube::is_youtube_video_url(u) {
                crate::youtube::fetch_transcript(u, None)
                    .await
                    .map(ReadPage::from_shared)
            } else {
                reader.read(u).await.map(ReadPage::from_shared)
            }
        })
        .collect();
    let results: Vec<std::result::Result<ReadPage, octos_research::ReadError>> =
        stream::iter(read_futs)
            .buffered(READ_CONCURRENCY)
            .collect()
            .await;

    for (hit, res) in hits.into_iter().zip(results) {
        match res {
            Ok(page) => {
                let canonical = page.canonical_url();
                let key = octos_research::urls::dedup_key(&canonical);
                if !st.seen_canonical.insert(key) {
                    continue;
                }
                let lang = page.meta.lang.as_deref().or(hit.lang.as_deref());
                let pub_date = page.meta.published.as_deref().or(hit.published.as_deref());
                if let Err(reason) = opts.filters.check(&canonical, lang, pub_date) {
                    st.skipped.push(SkippedUrl::new(canonical, reason));
                    continue;
                }
                if !st.cap.admit(&canonical) {
                    st.skipped
                        .push(SkippedUrl::new(canonical, "per_domain_cap"));
                    continue;
                }
                st.sources.push(CitedSource { hit, page });
            }
            Err(err) => {
                st.skipped.push(SkippedUrl::read_failed(&hit.url, &err));
                st.failed.push((hit.url.clone(), err));
                st.unread.push(hit);
            }
        }
    }
}

fn link_hit(url: String, provider: &str) -> SearchHit {
    SearchHit {
        url,
        provider: provider.to_string(),
        ..Default::default()
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("---", "—")
}

fn source_item(s: &CitedSource, citation: usize, cited: bool, file: &str) -> ResearchItem {
    let canonical = s.page.canonical_url();
    let domain = octos_research::urls::domain_of(&canonical).unwrap_or_default();
    let title = s
        .page
        .meta
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .or_else(|| (!s.hit.title.is_empty()).then(|| s.hit.title.clone()))
        .unwrap_or_else(|| canonical.clone());
    let source = s
        .page
        .meta
        .site_name
        .clone()
        .filter(|t| !t.trim().is_empty())
        .or_else(|| s.hit.source.clone())
        .unwrap_or_else(|| domain.clone());
    let summary = octos_research::item::extractive_summary(&s.page.text, 400);
    ResearchItem {
        url: canonical,
        title,
        source,
        domain,
        lang: s.page.meta.lang.clone().or_else(|| s.hit.lang.clone()),
        published: s
            .page
            .meta
            .published
            .clone()
            .or_else(|| s.hit.published.clone()),
        summary_kind: if summary.is_empty() {
            SummaryKind::None
        } else {
            SummaryKind::Extractive
        },
        summary,
        snippet: s
            .page
            .meta
            .excerpt
            .clone()
            .unwrap_or_else(|| s.hit.snippet.clone()),
        fetched_at: Some(s.page.fetched_at.clone()),
        provider: s.hit.provider.clone(),
        engines: s.hit.engines.clone(),
        score: s.hit.score,
        kind: s.hit.kind,
        read: true,
        rendered: s.page.rendered,
        citation: Some(citation),
        cited,
        file: Some(file.to_string()),
    }
}

fn unread_item(hit: &SearchHit, citation: Option<usize>, cited: bool) -> ResearchItem {
    let canonical = octos_research::urls::canonicalize(&hit.url);
    let domain = octos_research::urls::domain_of(&canonical).unwrap_or_default();
    let summary = hit.snippet.clone();
    ResearchItem {
        url: canonical,
        title: hit.title.clone(),
        source: hit.source.clone().unwrap_or_else(|| domain.clone()),
        domain,
        lang: hit.lang.clone(),
        published: hit.published.clone(),
        summary_kind: if summary.is_empty() {
            SummaryKind::None
        } else {
            SummaryKind::Snippet
        },
        summary,
        snippet: hit.snippet.clone(),
        fetched_at: None,
        provider: hit.provider.clone(),
        engines: hit.engines.clone(),
        score: hit.score,
        kind: hit.kind,
        read: false,
        rendered: false,
        citation,
        cited,
        file: None,
    }
}

fn source_meta_line(item: &ResearchItem) -> String {
    let mut parts = vec![one_line(&item.title), one_line(&item.source)];
    if let Some(p) = item.published.as_deref().filter(|s| !s.is_empty()) {
        parts.push(p.to_string());
    }
    if let Some(l) = item.lang.as_deref().filter(|s| !s.is_empty()) {
        parts.push(l.to_string());
    }
    format!("_{}_", parts.join(" · "))
}

fn headline_meta_line(hit: &SearchHit) -> String {
    let mut parts = vec![one_line(&hit.title)];
    if let Some(s) = hit.source.as_deref().filter(|s| !s.is_empty()) {
        parts.push(one_line(s));
    }
    if let Some(p) = hit.published.as_deref().filter(|s| !s.is_empty()) {
        parts.push(p.to_string());
    }
    parts.push("headline only".to_string());
    format!("_{}_", parts.join(" · "))
}

fn extract_links_from_html(html: &str, base_url: &str) -> Vec<ExtractedLink> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let doc = Html::parse_document(html);
    let Ok(sel) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for el in doc.select(&sel) {
        let Some(href) = el.value().attr("href") else {
            continue;
        };
        if let Ok(resolved) = base.join(href.trim())
            && matches!(resolved.scheme(), "http" | "https")
        {
            let url = resolved.to_string();
            if seen.insert(url.clone()) {
                let anchor = el
                    .text()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(ExtractedLink { url, anchor });
            }
        }
    }
    out
}

fn same_origin_links(
    page_url: &str,
    links: &[ExtractedLink],
    seen: &HashSet<String>,
    topic_tokens: &[String],
) -> Vec<String> {
    let Ok(base) = Url::parse(page_url) else {
        return Vec::new();
    };
    let origin = base.origin().ascii_serialization();
    links
        .iter()
        .filter(|l| {
            let Ok(u) = Url::parse(&l.url) else {
                return false;
            };
            u.origin().ascii_serialization() == origin
                && !is_non_content_url(&l.url)
                && !octos_research::urls::is_account_link(&l.url)
                && link_matches_topic(&l.url, &l.anchor, topic_tokens)
                && normalize_url(&l.url).is_some_and(|n| !seen.contains(&n))
        })
        .map(|l| l.url.clone())
        .collect()
}

fn is_portal_crawl_host(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = u.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    const PORTAL_SUFFIXES: &[&str] = &[
        "wikipedia.org",
        "wikimedia.org",
        "wiktionary.org",
        "yahoo.com",
        "cnn.com",
        "stockanalysis.com",
        "marketwatch.com",
        "barrons.com",
        "google.com",
        "baidu.com",
        "zhihu.com",
        "youtube.com",
        "reddit.com",
        "x.com",
        "twitter.com",
        "facebook.com",
        "linkedin.com",
        "instagram.com",
        "sec.gov",
    ];
    PORTAL_SUFFIXES
        .iter()
        .any(|suf| host == *suf || host.ends_with(&format!(".{suf}")))
}

fn is_non_content_url(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    const EXTENSIONS: &[&str] = &[
        ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".css", ".js", ".zip", ".tar",
        ".gz", ".mp4", ".mp3", ".woff", ".woff2", ".ttf",
    ];
    if EXTENSIONS.iter().any(|e| lower.ends_with(e)) {
        return true;
    }
    if let Ok(u) = Url::parse(raw) {
        let p = u.path().trim_matches('/');
        if p.is_empty() {
            return true;
        }
    }
    const PATHS: &[&str] = &[
        "/login",
        "/signin",
        "/signup",
        "/register",
        "/privacy",
        "/terms",
        "/cookie",
        "/contact",
        "/about",
        "/advertise",
        "/subscribe",
        "/help",
        "/pricing",
        "/watchlist",
        "/screener",
        "/portfolios",
        "/careers",
        "/jobs",
        "/legal",
        "/support",
        "/faq",
        "/search",
        "/wiki/wikipedia:",
        "/wiki/portal:",
        "/wiki/special:",
        "/wiki/help:",
        "/wiki/category:",
        "/wiki/talk:",
        "/wiki/file:",
        "/wiki/template:",
        "/wiki/main_page",
        "wikipedia:%",
        "portal:%",
        "%e9%a6%96%e9%a1%b5",
        "%e5%88%86%e9%a1%9e",
        "%e7%89%b9%e8%89%b2",
        "%e6%96%b0%e8%81%9e%e5%8b%95%e6%85%8b",
    ];
    PATHS.iter().any(|p| lower.contains(p))
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF
        )
    })
}

fn is_cjk_lang(lang: &str) -> bool {
    let p = octos_research::lang::primary(lang);
    matches!(p.as_str(), "zh" | "ja" | "ko")
}

/// Pair each follow-up query with the matching script language(s) instead of firing
/// English queries under `zh-CN` and Chinese queries under `en`.
fn select_langs_for_query(query: &str, langs: &[Option<String>]) -> Vec<Option<String>> {
    if langs.len() <= 1 {
        return langs.to_vec();
    }
    let q_cjk = has_cjk(query);
    let matched: Vec<Option<String>> = langs
        .iter()
        .filter(|l| match l.as_deref() {
            Some(tag) => is_cjk_lang(tag) == q_cjk,
            None => !q_cjk,
        })
        .cloned()
        .collect();
    if matched.is_empty() {
        vec![langs[0].clone()]
    } else {
        matched
    }
}

fn extract_topic_tokens(queries: &[String]) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "from", "that", "this", "into", "about", "over", "under",
        "between", "analysis", "report", "data", "overview", "guide", "review", "study", "how",
        "what", "why", "who", "are", "its", "their", "all", "new", "top", "2024", "2025", "2026",
        "2027", "2028", "2030", "研究", "分析", "报告", "全面", "深度", "介绍", "情况",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for q in queries {
        // ASCII words length >= 3
        for raw in q.split(|c: char| !c.is_ascii_alphanumeric()) {
            let w = raw.to_ascii_lowercase();
            if w.len() >= 3 && !STOP.contains(&w.as_str()) && seen.insert(w.clone()) {
                out.push(w);
            }
        }
        // CJK contiguous runs -> 2-char grams (first few per run)
        let mut run = Vec::new();
        for ch in q.chars().chain(std::iter::once(' ')) {
            if matches!(ch as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF) {
                run.push(ch);
            } else {
                if run.len() >= 2 {
                    for win in run.windows(2) {
                        let gram: String = win.iter().collect();
                        if !STOP.contains(&gram.as_str()) && seen.insert(gram.clone()) {
                            out.push(gram);
                        }
                    }
                }
                run.clear();
            }
        }
    }
    out
}

fn link_matches_topic(url: &str, anchor: &str, topic_tokens: &[String]) -> bool {
    if topic_tokens.is_empty() {
        return true;
    }
    let hay = format!(
        "{} {}",
        url.to_ascii_lowercase(),
        anchor.to_ascii_lowercase()
    );
    topic_tokens.iter().any(|tok| hay.contains(tok.as_str()))
}

/// Heuristic follow-up query generator when `depth >= 2` and no LLM-generated `extra_queries` were passed.
pub fn generate_follow_up_queries(original: &str, search_output: &str, depth: u8) -> Vec<String> {
    let mut queries = Vec::new();
    let lower = original.to_ascii_lowercase();
    if !lower.contains("comparison") && !lower.contains("vs") && !lower.contains("benchmark") {
        queries.push(format!("{original} comparison analysis"));
    }
    if !lower.contains("data") && !lower.contains("statistics") && !lower.contains("report") {
        queries.push(format!("{original} data report"));
    }
    if depth >= 3 {
        queries.push(format!("{original} architecture implementation details"));
        queries.push(format!("{original} limitations criticism challenges"));
    }
    // Extract capitalized multi-word entities from initial provider summary if present.
    if !search_output.is_empty()
        && let Ok(re) = regex::Regex::new(r"\b([A-Z][a-z]+(?:\s+[A-Z][a-z]+){1,2})\b")
    {
        for cap in re.captures_iter(search_output).take(2) {
            if let Some(m) = cap.get(1) {
                let entity = m.as_str();
                if !original.contains(entity) {
                    queries.push(format!("{original} {entity}"));
                }
            }
        }
    }
    queries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_follow_up_angles_and_filters_non_content_urls() {
        let qs = generate_follow_up_queries("Rust async runtimes", "", 3);
        assert!(qs.len() >= 3);
        assert!(is_non_content_url("https://example.com/logo.png"));
        assert!(is_non_content_url("https://example.com/privacy-policy"));
        assert!(is_non_content_url("https://finance.yahoo.com/"));
        assert!(is_non_content_url(
            "https://en.wikipedia.org/wiki/Portal:Current_events"
        ));
        assert!(is_portal_crawl_host("https://en.wikipedia.org/wiki/ASML"));
        assert!(is_portal_crawl_host("https://finance.yahoo.com/quote/ASML"));
        assert!(!is_portal_crawl_host(
            "https://www.asml.com/en/technology/euv"
        ));
        assert!(!is_non_content_url("https://example.com/blog/rust-2026"));

        let tokens = extract_topic_tokens(&["ASML 光刻机供应链 PCB 双工件台".to_string()]);
        assert!(link_matches_topic(
            "https://www.asml.com/en/products/euv",
            "ASML wafer stage",
            &tokens
        ));
        assert!(!link_matches_topic(
            "https://en.wikipedia.org/wiki/Fredonian_Rebellion",
            "Fredonian Rebellion",
            &tokens
        ));

        let langs = vec![Some("zh-CN".to_string()), Some("en".to_string())];
        assert_eq!(
            select_langs_for_query("ASML PCB suppliers", &langs),
            vec![Some("en".to_string())]
        );
        assert_eq!(
            select_langs_for_query("ASML 蔡司 供应链", &langs),
            vec![Some("zh-CN".to_string())]
        );
    }

    #[test]
    fn extracts_relative_and_absolute_links() {
        let html = r#"<html><body><a href="/docs/a">A</a><a href="https://other.com/b">B</a><a href="mailto:x@y">M</a></body></html>"#;
        let links = extract_links_from_html(html, "https://example.com/root/");
        let urls: Vec<String> = links.into_iter().map(|l| l.url).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/docs/a".to_string(),
                "https://other.com/b".to_string()
            ]
        );
    }
}
