//! Authoritative Rust request builders and response normalizers for standard
//! BYOK search API providers (Tavily, Brave Search API, Exa, Serper, Bocha).
//!
//! Pure protocol translation with zero external crate dependencies; transport
//! stays owned by Tofu's shared outbound network authority.

use crate::json_lite::{self, JsonValue};

/// Prepared HTTP request specification for a BYOK search API call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub params: Vec<(String, String)>,
    pub body_json: String,
}

/// Normalized search result row returned by a BYOK search API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResult {
    pub title: String,
    pub snippet: String,
    pub url: String,
    pub source: String,
    pub full_content: String,
    pub published_date: String,
}

pub const SUPPORTED_PROVIDERS: &[&str] = &["tavily", "brave_api", "exa", "serper", "bocha"];

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

use tofu_bytes_util::truncate_chars;

fn valid_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        && trimmed.len() <= 8192
        && !trimmed
            .chars()
            .any(|c| c.is_whitespace() || (c as u32) < 32)
}

/// Build the HTTP method, URL, headers, query params, and JSON body for one
/// supported BYOK search API provider.
pub fn build_provider_request(
    provider: &str,
    query: &str,
    max_results: usize,
    freshness: &str,
    full_content: bool,
    api_key: &str,
) -> Result<ProviderRequest, String> {
    let name = provider.trim().to_ascii_lowercase();
    let count = max_results.clamp(1, 20);
    let fresh = freshness.trim().to_ascii_lowercase();
    let key = api_key.trim();
    if key.is_empty() {
        return Err(format!("missing API key for provider {name}"));
    }

    match name.as_str() {
        "tavily" => {
            let mut fields = vec![
                ("query".into(), JsonValue::Str(query.to_string())),
                ("max_results".into(), JsonValue::Int(count as i64)),
                (
                    "search_depth".into(),
                    JsonValue::Str(if full_content { "advanced" } else { "basic" }.into()),
                ),
                ("include_raw_content".into(), JsonValue::Bool(full_content)),
            ];
            if matches!(fresh.as_str(), "day" | "week" | "month" | "year") {
                fields.push(("time_range".into(), JsonValue::Str(fresh)));
            }
            Ok(ProviderRequest {
                method: "POST".into(),
                url: "https://api.tavily.com/search".into(),
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Accept".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {key}")),
                ],
                params: Vec::new(),
                body_json: JsonValue::Object(fields).to_json_string(),
            })
        }
        "brave_api" => {
            let mut params = vec![
                ("q".into(), query.to_string()),
                ("count".into(), count.to_string()),
            ];
            let brave_fresh = match fresh.as_str() {
                "day" => Some("pd"),
                "week" => Some("pw"),
                "month" => Some("pm"),
                "year" => Some("py"),
                _ => None,
            };
            if let Some(f) = brave_fresh {
                params.push(("freshness".into(), f.into()));
            }
            Ok(ProviderRequest {
                method: "GET".into(),
                url: "https://api.search.brave.com/res/v1/web/search".into(),
                headers: vec![
                    ("Accept".into(), "application/json".into()),
                    ("X-Subscription-Token".into(), key.to_string()),
                ],
                params,
                body_json: String::new(),
            })
        }
        "exa" => {
            let contents = if full_content {
                JsonValue::Object(vec![
                    ("text".into(), JsonValue::Bool(true)),
                    ("highlights".into(), JsonValue::Bool(true)),
                ])
            } else {
                JsonValue::Object(vec![("highlights".into(), JsonValue::Bool(true))])
            };
            let fields = vec![
                ("query".into(), JsonValue::Str(query.to_string())),
                ("numResults".into(), JsonValue::Int(count as i64)),
                ("contents".into(), contents),
            ];
            Ok(ProviderRequest {
                method: "POST".into(),
                url: "https://api.exa.ai/search".into(),
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Accept".into(), "application/json".into()),
                    ("x-api-key".into(), key.to_string()),
                ],
                params: Vec::new(),
                body_json: JsonValue::Object(fields).to_json_string(),
            })
        }
        "serper" => {
            let mut fields = vec![
                ("q".into(), JsonValue::Str(query.to_string())),
                ("num".into(), JsonValue::Int(count as i64)),
            ];
            let tbs = match fresh.as_str() {
                "day" => Some("qdr:d"),
                "week" => Some("qdr:w"),
                "month" => Some("qdr:m"),
                "year" => Some("qdr:y"),
                _ => None,
            };
            if let Some(val) = tbs {
                fields.push(("tbs".into(), JsonValue::Str(val.into())));
            }
            Ok(ProviderRequest {
                method: "POST".into(),
                url: "https://google.serper.dev/search".into(),
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Accept".into(), "application/json".into()),
                    ("X-API-KEY".into(), key.to_string()),
                ],
                params: Vec::new(),
                body_json: JsonValue::Object(fields).to_json_string(),
            })
        }
        "bocha" => {
            let mut fields = vec![
                ("query".into(), JsonValue::Str(query.to_string())),
                ("count".into(), JsonValue::Int(count as i64)),
                ("summary".into(), JsonValue::Bool(true)),
            ];
            let bocha_fresh = match fresh.as_str() {
                "day" => Some("oneDay"),
                "week" => Some("oneWeek"),
                "month" => Some("oneMonth"),
                "year" => Some("oneYear"),
                _ => None,
            };
            if let Some(val) = bocha_fresh {
                fields.push(("freshness".into(), JsonValue::Str(val.into())));
            }
            Ok(ProviderRequest {
                method: "POST".into(),
                url: "https://api.bochaai.com/v1/web-search".into(),
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Accept".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {key}")),
                ],
                params: Vec::new(),
                body_json: JsonValue::Object(fields).to_json_string(),
            })
        }
        other => Err(format!("unsupported BYOK search provider: {other}")),
    }
}

/// Parse one BYOK search API JSON response into normalized result rows.
pub fn parse_provider_response(
    provider: &str,
    body_json: &str,
    max_results: usize,
) -> Result<Vec<ProviderResult>, String> {
    let name = provider.trim().to_ascii_lowercase();
    let root = json_lite::parse(body_json)?;
    let source = format!("API:{name}");
    let mut out = Vec::new();

    match name.as_str() {
        "tavily" => {
            let items = root
                .get_array("results")
                .ok_or_else(|| "tavily response missing results array".to_string())?;
            for item in items {
                if out.len() >= max_results {
                    break;
                }
                let url = item.get_str("url").unwrap_or("").trim();
                let title = normalize_ws(item.get_str("title").unwrap_or(""));
                if !valid_http_url(url) || title.is_empty() {
                    continue;
                }
                let content = item.get_str("content").unwrap_or("").trim();
                let raw = item.get_str("raw_content").unwrap_or("").trim();
                let full_content = if !raw.is_empty() {
                    raw.to_string()
                } else if content.len() >= 400 {
                    content.to_string()
                } else {
                    String::new()
                };
                out.push(ProviderResult {
                    title: truncate_chars(&title, 200),
                    snippet: truncate_chars(&normalize_ws(content), 500),
                    url: url.to_string(),
                    source: source.clone(),
                    full_content,
                    published_date: item.get_str("published_date").unwrap_or("").to_string(),
                });
            }
        }
        "brave_api" => {
            let items = root
                .get("web")
                .and_then(|w| w.get_array("results"))
                .ok_or_else(|| "brave_api response missing web.results array".to_string())?;
            for item in items {
                if out.len() >= max_results {
                    break;
                }
                let url = item.get_str("url").unwrap_or("").trim();
                let title = normalize_ws(item.get_str("title").unwrap_or(""));
                if !valid_http_url(url) || title.is_empty() {
                    continue;
                }
                let mut desc = normalize_ws(item.get_str("description").unwrap_or(""));
                if let Some(extras) = item.get_array("extra_snippets") {
                    for ex in extras.iter().take(2) {
                        if let Some(s) = ex.as_str() {
                            let clean = normalize_ws(s);
                            if !clean.is_empty() {
                                if !desc.is_empty() {
                                    desc.push(' ');
                                }
                                desc.push_str(&clean);
                            }
                        }
                    }
                }
                let pub_date = item
                    .get_str("page_age")
                    .or_else(|| item.get_str("age"))
                    .unwrap_or("")
                    .to_string();
                out.push(ProviderResult {
                    title: truncate_chars(&title, 200),
                    snippet: truncate_chars(&desc, 500),
                    url: url.to_string(),
                    source: source.clone(),
                    full_content: String::new(),
                    published_date: pub_date,
                });
            }
        }
        "exa" => {
            let items = root
                .get_array("results")
                .ok_or_else(|| "exa response missing results array".to_string())?;
            for item in items {
                if out.len() >= max_results {
                    break;
                }
                let url = item.get_str("url").unwrap_or("").trim();
                let title = normalize_ws(item.get_str("title").unwrap_or(""));
                if !valid_http_url(url) || title.is_empty() {
                    continue;
                }
                let highlights: Vec<String> = item
                    .get_array("highlights")
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(normalize_ws))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let text = item.get_str("text").unwrap_or("").trim();
                let snippet_src = if !highlights.is_empty() {
                    highlights.join(" ... ")
                } else {
                    normalize_ws(text)
                };
                let full_content = if text.len() >= 200 {
                    text.to_string()
                } else {
                    String::new()
                };
                out.push(ProviderResult {
                    title: truncate_chars(&title, 200),
                    snippet: truncate_chars(&snippet_src, 500),
                    url: url.to_string(),
                    source: source.clone(),
                    full_content,
                    published_date: item.get_str("publishedDate").unwrap_or("").to_string(),
                });
            }
        }
        "serper" => {
            let items = root
                .get_array("organic")
                .ok_or_else(|| "serper response missing organic array".to_string())?;
            for item in items {
                if out.len() >= max_results {
                    break;
                }
                let url = item.get_str("link").unwrap_or("").trim();
                let title = normalize_ws(item.get_str("title").unwrap_or(""));
                if !valid_http_url(url) || title.is_empty() {
                    continue;
                }
                let snippet = normalize_ws(item.get_str("snippet").unwrap_or(""));
                out.push(ProviderResult {
                    title: truncate_chars(&title, 200),
                    snippet: truncate_chars(&snippet, 500),
                    url: url.to_string(),
                    source: source.clone(),
                    full_content: String::new(),
                    published_date: item.get_str("date").unwrap_or("").to_string(),
                });
            }
        }
        "bocha" => {
            let items = root
                .get("data")
                .and_then(|d| d.get("webPages"))
                .and_then(|wp| wp.get_array("value"))
                .ok_or_else(|| "bocha response missing data.webPages.value array".to_string())?;
            for item in items {
                if out.len() >= max_results {
                    break;
                }
                let url = item.get_str("url").unwrap_or("").trim();
                let title = normalize_ws(item.get_str("name").unwrap_or(""));
                if !valid_http_url(url) || title.is_empty() {
                    continue;
                }
                let summary = item.get_str("summary").unwrap_or("").trim();
                let snippet_raw = item.get_str("snippet").unwrap_or("").trim();
                let snippet = normalize_ws(if !snippet_raw.is_empty() {
                    snippet_raw
                } else {
                    summary
                });
                let full_content = if summary.len() >= 300 {
                    summary.to_string()
                } else {
                    String::new()
                };
                out.push(ProviderResult {
                    title: truncate_chars(&title, 200),
                    snippet: truncate_chars(&snippet, 500),
                    url: url.to_string(),
                    source: source.clone(),
                    full_content,
                    published_date: item.get_str("datePublished").unwrap_or("").to_string(),
                });
            }
        }
        other => return Err(format!("unsupported BYOK search provider: {other}")),
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_all_five_byok_providers() {
        let req =
            build_provider_request("tavily", "vLLM tensor parallel", 5, "week", true, "tvly-k")
                .unwrap();
        assert_eq!(req.method, "POST");
        assert!(req.body_json.contains("\"time_range\":\"week\""));
        let rows = parse_provider_response(
            "tavily",
            r#"{"results":[{"title":"vLLM Docs","url":"https://docs.vllm.ai/en/latest/","content":"Short","raw_content":"Full page body","published_date":"2026-11-30"}]}"#,
            5,
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].full_content, "Full page body");
        assert_eq!(rows[0].source, "API:tavily");

        let req_b =
            build_provider_request("brave_api", "rust pyo3", 6, "month", false, "brv-k").unwrap();
        assert_eq!(req_b.method, "GET");
        assert!(req_b
            .params
            .iter()
            .any(|(k, v)| k == "freshness" && v == "pm"));
        let rows_b = parse_provider_response(
            "brave_api",
            r#"{"web":{"results":[{"title":"PyO3","url":"https://pyo3.rs/","description":"Rust bindings","extra_snippets":["abi3 wheels"]}]}}"#,
            5,
        )
        .unwrap();
        assert_eq!(rows_b[0].snippet, "Rust bindings abi3 wheels");

        let req_e =
            build_provider_request("exa", "neural retrieval", 4, "", false, "exa-k").unwrap();
        assert_eq!(req_e.url, "https://api.exa.ai/search");
        let rows_e = parse_provider_response(
            "exa",
            r#"{"results":[{"title":"Neural IR","url":"https://arxiv.org/abs/2401.00001","highlights":["Dense retrieval wins"]}]}"#,
            4,
        )
        .unwrap();
        assert_eq!(rows_e[0].snippet, "Dense retrieval wins");

        let req_s =
            build_provider_request("serper", "gemini pricing", 8, "day", false, "srp-k").unwrap();
        assert!(req_s.body_json.contains("\"tbs\":\"qdr:d\""));
        let rows_s = parse_provider_response(
            "serper",
            r#"{"organic":[{"title":"Gemini Pricing","link":"https://ai.google.dev/pricing","snippet":"Per million tokens","date":"1 day ago"}]}"#,
            8,
        )
        .unwrap();
        assert_eq!(rows_s[0].url, "https://ai.google.dev/pricing");

        let req_bo =
            build_provider_request("bocha", "2026新能源销量", 6, "month", false, "bch-k").unwrap();
        assert!(req_bo.body_json.contains("\"freshness\":\"oneMonth\""));
        let rows_bo = parse_provider_response(
            "bocha",
            r#"{"data":{"webPages":{"value":[{"name":"销量汇总","url":"https://example.cn/ev","snippet":"摘要","summary":"详细正文内容"}]}}}"#,
            6,
        )
        .unwrap();
        assert_eq!(rows_bo[0].title, "销量汇总");
    }

    #[test]
    fn rejects_non_http_urls_and_missing_keys() {
        assert_eq!(
            build_provider_request("tavily", "q", 5, "", false, "").unwrap_err(),
            "missing API key for provider tavily"
        );
        assert_eq!(
            build_provider_request("nonexistent", "q", 5, "", false, "k").unwrap_err(),
            "unsupported BYOK search provider: nonexistent"
        );
        let rows = parse_provider_response(
            "serper",
            r#"{"organic":[{"title":"Bad","link":"javascript:alert(1)","snippet":"x"}]}"#,
            5,
        )
        .unwrap();
        assert!(rows.is_empty());
    }
}
