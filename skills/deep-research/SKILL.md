---
name: deep-research
description: Deep multi-round web research with parallel polite fetching, reference chasing, structured items, and map-reduce cited report synthesis. Triggers: deep search, deep research, 深度搜索, 调研, investigate, synthesize research.
---

# Deep Research (`octos-web-tools`)

## When to Use Which Tool

1. **Full cited report (default for research requests):** call `workflow_run` with:
   ```json
   {
     "driver": "web-tools",
     "workflow": "deep_research",
     "input": {
       "query": "Your research question",
       "depth": 2,
       "lang": ["en", "zh-CN"],
       "since": "7d",
       "category": "auto",
       "deliverable": "research/topic_report.md"
     }
   }
   ```
   - Always pass `"driver": "web-tools"` so `workflow_run` resolves cleanly even when other workflow drivers (such as `office`) are installed.
   - Defaults to fast **packed single-turn mode** (`mode: "packed"`): plans angles → runs deterministic multi-round search, parallel polite page reads, reference chasing, and site crawl in Rust → runs parallel packed map-phase extraction batches → produces a `[N]`-cited report with automatic truncation retry and uncited-sentence flagging → updates `items.json` (`octos.research.items.v1`).
   - Pass `"mode": "agentic"` when you want parallel autonomous read-only researcher workers (each using `web_search` / `web_fetch` / `deep_search` / `deep_crawl`) before final synthesis.
2. **Corpus gathering without synthesis (or structured items JSON):** call `mcp__web-tools__deep_search` directly (`output: "index"` or `"items"`). All pages are written under `research/<slug>/` with `items.json` and `_search_results.md`.
3. **Synthesize an existing `research/<slug>/` directory:** call `workflow_run` with:
   ```json
   {
     "driver": "web-tools",
     "workflow": "synthesize_research",
     "input": {
       "research_dir": "research/<slug>",
       "query": "Original research question",
       "focus": "Optional focus aspect"
     }
   }
   ```

## Parameters

- `query` (required); `depth` `1..3` (default `2`: 10 / 30 / 50 max pages; 1 / 3 / 5 search rounds); `max_results` per provider per round (default `8`).
- `angles`: optional explicit follow-up search queries (skips the LLM planning turn when supplied).
- `lang`: BCP-47 tag(s), e.g. `"en"` or `["en", "zh-CN"]`. Pair with `query_by_lang` (e.g. `{"zh": "人工智能 监管"}`) when searching multiple languages.
- `region`: ISO 3166-1 alpha-2 country (e.g. `US`, `TW`).
- `since`: ISO date or span (`24h`, `7d`, `2w`, `3m`, `1y`). Use `since` instead of putting years or `"latest"` in the query.
- `category`: `auto` (default), `news`, `general`, `science`, `it`, or `social`.
- `max_per_domain`, `domains_allow`, `domains_deny`: source diversity and domain filters.
- `render`: `auto` (default, falls back to headless Chrome on JS-heavy or blocked pages) or `off` (plain HTTP only).
- `search_engine`: optional provider override (`metasearch`, `gdelt`, `google_news_rss`, `searxng`, `agent_reach`, `agent_reach:<channel>`, `tavily`, `exa`, `brave`, `serper`, `you`, `keenable`, `perplexity`, `duckduckgo`, `bing_cdp`, or `all`).
- `objective`: optional 1–3 sentence ranking objective (sent to Keenable only).

## Providers & Automation Policy (ADR 0002 §6)

1. **Key-less Metasearch** (default on, 18 sandboxed OctoScript engines): GDELT, Google News RSS, publisher RSS feeds, arXiv, OpenAlex, Hacker News, GitHub, Stack Exchange, Mastodon, Wikipedia, Wikidata, plus results-page engines (DuckDuckGo, Bing, Bing News, Brave Web, Google). Disable results-page engines with `OCTOS_ALLOW_SERP_SCRAPE=0`, or disable metasearch with `OCTOS_METASEARCH=0`.
2. **Self-hosted SearXNG / Agent Reach** when `SEARXNG_URL` (`json` format enabled) or `AGENT_REACH_URL` (optional `AGENT_REACH_API_KEY`, `AGENT_REACH_CHANNEL`) is set.
3. **Keyed APIs** (configured via `octos mcp env web-tools KEY=VAL`): `TAVILY_API_KEY`, `EXA_API_KEY`, `BRAVE_API_KEY`, `SERPER_API_KEY`, `YDC_API_KEY`, `KEENABLE_API_KEY`, `PERPLEXITY_API_KEY` — automatically rotating on 429/quota errors.
4. **Polite reading**: honest User-Agent (`octos-research/1.0`), per-host spacing (`DEEP_SEARCH_HOST_INTERVAL_MS`, default 1000ms), 429/503 `Retry-After` backoff, DNS-pinned SSRF checks on every hop and inside headless Chrome, no CAPTCHA/paywall bypass, and optional `OCTOS_RESPECT_ROBOTS=1`.
