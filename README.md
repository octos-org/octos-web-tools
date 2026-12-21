# octos-web-tools

Standalone MCP Server (stdio + HTTP) providing **18-engine key-less metasearch**, **multi-round deep research workflows**, **recursive headless Chrome crawling**, **polite readability web fetching**, and **interactive Chromium browser automation** for [Octos](https://github.com/octos-org/octos).

## MCP Tools

| Tool | Description |
|---|---|
| `web_search` | Key-less 18-engine sandboxed OctoScript metasearch (`octos-research`) → `SEARXNG_URL` / `AGENT_REACH_URL` → keyed APIs (`Tavily`, `Exa`, `Brave`, `Serper`, `You.com`, `Keenable`, `Perplexity`) with quota rotation → DDG/Bing SERP fallback |
| `web_fetch` | DNS-pinned SSRF-protected fetch with per-host throttling, 429/503 backoff, readability & native PDF text extraction (`application/pdf` up to 35 MiB), and optional headless Chrome rendering |
| `deep_search` | Multi-round search + parallel polite page reading + reference chasing + same-origin site crawl, saving sources + `items.json` (`octos.research.items.v1`) under `research/<slug>/` |
| `deep_crawl` | Same-origin BFS headless Chrome (CDP) crawler with in-browser `Fetch`-domain SSRF interception, saving numbered Markdown pages under `crawl-<host>/` |
| `browser_open` | Open a URL in a named headless Chromium tab session (SSRF-protected) |
| `browser_snapshot` | Capture readable text, indexed interactive refs (`e1..e80`), and optional PNG screenshot |
| `browser_act` | Interact with the page (`click`, `type`, `press`, `scroll`, `eval`, `wait`, `back`, `close`) |
| `workflow_driver` | Generic 3-verb (`prepare` / `next` / `finalize`) workflow driver consumed by `octos-harness`'s `workflow_run` (`workflow: "deep_research"` with automatic 2nd-round gap-check follow-up search and `"synthesize_research"`) |

## Install & Configure in Octos

```bash
# Install binary, register MCP connector, and install web-tools + deep-research + deep-crawl skills
octos ext install web-tools

# Optional: store search provider config in the connector's encrypted env
octos mcp env web-tools \
  AGENT_REACH_URL=http://127.0.0.1:8024 \
  AGENT_REACH_API_KEY=... \
  TAVILY_API_KEY=...

# Run deep research over OASP API (automatically uses OASP work groups + shared system-root prefix caching)
OASP_API_KEY=... octos chat \
  --api-type oasp \
  --base-url ws://127.0.0.1:8000/v1/oasp/ws \
  --model <model-id> \
  --prompt 'Run deep research on ...'
```

> **Build note:** The default `impersonate` feature (for Google mobile results-page search via `wreq`/BoringSSL on Unix) requires `cmake` and a C++ toolchain. On Windows it is a no-op; on Unix without `cmake`, build with `--no-default-features`.

## Standalone HTTP MCP Mode

Run as a shared HTTP JSON-RPC MCP server (`POST /mcp`, `GET /health`):

```bash
octos-web-tools --http 127.0.0.1:8093 --workspace /path/to/workspace
```

## Environment Variables (Configure via `octos mcp env web-tools KEY=VAL`)

- **Search providers (all optional; key-less metasearch works out of the box):** `SEARXNG_URL`, `AGENT_REACH_URL` (with optional `AGENT_REACH_API_KEY`, `AGENT_REACH_CHANNEL`), `TAVILY_API_KEY`, `EXA_API_KEY`, `BRAVE_API_KEY`, `SERPER_API_KEY`, `YDC_API_KEY`, `KEENABLE_API_KEY`, `PERPLEXITY_API_KEY`, `GITHUB_TOKEN`, `OPENALEX_API_KEY`, `STACKEXCHANGE_KEY`.
- **Metasearch & crawling controls:** `OCTOS_METASEARCH=0`, `OCTOS_ALLOW_SERP_SCRAPE=0`, `OCTOS_RESPECT_ROBOTS=1`, `OCTOS_BROWSER=off|auto|window|headless`, `DEEP_SEARCH_HOST_INTERVAL_MS` (default `1000`), `DEEP_SEARCH_MAX_BROWSERS` (default `3`).
- **Browser & dev:** `CHROME_PATH`, `OCTOS_WEB_ALLOW_PRIVATE=1` (opt-in escape hatch for local dev; blocked by default).
