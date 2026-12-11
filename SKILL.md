---
name: web-tools
description: Standalone MCP server providing SSRF-safe web_fetch, web_search, and headless Chromium browser automation (browser_open, browser_snapshot, browser_act) for Octos.
---

# Web Tools Skill (`octos-web-tools`)

Attach this MCP server to any Octos instance when an agent needs live web search, webpage fetching, or interactive browser automation.

## Tools

- `web_search` — Search the web (uses Tavily, Brave, or Serper when an API key is configured; falls back to zero-key DuckDuckGo HTML search).
- `web_fetch` — Fetch a public HTTP/HTTPS page with fail-closed SSRF protection and return clean Markdown or plain text.
- `browser_open` — Open a URL in a headless Chromium session (SSRF-checked) and return title, URL, and interactive elements.
- `browser_snapshot` — Inspect the current page's readable text, indexed interactive element refs (`e1`, `e2`, ...), and optional PNG screenshot.
- `browser_act` — Interact with an open browser session (`click`, `type`, `press`, `scroll`, `eval`, `wait`, `back`, `close`).

## Usage Guidelines

- Prefer `web_search` + `web_fetch` for static documentation and articles (faster, lower token cost).
- Use `browser_open` → `browser_snapshot` → `browser_act` for JS-rendered pages, forms, or interactive flows.
- Private/loopback/metadata IPs are blocked by default unless explicitly allowed for local development (`OCTOS_WEB_ALLOW_PRIVATE=1`).
