use std::time::Duration;

use eyre::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    pub query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_limit() -> usize {
    5
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

pub async fn run_search(args: SearchArgs) -> Result<String> {
    let query = args.query.trim();
    if query.is_empty() {
        bail!("query must not be empty");
    }
    let limit = args.limit.clamp(1, 20);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(USER_AGENT)
        .build()?;

    let (provider, hits) = if let Some(key) = env_key("TAVILY_API_KEY") {
        ("tavily", search_tavily(&client, &key, query, limit).await?)
    } else if let Some(key) = env_key("BRAVE_API_KEY") {
        ("brave", search_brave(&client, &key, query, limit).await?)
    } else if let Some(key) = env_key("SERPER_API_KEY") {
        ("serper", search_serper(&client, &key, query, limit).await?)
    } else {
        (
            "duckduckgo",
            search_duckduckgo(&client, query, limit).await?,
        )
    };

    if hits.is_empty() {
        return Ok(format!(
            "No results found for \"{query}\" (provider: {provider})."
        ));
    }

    let mut out = format!("Search results for \"{query}\" (provider: {provider}):\n\n");
    for (idx, hit) in hits.iter().enumerate() {
        out.push_str(&format!("{}. **{}**\n   {}\n", idx + 1, hit.title, hit.url));
        if !hit.snippet.is_empty() {
            out.push_str(&format!("   {}\n", hit.snippet));
        }
        out.push('\n');
    }
    Ok(out.trim_end().to_string())
}

fn env_key(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn search_tavily(
    client: &reqwest::Client,
    api_key: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let resp: Value = client
        .post("https://api.tavily.com/search")
        .json(&json!({
            "api_key": api_key,
            "query": query,
            "max_results": limit,
            "search_depth": "basic"
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(resp
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(limit)
        .filter_map(|item| {
            Some(SearchHit {
                title: item.get("title")?.as_str()?.trim().to_string(),
                url: item.get("url")?.as_str()?.trim().to_string(),
                snippet: item
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            })
        })
        .collect())
}

async fn search_brave(
    client: &reqwest::Client,
    api_key: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let resp: Value = client
        .get("https://api.search.brave.com/res/v1/web/search")
        .header("X-Subscription-Token", api_key)
        .header("Accept", "application/json")
        .query(&[("q", query), ("count", &limit.to_string())])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(resp
        .pointer("/web/results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(limit)
        .filter_map(|item| {
            Some(SearchHit {
                title: item.get("title")?.as_str()?.trim().to_string(),
                url: item.get("url")?.as_str()?.trim().to_string(),
                snippet: item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            })
        })
        .collect())
}

async fn search_serper(
    client: &reqwest::Client,
    api_key: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let resp: Value = client
        .post("https://google.serper.dev/search")
        .header("X-API-KEY", api_key)
        .json(&json!({ "q": query, "num": limit }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(resp
        .get("organic")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(limit)
        .filter_map(|item| {
            Some(SearchHit {
                title: item.get("title")?.as_str()?.trim().to_string(),
                url: item.get("link")?.as_str()?.trim().to_string(),
                snippet: item
                    .get("snippet")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            })
        })
        .collect())
}

async fn search_duckduckgo(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let html = client
        .get(format!("https://html.duckduckgo.com/html/?q={encoded}"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    Ok(parse_ddg_html(&html, limit))
}

pub fn parse_ddg_html(html: &str, limit: usize) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    let mut cursor = html;
    while hits.len() < limit {
        let Some(pos) = cursor.find("class=\"result__a\"") else {
            break;
        };
        let rest = &cursor[pos..];
        let href = extract_attr(rest, "href").unwrap_or_default();
        let url = unwrap_ddg_redirect(&decode_html_entities(&href));
        let title = extract_tag_text(rest, "</a>").unwrap_or_default();

        let after_link = &rest[rest.find("</a>").unwrap_or(0)..];
        let next_result = after_link
            .find("class=\"result__a\"")
            .unwrap_or(after_link.len());
        let block = &after_link[..next_result];
        let snippet = block
            .find("class=\"result__snippet\"")
            .and_then(|s| {
                extract_tag_text(&block[s..], "</a>")
                    .or_else(|| extract_tag_text(&block[s..], "</div>"))
            })
            .unwrap_or_default();

        if !url.is_empty() && !title.is_empty() {
            hits.push(SearchHit {
                title: strip_tags(&decode_html_entities(&title)),
                url,
                snippet: strip_tags(&decode_html_entities(&snippet)),
            });
        }
        cursor = &after_link[next_result..];
    }
    hits
}

fn extract_attr(s: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = s.find(&needle)? + needle.len();
    let end = s[start..].find('"')? + start;
    Some(s[start..end].to_string())
}

fn extract_tag_text(s: &str, close_tag: &str) -> Option<String> {
    let gt = s.find('>')? + 1;
    let end = s[gt..].find(close_tag)? + gt;
    Some(s[gt..end].to_string())
}

fn unwrap_ddg_redirect(raw: &str) -> String {
    if let Ok(parsed) = url::Url::parse(raw)
        && let Some((_, target)) = parsed.query_pairs().find(|(k, _)| k == "uddg")
    {
        return target.into_owned();
    }
    if raw.starts_with("//") {
        let with_scheme = format!("https:{raw}");
        return unwrap_ddg_redirect(&with_scheme);
    }
    raw.to_string()
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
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
        let hits = parse_ddg_html(html, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Example & Docs");
        assert_eq!(hits[0].url, "https://example.com/docs");
        assert_eq!(hits[0].snippet, "Fast Rust documentation.");
    }
}
