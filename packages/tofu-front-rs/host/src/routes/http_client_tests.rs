use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

async fn read_http_head(
    stream: &mut tokio::net::TcpStream,
) -> (String, HashMap<String, String>, Vec<u8>) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await.unwrap();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert_ne!(n, 0, "unexpected EOF reading request headers");
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut body).await.unwrap();
    }
    (request_line, headers, body)
}

#[tokio::test]
async fn sends_custom_and_authorization_headers_without_spawning_child_process() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/private-headers", listener.local_addr().unwrap());
    let authorization = "Bearer local-test-secret";

    let server = crate::spawn_task(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (req_line, headers, body) = read_http_head(&mut socket).await;
        assert!(req_line.starts_with("POST /private-headers HTTP/1.1"));
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some(authorization)
        );
        assert_eq!(
            headers.get("x-custom-trace").map(String::as_str),
            Some("trace-42")
        );
        assert_eq!(body, b"{\"ping\":true}");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nX-Reply-Header: pong\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
    });

    let resp = request_bytes(
        "POST",
        &url,
        &[
            ("Authorization".into(), authorization.into()),
            ("X-Custom-Trace".into(), "trace-42".into()),
        ],
        Some(b"{\"ping\":true}".to_vec()),
        5,
        false,
        1024,
    )
    .await
    .unwrap();
    server.await.unwrap();

    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"ok");
    assert_eq!(
        resp.headers.get("x-reply-header").map(String::as_str),
        Some("pong")
    );
    #[cfg(target_os = "linux")]
    {
        let has_curl_child = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
            .flat_map(|children| {
                children
                    .split_whitespace()
                    .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok())
                    .collect::<Vec<_>>()
            })
            .any(|cmdline| cmdline.contains("curl") && cmdline.contains(&url));
        assert!(!has_curl_child, "must never spawn a curl child process");
    }
}

#[tokio::test]
async fn enforces_timeout_and_max_response_bytes_guard() {
    // Timeout test: server accepts connection and holds headers open past 1s.
    let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_url = format!("http://{}/slow", slow_listener.local_addr().unwrap());
    let slow_server = crate::spawn_task(async move {
        let (_socket, _) = slow_listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
    });
    let err = request_bytes("GET", &slow_url, &[], None, 1, false, 1024)
        .await
        .unwrap_err();
    assert!(err.timed_out, "expected timeout error, got: {err:?}");
    slow_server.abort();

    // Max response bytes guard: server sends 64 bytes when limit is 16 bytes.
    let big_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let big_url = format!("http://{}/big", big_listener.local_addr().unwrap());
    let big_server = crate::spawn_task(async move {
        let (mut socket, _) = big_listener.accept().await.unwrap();
        let _ = read_http_head(&mut socket).await;
        let payload = "x".repeat(64);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        let _ = socket.write_all(reply.as_bytes()).await;
    });
    let err = request_bytes("GET", &big_url, &[], None, 5, false, 16)
        .await
        .unwrap_err();
    assert!(!err.timed_out);
    assert!(err.detail.contains("exceeded 16 byte limit"), "{err:?}");
    big_server.await.unwrap();
}

#[tokio::test]
async fn enforces_redirect_policy_none_and_max_five_hops() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = crate::spawn_task(async move {
        for _ in 0..10 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            crate::spawn_task(async move {
                let (req_line, _, _) = read_http_head(&mut socket).await;
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let reply = match path {
                    "/hop0" => "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /hop1\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    "/hop1" => "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    "/final" => "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 4\r\n\r\ndone".to_owned(),
                    p if p.starts_with("/loop/") => {
                        let n: usize = p.trim_start_matches("/loop/").parse().unwrap_or(0);
                        format!("HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /loop/{}\r\nContent-Length: 0\r\n\r\n", n + 1)
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_owned(),
                };
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });

    // follow_redirects = false returns 302 with location header.
    let no_follow = request_bytes(
        "GET",
        &format!("http://{addr}/hop0"),
        &[],
        None,
        5,
        false,
        1024,
    )
    .await
    .unwrap();
    assert_eq!(no_follow.status, 302);
    assert_eq!(
        no_follow.headers.get("location").map(String::as_str),
        Some("/hop1")
    );

    // follow_redirects = true follows 2 hops to 200 OK.
    let followed = request_bytes(
        "GET",
        &format!("http://{addr}/hop0"),
        &[],
        None,
        5,
        true,
        1024,
    )
    .await
    .unwrap();
    assert_eq!(followed.status, 200);
    assert_eq!(followed.body, b"done");

    // Exceeding 5 hops fails cleanly.
    let too_many = request_bytes(
        "GET",
        &format!("http://{addr}/loop/0"),
        &[],
        None,
        5,
        true,
        1024,
    )
    .await
    .unwrap_err();
    assert!(!too_many.timed_out);
    server.abort();
}

#[tokio::test]
async fn validated_redirects_strip_provider_auth_headers_cross_origin() {
    const ENV_KEY: &str = "TOFU_TEST_REDIRECT_ALLOW_HOSTS_STRIP_HDRS";
    struct EnvGuard;
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(ENV_KEY);
        }
    }
    std::env::set_var(ENV_KEY, "127.0.0.1");
    let _guard = EnvGuard;

    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    let seen_cross_headers = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    let seen_cross_clone = std::sync::Arc::clone(&seen_cross_headers);
    let target_server = crate::spawn_task(async move {
        let (mut socket, _) = target_listener.accept().await.unwrap();
        let (_line, headers, _body) = read_http_head(&mut socket).await;
        *seen_cross_clone.lock().unwrap() = headers;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 5\r\n\r\ncross")
            .await
            .unwrap();
    });

    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let seen_same_headers = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    let seen_same_clone = std::sync::Arc::clone(&seen_same_headers);
    let origin_server = crate::spawn_task(async move {
        for _ in 0..3 {
            let Ok((mut socket, _)) = origin_listener.accept().await else {
                break;
            };
            let seen_same = std::sync::Arc::clone(&seen_same_clone);
            crate::spawn_task(async move {
                let (req_line, headers, _) = read_http_head(&mut socket).await;
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let reply = match path {
                    "/to-cross" => format!(
                        "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: http://{target_addr}/dest\r\nContent-Length: 0\r\n\r\n"
                    ),
                    "/to-same" => "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /same-dest\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    "/same-dest" => {
                        *seen_same.lock().unwrap() = headers;
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 4\r\n\r\nsame".to_owned()
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_owned(),
                };
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });

    let headers = vec![
        ("Authorization".into(), "Bearer tok".into()),
        ("Cookie".into(), "sid=1".into()),
        ("Proxy-Authorization".into(), "Basic abc".into()),
        ("X-Goog-Api-Key".into(), "goog-secret".into()),
        ("x-api-key".into(), "ant-secret".into()),
        ("ChatGPT-Account-Id".into(), "acct-secret".into()),
        ("Api-Key".into(), "azure-secret".into()),
        ("Zotero-API-Key".into(), "zotero-secret".into()),
        ("Provider-Api-Key".into(), "prov-secret".into()),
        ("X-Safe-Trace".into(), "keep-me".into()),
    ];

    let cross_resp = request_bytes_validated_redirects_after_initial(
        "GET",
        &format!("http://{origin_addr}/to-cross"),
        &headers,
        None,
        5,
        1024,
        false,
        Some(ENV_KEY),
    )
    .await
    .unwrap();
    assert_eq!(cross_resp.body, b"cross");
    target_server.await.unwrap();
    let cross_got = seen_cross_headers.lock().unwrap().clone();
    for forbidden in [
        "authorization",
        "cookie",
        "proxy-authorization",
        "x-goog-api-key",
        "x-api-key",
        "chatgpt-account-id",
        "api-key",
        "zotero-api-key",
        "provider-api-key",
    ] {
        assert!(
            !cross_got.contains_key(forbidden),
            "header {forbidden} must be stripped on cross-origin redirect, got: {cross_got:?}"
        );
    }
    assert_eq!(
        cross_got.get("x-safe-trace").map(String::as_str),
        Some("keep-me")
    );

    let same_resp = request_bytes_validated_redirects_after_initial(
        "GET",
        &format!("http://{origin_addr}/to-same"),
        &headers,
        None,
        5,
        1024,
        false,
        Some(ENV_KEY),
    )
    .await
    .unwrap();
    assert_eq!(same_resp.body, b"same");
    origin_server.await.unwrap();
    let same_got = seen_same_headers.lock().unwrap().clone();
    assert_eq!(
        same_got.get("x-goog-api-key").map(String::as_str),
        Some("goog-secret")
    );
    assert_eq!(
        same_got.get("x-api-key").map(String::as_str),
        Some("ant-secret")
    );
    assert_eq!(
        same_got.get("chatgpt-account-id").map(String::as_str),
        Some("acct-secret")
    );
    assert_eq!(
        same_got.get("api-key").map(String::as_str),
        Some("azure-secret")
    );
    assert_eq!(
        same_got.get("zotero-api-key").map(String::as_str),
        Some("zotero-secret")
    );
    assert_eq!(
        same_got.get("provider-api-key").map(String::as_str),
        Some("prov-secret")
    );
}

#[test]
fn ip_is_public_rejects_special_use_and_transition_ranges() {
    for blocked in [
        "198.18.0.1",
        "198.19.255.254",
        "2001::82d3:f96",
        "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
        "2002:7f00:0001::1",
        "2002:0a00:0001::1",
        "2002:a9fe:a9fe::1",
        "2002:c612:0001::1",
        "64:ff9b::127.0.0.1",
        "64:ff9b::169.254.169.254",
        "64:ff9b::10.0.0.1",
        "64:ff9b:1::1",
        "64:ff9b:1:ffff::1.1.1.1",
        "fec0::1",
        "feff::1",
        "100::1",
        "100::ffff:ffff:ffff:ffff",
        "2001:2::1",
        "2001:2:0:ffff::1",
        "0.1.2.3",
        "192.0.0.1",
        "240.0.0.1",
        "2001:10::1",
        "2001:20::1",
        "::ffff:0:8.8.8.8",
        "::ffff:0:127.0.0.1",
        "4000::1",
        "5f00::1",
        "64:ff9b:2::1",
        "100:0:0:1::1",
    ] {
        let ip: IpAddr = blocked.parse().unwrap();
        assert!(!ip_is_public(ip), "expected {blocked} to be rejected");
    }
    for allowed in [
        "1.1.1.1",
        "93.184.216.34",
        "198.17.255.255",
        "198.20.0.1",
        "2606:4700:4700::1111",
        "2001:4860:4860::8888",
        "2001:2:1::1",
        "2002:0101:0101::1",
        "64:ff9b::1.1.1.1",
    ] {
        let ip: IpAddr = allowed.parse().unwrap();
        assert!(ip_is_public(ip), "expected {allowed} to remain public");
    }
}

#[test]
fn build_reqwest_client_error_omits_proxy_credentials() {
    for bad_proxy in [
        "http://proxyuser:s3cr3t-pass@127.0.0.1:99999",
        "http://proxyuser:s3cr3t-pass@",
        "socks5://proxyuser:s3cr3t-pass@",
        "mailto:proxyuser:s3cr3t-pass@",
        "mailto:proxyuser:s3cr3t-pass@?token=xyz",
        "mailto:proxyuser:s3cr3t-pass@bad host",
        "data:proxyuser:s3cr3t-pass:bad",
    ] {
        let err = build_reqwest_client(false, false, Some(bad_proxy)).unwrap_err();
        assert!(
            !err.contains("s3cr3t-pass") && !err.contains("proxyuser") && !err.contains("xyz"),
            "proxy error for {bad_proxy} leaked credentials: {err}"
        );
    }
}

#[test]
fn proxy_builder_error_strips_nested_source_credentials() {
    // Confirm `reqwest::Proxy::all` with a hostless non-HTTP scheme leaves a
    // nested URL on `source()` even after `.without_url()`, so the guard stays active.
    let raw_nested = reqwest::Proxy::all("mailto:proxyuser:s3cr3t-pass@")
        .unwrap_err()
        .without_url();
    assert!(
        has_nested_reqwest_url(&raw_nested),
        "expected nested URL in reqwest::Proxy::all error before sanitization"
    );
    let formatted_nested = format_reqwest_error(raw_nested);
    assert!(
        !formatted_nested.contains("s3cr3t-pass") && !formatted_nested.contains("proxyuser"),
        "format_reqwest_error leaked credentials: {formatted_nested}"
    );

    for bad_proxy in [
        "http://proxyuser:s3cr3t-pass@127.0.0.1:99999",
        "http://proxyuser:s3cr3t-pass@",
        "mailto:proxyuser:s3cr3t-pass@",
        "mailto:proxyuser:s3cr3t-pass@?token=xyz",
        "mailto:proxyuser:s3cr3t-pass@bad host",
        "data:proxyuser:s3cr3t-pass:bad",
    ] {
        let err = sanitize_builder_error(reqwest::Proxy::all(bad_proxy).unwrap_err());
        assert!(err.url().is_none(), "expected stripped url for {bad_proxy}");
        assert!(
            !has_nested_reqwest_url(&err),
            "expected no nested url for {bad_proxy}"
        );
        let display = err.to_string();
        let debug = format!("{err:?}");
        for (kind, text) in [("Display", display), ("Debug", debug)] {
            assert!(
                !text.contains("s3cr3t-pass")
                    && !text.contains("proxyuser")
                    && !text.contains("xyz"),
                "proxy error {kind} leaked credentials for {bad_proxy}: {text}"
            );
        }
        for src in std::iter::successors(std::error::Error::source(&err), |s| s.source()) {
            let s = src.to_string();
            assert!(
                !s.contains("s3cr3t-pass") && !s.contains("proxyuser") && !s.contains("xyz"),
                "proxy error source leaked credentials for {bad_proxy}: {s}"
            );
        }
    }
}

#[tokio::test]
async fn opened_stream_response_exposes_upstream_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = crate::spawn_task(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_head(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nX-RateLimit-Reset-Requests: 15s\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
    });

    let opened = open_post_stream(&format!("http://{addr}/chat"), &[], b"{}".to_vec(), 5)
        .await
        .unwrap_or_else(|e| panic!("expected stream open: {e:?}"));
    assert_eq!(opened.status, 429);
    assert_eq!(
        opened
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("42")
    );
    assert_eq!(
        opened
            .headers()
            .get("x-ratelimit-reset-requests")
            .and_then(|v| v.to_str().ok()),
        Some("15s")
    );
    server.await.unwrap();
}

#[tokio::test]
async fn resolve_managed_proxy_in_dir_caches_reloads_and_preserves_on_error() {
    let loopback = url::Url::parse("http://127.0.0.1:8080/x").unwrap();
    assert_eq!(resolve_managed_proxy_for_url(&loopback).await, None);

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    let target = url::Url::parse("https://example.org/v1").unwrap();
    let settings = dir.join("server_config.json");

    // Missing settings file returns None without crashing.
    assert_eq!(
        resolve_managed_proxy_in_dir(dir.clone(), &target).await,
        None
    );

    // First valid load populates the shared cache entry keyed by (dir, (mtime, len)).
    let first_body = br#"{"proxy_bypass_domains":["example.org"]}"#;
    std::fs::write(&settings, first_body).unwrap();
    let first_meta = std::fs::metadata(&settings).unwrap();
    let first_stamp = Some((first_meta.modified().unwrap(), first_meta.len()));
    let first = resolve_managed_proxy_in_dir(dir.clone(), &target).await;
    assert_eq!(first, None);
    assert_eq!(
        cached_managed_proxy(&dir, &first_stamp, &target),
        Some(None)
    );

    // Second call with unchanged metadata hits the cache.
    assert_eq!(
        resolve_managed_proxy_in_dir(dir.clone(), &target).await,
        None
    );
    assert_eq!(
        cached_managed_proxy(&dir, &first_stamp, &target),
        Some(None)
    );

    // Changing file size invalidates and reloads asynchronously.
    let second_body = br#"{"proxy_bypass_domains":["example.org","extra.example"]}"#;
    std::fs::write(&settings, second_body).unwrap();
    let second_meta = std::fs::metadata(&settings).unwrap();
    let second_stamp = Some((second_meta.modified().unwrap(), second_meta.len()));
    assert_ne!(first_stamp, second_stamp);
    assert_eq!(cached_managed_proxy(&dir, &second_stamp, &target), None);
    assert_eq!(
        resolve_managed_proxy_in_dir(dir.clone(), &target).await,
        None
    );
    assert_eq!(
        cached_managed_proxy(&dir, &second_stamp, &target),
        Some(None)
    );

    // Corrupt reload returns None without overwriting the last valid cache entry.
    std::fs::write(&settings, b"{not-json").unwrap();
    assert_eq!(
        resolve_managed_proxy_in_dir(dir.clone(), &target).await,
        None
    );
    assert_eq!(
        cached_managed_proxy(&dir, &second_stamp, &target),
        Some(None)
    );
}

#[test]
fn parse_http_url_errors_omit_credentials_and_query_tokens() {
    for raw in [
        "http://user:secret@bad host?token=xyz",
        "https://user:secret@127.0.0.1:99999/v1?token=xyz",
        "ftp://user:secret@example.com/file?token=xyz",
        "mailto:user:secret@host?token=xyz",
    ] {
        let err = parse_http_url(raw).unwrap_err();
        for needle in ["user", "secret", "token", "xyz"] {
            assert!(
                !err.detail.contains(needle),
                "parse_http_url({raw:?}) leaked {needle:?}: {}",
                err.detail
            );
        }
    }
}

#[tokio::test]
async fn runtime_request_and_stream_errors_omit_credentials_and_query_tokens() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = crate::spawn_task(async move {
        // 1. request_bytes send error (EOF before response headers)
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_head(&mut s1).await;
        drop(s1);

        // 2. request_bytes body read error (truncated response body)
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_head(&mut s2).await;
        let _ = s2
            .write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 200\r\n\r\npartial",
            )
            .await;
        drop(s2);

        // 3. open_post_stream connect/send error (EOF before response headers)
        let (mut s3, _) = listener.accept().await.unwrap();
        let _ = read_http_head(&mut s3).await;
        drop(s3);

        // 4. stream_lines_into read error (truncated stream body)
        let (mut s4, _) = listener.accept().await.unwrap();
        let _ = read_http_head(&mut s4).await;
        let _ = s4
            .write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 200\r\n\r\ndata: part\n",
            )
            .await;
        drop(s4);
    });

    let assert_clean = |label: &str, err: OutboundError| {
        for needle in ["alice", "s3cr3t-pass", "api_key", "tok-xyz"] {
            assert!(
                !err.detail.contains(needle),
                "{label} leaked {needle:?}: {}",
                err.detail
            );
        }
    };

    let send_err = request_bytes(
        "GET",
        &format!("http://alice:s3cr3t-pass@{addr}/req?api_key=tok-xyz"),
        &[],
        None,
        5,
        false,
        1024,
    )
    .await
    .unwrap_err();
    assert_clean("request_bytes send", send_err);

    let body_err = request_bytes(
        "GET",
        &format!("http://alice:s3cr3t-pass@{addr}/body?api_key=tok-xyz"),
        &[],
        None,
        5,
        false,
        1024,
    )
    .await
    .unwrap_err();
    assert_clean("request_bytes body", body_err);

    let open_err = match open_post_stream(
        &format!("http://alice:s3cr3t-pass@{addr}/open?api_key=tok-xyz"),
        &[],
        b"{}".to_vec(),
        5,
    )
    .await
    {
        Ok(_) => panic!("expected open_post_stream to fail on EOF"),
        Err(err) => err,
    };
    assert_clean("open_post_stream", open_err);

    let opened = open_post_stream(
        &format!("http://alice:s3cr3t-pass@{addr}/sse?api_key=tok-xyz"),
        &[],
        b"{}".to_vec(),
        5,
    )
    .await
    .unwrap_or_else(|e| panic!("expected stream open to succeed: {e:?}"));
    let (tx, _rx) = mpsc::channel(8);
    let stream_err = opened.stream_lines_into(tx).await.unwrap_err();
    assert_clean("stream_lines_into", stream_err);

    server.await.unwrap();
}

#[test]
fn is_sensitive_auth_header_matches_all_credential_headers_case_insensitively() {
    for name in [
        "Authorization",
        "cookie",
        "PROXY-AUTHORIZATION",
        "X-Goog-Api-Key",
        "x-api-key",
        "ChatGPT-Account-Id",
        "Api-Key",
        "Zotero-API-Key",
        "provider-api-key",
    ] {
        assert!(is_sensitive_auth_header(name), "expected {name} sensitive");
    }
    assert!(!is_sensitive_auth_header("Accept"));
    assert!(!is_sensitive_auth_header("X-Safe-Trace"));
}

#[test]
fn shared_client_pool_evicts_single_lru_entry_instead_of_clearing() {
    let mut pool = LruClientPool::new(SHARED_HTTP_CLIENT_POOL_CAPACITY);
    let key = |i: usize| (false, false, Some(format!("http://proxy-{i}.local:8080")));
    for i in 0..SHARED_HTTP_CLIENT_POOL_CAPACITY {
        assert_eq!(pool.insert_or_get(key(i), i), i);
    }
    // Touch entry 0 so entry 1 becomes least-recently-used.
    assert_eq!(pool.get(&key(0)), Some(0));
    // Duplicate insert preserves existing entry without evicting.
    assert_eq!(pool.insert_or_get(key(2), 999), 2);
    assert_eq!(pool.entries.len(), SHARED_HTTP_CLIENT_POOL_CAPACITY);

    // Inserting one entry past capacity evicts only entry 1; all other 31 survive.
    let extra = SHARED_HTTP_CLIENT_POOL_CAPACITY;
    assert_eq!(pool.insert_or_get(key(extra), extra), extra);
    assert_eq!(pool.entries.len(), SHARED_HTTP_CLIENT_POOL_CAPACITY);
    assert_eq!(pool.order.len(), SHARED_HTTP_CLIENT_POOL_CAPACITY);
    assert_eq!(pool.get(&key(1)), None);
    assert_eq!(pool.get(&key(0)), Some(0));
    assert_eq!(pool.get(&key(extra)), Some(extra));
    for i in 2..SHARED_HTTP_CLIENT_POOL_CAPACITY {
        assert!(pool.entries.contains_key(&key(i)), "entry {i} was wiped");
    }
}

#[tokio::test]
async fn streams_sse_lines_and_reports_mid_stream_truncation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = crate::spawn_task(async move {
        // Request 1: healthy chunked SSE stream with split lines + trailing line.
        let (mut socket, _) = listener.accept().await.unwrap();
        let (req_line, headers, body) = read_http_head(&mut socket).await;
        assert!(req_line.starts_with("POST /sse HTTP/1.1"));
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer stream-key")
        );
        assert_eq!(body, b"{\"stream\":true}");
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        let part1 = b"data: one\r\ndata: t";
        socket
            .write_all(format!("{:x}\r\n", part1.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(part1).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
        socket.flush().await.unwrap();

        let part2 = b"wo\n\ndata: [DONE]";
        socket
            .write_all(format!("{:x}\r\n", part2.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(part2).await.unwrap();
        socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        socket.flush().await.unwrap();
        drop(socket);

        // Request 2: 200 OK with Content-Length: 200, then truncated mid-stream.
        let (mut broken, _) = listener.accept().await.unwrap();
        let _ = read_http_head(&mut broken).await;
        broken
            .write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 200\r\n\r\ndata: partial\n",
            )
            .await
            .unwrap();
        drop(broken);
    });

    let (tx, mut rx) = mpsc::channel(16);
    let status = stream_post_lines(
        &format!("http://{addr}/sse"),
        &[("Authorization".into(), "Bearer stream-key".into())],
        b"{\"stream\":true}".to_vec(),
        5,
        tx,
    )
    .await
    .unwrap();
    assert_eq!(status, 200);
    let mut lines = Vec::new();
    while let Some(line) = rx.recv().await {
        lines.push(line);
    }
    assert_eq!(lines, vec!["data: one", "data: two", "", "data: [DONE]"]);

    // A received HTTP 200 status must not hide a mid-stream transport failure.
    let (tx2, _rx2) = mpsc::channel(16);
    let err = stream_post_lines(
        &format!("http://{addr}/broken"),
        &[],
        b"{}".to_vec(),
        5,
        tx2,
    )
    .await
    .unwrap_err();
    assert!(
        !err.timed_out,
        "truncation should be a network error: {err:?}"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn paper_stop_cancels_in_flight_https_request_and_closes_socket() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/paper-stop", provider.local_addr().unwrap());
    let target = url.clone();
    let (cancel, mut stop) = tokio::sync::watch::channel(false);
    let request = crate::spawn_task(async move {
        post_bytes_until_stopped(&target, &[], b"{}".to_vec(), 10, 1024, &mut stop).await
    });
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), provider.accept())
        .await
        .unwrap()
        .unwrap();
    let mut client_hello = [0; 5];
    tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut client_hello))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        client_hello[0], 0x16,
        "native reqwest rustls client must start an actual TLS handshake"
    );

    cancel.send_replace(true);
    let result = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(result.is_none());
    let mut pending = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut pending))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn public_only_dns_resolver_blocks_loopback_and_private_ips() {
    use reqwest::dns::Resolve;
    use std::str::FromStr;

    let resolver = PublicOnlyDnsResolver {
        allow_hosts: Vec::new(),
    };
    for blocked in ["localhost", "127.0.0.1", "169.254.169.254", "10.0.0.1"] {
        let name = reqwest::dns::Name::from_str(blocked).unwrap();
        assert!(
            resolver.resolve(name).await.is_err(),
            "expected PublicOnlyDnsResolver to block {blocked}"
        );
    }
    let public_name = reqwest::dns::Name::from_str("1.1.1.1").unwrap();
    let addrs: Vec<_> = resolver.resolve(public_name).await.unwrap().collect();
    assert_eq!(addrs.len(), 1);
    assert_eq!(addrs[0].ip().to_string(), "1.1.1.1");
}

#[tokio::test]
async fn stream_lines_into_rejects_oversized_newline_free_payload() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = crate::spawn_task(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_http_head(&mut socket).await;
        let oversize_len = MAX_STREAM_LINE_BYTES + 4096;
        let header = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {oversize_len}\r\n\r\n"
        );
        let _ = socket.write_all(header.as_bytes()).await;
        let chunk = vec![b'a'; 64 * 1024];
        let mut sent = 0usize;
        while sent < oversize_len {
            let take = (oversize_len - sent).min(chunk.len());
            if socket.write_all(&chunk[..take]).await.is_err() {
                break;
            }
            sent += take;
        }
    });

    let opened = open_post_stream(&format!("http://{addr}/huge"), &[], b"{}".to_vec(), 5)
        .await
        .unwrap();
    let (tx, _rx) = mpsc::channel(4);
    let err = opened.stream_lines_into(tx).await.unwrap_err();
    assert!(
        err.detail.contains("exceeded"),
        "expected line limit error, got: {err:?}"
    );
    server.abort();
}

#[tokio::test]
async fn resolve_provider_target_prefers_exact_connection_and_access_ids() {
    use crate::routes::{ApiStoragePort, RouteStorageError};

    struct MultiConnStore(Value);
    impl ApiStoragePort for MultiConnStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "model_routing.get" => Ok(self.0.clone()),
                _ => Ok(Value::Null),
            }
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    let doc = serde_json::json!({
        "revision": 1,
        "document": {
            "providers": [
                {"provider_id": "openai", "base_url": "https://fallback.example"}
            ],
            "provider_accesses": [
                {"provider_access_id": "acc-1", "provider_id": "openai"},
                {"provider_access_id": "acc-2", "provider_id": "openai"}
            ],
            "connections": [
                {"connection_id": "conn-1", "provider_id": "openai", "base_url": "https://wrong.example", "protocol": "openai"},
                {"connection_id": "conn-2", "provider_id": "openai", "base_url": "https://right.example", "protocol": "openai"}
            ],
            "credentials": [
                {"credential_id": "cr-1", "provider_id": "openai", "provider_access_id": "acc-1", "enabled": true}
            ],
            "offerings": [
                {
                    "offering_id": "off-2",
                    "provider_id": "openai",
                    "provider_access_id": "acc-2",
                    "connection_id": "conn-2",
                    "model_id": "m-target",
                    "wire_model": "m-target",
                    "capabilities": ["embedding"],
                    "enabled": true
                }
            ],
            "deployments": []
        }
    });
    let routes = NativeRoutes::with_store(Arc::new(MultiConnStore(doc)));
    let target = resolve_owner_provider_target(&routes, 1, "", Some("m-target"), None, "embedding")
        .await
        .unwrap();
    assert_eq!(target.base_url, "https://right.example");
}
