//! Integration tests for the in-process `tofu_search_native` operation dispatcher.

use tofu_search_native::core::dispatch_op;
use tofu_search_native::json_lite;

#[test]
fn dispatch_query_plan_and_fuse_rank() {
    let payload =
        json_lite::parse(r#"{"query":"site:docs.rs rust tokio","language":"en"}"#).unwrap();
    let val = dispatch_op("query-plan", &payload).unwrap();
    assert_eq!(val.get_str("subject"), Some("rust tokio"));
    assert_eq!(val.get_bool("has_web_operators"), Some(true));
    assert_eq!(val.get_array("site_scopes").unwrap().len(), 1);

    let fuse_in = json_lite::parse(
        r#"{
            "action": "fuse_and_rank",
            "query": "rust tokio tutorial",
            "max_results": 3,
            "batches": [
                {"engine": "Bing", "rows": [
                    {"title": "Tokio Guide", "snippet": "Rust tokio async runtime tutorial", "url": "https://tokio.rs/tutorial?utm_source=bing", "source": "Bing"},
                    {"title": "Pasta Recipe", "snippet": "Boil water", "url": "https://food.example/pasta", "source": "Bing"}
                ]},
                {"engine": "Brave", "rows": [
                    {"title": "Tokio Guide", "snippet": "Rust tokio async runtime tutorial", "url": "https://tokio.rs/tutorial", "source": "Brave"}
                ]}
            ]
        }"#,
    )
    .unwrap();
    let fval = dispatch_op("fuse-rank", &fuse_in).unwrap();
    let results = fval.get_array("results").unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].get_i64("engine_count"), Some(2));
    assert_eq!(fval.get_array("unverified").unwrap().len(), 1);
}

#[test]
fn dispatch_handles_multiple_ops_and_errors() {
    let p1 = json_lite::parse(
        r#"{"provider":"decode_bing_url","url":"https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vaw"}"#,
    )
    .unwrap();
    assert_eq!(
        dispatch_op("parse-provider", &p1).unwrap().as_str(),
        Some("https://example.com/ok")
    );

    let p2 = json_lite::parse(
        r#"{"kind":"npm","identifier":"express","body":"{\"name\":\"express\",\"dist-tags\":{\"latest\":\"5.0.0\"},\"repository\":{\"url\":\"git+https://github.com/expressjs/express.git\"}}"}"#,
    )
    .unwrap();
    assert!(dispatch_op("parse-vertical", &p2)
        .unwrap()
        .get_str("content")
        .unwrap()
        .contains("https://github.com/expressjs/express"));

    let p3 = json_lite::parse(
        r#"{"action":"html_fragment_to_text","html":"<p>Hello &amp; <code>rust</code></p>"}"#,
    )
    .unwrap();
    assert_eq!(
        dispatch_op("extract-html", &p3).unwrap().as_str(),
        Some("Hello & `rust`")
    );

    let empty = json_lite::parse("{}").unwrap();
    let err = dispatch_op("nonexistent", &empty).unwrap_err();
    assert!(err.contains("unknown operation"), "{err}");
}

#[test]
fn dispatch_safety_and_extract_work() {
    let p1 = json_lite::parse(
        r#"{"action":"blocked_url","url":"https://sub.example.com/private/x","entries":["example.com/private/*"]}"#,
    )
    .unwrap();
    assert_eq!(
        dispatch_op("safety", &p1).unwrap().as_str(),
        Some("example.com/private/*")
    );

    let p2 = json_lite::parse(r#"{"action":"ip_is_blocked","ip":"169.254.169.254"}"#).unwrap();
    assert_eq!(dispatch_op("safety", &p2).unwrap().as_bool(), Some(true));

    let extract_payload = json_lite::parse(
        r#"{"action":"extract_readable","url":"https://docs.example.test/rust","html":"<html><head><title>Rust Guide</title><meta property=\"article:published_time\" content=\"2025-04-10\"></head><body><nav>Menu</nav><main><h1>Rust Async</h1><p>Pure Rust extraction removes nav boilerplate and preserves structured markdown content.</p></main></body></html>"}"#,
    )
    .unwrap();
    let eval = dispatch_op("extract", &extract_payload).unwrap();
    assert!(eval.get_str("text").unwrap().contains("# Rust Async"));
    assert_eq!(
        eval.get("metadata").unwrap().get_str("publish_date"),
        Some("2025-04-10")
    );
}

#[cfg(feature = "http-runtime")]
#[test]
fn dispatch_async_fetch_and_search_against_local_mock_http() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use tofu_search_native::core::dispatch_async_op;
    use tofu_search_native::http_fetch::{RuntimeConfig, SearchRuntime};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.contains("/page") {
                let body = "<html><head><title>Local Page</title></head><body><main><h1>Local Title</h1><p>This is a full-text HTML body served by a local test socket for async Rust fetch verification.</p></main></body></html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"results":[{"title":"Rust Tokio","content":"Async runtime in Rust","url":"https://tokio.rs/","engines":["bing"]}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let search_rt = SearchRuntime::new(RuntimeConfig::from_env()).expect("search runtime");

    let fetch_in = json_lite::parse(&format!(
        r#"{{"url":"http://127.0.0.1:{port}/page","block_private_addresses":false}}"#
    ))
    .unwrap();
    let fval = rt
        .block_on(dispatch_async_op("fetch", &fetch_in, &search_rt))
        .unwrap();
    assert_eq!(fval.get_bool("ok"), Some(true));
    assert_eq!(fval.get_str("title"), Some("Local Page"));
    assert!(fval
        .get_str("content")
        .unwrap()
        .contains("async Rust fetch verification"));

    let search_in = json_lite::parse(&format!(
        r#"{{"query":"rust tokio","max_results":3,"fetch_pages":false,"engines":["SearXNG"],"searxng_url":"http://127.0.0.1:{port}","block_private_addresses":false}}"#
    ))
    .unwrap();
    let sval = rt
        .block_on(dispatch_async_op("search", &search_in, &search_rt))
        .unwrap();
    assert_eq!(sval.get_array("results").unwrap().len(), 1);
    assert!(sval
        .get_str("formatted")
        .unwrap()
        .contains("[1] Rust Tokio"));

    let _ = handle.join();
}
