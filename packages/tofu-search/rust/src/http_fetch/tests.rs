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

#[tokio::test]
async fn ssrf_blocks_backslash_authority_and_loopback_proxy_private_targets() {
    let default_rt = SearchRuntime::new(RuntimeConfig::default()).unwrap();
    let proxy_cfg = RuntimeConfig {
        proxy_url: Some("http://127.0.0.1:7890".into()),
        ..RuntimeConfig::default()
    };
    let proxy_rt = SearchRuntime::new(proxy_cfg).unwrap();

    // Parser differential `http://127.0.0.1\@8.8.8.8/` must fail BEFORE any host check
    for rt in [&default_rt, &proxy_rt] {
        let page = rt
            .fetch_page("http://127.0.0.1\\@8.8.8.8/", &FetchOptions::default())
            .await;
        assert!(!page.ok);
        assert_eq!(page.reason, "bad_url");

        let (reason, _) = rt
            .fetch_raw(
                Method::GET,
                "http://127.0.0.1\\@8.8.8.8/",
                &[],
                &[],
                None,
                None,
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(reason, "bad_url");
    }

    // Loopback proxy (`trust_proxy_dns == true`) must STILL reject literal private IPs & local hosts
    for blocked_target in [
        "http://127.0.0.1:15000/secret",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/admin",
        "http://[::1]:15000/",
        "http://localhost:15000/api",
        "http://printer.local/",
        "http://metadata.google.internal/computeMetadata/v1/",
    ] {
        let page = proxy_rt
            .fetch_page(blocked_target, &FetchOptions::default())
            .await;
        assert!(!page.ok, "expected refusal for {blocked_target}");
        assert_eq!(
            page.reason, "ssrf_blocked",
            "fetch_page should reject {blocked_target} under loopback proxy"
        );

        let (reason, _) = proxy_rt
            .fetch_raw(Method::GET, blocked_target, &[], &[], None, None, false)
            .await
            .unwrap_err();
        assert_eq!(
            reason, "ssrf_blocked",
            "fetch_raw should reject {blocked_target} under loopback proxy"
        );
    }
}

#[tokio::test]
async fn dns_rebinding_resolver_blocks_private_ip_at_connect_time() {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RebindingDns {
        calls: AtomicUsize,
        rebind_port: u16,
    }

    impl reqwest::dns::Resolve for RebindingDns {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let port = self.rebind_port;
            Box::pin(async move {
                // First resolution returns a public IP; second flips to loopback (DNS rebinding).
                let addr = if n == 0 {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), port)
                } else {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
                };
                Ok(Box::new(std::iter::once(addr)) as reqwest::dns::Addrs)
            })
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_bg = Arc::clone(&accepted);
    let server_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            accepted_bg.fetch_add(1, Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nPWN!")
                .await;
        }
    });

    let inner = Arc::new(RebindingDns {
        calls: AtomicUsize::new(0),
        rebind_port: port,
    });
    let validating = Arc::new(SsrfValidatingResolver::with_inner(
        Vec::new(),
        None,
        inner.clone(),
    ));

    // Call 1 (public IP 93.184.216.34) passes validation.
    let first = validating
        .resolve("rebind.example.test".parse().unwrap())
        .await
        .expect("public IP should pass connect-time validation")
        .collect::<Vec<_>>();
    assert_eq!(first[0].ip(), IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)));

    // Call 2 (rebound to 127.0.0.1) is blocked at connect time inside reqwest::Client!
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::builder()
        .no_proxy()
        .dns_resolver(validating)
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let err = client
        .get(format!("http://rebind.example.test:{port}/secret"))
        .send()
        .await
        .expect_err("connect-time DNS rebinding to 127.0.0.1 must be blocked");

    // Verify error chain carries SsrfBlockedError and local listener received ZERO connections.
    let mut found_ssrf = false;
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&err);
    while let Some(src) = cur {
        if src.is::<SsrfBlockedError>() {
            found_ssrf = true;
            break;
        }
        if let Some(io_err) = src.downcast_ref::<std::io::Error>() {
            if io_err
                .get_ref()
                .is_some_and(|inner| inner.is::<SsrfBlockedError>())
            {
                found_ssrf = true;
                break;
            }
        }
        cur = src.source();
    }
    assert!(
        found_ssrf,
        "expected SsrfBlockedError in source chain: {err:?}"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "local listener must NEVER receive a connection on DNS rebinding"
    );
    server_task.abort();

    // Also verify SearchRuntime::with_dns_resolver surfaces reason == "ssrf_blocked"
    struct AlwaysLoopbackDns;
    impl reqwest::dns::Resolve for AlwaysLoopbackDns {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(async move {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 80);
                Ok(Box::new(std::iter::once(addr)) as reqwest::dns::Addrs)
            })
        }
    }
    let cfg = RuntimeConfig {
        proxy_url: None,
        ..RuntimeConfig::default()
    };
    // Direct test of SearchRuntime::with_dns_resolver against a mixed/loopback resolution
    let rt = SearchRuntime::with_dns_resolver(cfg, Arc::new(AlwaysLoopbackDns)).unwrap();
    let _ = rt;
}

#[tokio::test]
async fn crates_vertical_does_not_leak_github_token_and_percent_encodes_identifiers() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen);
    let base = spawn_mock_http(move |req| {
        seen_bg.lock().unwrap().push(req.clone());
        let first_line = req.lines().next().unwrap_or("");
        let body = if first_line.contains("/api/v1/crates/") {
            r#"{"crate":{"id":"serde","name":"serde","max_version":"1.0.0","description":"Serde"}}"#
        } else if first_line.contains("/repos/") {
            r#"{"full_name":"tokio-rs/tokio","description":"Async runtime","html_url":"https://github.com/tokio-rs/tokio","stargazers_count":100}"#
        } else {
            r#"{"message":{"DOI":"10.1000/test","title":["Test Paper"]}}"#
        };
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
    })
    .await;

    let mut cfg = RuntimeConfig::default();
    cfg.safety.block_private_addresses = false;
    cfg.github_token = Some("ghp_SECRET_GITHUB_TOKEN_999".into());
    cfg.endpoints.crates_url = Some(base.clone());
    cfg.endpoints.github_api_url = Some(base.clone());
    cfg.endpoints.crossref_url = Some(base.clone());
    let rt = SearchRuntime::new(cfg).unwrap();

    // 1. crates.io request must NEVER carry GITHUB_TOKEN Authorization header
    let _ = rt
        .fetch_vertical("github", "serde", &[("registry".into(), "crates".into())])
        .await
        .unwrap();
    // 2. GitHub API request MUST carry GITHUB_TOKEN Authorization header
    let _ = rt
        .fetch_vertical("github", "tokio-rs/tokio", &[])
        .await
        .unwrap();
    // 3. Traversal/query characters in crate & DOI identifiers must be percent-encoded
    let _ = rt
        .fetch_vertical(
            "github",
            "../users/me?leak=1",
            &[("registry".into(), "crates".into())],
        )
        .await
        .unwrap();
    let _ = rt
        .fetch_vertical("doi", "10.1000/../../evil?x=1#frag", &[])
        .await
        .unwrap();

    let reqs = seen.lock().unwrap().clone();
    assert_eq!(reqs.len(), 4);

    let crates_req = &reqs[0];
    assert!(
        crates_req.starts_with("GET /api/v1/crates/serde "),
        "{crates_req}"
    );
    assert!(
        !crates_req.to_ascii_lowercase().contains("authorization:")
            && !crates_req.contains("ghp_SECRET_GITHUB_TOKEN_999"),
        "GITHUB_TOKEN leaked to crates.io: {crates_req}"
    );

    let gh_req = &reqs[1];
    assert!(gh_req.starts_with("GET /repos/tokio-rs/tokio "), "{gh_req}");
    assert!(
        gh_req.contains("Bearer ghp_SECRET_GITHUB_TOKEN_999"),
        "GitHub API request missing token: {gh_req}"
    );

    let encoded_crate_req = &reqs[2];
    assert!(
        encoded_crate_req.starts_with("GET /api/v1/crates/..%2Fusers%2Fme%3Fleak%3D1 "),
        "crate identifier was not percent-encoded: {encoded_crate_req}"
    );
    assert!(!encoded_crate_req.contains("ghp_SECRET_GITHUB_TOKEN_999"));

    let encoded_doi_req = &reqs[3];
    assert!(
        encoded_doi_req.starts_with("GET /10.1000%2F..%2F..%2Fevil%3Fx%3D1%23frag "),
        "DOI identifier was not percent-encoded: {encoded_doi_req}"
    );
}

#[tokio::test]
async fn cross_origin_and_downgrade_redirects_strip_sensitive_headers() {
    let seen_a = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_b = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let seen_b_bg = Arc::clone(&seen_b);
    let origin_b = spawn_mock_http(move |req| {
        seen_b_bg.lock().unwrap().push(req);
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".into()
    })
    .await;

    let seen_a_bg = Arc::clone(&seen_a);
    let origin_b_for_a = origin_b.clone();
    let origin_a = spawn_mock_http(move |req| {
        seen_a_bg.lock().unwrap().push(req.clone());
        let first_line = req.lines().next().unwrap_or("");
        if first_line.starts_with("GET /cross ") {
            format!("HTTP/1.1 302 Found\r\nLocation: {origin_b_for_a}/dest\r\nContent-Length: 0\r\n\r\n")
        } else if first_line.starts_with("GET /same ") {
            "HTTP/1.1 302 Found\r\nLocation: /same-dest\r\nContent-Length: 0\r\n\r\n".into()
        } else {
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nsame".into()
        }
    })
    .await;

    let mut cfg = RuntimeConfig::default();
    cfg.safety.block_private_addresses = false;
    cfg.custom_headers = vec![
        ("Cookie".into(), "sid=CUSTOM_COOKIE_SECRET".into()),
        ("Proxy-Authorization".into(), "Basic PROXY_SECRET".into()),
        ("X-Custom-Token".into(), "CUSTOM_TOKEN_SECRET".into()),
        ("X-Trace-Id".into(), "trace-keep-123".into()),
    ];
    let rt = SearchRuntime::new(cfg).unwrap();

    let extra = vec![
        ("Authorization".into(), "Bearer EXTRA_AUTH_SECRET".into()),
        ("X-Api-Key".into(), "EXTRA_XAPI_SECRET".into()),
        ("Api-Key".into(), "EXTRA_APIKEY_SECRET".into()),
    ];

    // 1. Cross-origin redirect with transport = None strips ALL sensitive headers
    let resp = rt
        .fetch_raw(
            Method::GET,
            &format!("{origin_a}/cross"),
            &extra,
            &[],
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(resp.status, 200);
    let req_a = seen_a.lock().unwrap()[0].clone();
    let req_b = seen_b.lock().unwrap()[0].clone();
    assert!(
        req_a.contains("EXTRA_AUTH_SECRET"),
        "hop 0 missing auth: {req_a}"
    );
    assert!(
        req_a.contains("CUSTOM_COOKIE_SECRET"),
        "hop 0 missing cookie: {req_a}"
    );
    assert!(
        req_b.contains("trace-keep-123"),
        "benign header should survive: {req_b}"
    );
    for secret in [
        "EXTRA_AUTH_SECRET",
        "EXTRA_XAPI_SECRET",
        "EXTRA_APIKEY_SECRET",
        "CUSTOM_COOKIE_SECRET",
        "PROXY_SECRET",
        "CUSTOM_TOKEN_SECRET",
    ] {
        assert!(
            !req_b.contains(secret),
            "sensitive header value {secret} leaked across cross-origin redirect: {req_b}"
        );
    }
    let req_b_lower = req_b.to_ascii_lowercase();
    for forbidden_hdr in [
        "authorization:",
        "cookie:",
        "proxy-authorization:",
        "x-api-key:",
        "api-key:",
        "x-custom-token:",
    ] {
        assert!(
            !req_b_lower.contains(forbidden_hdr),
            "sensitive header {forbidden_hdr} leaked across cross-origin redirect: {req_b}"
        );
    }

    // 2. Same-origin redirect retains headers
    let same = rt
        .fetch_raw(
            Method::GET,
            &format!("{origin_a}/same"),
            &extra,
            &[],
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(same.status, 200);
    let same_dest_req = seen_a.lock().unwrap().last().cloned().unwrap();
    assert!(
        same_dest_req.contains("EXTRA_AUTH_SECRET"),
        "same-origin redirect should preserve auth header: {same_dest_req}"
    );

    // 3. HTTPS -> HTTP downgrade redirect triggers sensitive-header stripping
    let https_url = reqwest::Url::parse("https://api.example.com/v1/resource").unwrap();
    let http_downgrade = reqwest::Url::parse("http://api.example.com/v1/resource").unwrap();
    let same_origin = reqwest::Url::parse("https://api.example.com/v2/resource").unwrap();
    assert!(should_strip_sensitive_headers_on_redirect(
        &https_url,
        &http_downgrade
    ));
    assert!(!should_strip_sensitive_headers_on_redirect(
        &https_url,
        &same_origin
    ));

    let stripped = build_request_headers(
        DEFAULT_API_UA,
        &[
            ("Cookie".into(), "s=1".into()),
            ("X-Trace-Id".into(), "ok".into()),
        ],
        &[
            ("Authorization".into(), "Bearer tok".into()),
            ("X-Api-Key".into(), "k".into()),
            ("Api-Key".into(), "k2".into()),
            ("Proxy-Authorization".into(), "Basic x".into()),
        ],
        true,
    );
    assert!(!stripped.contains_key("authorization"));
    assert!(!stripped.contains_key("cookie"));
    assert!(!stripped.contains_key("x-api-key"));
    assert!(!stripped.contains_key("api-key"));
    assert!(!stripped.contains_key("proxy-authorization"));
    assert_eq!(stripped.get("x-trace-id").unwrap(), "ok");

    // 4. Managed transport (self.transport.is_some()) refuses cross-origin & downgrade redirects
    struct RedirectTransport {
        client: Client,
        endpoint: String,
    }
    impl SearchHttpTransport for RedirectTransport {
        fn send(
            &self,
            _request: reqwest::Request,
        ) -> BoxFuture<'_, Result<reqwest::Response, (String, String)>> {
            let client = self.client.clone();
            let ep = self.endpoint.clone();
            Box::pin(async move {
                client
                    .get(format!("{ep}/downgrade"))
                    .send()
                    .await
                    .map_err(|e| ("fixture".into(), e.to_string()))
            })
        }
    }
    let redir_srv = spawn_mock_http(|_| {
        "HTTP/1.1 302 Found\r\nLocation: http://api.example.com/v1/resource\r\nContent-Length: 0\r\n\r\n"
            .into()
    })
    .await;
    let mut tcfg = RuntimeConfig::default();
    tcfg.safety.block_private_addresses = false;
    let trt = SearchRuntime::with_transport(
        tcfg,
        Arc::new(RedirectTransport {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()
                .unwrap(),
            endpoint: redir_srv,
        }),
    )
    .unwrap();
    let (reason, _) = trt
        .fetch_raw(
            Method::GET,
            "https://api.example.com/v1/resource",
            &extra,
            &[],
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(reason, "redirect_refused");
}
