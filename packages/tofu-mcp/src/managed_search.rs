//! The owner-bound resident route into the common public search pipeline.

use std::{path::PathBuf, sync::Arc};

use futures::future::BoxFuture;
use reqwest::{Request, RequestBuilder, Response};
use serde_json::{json, Value};
use tofu_search_native::evidence::{coverage_complete, EvidencePage};
use tofu_search_native::fusion::SearchCandidate;
use tofu_search_native::host_search::strict_saved_skip_domains;
use tofu_search_native::http_fetch::{
    RuntimeConfig, SearchHttpTransport, SearchRequest, SearchResponse, SearchRuntime,
};
use tofu_search_native::json_lite;
use tofu_search_native::safety::url_is_blocked;
use tofu_search_native::vertical_parsers::EngineRow;

use crate::errors::CallError;
use crate::network::{NetworkClient, NetworkError};

const DEFAULT_EXA_MCP_URL: &str = "https://mcp.exa.ai/mcp";

fn exa_mcp_is_blocked(config: &RuntimeConfig, skip_domains: &[String]) -> bool {
    let exa_url = config
        .endpoints
        .exa_mcp_url
        .as_deref()
        .unwrap_or(DEFAULT_EXA_MCP_URL);
    url_is_blocked(exa_url, skip_domains)
}

fn merge_exa_rows(
    results: &mut Vec<SearchCandidate>,
    rows: Vec<EngineRow>,
    skip_domains: &[String],
) {
    for row in rows {
        if url_is_blocked(&row.url, skip_domains) {
            continue;
        }
        if let Some(existing) = results
            .iter_mut()
            .find(|candidate| candidate.url == row.url)
        {
            if existing.full_content.trim().is_empty() {
                existing.full_content = row.full_content;
            }
            if existing.snippet.trim().is_empty() {
                existing.snippet = row.snippet;
            }
            continue;
        }
        let mut candidate = SearchCandidate {
            title: row.title,
            snippet: row.snippet,
            url: row.url,
            source: row.source,
            full_content: row.full_content,
            published_date: row.published_date,
            ..SearchCandidate::default()
        };
        candidate.relevance = "lexical_match".into();
        results.push(candidate);
    }
}

struct SearchNetwork(NetworkClient);

impl SearchHttpTransport for SearchNetwork {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, (String, String)>> {
        Box::pin(async move {
            self.0
                .send_authorized(
                    request.url().as_str(),
                    || {
                        std::future::ready(request.try_clone().ok_or_else(|| {
                            NetworkError::Authority("search request cannot be cloned".into())
                        }))
                    },
                    |client, request| RequestBuilder::from_parts(client.clone(), request),
                )
                .await
                .map_err(|error| match error {
                    NetworkError::Http(error) if error.is_timeout() => {
                        ("timeout".into(), "Search source timed out".into())
                    }
                    _ => (
                        "network_error".into(),
                        "Search source could not be reached through the shared network".into(),
                    ),
                })
        })
    }
}

pub(crate) struct ManagedSearch {
    config_dir: PathBuf,
    network: Arc<SearchNetwork>,
}

impl ManagedSearch {
    pub(crate) fn new(config_dir: PathBuf, network: NetworkClient) -> Self {
        Self {
            config_dir,
            network: Arc::new(SearchNetwork(network)),
        }
    }

    pub(crate) async fn run(&self, params: &Value) -> Result<Value, CallError> {
        let query = params["query"].as_str().unwrap_or_default().trim();
        if query.is_empty() {
            return Err(CallError::Invalid("Web search requires a query".into()));
        }
        let policy_error = || CallError::Error("Web search settings cannot be verified".into());
        let settings = std::fs::read_to_string(self.config_dir.join("server_config.json"))
            .map_err(|_| policy_error())?;
        let settings = json_lite::parse(&settings).map_err(|_| policy_error())?;
        let mut config = RuntimeConfig::from_env();
        config.safety.skip_domains =
            strict_saved_skip_domains(&settings).map_err(|_| policy_error())?;
        config.safety.block_private_addresses = true;
        config.safety.allow_private_hosts.clear();
        let skip_domains = config.safety.skip_domains.clone();
        let fallback_config = config.clone();
        let exa_blocked = exa_mcp_is_blocked(&fallback_config, &skip_domains);
        let runtime = SearchRuntime::with_transport(config, self.network.clone())
            .map_err(|_| CallError::Error("Web search transport could not start".into()))?;
        let request = SearchRequest {
            query: query.into(),
            freshness: params["freshness"].as_str().unwrap_or_default().into(),
            max_results: params["max_results"].as_i64().unwrap_or(6).clamp(1, 20) as usize,
            content_budget_chars: params["content_budget_chars"]
                .as_u64()
                .map(|n| n.clamp(256, 200_000) as usize),
            // This transport is for search provider requests. Candidate pages
            // use the separate public or owner-browser read tool.
            fetch_pages: false,
            fetch_tool_name: "web_fetch".into(),
            ..SearchRequest::default()
        };
        let mut result = runtime.web_search(&request).await;

        // The shared route authority may have no configured route for a
        // keyless engine (Mwmbl currently returns RoutesExhausted). Search is
        // the one place where a loopback operator proxy is an admitted direct
        // route, so retry through the ordinary HTTP client before accepting
        // an empty result set. Keep whichever response delivered more rows.
        let transport_unreachable = result
            .diagnostics
            .engine_errors
            .values()
            .any(|error| error.contains("network_error"));
        let direct_runtime = SearchRuntime::new(fallback_config).ok();
        if transport_unreachable {
            if let Some(direct) = direct_runtime.as_ref() {
                let retry = direct.web_search(&request).await;
                let score = |response: &SearchResponse| {
                    response.results.len() + response.diagnostics.unverified_candidates.len()
                };
                if score(&retry) > score(&result) {
                    result = retry;
                }
            }
        }

        // The free discovery engines answer with snippets, not page text. Use
        // the keyless Exa MCP content lane as a supplement when any row lacks
        // text, then prefer content-bearing rows. This is the same
        // `EvidencePage` contract the self-hosted reader uses; it does not
        // replace the free ranking, and a rate-limited content lane is simply
        // ignored.
        let content_pages: Vec<EvidencePage> = result
            .results
            .iter()
            .filter(|candidate| !candidate.full_content.trim().is_empty())
            .map(|candidate| EvidencePage {
                url: candidate.url.clone(),
                title: candidate.title.clone(),
                published: candidate.published_date.clone(),
                text: Some(candidate.full_content.clone()),
                source: candidate.source.clone(),
                ..EvidencePage::default()
            })
            .collect();
        let content_budget = request.content_budget_chars.unwrap_or(18_000);
        let needs_content =
            result.results.is_empty() || !coverage_complete(query, &content_pages, content_budget);
        if needs_content && !exa_blocked {
            if let Some(direct) = direct_runtime.as_ref() {
                if let Ok(rows) = direct.search_exa_mcp(query, request.max_results).await {
                    merge_exa_rows(&mut result.results, rows, &skip_domains);
                }
            }
        }
        result
            .results
            .sort_by_key(|candidate| candidate.full_content.trim().is_empty());
        result.results.truncate(request.max_results);

        let results: Vec<Value> = result
            .results
            .iter()
            .map(|candidate| {
                json!({
                    "title": candidate.title,
                    "url": candidate.url,
                    "snippet": candidate.snippet,
                    "published": candidate.published_date,
                    "source": candidate.source,
                    "relevance": candidate.relevance,
                    "content": candidate.full_content,
                })
            })
            .collect();
        let unverified: Vec<Value> = result
            .diagnostics
            .unverified_candidates
            .iter()
            .map(|candidate| {
                json!({
                    "title": candidate.title,
                    "url": candidate.url,
                })
            })
            .collect();
        Ok(json!({
            "output": result.formatted,
            "is_error": matches!(result.diagnostics.reason.as_str(), "network_error" | "query_too_long"),
            "results": results,
            "unverified": unverified,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn provider_requests_keep_query_scope_on_the_exact_native_route() {
        let config_dir = tempfile::tempdir().unwrap();
        std::fs::write(config_dir.path().join("server_config.json"), "{}").unwrap();
        let binding = crate::network::native::NativeNetworkBinding::for_process(
            7,
            config_dir.path().to_path_buf(),
            tokio::runtime::Handle::current(),
            None,
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let wire = String::from_utf8(request).unwrap();
            assert!(
                wire.starts_with("GET /search?q=urban+water+quality&format=json&time_range=month "),
                "{wire}"
            );
            let body = r#"{"results":[{"title":"Urban water quality","url":"https://utility.example/report","content":"Public water quality measurements"},{"title":"Urban water quality","url":"https://blocked.example/report","content":"Public water quality measurements"}]}"#;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let mut config = RuntimeConfig {
            searxng_url: Some(url),
            ..RuntimeConfig::default()
        };
        // The loopback provider belongs to the fixture, not tool input.
        config.safety.skip_domains.push("blocked.example".into());
        let runtime = SearchRuntime::with_transport(
            config,
            Arc::new(SearchNetwork(binding.exact_client(None))),
        )
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.web_search(&SearchRequest {
                query: "urban water quality".into(),
                freshness: "month".into(),
                engines: vec!["SearXNG".into()],
                fetch_pages: false,
                ..SearchRequest::default()
            }),
        )
        .await
        .unwrap();
        fixture.await.unwrap();
        assert!(result.formatted.contains("https://utility.example/report"));
        assert!(!result.formatted.contains("blocked.example"));
        binding.close();
    }

    #[test]
    fn skip_domains_blocks_exa_endpoint_and_filters_exa_rows() {
        let mut config = RuntimeConfig::default();
        assert!(exa_mcp_is_blocked(&config, &["exa.ai".into()]));
        assert!(!exa_mcp_is_blocked(&config, &["blocked.example".into()]));

        config.endpoints.exa_mcp_url = Some("https://custom.exa.test/mcp".into());
        assert!(exa_mcp_is_blocked(&config, &["exa.test".into()]));
        assert!(!exa_mcp_is_blocked(&config, &["exa.ai".into()]));

        let skip_domains = vec!["blocked.example".to_string()];
        let mut results = vec![SearchCandidate {
            title: "Existing".into(),
            url: "https://allowed.example/report".into(),
            ..SearchCandidate::default()
        }];
        merge_exa_rows(
            &mut results,
            vec![
                EngineRow {
                    title: "Blocked".into(),
                    snippet: "blocked snippet".into(),
                    url: "https://sub.blocked.example/secret".into(),
                    source: "Exa MCP".into(),
                    full_content: "blocked body".into(),
                    ..EngineRow::default()
                },
                EngineRow {
                    title: "Existing".into(),
                    snippet: "allowed snippet".into(),
                    url: "https://allowed.example/report".into(),
                    source: "Exa MCP".into(),
                    full_content: "allowed body".into(),
                    ..EngineRow::default()
                },
                EngineRow {
                    title: "New Allowed".into(),
                    snippet: "new snippet".into(),
                    url: "https://other.example/page".into(),
                    source: "Exa MCP".into(),
                    full_content: "new body".into(),
                    ..EngineRow::default()
                },
            ],
            &skip_domains,
        );
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://allowed.example/report");
        assert_eq!(results[0].full_content, "allowed body");
        assert_eq!(results[0].snippet, "allowed snippet");
        assert_eq!(results[1].url, "https://other.example/page");
        assert_eq!(results[1].relevance, "lexical_match");
        assert!(!results.iter().any(|c| c.url.contains("blocked.example")));
    }
}
