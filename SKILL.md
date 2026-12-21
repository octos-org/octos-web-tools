---
name: web-tools
description: Standalone MCP server providing 18-engine key-less metasearch, deep research workflows, recursive Chrome crawling, polite readability web_fetch, and interactive headless Chromium browser automation for Octos.
---

# Web Tools Skill (`octos-web-tools`)

Attach this MCP server to any Octos instance (`octos ext install web-tools`) for live web search, multi-round deep research, recursive site crawling, webpage fetching, and interactive browser automation.

## Tools

- `mcp__web-tools__web_search` — Search the web: key-less metasearch (18 sandboxed OctoScript engines covering news, science, IT, social, and general web) first, then self-hosted SearXNG (`SEARXNG_URL`) or Agent Reach (`AGENT_REACH_URL`), then keyed APIs (`TAVILY_API_KEY`, `EXA_API_KEY`, `BRAVE_API_KEY`, `SERPER_API_KEY`, `YDC_API_KEY`, `KEENABLE_API_KEY`, `PERPLEXITY_API_KEY`) with quota rotation. Supports `lang`, `query_by_lang`, `region`, `since`, `category`, `search_engine` (including `agent_reach` or `agent_reach:<channel>` such as `agent_reach:github`), and `objective`.
- `mcp__web-tools__web_fetch` — Fetch a public HTTP/HTTPS page or PDF (`application/pdf`, up to 35 MiB) with DNS-pinned SSRF protection, per-host throttling, readability/PDF text extraction (`readability`, `markdown`, or `text`), and optional headless Chrome rendering (`render: "auto"`).
- `mcp__web-tools__deep_search` — Multi-round search + parallel polite page reading + reference chasing + same-origin site crawl. Saves full sources and `items.json` (`octos.research.items.v1`) under `research/<slug>/` in the workspace and returns a compact index (or JSON with `output: "items"`).
- `mcp__web-tools__deep_crawl` — Recursively crawl a same-origin website via headless Chrome (CDP) with in-browser SSRF interception, saving numbered markdown files under `crawl-<host>/`.
- `workflow_run` (`driver: "web-tools"`, `workflow: "deep_research"` or `"synthesize_research"`) — Verified multi-angle deep research & map-reduce cited report synthesis driven by `octos-web-tools`'s `workflow_driver` (no API keys leave Octos; see companion `skills/deep-research/SKILL.md`).
- `mcp__web-tools__browser_open` / `browser_snapshot` / `browser_act` — Interactive headless Chromium sessions (`e1..e80` refs, optional PNG screenshots, `click`/`type`/`press`/`scroll`/`eval`/`wait`/`back`/`close`).

## Usage Guidelines

- For quick lookups, call `mcp__web-tools__web_search` + `mcp__web-tools__web_fetch`.
- For thorough multi-source investigation and cited reports, call `workflow_run` with `{"driver": "web-tools", "workflow": "deep_research", "input": {"query": "...", "depth": 2}}` (always include `"driver": "web-tools"` so it coexists cleanly with `office` or other workflow drivers).
- Configure optional search API keys in the connector's encrypted environment via `octos mcp env web-tools TAVILY_API_KEY=... BRAVE_API_KEY=...`.
- Private/loopback/metadata IPs are blocked by default (including inside Chrome via CDP `Fetch` interception) unless `OCTOS_WEB_ALLOW_PRIVATE=1` is explicitly enabled for local development.
