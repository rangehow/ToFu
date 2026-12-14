use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use reqwest::{Client, Method};

use super::config::*;
use super::engine_parsers::*;
use super::orchestrator::*;
use super::page_fetch::*;
use super::*;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn parses_exa_mcp_sse_results_and_rate_limit() {
    let body = r#"event: message
data: {"result":{"content":[{"type":"text","text":"Title: Understanding Success Criterion 2.5.8: Target Size (Minimum)\nURL: https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum\nPublished: N/A\nHighlights:\nThe size of the target is at least 24 by 24 CSS pixels.\n---\n"}]}}"#;
    let rows = parse_exa_mcp_body(body, 3).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, "Exa MCP");
    assert_eq!(
        rows[0].url,
        "https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum"
    );
    assert!(rows[0].full_content.contains("24 by 24 CSS pixels"));

    let limited = r#"{"result":{"_meta":{"ai.exa/rateLimited":true}}}"#;
    assert_eq!(parse_exa_mcp_body(limited, 3).unwrap_err(), "rate_limited");
}

#[tokio::test]
async fn exa_mcp_search_parses_sse_rows_from_the_endpoint() {
    let base = spawn_mock_http(|request| {
            assert!(request.starts_with("POST /?tools=web_search_exa "), "{request}");
            let body = r#"event: message
data: {"result":{"content":[{"type":"text","text":"Title: Understanding Success Criterion 2.5.8\nURL: https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum\nPublished: N/A\nHighlights:\nThe size of the target is at least 24 by 24 CSS pixels.\n---\n"}]}}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;
    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    config.endpoints.exa_mcp_url = Some(base);
    let runtime = SearchRuntime::new(config).unwrap();
    let rows = runtime
        .search_exa_mcp("WCAG 2.5.8 target size", 3)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, "Exa MCP");
    assert!(rows[0].full_content.contains("24 by 24 CSS pixels"));
}

async fn spawn_mock_http(handler: impl Fn(String) -> String + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if let Ok(n) = stream.read(&mut buf).await {
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let resp = h(req);
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

async fn spawn_delayed_http(
    delay: Duration,
    handler: impl Fn(String) -> String + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if let Ok(n) = stream.read(&mut buf).await {
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    tokio::time::sleep(delay).await;
                    let resp = h(req);
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[tokio::test]
async fn failed_engine_becomes_a_probe_and_does_not_hold_the_wave() {
    reset_engine_health();
    let brave = spawn_delayed_http(Duration::from_millis(800), |_| {
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".into()
    })
    .await;
    let searx = spawn_mock_http(|_| {
            let body = r#"{"results":[{"title":"Rust async","url":"https://docs.rs/tokio","content":"Rust async runtime guide"}]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;

    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    config.searxng_url = Some(searx);
    config.endpoints.brave_url = Some(brave);
    config.search_deadline_secs = 5;
    let runtime = SearchRuntime::new(config).unwrap();
    let request = SearchRequest {
        query: "rust async runtime".into(),
        engines: vec!["Brave".into(), "SearXNG".into()],
        fetch_pages: false,
        ..SearchRequest::default()
    };

    let first_started = Instant::now();
    let first = runtime.web_search(&request).await;
    let first_elapsed = first_started.elapsed();
    assert!(
        first_elapsed >= Duration::from_millis(500),
        "{first_elapsed:?}"
    );
    assert!(!first.results.is_empty());

    let second_started = Instant::now();
    let second = runtime.web_search(&request).await;
    let second_elapsed = second_started.elapsed();
    assert!(
        second_elapsed < Duration::from_millis(600),
        "probe wave waited {second_elapsed:?}"
    );
    assert!(!second.results.is_empty());
    assert_eq!(
        second.diagnostics.engine_unavailable.get("Brave"),
        Some(&"recovery_pending".to_string())
    );
    reset_engine_health();
}

#[tokio::test]
async fn a_wave_timeout_does_not_demote_the_engine_for_later_queries() {
    reset_engine_health();
    let brave = spawn_delayed_http(Duration::from_millis(1_500), |_| {
            let body = r#"<div data-pos="1"><a href="https://docs.rs/tokio-slow"><div class="search-snippet-title">Rust async runtime</div></a><div class="snippet-content">Rust async runtime guide</div></div>"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;
    let searx = spawn_mock_http(|_| {
            let body = r#"{"results":[{"title":"Rust async","url":"https://docs.rs/tokio","content":"Rust async runtime guide"}]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;
    let request = SearchRequest {
        query: "rust async runtime".into(),
        engines: vec!["Brave".into(), "SearXNG".into()],
        fetch_pages: false,
        ..SearchRequest::default()
    };

    // The first wave expires while Brave is still in flight.
    let mut short = RuntimeConfig::default();
    short.safety.block_private_addresses = false;
    short.searxng_url = Some(searx.clone());
    short.endpoints.brave_url = Some(brave.clone());
    short.search_deadline_secs = 1;
    let first = SearchRuntime::new(short)
        .unwrap()
        .web_search(&request)
        .await;
    assert!(!first.results.is_empty());
    assert_eq!(
        first.diagnostics.engine_unavailable.get("Brave"),
        Some(&"wave_deadline".to_string()),
        "a wave cutoff is not an engine failure"
    );

    // A later query with enough room must still wait for the engine and
    // receive its rows; the timeout above is not a two-minute demotion.
    let mut long = RuntimeConfig::default();
    long.safety.block_private_addresses = false;
    long.searxng_url = Some(searx);
    long.endpoints.brave_url = Some(brave);
    long.search_deadline_secs = 3;
    let started = Instant::now();
    let second = SearchRuntime::new(long).unwrap().web_search(&request).await;
    assert!(started.elapsed() >= Duration::from_millis(1_200));
    assert!(
        second
            .diagnostics
            .engine_ok
            .iter()
            .any(|engine| engine == "Brave"),
        "slow engine did not run on the later query: {:?}",
        second.diagnostics
    );
    reset_engine_health();
}

#[tokio::test]
async fn raw_fetch_deadline_covers_a_stalled_managed_route() {
    struct PendingRoute;
    impl SearchHttpTransport for PendingRoute {
        fn send(
            &self,
            _request: reqwest::Request,
        ) -> BoxFuture<'_, Result<reqwest::Response, (String, String)>> {
            Box::pin(std::future::pending())
        }
    }

    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    let runtime = SearchRuntime::with_transport(config, Arc::new(PendingRoute)).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        runtime.fetch_raw(
            Method::GET,
            "https://publisher.example/article",
            &[],
            &[],
            None,
            Some(Duration::from_millis(30)),
            true,
        ),
    )
    .await
    .expect("a pending route must honor the existing HTTP budget");
    assert!(matches!(result, Err((reason, _)) if reason == "timeout"));
}

#[tokio::test]
async fn scoped_ddg_query_does_not_fall_back_to_topic_answers() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let server = spawn_mock_http(move |req| {
        if req.contains("rate-limit") {
            return "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n".into();
        }
        if req.starts_with("GET /instant?") {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let body = "Empty";
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    })
    .await;
    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    config.endpoints.ddg_html_url = Some(format!("{server}/search"));
    config.endpoints.ddg_api_url = Some(format!("{server}/instant"));
    let runtime = SearchRuntime::new(config).unwrap();
    assert!(runtime
        .search_ddg("observatory opening site:publisher.example", 6, "")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    let refused = runtime
        .search_ddg("rate-limit site:publisher.example", 6, "")
        .await;
    assert_eq!(refused.unwrap_err(), "rate_limited");
    let _ = runtime.search_ddg("observatory opening", 6, "").await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn can_complete_a_metadata_read_when_the_remaining_body_fails() {
    let head = "<html><head><title>Public record</title></HeAd>";
    let server = spawn_mock_http(move |_| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{head}",
            head.len() * 2
        )
    })
    .await;
    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    let runtime = SearchRuntime::new(config).unwrap();
    let metadata = runtime
        .fetch_raw_body(
            Method::GET,
            &server,
            &[],
            &[],
            None,
            None,
            false,
            Some(b"</head>"),
        )
        .await
        .unwrap();
    assert_eq!(metadata.body, head.as_bytes());
    assert!(runtime
        .fetch_raw(Method::GET, &server, &[], &[], None, None, false)
        .await
        .is_err());
    assert_eq!(body_prefix_end(b"a</HeAd>body", 4, b"</head>"), Some(8));
}

#[tokio::test]
async fn exact_official_record_finishes_before_unresponsive_general_engines() {
    struct JournalFixture {
        client: Client,
        endpoint: String,
    }

    impl SearchHttpTransport for JournalFixture {
        fn send(
            &self,
            request: reqwest::Request,
        ) -> BoxFuture<'_, Result<reqwest::Response, (String, String)>> {
            Box::pin(async move {
                let path = match request.url().host_str() {
                    Some("eur-lex.europa.eu") => "/eur-lex",
                    Some("publications.europa.eu") => {
                        if request
                            .url()
                            .query_pairs()
                            .any(|(key, value)| key == "query" && value.contains("?type ?item"))
                        {
                            "/editions"
                        } else {
                            "/identities"
                        }
                    }
                    _ => return std::future::pending().await,
                };
                self.client
                    .get(format!("{}{path}", self.endpoint))
                    .send()
                    .await
                    .map_err(|err| ("fixture_error".into(), err.to_string()))
            })
        }
    }

    let html_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let html_calls = html_requests.clone();
    let endpoint = spawn_mock_http(move |request| {
            if request.starts_with("GET /eur-lex ") {
                html_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".into();
            }
            let body = if request.starts_with("GET /editions ") {
                r#"{"results":{"bindings":[{
                    "type":{"value":"xhtml"},
                    "item":{"value":"http://publications.europa.eu/resource/cellar/record.0006.03/DOC_1"}
                }]}}"#
            } else {
                r#"{"results":{"bindings":[{
                    "work":{"value":"http://publications.europa.eu/resource/cellar/record"},
                    "eli":{"value":"http://publications.europa.eu/resource/eli/reg/2024/1689/oj"}
                }]}}"#
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    let runtime = SearchRuntime::with_transport(
        config,
        Arc::new(JournalFixture {
            client: {
                let _ = rustls::crypto::ring::default_provider().install_default();
                Client::builder().no_proxy().build().unwrap()
            },
            endpoint,
        }),
    )
    .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        runtime.web_search(&SearchRequest {
            query: "site:eur-lex.europa.eu 2024/1689 Article 113".into(),
            fetch_pages: false,
            ..Default::default()
        }),
    )
    .await
    .expect("exact record should settle without waiting for other engines");
    assert_eq!(result.results.len(), 1);
    assert_eq!(
        result.results[0].url,
        "https://eur-lex.europa.eu/eli/reg/2024/1689/oj/eng"
    );
    assert!(result
        .formatted
        .contains("https://publications.europa.eu/resource/cellar/record.0006.03/DOC_1"));
    assert_eq!(html_requests.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[tokio::test]
async fn fetch_enforces_ssrf_and_extracts_html_and_redirects() {
    let base = spawn_mock_http(|req| {
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if path == "/redirect" {
                "HTTP/1.1 302 Found\r\nLocation: /article\r\nContent-Length: 0\r\n\r\n".into()
            } else if path == "/article" {
                let body = "<html><head><title>Async Rust</title><meta property=\"article:published_time\" content=\"2025-05-01\"></head><body><main><h1>Async Rust</h1><p>Tokio and reqwest provide a fast, memory-safe asynchronous HTTP runtime in pure Rust.</p></main></body></html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
            }
        })
        .await;

    // 1. Default safety policy blocks loopback (SSRF guard)
    let strict_rt = SearchRuntime::new(RuntimeConfig::default()).unwrap();
    let blocked = strict_rt
        .fetch_page(&format!("{base}/article"), &FetchOptions::default())
        .await;
    assert!(!blocked.ok);
    assert_eq!(blocked.reason, "ssrf_blocked");

    // 2. With private addresses allowed for local test server, follows redirect & extracts Markdown
    let mut cfg = RuntimeConfig::default();
    cfg.safety.block_private_addresses = false;
    let rt = SearchRuntime::new(cfg).unwrap();
    let res = rt
        .fetch_page(&format!("{base}/redirect"), &FetchOptions::default())
        .await;
    assert!(res.ok, "fetch failed: {:?}", res);
    assert_eq!(res.title, "Async Rust");
    assert_eq!(res.publish_date, "2025-05-01");
    assert!(res.final_url.ends_with("/article"));
    assert!(res
        .content
        .as_deref()
        .unwrap()
        .contains("memory-safe asynchronous HTTP runtime"));

    // 3. Second fetch hits TTL cache
    let cached = rt
        .fetch_page(&format!("{base}/redirect"), &FetchOptions::default())
        .await;
    assert!(cached.ok && cached.cached);
}

#[tokio::test]
async fn keyless_wikipedia_engine_returns_shared_rows() {
    reset_engine_health();
    let base = spawn_mock_http(|req| {
            let line = req.lines().next().unwrap_or("");
            if line.contains("list=search") {
                let body = r#"{"query":{"search":[{"title":"Rust (programming language)","snippet":"Rust is a general-purpose programming language"}]}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"query":{"pages":{"1":{"extract":"Rust is a general-purpose programming language."}}}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            }
        })
        .await;
    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    config.endpoints.wikipedia_base_url = Some(base);
    config.search_deadline_secs = 5;
    let runtime = SearchRuntime::new(config).unwrap();
    let result = runtime
        .web_search(&SearchRequest {
            query: "Rust programming language".into(),
            engines: vec!["Wikipedia".into()],
            fetch_pages: false,
            ..SearchRequest::default()
        })
        .await;
    assert_eq!(result.results.len(), 1);
    assert_eq!(result.results[0].source, "Wikipedia");
    assert!(result.results[0].url.contains("wikipedia.org/wiki/Rust"));
    assert!(result.results[0].snippet.contains("general-purpose"));
    reset_engine_health();
}

#[tokio::test]
async fn search_runtime_dispatches_mock_engines_and_verticals() {
    let base = spawn_mock_http(|req| {
            let line = req.lines().next().unwrap_or("");
            if line.contains("/search?") {
                let body = r#"{"results":[{"title":"Tokio Async","content":"Rust async runtime guide","url":"https://tokio.rs/guide","engines":["duckduckgo"]}],"unresponsive_engines":[["bing","timeout"]]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else if line.contains("/esearch.fcgi") {
                let body = r#"{"esearchresult":{"idlist":["12345678"]}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else if line.contains("/esummary.fcgi") {
                let body = r#"{"result":{"12345678":{"title":"CRISPR Advances","pubdate":"2025 Jan","fulljournalname":"Nature"}}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
            }
        })
        .await;

    let mut cfg = RuntimeConfig::default();
    cfg.safety.block_private_addresses = false;
    cfg.searxng_url = Some(base.clone());
    cfg.endpoints.pubmed_base_url = Some(base.clone());
    let rt = SearchRuntime::new(cfg).unwrap();

    let search_resp = rt
        .web_search(&SearchRequest {
            query: "tokio async runtime".into(),
            max_results: 3,
            fetch_pages: false,
            engines: vec!["SearXNG".into()],
            ..Default::default()
        })
        .await;
    assert_eq!(search_resp.results.len(), 1);
    assert_eq!(search_resp.results[0].url, "https://tokio.rs/guide");
    assert!(search_resp.formatted.contains("[1] Tokio Async"));
    assert_eq!(
        search_resp.diagnostics.engine_warnings["SearXNG"],
        ["upstream_unavailable"]
    );
    assert!(search_resp.formatted.contains("Partial engine coverage"));

    let pubmed = rt
        .fetch_vertical("pubmed", "CRISPR", &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pubmed.source, "PubMed");
    assert!(pubmed.content.contains("CRISPR Advances"));
}

#[tokio::test]
async fn keeps_completed_evidence_when_an_engine_misses_the_search_deadline() {
    let fast = spawn_mock_http(|_| {
            let body = r#"{"results":[{"title":"Regional grid storage","content":"Regional grid storage capacity data","url":"https://grid.example/storage"}]}"#;
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        })
        .await;
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = format!("http://{}/search", silent.local_addr().unwrap());
    let silent_engine = tokio::spawn(async move {
        let (mut socket, _) = silent.accept().await.unwrap();
        let mut buf = [0; 1024];
        assert!(socket.read(&mut buf).await.unwrap() > 0);
        // Holding the connection open without headers leaves the client
        // waiting for its much longer per-request timeout.
        std::future::pending::<()>().await;
    });
    let mut config = RuntimeConfig {
        search_deadline_secs: 5,
        searxng_url: Some(fast),
        ..RuntimeConfig::default()
    };
    config.safety.block_private_addresses = false;
    config.endpoints.brave_url = Some(silent_url);
    let rt = SearchRuntime::new(config).unwrap();
    let search = SearchRequest {
        query: "regional grid storage".into(),
        engines: vec!["Brave".into(), "SearXNG".into()],
        fetch_pages: false,
        ..Default::default()
    };
    let result = tokio::time::timeout(Duration::from_secs(10), rt.web_search(&search)).await;
    silent_engine.abort();
    let result = result.expect("search exceeded its five-second deadline");
    assert_eq!(result.results[0].url, "https://grid.example/storage");
    assert_eq!(result.diagnostics.engine_ok, ["SearXNG"]);
    assert_eq!(
        result.diagnostics.engine_unavailable.get("Brave"),
        Some(&"wave_deadline".to_string())
    );
    assert!(!result.diagnostics.engine_error_facts.contains_key("Brave"));
    assert!(result.formatted.contains("PARTIAL"));
}

#[tokio::test]
async fn mwmbl_keeps_source_constraints_and_discloses_unsupported_freshness() {
    let server = spawn_mock_http(|request| {
            assert!(request.starts_with("GET /search?q=urban+water+quality+site%3Autility.example "), "{request}");
            let body = r#"{"query":"urban water quality site:utility.example","number_of_results":2,"results":[{"url":"https://utility.example/report","title":"Urban water quality","content":"Urban water quality measurements","engine":"mwmbl"},{"url":"https://elsewhere.example/report","title":"Urban water quality","content":"Urban water quality measurements","engine":"mwmbl"}]}"#;
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        }).await;
    let mut config = RuntimeConfig::default();
    config.safety.block_private_addresses = false;
    config.endpoints.mwmbl_url = Some(format!("{server}/search"));
    let runtime = SearchRuntime::new(config).unwrap();
    let result = runtime
        .web_search(&SearchRequest {
            query: "urban water quality site:utility.example".into(),
            freshness: "week".into(),
            engines: vec!["Mwmbl".into()],
            fetch_pages: false,
            ..SearchRequest::default()
        })
        .await;
    assert_eq!(result.results.len(), 1);
    assert_eq!(result.results[0].source, "Mwmbl");
    assert_eq!(result.results[0].url, "https://utility.example/report");
    assert_eq!(result.diagnostics.constraint_rejected, 1);
    assert_eq!(
        result.diagnostics.engine_warnings["Mwmbl"],
        ["freshness_unsupported"]
    );
}

#[test]
fn parses_cjk_serp_html_for_sogou_and_baidu() {
    let html = r#"<html><body>
            <div class="result"><h3><a href="https://example.cn/rust-guide">Rust 异步编程实战</a></h3>
            <p>深入探讨 Tokio 与无锁并发架构设计。</p></div>
            <div class="result"><h3><a href="https://www.baidu.com/help/privacy">帮助</a></h3></div>
            <div class="result"><h3><a href="https://example.cn/mihomo">Mihomo 分流规则指南</a></h3>
            <p>基于 loopback controller 的自动节点切换。</p></div>
        </body></html>"#;
    let rows = parse_generic_cjk_serp_html(html, 5, "Baidu", "baidu.com");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].title, "Rust 异步编程实战");
    assert_eq!(rows[0].url, "https://example.cn/rust-guide");
    assert!(rows[0].snippet.contains("Tokio"));
    assert_eq!(rows[1].source, "Baidu");
}
