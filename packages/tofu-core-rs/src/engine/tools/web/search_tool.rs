use std::thread;
use std::time::Instant;

use serde_json::{json, Value};
use tofu_search_native::formatting::{format_search_for_tool_response, FormatOptions};
use tofu_search_native::fusion::{fuse_and_rank_batches, FusePipelineOptions, SearchCandidate};
use tofu_search_native::providers_api;
use tofu_search_native::vertical_parsers::{
    parse_ddg_instant_answer_json, parse_gateway_json, parse_searxng_json, EngineRow,
};

use crate::engine::cancel::CancelToken;
use crate::engine::tools::mcp::McpHostClient;
use crate::engine::tools::web_evidence::{augment_search, prior_evidence_output, SearchHit};
use crate::engine::types::ToolRun;

use super::extract::*;
use super::http_fetch::*;
use super::http_wire::*;
use super::*;

pub(super) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else if byte == b' ' {
            out.push('+');
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub(super) fn append_query_param(base: &str, key: &str, value: &str) -> String {
    let sep = if base.contains('?') { '&' } else { '?' };
    format!(
        "{base}{sep}{}={}",
        percent_encode(key),
        percent_encode(value)
    )
}

#[derive(Debug, Clone)]
pub(super) struct SearchResultRow {
    pub(super) title: String,
    pub(super) url: String,
    pub(super) snippet: String,
    pub(super) source: String,
}

pub(super) fn parse_search_results_json(
    body: &str,
    provider: SearchProviderKind,
) -> Vec<SearchResultRow> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    // 1. Standard `{results: [...]}` (SearXNG, Tavily, Gateway)
    if let Some(arr) = val
        .get("results")
        .or_else(|| val.get("data"))
        .or_else(|| val.get("web").and_then(|w| w.get("results")))
        .or_else(|| val.get("organic"))
        .and_then(Value::as_array)
    {
        for item in arr {
            let url = item
                .get("url")
                .or_else(|| item.get("link"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if url.is_empty() {
                continue;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(url)
                .trim();
            let snippet = item
                .get("snippet")
                .or_else(|| item.get("content"))
                .or_else(|| item.get("description"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let source = item
                .get("source")
                .or_else(|| item.get("engine"))
                .and_then(Value::as_str)
                .unwrap_or(match provider {
                    SearchProviderKind::Searxng => "SearXNG",
                    SearchProviderKind::Tavily => "Tavily",
                    SearchProviderKind::Brave => "Brave",
                    SearchProviderKind::DuckDuckGo => "DuckDuckGo",
                    SearchProviderKind::Gateway | SearchProviderKind::Auto => "Web",
                });
            out.push(SearchResultRow {
                title: title.to_owned(),
                url: url.to_owned(),
                snippet: snippet.to_owned(),
                source: source.to_owned(),
            });
        }
    }

    // 2. DuckDuckGo Instant Answer `{AbstractText, AbstractURL, RelatedTopics}`
    if out.is_empty() {
        if let (Some(text), Some(url)) = (
            val.get("AbstractText")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            val.get("AbstractURL")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) {
            let title = val
                .get("Heading")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(url);
            out.push(SearchResultRow {
                title: title.to_owned(),
                url: url.to_owned(),
                snippet: text.to_owned(),
                source: "DuckDuckGo".to_owned(),
            });
        }
        if let Some(topics) = val.get("RelatedTopics").and_then(Value::as_array) {
            for topic in topics {
                let Some(url) = topic.get("FirstURL").and_then(Value::as_str) else {
                    continue;
                };
                let text = topic.get("Text").and_then(Value::as_str).unwrap_or("");
                let title = text.split(" - ").next().unwrap_or(url);
                out.push(SearchResultRow {
                    title: title.to_owned(),
                    url: url.to_owned(),
                    snippet: text.to_owned(),
                    source: "DuckDuckGo".to_owned(),
                });
            }
        }
    }

    out
}

pub(super) fn candidate_from_engine_row(row: EngineRow) -> SearchCandidate {
    SearchCandidate {
        title: row.title,
        snippet: row.snippet,
        url: row.url,
        source: row.source,
        full_content: row.full_content,
        published_date: row.published_date,
        upstream_engines: row.upstream_engines,
        engine_count: row.engine_count,
        ..Default::default()
    }
}

pub(super) fn parse_provider_candidates(
    body: &str,
    provider: SearchProviderKind,
    query: &str,
    max_results: usize,
    freshness: &str,
    api_key: &str,
) -> Vec<SearchCandidate> {
    match provider {
        SearchProviderKind::Searxng => parse_searxng_json(body, max_results)
            .map(|parsed| {
                parsed
                    .rows
                    .into_iter()
                    .map(candidate_from_engine_row)
                    .collect()
            })
            .unwrap_or_default(),
        SearchProviderKind::Tavily | SearchProviderKind::Brave => {
            let pname = match provider {
                SearchProviderKind::Tavily => "tavily",
                SearchProviderKind::Brave => "brave_api",
                _ => unreachable!(),
            };
            providers_api::parse_provider_response(pname, body, max_results)
                .map(|rows| {
                    rows.into_iter()
                        .map(|r| SearchCandidate {
                            title: r.title,
                            snippet: r.snippet,
                            url: r.url,
                            source: r.source,
                            full_content: r.full_content,
                            published_date: r.published_date,
                            ..Default::default()
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        SearchProviderKind::DuckDuckGo => parse_ddg_instant_answer_json(body, query, max_results)
            .map(|rows| rows.into_iter().map(candidate_from_engine_row).collect())
            .unwrap_or_default(),
        SearchProviderKind::Gateway => {
            parse_gateway_json(body, "", "Gateway", api_key, false, freshness, None)
                .ok()
                .flatten()
                .map(|rows| rows.into_iter().map(candidate_from_engine_row).collect())
                .unwrap_or_default()
        }
        SearchProviderKind::Auto => Vec::new(),
    }
}

// ── Built-in tool entry points ───────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct SearchQuerySpec {
    pub(super) query: String,
    pub(super) freshness: Option<String>,
    pub(super) vertical: Option<String>,
    pub(super) depth: String,
    pub(super) max_results: Option<usize>,
}

pub(super) fn execute_single_search(
    config: &WebToolConfig,
    managed_search: Option<(&McpHostClient, u64)>,
    spec: &SearchQuerySpec,
    max_chars: usize,
    cancel: &CancelToken,
    deadline: Instant,
) -> ToolRun {
    let trimmed = spec.query.trim();
    if trimmed.is_empty() {
        return ToolRun::Finished {
            output: "Error: web_search query must be non-empty".into(),
            is_error: true,
        };
    }
    if trimmed.chars().count() > WEB_SEARCH_MAX_QUERY_CHARS {
        return ToolRun::Finished {
            output: format!(
                "Error: web_search query exceeds {WEB_SEARCH_MAX_QUERY_CHARS} characters"
            ),
            is_error: true,
        };
    }
    if spec.depth != "scan" {
        if let Some(output) = prior_evidence_output(
            config,
            trimmed,
            max_chars,
            spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS),
        ) {
            return ToolRun::Finished {
                output,
                is_error: false,
            };
        }
    }
    let Some(endpoint) = config
        .search_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        if let Some((host, owner)) = managed_search {
            // The first search on a cold host can lose every engine to
            // connection setup and the discovery deadline while still having
            // warmed the clients. One retry is only made when the host
            // reported an error and produced no established or unverified
            // rows, so a genuine empty result is not searched twice.
            let mut attempt = 0;
            let result = loop {
                attempt += 1;
                let result = host.request(
                    "native_web_search",
                    json!({
                        "owner_user_id": owner,
                        "query": trimmed,
                        "freshness": spec.freshness.clone(),
                        "max_results": spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS),
                        "content_budget_chars": max_chars,
                    }),
                    Some(cancel),
                );
                let retry = attempt == 1
                    && !cancel.is_cancelled()
                    && Instant::now() < deadline
                    && result.as_ref().is_ok_and(|value| {
                        value["is_error"].as_bool() == Some(true)
                            && value["results"]
                                .as_array()
                                .is_none_or(|rows| rows.is_empty())
                            && value["unverified"]
                                .as_array()
                                .is_none_or(|rows| rows.is_empty())
                    });
                if !retry {
                    break result;
                }
            };
            if cancel.is_cancelled()
                || result
                    .as_ref()
                    .is_err_and(|error| error.kind == "cancelled")
            {
                return ToolRun::Cancelled { entered: true };
            }
            if let Ok(result) = result {
                if let (Some(output), Some(is_error)) =
                    (result["output"].as_str(), result["is_error"].as_bool())
                {
                    let limit = spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS);
                    let mut hits: Vec<SearchHit> = result["results"]
                        .as_array()
                        .map(|rows| rows.iter().filter_map(SearchHit::from_json).collect())
                        .unwrap_or_default();
                    hits.truncate(limit);
                    if hits.len() < limit {
                        let extra: Vec<SearchHit> = result["unverified"]
                            .as_array()
                            .map(|rows| {
                                rows.iter()
                                    .filter_map(SearchHit::from_unverified_json)
                                    .collect()
                            })
                            .unwrap_or_default();
                        hits.extend(extra.into_iter().take(limit - hits.len()));
                    }
                    if !is_error && spec.depth != "scan" {
                        if let Some(augmented) = augment_search(
                            config,
                            trimmed,
                            &hits,
                            output,
                            max_chars,
                            &spec.depth,
                            cancel,
                            deadline,
                        ) {
                            return ToolRun::Finished {
                                output: augmented,
                                is_error: false,
                            };
                        }
                    }
                    return ToolRun::Finished {
                        output: output.to_owned(),
                        is_error,
                    };
                }
            }
            return ToolRun::Finished {
                output: "Web search could not reach its managed search host. Coverage is unknown."
                    .into(),
                is_error: true,
            };
        }
        return ToolRun::Finished {
            output: "Error: web_search endpoint is not configured".into(),
            is_error: true,
        };
    };

    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    let (method, target_url, body_bytes) = match config.search_provider {
        SearchProviderKind::Tavily => {
            headers.push(("Content-Type".into(), "application/json".into()));
            let mut payload = json!({
                "query": trimmed,
                "search_depth": if spec.depth == "deep" { "advanced" } else { "basic" },
            });
            if let Some(ref key) = config.search_api_key {
                payload["api_key"] = json!(key);
            }
            (
                "POST",
                endpoint.to_owned(),
                Some(serde_json::to_vec(&payload).unwrap_or_default()),
            )
        }
        SearchProviderKind::Brave => {
            if let Some(ref key) = config.search_api_key {
                headers.push(("X-Subscription-Token".into(), key.clone()));
            }
            let mut u = append_query_param(endpoint, "q", trimmed);
            if let Some(ref f) = spec.freshness {
                u = append_query_param(&u, "freshness", f);
            }
            ("GET", u, None)
        }
        SearchProviderKind::Searxng => {
            let mut u = append_query_param(endpoint, "q", trimmed);
            u = append_query_param(&u, "format", "json");
            if let Some(ref f) = spec.freshness {
                u = append_query_param(&u, "time_range", f);
            }
            ("GET", u, None)
        }
        SearchProviderKind::DuckDuckGo => {
            let mut u = append_query_param(endpoint, "q", trimmed);
            u = append_query_param(&u, "format", "json");
            ("GET", u, None)
        }
        SearchProviderKind::Gateway | SearchProviderKind::Auto => {
            if let Some(ref key) = config.search_api_key {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
            }
            let mut u = append_query_param(endpoint, "q", trimmed);
            if let Some(ref f) = spec.freshness {
                u = append_query_param(&u, "freshness", f);
            }
            if let Some(ref v) = spec.vertical {
                u = append_query_param(&u, "vertical", v);
            }
            ("GET", u, None)
        }
    };

    // Explicitly configured search endpoints may be local loopback gateways.
    let resp = match http_fetch(
        config,
        method,
        &target_url,
        &headers,
        body_bytes.as_deref(),
        true,
        cancel,
    ) {
        Ok(r) => r,
        Err(HttpFetchError::Refused(reason)) => return ToolRun::RefusedBeforeEntry { reason },
        Err(error @ HttpFetchError::FetchQuality { .. }) => {
            return ToolRun::Finished {
                output: error.to_string(),
                is_error: true,
            };
        }
        Err(HttpFetchError::Cancelled) => return ToolRun::Cancelled { entered: true },
        Err(
            HttpFetchError::Network(msg)
            | HttpFetchError::SharedRouteApproval {
                direct_failure: msg,
                ..
            },
        ) => {
            return ToolRun::Finished {
                output: format!("Error executing web_search for {trimmed:?}: {msg}"),
                is_error: true,
            };
        }
    };
    if resp.status >= 400 {
        let preview = String::from_utf8_lossy(&resp.body);
        let (short, _) = truncate_chars(&preview, 500);
        return ToolRun::Finished {
            output: format!("Search provider HTTP {}: {}", resp.status, short),
            is_error: true,
        };
    }

    let body_text = String::from_utf8_lossy(&resp.body);

    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }

    let limit = spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS);
    let mut candidates = parse_provider_candidates(
        &body_text,
        config.search_provider,
        trimmed,
        limit,
        spec.freshness.as_deref().unwrap_or(""),
        config.search_api_key.as_deref().unwrap_or(""),
    );
    if candidates.is_empty() {
        candidates = parse_search_results_json(&body_text, config.search_provider)
            .into_iter()
            .map(|r| SearchCandidate {
                title: r.title,
                snippet: r.snippet,
                url: r.url,
                source: r.source,
                ..Default::default()
            })
            .collect();
    }

    let ranked = if candidates.is_empty() {
        Vec::new()
    } else {
        let opts = FusePipelineOptions {
            max_results: limit,
            max_chars,
            ..FusePipelineOptions::default()
        };
        let mut rows = match fuse_and_rank_batches(
            trimmed,
            vec![("web".to_owned(), candidates.clone())],
            &opts,
        ) {
            Ok(out) => {
                if out.results.is_empty() {
                    out.unverified
                } else {
                    out.results
                }
            }
            Err(_) => candidates,
        };
        rows.truncate(limit);
        rows
    };

    let output = if ranked.is_empty() {
        format!("No results found for query: {trimmed}")
    } else {
        let fmt_opts = FormatOptions {
            max_total_content_chars: Some(max_chars),
            ..FormatOptions::default()
        };
        let formatted = format_search_for_tool_response(&ranked, None, trimmed, &fmt_opts);
        let (bounded, truncated) = truncate_chars(formatted.trim_end(), max_chars);
        if truncated {
            format!("{bounded}\n...[truncated]")
        } else {
            bounded
        }
    };

    if spec.depth != "scan" {
        let hits: Vec<SearchHit> = ranked
            .iter()
            .map(|row| SearchHit {
                title: row.title.clone(),
                url: row.url.clone(),
                published: if !row.published_date.is_empty() {
                    row.published_date.clone()
                } else {
                    row.publish_date.clone()
                },
                snippet: row.snippet.clone(),
                content: row.full_content.clone(),
                source: if row.source.trim().is_empty() || row.source.eq_ignore_ascii_case("web") {
                    "search".into()
                } else {
                    row.source.clone()
                },
                verified: false,
            })
            .collect();
        if let Some(augmented) = augment_search(
            config,
            trimmed,
            &hits,
            &output,
            max_chars,
            &spec.depth,
            cancel,
            deadline,
        ) {
            return ToolRun::Finished {
                output: augmented,
                is_error: false,
            };
        }
    }
    ToolRun::Finished {
        output,
        is_error: false,
    }
}

/// Built-in `web_search` handler. Supports single `query` or concurrent batch
/// `queries: [{query, freshness?, vertical?, depth?}]` with zero concurrency cap.
pub fn tool_web_search(
    config: &WebToolConfig,
    managed_search: Option<(&McpHostClient, u64)>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if !config.search_enabled {
        return ToolRun::RefusedBeforeEntry {
            reason: "Web search is disabled for this Turn.".into(),
        };
    }
    let deadline = Instant::now() + WEB_SEARCH_TOOL_BUDGET;
    let max_chars = args
        .get("max_chars")
        .or_else(|| args.get("maxChars"))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(256, 200_000))
        .unwrap_or(config.max_output_chars);
    let default_freshness = args
        .get("freshness")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let default_vertical = args
        .get("vertical")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let default_depth = args
        .get("depth")
        .and_then(Value::as_str)
        .unwrap_or("standard")
        .to_owned();
    let default_max_results = args["max_results"]
        .as_u64()
        .map(|n| n.clamp(1, 20) as usize);

    if let Some(batch) = args.get("queries").and_then(Value::as_array) {
        if batch.is_empty() {
            return ToolRun::Finished {
                output: "Error: web_search queries must be a non-empty array".into(),
                is_error: true,
            };
        }
        let specs: Vec<SearchQuerySpec> = batch
            .iter()
            .map(|entry| {
                let query = entry
                    .get("query")
                    .and_then(Value::as_str)
                    .or_else(|| entry.as_str())
                    .unwrap_or("")
                    .to_owned();
                let freshness = entry
                    .get("freshness")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| default_freshness.clone());
                let vertical = entry
                    .get("vertical")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| default_vertical.clone());
                let depth = entry
                    .get("depth")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_depth.clone());
                SearchQuerySpec {
                    query,
                    freshness,
                    vertical,
                    depth,
                    max_results: entry["max_results"]
                        .as_u64()
                        .map(|n| n.clamp(1, 20) as usize)
                        .or(default_max_results),
                }
            })
            .collect();

        let per_budget = (max_chars / specs.len()).max(512);
        // Design Principle 3: launch every query in the batch concurrently on its
        // own OS thread with zero worker-pool / CPU / RAM concurrency caps.
        let results: Vec<(String, ToolRun)> = thread::scope(|scope| {
            let handles: Vec<_> = specs
                .iter()
                .map(|spec| {
                    scope.spawn(move || {
                        let run = execute_single_search(
                            config,
                            managed_search,
                            spec,
                            per_budget,
                            cancel,
                            deadline,
                        );
                        (spec.query.clone(), run)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            ToolRun::Finished {
                                output: "Error: search worker panicked".into(),
                                is_error: true,
                            },
                        )
                    })
                })
                .collect()
        });
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: true };
        }
        let mut sections = Vec::with_capacity(results.len());
        let mut all_err = true;
        for (q, run) in results {
            match run {
                ToolRun::Finished { output, is_error } => {
                    if !is_error {
                        all_err = false;
                    }
                    sections.push(format!("## Query: {q}\n{output}"));
                }
                ToolRun::RefusedBeforeEntry { reason } => {
                    sections.push(format!("## Query: {q}\nRefused: {reason}"));
                }
                ToolRun::Cancelled { .. } => {
                    return ToolRun::Cancelled { entered: true };
                }
                other => {
                    sections.push(format!("## Query: {q}\nError: {other:?}"));
                }
            }
        }
        return ToolRun::Finished {
            output: sections.join("\n\n"),
            is_error: all_err,
        };
    }

    let Some(query) = args.get("query").and_then(Value::as_str) else {
        return ToolRun::Finished {
            output: "Error: web_search requires query or queries".into(),
            is_error: true,
        };
    };
    let spec = SearchQuerySpec {
        query: query.to_owned(),
        freshness: default_freshness,
        vertical: default_vertical,
        depth: default_depth,
        max_results: default_max_results,
    };
    let run = execute_single_search(config, managed_search, &spec, max_chars, cancel, deadline);
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    run
}
