//! The owner-bound resident route into the common public search pipeline.

use std::{path::PathBuf, sync::Arc};

use futures::future::BoxFuture;
use reqwest::{Request, RequestBuilder, Response};
use serde_json::{json, Value};
use tofu_search_native::evidence::{coverage_complete, EvidencePage};
use tofu_search_native::formatting::SearchDiagnostics;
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

fn exa_rows_to_candidates(rows: Vec<EngineRow>, skip_domains: &[String]) -> Vec<SearchCandidate> {
    rows.into_iter()
        .filter(|row| !url_is_blocked(&row.url, skip_domains))
        .map(|row| {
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
            candidate
        })
        .collect()
}

fn merge_exa_candidates(results: &mut Vec<SearchCandidate>, candidates: Vec<SearchCandidate>) {
    for candidate in candidates {
        if let Some(existing) = results
            .iter_mut()
            .find(|existing| existing.url == candidate.url)
        {
            if existing.full_content.trim().is_empty() {
                existing.full_content = candidate.full_content;
            }
            if existing.snippet.trim().is_empty() {
                existing.snippet = candidate.snippet;
            }
            continue;
        }
        results.push(candidate);
    }
}

fn candidates_cover(query: &str, candidates: &[SearchCandidate], budget: usize) -> bool {
    let pages: Vec<EvidencePage> = candidates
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
    !pages.is_empty() && coverage_complete(query, &pages, budget)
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

struct CachedSearchRuntimes {
    fingerprint: String,
    routed: Arc<SearchRuntime>,
    direct: Option<Arc<SearchRuntime>>,
}

pub(crate) struct ManagedSearch {
    config_dir: PathBuf,
    network: Arc<SearchNetwork>,
    runtimes: std::sync::Mutex<Option<CachedSearchRuntimes>>,
}

fn read_search_setting(settings: &json_lite::JsonValue, keys: &[&str]) -> Option<String> {
    let lookup_in = |obj: &json_lite::JsonValue| -> Option<String> {
        for key in keys {
            if let Some(val) = obj
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(val.to_owned());
            }
        }
        None
    };
    lookup_in(settings)
        .or_else(|| settings.get("web_search").and_then(lookup_in))
        .or_else(|| settings.get("search").and_then(lookup_in))
        .or_else(|| settings.get("search_config").and_then(lookup_in))
}

fn apply_settings_byok_keys(config: &mut RuntimeConfig, settings: &json_lite::JsonValue) {
    if config.tavily_api_key.is_none() {
        config.tavily_api_key = read_search_setting(settings, &["tavily_api_key", "tavilyApiKey"]);
    }
    if config.brave_api_key.is_none() {
        config.brave_api_key = read_search_setting(settings, &["brave_api_key", "braveApiKey"]);
    }
    if config.exa_api_key.is_none() {
        config.exa_api_key = read_search_setting(settings, &["exa_api_key", "exaApiKey"]);
    }
    if config.serper_api_key.is_none() {
        config.serper_api_key = read_search_setting(settings, &["serper_api_key", "serperApiKey"]);
    }
    if config.bocha_api_key.is_none() {
        config.bocha_api_key = read_search_setting(settings, &["bocha_api_key", "bochaApiKey"]);
    }
    if config.searxng_url.is_none() {
        config.searxng_url = read_search_setting(settings, &["searxng_url", "searxngUrl"]);
    }
}

fn runtime_config_fingerprint(config: &RuntimeConfig) -> String {
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        config.safety.skip_domains,
        config.tavily_api_key,
        config.brave_api_key,
        config.exa_api_key,
        config.serper_api_key,
        config.bocha_api_key,
        config.searxng_url
    )
}

async fn read_server_config(config_dir: &std::path::Path) -> std::io::Result<String> {
    let config_path = config_dir.join("server_config.json");
    tokio::task::spawn_blocking(move || {
        crate::relay::read_regular_nofollow_to_string_bounded(
            &config_path,
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES,
        )
    })
    .await
    .map_err(std::io::Error::other)?
}

impl ManagedSearch {
    pub(crate) fn new(config_dir: PathBuf, network: NetworkClient) -> Self {
        Self {
            config_dir,
            network: Arc::new(SearchNetwork(network)),
            runtimes: std::sync::Mutex::new(None),
        }
    }

    fn get_or_build_runtimes(
        &self,
        config: RuntimeConfig,
    ) -> Result<(Arc<SearchRuntime>, Option<Arc<SearchRuntime>>), CallError> {
        let fp = runtime_config_fingerprint(&config);
        let mut guard = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            if cached.fingerprint == fp {
                return Ok((Arc::clone(&cached.routed), cached.direct.clone()));
            }
        }
        let fallback_config = config.clone();
        let routed = Arc::new(
            SearchRuntime::with_transport(config, self.network.clone())
                .map_err(|_| CallError::Error("Web search transport could not start".into()))?,
        );
        let direct = SearchRuntime::new(fallback_config).ok().map(Arc::new);
        *guard = Some(CachedSearchRuntimes {
            fingerprint: fp,
            routed: Arc::clone(&routed),
            direct: direct.clone(),
        });
        Ok((routed, direct))
    }

    pub(crate) async fn run(&self, params: &Value) -> Result<Value, CallError> {
        let query = params["query"].as_str().unwrap_or_default().trim();
        if query.is_empty() {
            return Err(CallError::Invalid("Web search requires a query".into()));
        }
        let policy_error = || CallError::Error("Web search settings cannot be verified".into());
        let settings = read_server_config(&self.config_dir)
            .await
            .map_err(|_| policy_error())?;
        let settings = json_lite::parse(&settings).map_err(|_| policy_error())?;
        let mut config = RuntimeConfig::from_env();
        apply_settings_byok_keys(&mut config, &settings);
        config.safety.skip_domains =
            strict_saved_skip_domains(&settings).map_err(|_| policy_error())?;
        config.safety.block_private_addresses = true;
        config.safety.allow_private_hosts.clear();
        let skip_domains = config.safety.skip_domains.clone();
        let exa_blocked = exa_mcp_is_blocked(&config, &skip_domains);
        // Reuse persistent SearchRuntime instances across queries so FetchCache,
        // DomainCircuitBreaker, and HTTP connection pools stay warm.
        let (runtime, direct_runtime) = self.get_or_build_runtimes(config)?;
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
        // Start free discovery and the keyless content lane together, but
        // only let the content lane win when its text covers every facet.
        // Otherwise keep the free/official rows, which carry the source
        // coverage the content lane may lack.
        let content_budget = request.content_budget_chars.unwrap_or(18_000);
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let free = runtime.web_search_with_progress(&request, Some(progress_tx));
        let exa = async {
            if exa_blocked {
                return None;
            }
            let direct = direct_runtime.as_ref()?;
            let rows = direct
                .search_exa_mcp(&request.query, request.max_results)
                .await
                .ok()?;
            Some(exa_rows_to_candidates(rows, &skip_domains))
        };
        tokio::pin!(free, exa);
        let mut free_result: Option<SearchResponse> = None;
        let mut exa_candidates: Option<Vec<SearchCandidate>> = None;
        let mut free_done = false;
        let mut exa_done = false;
        loop {
            tokio::select! {
                biased;
                result = &mut free, if !free_done => {
                    free_done = true;
                    free_result = Some(result);
                    if free_result.as_ref().is_some_and(|response| {
                        candidates_cover(query, &response.results, content_budget)
                    }) {
                        break;
                    }
                    if exa_done {
                        break;
                    }
                }
                rows = &mut exa, if !exa_done => {
                    exa_done = true;
                    exa_candidates = rows;
                    if exa_candidates.as_ref().is_some_and(|candidates| {
                        candidates_cover(query, candidates, content_budget)
                    }) {
                        break;
                    }
                    if free_done {
                        break;
                    }
                }
            }
        }
        let mut result = free_result.unwrap_or_else(|| SearchResponse {
            results: Vec::new(),
            diagnostics: SearchDiagnostics::default(),
            formatted: String::new(),
        });

        // The shared route authority may have no configured route for a
        // keyless engine. If both lanes failed, retry through the ordinary
        // HTTP client before accepting an empty result.
        let transport_unreachable = result
            .diagnostics
            .engine_errors
            .values()
            .any(|error| error.contains("network_error"));
        if result.results.is_empty() && transport_unreachable {
            if let Some(direct) = direct_runtime.as_ref() {
                result = direct.web_search(&request).await;
            }
        }

        // Rows emitted by free engines before the winner are already observed;
        // merge them even when the content lane won, so their authority-host
        // hints and corroborating URLs are not lost.
        let mut free_progress = Vec::new();
        while let Ok(rows) = progress_rx.try_recv() {
            free_progress.extend(exa_rows_to_candidates(rows, &skip_domains));
        }
        if let Some(candidates) = exa_candidates {
            merge_exa_candidates(&mut result.results, candidates);
        }
        if !free_progress.is_empty() {
            merge_exa_candidates(&mut result.results, free_progress);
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
        let candidates = exa_rows_to_candidates(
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
        merge_exa_candidates(&mut results, candidates);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://allowed.example/report");
        assert_eq!(results[0].full_content, "allowed body");
        assert_eq!(results[0].snippet, "allowed snippet");
        assert_eq!(results[1].url, "https://other.example/page");
        assert_eq!(results[1].relevance, "lexical_match");
        assert!(!results.iter().any(|c| c.url.contains("blocked.example")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_server_config_rejects_symlinks_and_oversized_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("server_config.json");
        std::fs::write(&target, "{}").unwrap();
        assert_eq!(read_server_config(outside.path()).await.unwrap(), "{}");

        symlink(&target, dir.path().join("server_config.json")).unwrap();
        assert!(
            read_server_config(dir.path()).await.is_err(),
            "symlinked server_config.json must be rejected"
        );

        let big_dir = tempfile::tempdir().unwrap();
        let big = std::fs::File::create(big_dir.path().join("server_config.json")).unwrap();
        big.set_len(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES as u64 + 1)
            .unwrap();
        let err = read_server_config(big_dir.path())
            .await
            .expect_err("oversized server_config.json must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let missing_dir = tempfile::tempdir().unwrap();
        let err = read_server_config(missing_dir.path())
            .await
            .expect_err("missing server_config.json must return NotFound");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let binding = crate::network::native::NativeNetworkBinding::for_process(
            7,
            outside.path().to_path_buf(),
            tokio::runtime::Handle::current(),
            None,
        )
        .unwrap();
        let search = ManagedSearch::new(dir.path().to_path_buf(), binding.exact_client(None));
        let err = search
            .run(&json!({"query": "test"}))
            .await
            .expect_err("ManagedSearch::run must fail closed on symlinked server_config.json");
        assert_eq!(err.kind(), "error");
        assert_eq!(err.message(), "Web search settings cannot be verified");
        binding.close();
    }
}
