use std::time::Duration;

use octos_research::access::{ReadError, ReadFailure};
use octos_research::extract::PageMeta;
use octos_research::reader::ReadPage;
use serde_json::{Value, json};
use url::Url;

const DEFAULT_SUBTITLE_LANGS: &str = "en,en-orig,zh-Hans,zh";
const DEFAULT_TIMEOUT_SECS: u64 = 45;

/// Return `AGENT_REACH_URL` if configured and non-empty.
pub fn configured_agent_reach_url() -> Option<String> {
    std::env::var(octos_research::AGENT_REACH_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn configured_agent_reach_api_key() -> Option<String> {
    std::env::var(octos_research::AGENT_REACH_API_KEY_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// True when `raw` points to a specific YouTube video (`/watch?v=...`,
/// `youtu.be/<id>`, `/shorts/<id>`, `/live/<id>`, or `/embed/<id>`).
/// Channel pages, playlists, and the YouTube homepage return `false`.
pub fn is_youtube_video_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };

    if host == "youtu.be" {
        return first_segment(&url).is_some_and(looks_like_video_id);
    }

    let is_yt = matches!(
        host.as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com"
    );
    if !is_yt {
        return false;
    }

    let segs: Vec<&str> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    match segs.as_slice() {
        ["watch"] => url
            .query_pairs()
            .any(|(k, v)| k == "v" && looks_like_video_id(&v)),
        ["shorts" | "live" | "embed", id, ..] => looks_like_video_id(id),
        _ => false,
    }
}

fn first_segment(url: &Url) -> Option<&str> {
    url.path_segments()?.find(|s| !s.is_empty())
}

fn looks_like_video_id(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Resolve the Agent Reach `/v1/action` endpoint from `AGENT_REACH_URL`.
pub fn agent_reach_action_url(base: &str) -> std::result::Result<String, String> {
    let trimmed = base.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid AGENT_REACH_URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("AGENT_REACH_URL must use http:// or https://".to_string());
    }
    if trimmed.ends_with("/v1/action") {
        Ok(trimmed.to_string())
    } else if let Some(prefix) = trimmed.strip_suffix("/v1/search") {
        Ok(format!("{prefix}/v1/action"))
    } else if let Some(prefix) = trimmed.strip_suffix("/v1/read") {
        Ok(format!("{prefix}/v1/action"))
    } else {
        Ok(format!("{trimmed}/v1/action"))
    }
}

/// Fetch a YouTube video's transcript via the configured self-hosted Agent Reach API.
pub async fn fetch_transcript(
    raw_url: &str,
    lang: Option<&str>,
) -> std::result::Result<ReadPage, ReadError> {
    let base = configured_agent_reach_url().ok_or_else(|| {
        ReadError::new(
            ReadFailure::FetchError,
            "AGENT_REACH_URL is not configured for YouTube transcript extraction",
        )
        .at(raw_url)
    })?;
    let token = configured_agent_reach_api_key();
    fetch_transcript_from(&base, token.as_deref(), raw_url, lang).await
}

pub async fn fetch_transcript_from(
    base_url: &str,
    api_key: Option<&str>,
    raw_url: &str,
    lang: Option<&str>,
) -> std::result::Result<ReadPage, ReadError> {
    let endpoint = agent_reach_action_url(base_url)
        .map_err(|e| ReadError::new(ReadFailure::FetchError, e).at(raw_url))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS + 10))
        .build()
        .map_err(|e| ReadError::new(ReadFailure::FetchError, e.to_string()).at(raw_url))?;

    let langs = lang
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SUBTITLE_LANGS);

    let mut req = client.post(&endpoint).json(&json!({
        "channel": "youtube",
        "action": "subtitle",
        "params": {
            "target": raw_url.trim(),
            "lang": langs,
        },
        "timeout": DEFAULT_TIMEOUT_SECS,
    }));
    if let Some(tok) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.bearer_auth(tok);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| ReadError::new(ReadFailure::FetchError, e.to_string()).at(raw_url))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| ReadError::new(ReadFailure::FetchError, e.to_string()).at(raw_url))?;

    // Agent Reach returns structured JSON error envelopes even on 4xx/5xx; parse first.
    if let Ok(parsed) = serde_json::from_str::<Value>(&body)
        && parsed.get("ok").is_some()
    {
        return parse_subtitle_value(raw_url, &parsed);
    }
    if !status.is_success() {
        return Err(ReadError::new(
            ReadFailure::Http(status.as_u16()),
            format!("Agent Reach subtitle HTTP {status}"),
        )
        .at(raw_url));
    }
    parse_subtitle_response(raw_url, &body)
}

pub fn parse_subtitle_response(
    raw_url: &str,
    body: &str,
) -> std::result::Result<ReadPage, ReadError> {
    let data: Value = serde_json::from_str(body).map_err(|e| {
        ReadError::new(
            ReadFailure::FetchError,
            format!("invalid Agent Reach JSON: {e}"),
        )
        .at(raw_url)
    })?;
    parse_subtitle_value(raw_url, &data)
}

fn parse_subtitle_value(raw_url: &str, data: &Value) -> std::result::Result<ReadPage, ReadError> {
    if data.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = data["error"]["code"].as_str().unwrap_or("UPSTREAM_BROKEN");
        let msg = data["error"]["message"]
            .as_str()
            .unwrap_or("YouTube transcript extraction failed");
        let reason = match code {
            "NOT_FOUND" => ReadFailure::NoMainText,
            "RATE_LIMITED" => ReadFailure::Http(429),
            "PLATFORM_BLOCKED" => ReadFailure::BotChallenge,
            _ => ReadFailure::FetchError,
        };
        return Err(ReadError::new(reason, format!("{code}: {msg}")).at(raw_url));
    }

    let item = data["items"]
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| {
            ReadError::new(
                ReadFailure::NoMainText,
                "YouTube subtitle response contained no items",
            )
            .at(raw_url)
        })?;

    let transcript = item["text"].as_str().unwrap_or("").trim();
    if transcript.is_empty() {
        return Err(ReadError::new(
            ReadFailure::NoMainText,
            "YouTube video returned an empty transcript",
        )
        .at(raw_url));
    }

    let final_url = item["url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(raw_url)
        .to_string();
    let title = item["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let author = item["author"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let published = item["published_at"]
        .as_str()
        .and_then(octos_research::date::to_iso);
    let raw_lang = item["raw"]["lang"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let lang = raw_lang.and_then(octos_research::lang::normalize);
    let is_auto = item["raw"]["is_auto"].as_bool();
    let duration = item["raw"]["duration"].as_u64();

    let site_name = match author {
        Some(ch) => Some(format!("YouTube · {ch}")),
        None => Some("YouTube".to_string()),
    };

    let mut meta_parts = Vec::new();
    if let Some(ch) = author {
        meta_parts.push(format!("Channel: {ch}"));
    }
    if let Some(secs) = duration {
        meta_parts.push(format!("Duration: {}:{:02}", secs / 60, secs % 60));
    }
    if let Some(code) = raw_lang {
        let kind = match is_auto {
            Some(true) => "auto-captions",
            Some(false) => "manual subtitles",
            None => "subtitles",
        };
        meta_parts.push(format!("Transcript: {code} ({kind})"));
    }

    let text = if meta_parts.is_empty() {
        transcript.to_string()
    } else {
        format!("[{}]\n\n{transcript}", meta_parts.join(" | "))
    };

    Ok(ReadPage {
        final_url,
        text,
        meta: PageMeta {
            title,
            site_name,
            lang,
            published,
            canonical: None,
            excerpt: None,
        },
        html: String::new(),
        rendered: false,
        fetched_at: chrono::Utc::now().to_rfc3339(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_youtube_video_urls_and_ignores_non_video_paths() {
        for ok in [
            "https://www.youtube.com/watch?v=JZs1AaulW2s",
            "https://youtube.com/watch?v=iSVHp6CAyQ8&t=42s",
            "https://m.youtube.com/watch?v=jNQXAC9IVRw",
            "https://youtu.be/JZs1AaulW2s?si=abc",
            "https://www.youtube.com/shorts/abcdefghijk",
            "https://www.youtube.com/live/abcdefghijk",
            "https://www.youtube-nocookie.com/embed/abcdefghijk",
        ] {
            assert!(is_youtube_video_url(ok), "expected video URL: {ok}");
        }
        for skip in [
            "https://www.youtube.com/",
            "https://www.youtube.com/@ASML",
            "https://www.youtube.com/channel/UCIT9d3JjHEnsVi_w9guSXvA",
            "https://www.youtube.com/playlist?list=PL12345",
            "https://www.youtube.com/watch",
            "https://youtu.be/",
            "https://example.com/watch?v=JZs1AaulW2s",
            "ftp://youtu.be/JZs1AaulW2s",
        ] {
            assert!(
                !is_youtube_video_url(skip),
                "should ignore non-video: {skip}"
            );
        }
    }

    #[test]
    fn builds_agent_reach_action_url() {
        assert_eq!(
            agent_reach_action_url("http://127.0.0.1:8024/").unwrap(),
            "http://127.0.0.1:8024/v1/action"
        );
        assert_eq!(
            agent_reach_action_url("http://127.0.0.1:8024/v1/search").unwrap(),
            "http://127.0.0.1:8024/v1/action"
        );
        assert_eq!(
            agent_reach_action_url("http://127.0.0.1:8024/v1/action").unwrap(),
            "http://127.0.0.1:8024/v1/action"
        );
        assert!(agent_reach_action_url("ftp://127.0.0.1:8024").is_err());
    }

    #[test]
    fn parses_subtitle_envelope_success_and_errors() {
        let ok_json = json!({
            "schema_version": 1,
            "ok": true,
            "channel": "youtube",
            "action": "subtitle",
            "items": [{
                "title": "Why ASML Matters",
                "url": "https://www.youtube.com/watch?v=iSVHp6CAyQ8",
                "author": "CNBC",
                "published_at": "2022-03-23",
                "text": "At the center of this big factory in the Netherlands.",
                "raw": { "lang": "en", "is_auto": false, "duration": 1119 }
            }]
        })
        .to_string();
        let page = parse_subtitle_response("https://youtu.be/iSVHp6CAyQ8", &ok_json).unwrap();
        assert_eq!(
            page.final_url,
            "https://www.youtube.com/watch?v=iSVHp6CAyQ8"
        );
        assert_eq!(page.meta.title.as_deref(), Some("Why ASML Matters"));
        assert_eq!(page.meta.site_name.as_deref(), Some("YouTube · CNBC"));
        assert_eq!(page.meta.published.as_deref(), Some("2022-03-23"));
        assert_eq!(page.meta.lang.as_deref(), Some("en"));
        assert!(
            page.text
                .contains("Channel: CNBC | Duration: 18:39 | Transcript: en (manual subtitles)")
        );
        assert!(page.text.contains("At the center of this big factory"));

        let not_found = json!({
            "ok": false,
            "error": { "code": "NOT_FOUND", "message": "no subtitles available" }
        })
        .to_string();
        let err = parse_subtitle_response("https://youtu.be/h_zgURwr6nA", &not_found).unwrap_err();
        assert_eq!(err.reason, ReadFailure::NoMainText);

        let limited = json!({
            "ok": false,
            "error": { "code": "RATE_LIMITED", "message": "HTTP 429" }
        })
        .to_string();
        let err = parse_subtitle_response("https://youtu.be/h_zgURwr6nA", &limited).unwrap_err();
        assert_eq!(err.reason, ReadFailure::Http(429));
    }

    #[tokio::test]
    async fn fetches_transcript_from_mock_agent_reach_server() {
        use axum::http::HeaderMap;
        use axum::routing::post;
        use axum::{Json, Router};

        let app = Router::new().route(
            "/v1/action",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer secret-tok")
                );
                assert_eq!(body["channel"], "youtube");
                assert_eq!(body["action"], "subtitle");
                assert_eq!(
                    body["params"]["target"],
                    "https://www.youtube.com/watch?v=JZs1AaulW2s"
                );
                assert_eq!(body["params"]["lang"], "en");
                Json(json!({
                    "ok": true,
                    "items": [{
                        "title": "High-NA EUV",
                        "url": "https://www.youtube.com/watch?v=JZs1AaulW2s",
                        "author": "42 Index",
                        "published_at": "2025-08-29",
                        "text": "This incredible machine weighs as much as a blue whale.",
                        "raw": { "lang": "en", "is_auto": false, "duration": 364 }
                    }]
                }))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let page = fetch_transcript_from(
            &format!("http://{addr}"),
            Some("secret-tok"),
            "https://www.youtube.com/watch?v=JZs1AaulW2s",
            Some("en"),
        )
        .await
        .unwrap();
        srv.abort();

        assert_eq!(page.meta.title.as_deref(), Some("High-NA EUV"));
        assert!(page.text.contains("blue whale"));
    }
}
