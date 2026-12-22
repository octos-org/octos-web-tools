---
name: deep-crawl
description: Recursively crawl same-origin websites using headless Chrome (CDP) with in-browser SSRF blocking. Triggers: crawl, scrape website, 爬取, crawl site, deep crawl, website content.
---

# Deep Crawl (`mcp__web-tools__deep_crawl`)

Recursively crawls a website via headless Chrome (CDP), rendering JavaScript, following same-origin links via BFS, extracting text from each page, and saving numbered Markdown files under `crawl-<hostname>/` inside the workspace.

## Parameters

| Parameter | Type | Required | Default | Description |
|---|---|---|---|---|
| `url` | string | yes | — | Seed `http://` or `https://` URL |
| `max_depth` | integer | no | `3` | Maximum BFS link depth (`0..10`; `0` reads only the seed page) |
| `max_pages` | integer | no | `50` | Maximum pages to crawl (`1..200`) |
| `path_prefix` | string | no | — | Only follow links whose path starts with this prefix |
| `include_html` | boolean | no | `false` | Save rendered HTML alongside metadata in `_crawl_pages.json` |
| `output_dir` | string | no | `crawl-<host>` | Optional workspace-relative output directory |

## Behavior & Safety

- Only `http://` and `https://` same-origin links are followed; URL fragments and duplicate trailing slashes are normalized.
- Every browser request (documents, redirects, subresources) is intercepted via the CDP `Fetch` domain and blocked if its destination resolves to a private/loopback/metadata IP.
- Honest User-Agent (`octos-research/1.0` appended to Chrome's UA), no CAPTCHA/bot-challenge evasion (waits up to ~10s for self-clearing interstitials; active challenges are recorded as blocked).
- Sign-in/sign-up/account links are skipped unless explicitly covered by `path_prefix`.
- `robots.txt` checking is opt-in via `OCTOS_RESPECT_ROBOTS=1` (configure with `octos mcp env web-tools OCTOS_RESPECT_ROBOTS=1`).
