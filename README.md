# octos-web-tools

Standalone **MCP Server** (stdio + HTTP) providing SSRF-safe web search, webpage fetching, and headless Chromium browser automation for [Octos](https://github.com/octos-org/octos).

## Tools

| Tool | Description |
|---|---|
| `web_search` | Multi-provider web search (`TAVILY_API_KEY` / `BRAVE_API_KEY` / `SERPER_API_KEY` + zero-key DuckDuckGo fallback) |
| `web_fetch` | SSRF-protected HTTP/HTTPS fetch with HTML → Markdown conversion |
| `browser_open` | Open a URL in headless Chrome/Chromium via CDP and return a page summary |
| `browser_snapshot` | Capture readable text, indexed interactive refs (`e1..eN`), and optional PNG screenshot |
| `browser_act` | Interact with the page (`click`, `type`, `press`, `scroll`, `eval`, `wait`, `back`, `close`) |

## Install & Attach to Octos

```bash
cargo install --git https://github.com/octos-org/octos-web-tools
octos mcp add web-tools -- octos-web-tools
```

## Standalone HTTP MCP Mode

Run as a shared HTTP JSON-RPC MCP server (`POST /mcp`, `GET /health`):

```bash
octos-web-tools --http 127.0.0.1:8093
```

## Optional Environment Variables

- `TAVILY_API_KEY` / `BRAVE_API_KEY` / `SERPER_API_KEY` — optional search API keys (without any key, DuckDuckGo HTML search is used automatically).
- `CHROME_PATH` — explicit Chrome/Chromium executable path (auto-detected if omitted).
- `OCTOS_WEB_ALLOW_PRIVATE=1` — opt-in escape hatch to allow fetching `localhost`/private IPs during local development (blocked by default).
