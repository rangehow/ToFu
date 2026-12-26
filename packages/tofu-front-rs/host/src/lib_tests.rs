use super::*;

#[test]
fn static_paths_cannot_escape_the_root() {
    assert_eq!(safe_relative("a/b.js"), Some(PathBuf::from("a/b.js")));
    assert_eq!(safe_relative("../etc/passwd"), None);
    assert_eq!(safe_relative("a/../../b"), None);
    assert_eq!(safe_relative("/etc/passwd"), None);
    assert_eq!(safe_relative(""), None);
}

#[test]
fn percent_encoded_subpaths_reject_traversal_backslash_and_nul() {
    assert_eq!(
        decode_static_subpath("vite/assets/main-1234.js"),
        Some("vite/assets/main-1234.js".to_string())
    );
    assert_eq!(
        decode_static_subpath("hello%20world.txt"),
        Some("hello world.txt".to_string())
    );
    assert_eq!(
        decode_static_subpath("..%2f..%2fetc%2fpasswd")
            .as_deref()
            .and_then(safe_relative),
        None
    );
    assert_eq!(
        decode_static_subpath("%2e%2e/Cargo.toml")
            .as_deref()
            .and_then(safe_relative),
        None
    );
    assert_eq!(decode_static_subpath("a%5cb"), None);
    assert_eq!(decode_static_subpath("a%00b"), None);
    assert_eq!(decode_static_subpath("bad%ZZescape"), None);
}

#[test]
fn static_cache_control_matches_compat_middleware_contract() {
    assert_eq!(
        static_cache_control("/static/vite/manifest.json", None),
        "no-store"
    );
    assert_eq!(
        static_cache_control("/static/vite/assets/main-1234abcd.js", None),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(
        static_cache_control("/static/vendor/katex/katex.min.css", None),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(static_cache_control("/static/login.html", None), "no-store");
    assert_eq!(
        static_cache_control("/static/app.js", Some("v=0.19.3")),
        "public, max-age=604800, immutable"
    );
    assert_eq!(
        static_cache_control("/static/app.js", None),
        "public, max-age=300, must-revalidate"
    );
    assert_eq!(
        static_cache_control("/static/icons/logo.png", None),
        "public, max-age=86400"
    );
}

#[test]
fn query_token_login_sets_the_session_cookie_and_strips_the_token() {
    let uri: Uri = "/?token=tofu_admin_abc&tab=chat".parse().unwrap();
    let resp = session_cookie_redirect(&uri, "tofu_admin_abc", false);
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        resp.headers().get(LOCATION).unwrap().to_str().unwrap(),
        "/?tab=chat"
    );
    let cookie = resp.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(cookie.starts_with("tofu_session=tofu_admin_abc;"));
    assert!(cookie.contains("HttpOnly"));
}

#[test]
fn session_cookie_redirect_bad_request_sets_no_store() {
    let uri: Uri = "/?token=bad".parse().unwrap();
    let resp = session_cookie_redirect(&uri, "bad\r\nSet-Cookie: evil=1", false);
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        resp.headers().get(CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store"))
    );
    assert!(resp.headers().get(SET_COOKIE).is_none());
    assert!(resp.headers().get(LOCATION).is_none());
}

#[test]
fn process_boot_id_is_shared_by_conversation_sse_and_health() {
    let canonical = process_boot_id();
    assert_eq!(canonical.len(), 32);
    assert_eq!(
        crate::conversation_sse::ConversationSseConfig::default().server_boot_id,
        canonical
    );
}

#[test]
fn build_id_provider_reads_main_bundle_basename_from_vite_manifest() {
    let tmp = std::env::temp_dir().join(format!(
        "tofu-build-id-test-{}-{}",
        std::process::id(),
        NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let vite_dir = tmp.join("vite");
    std::fs::create_dir_all(&vite_dir).unwrap();
    std::fs::write(
        vite_dir.join("manifest.json"),
        r#"{"frontend/src/main.ts":{"file":"assets/main-AbCd1234.js"}}"#,
    )
    .unwrap();
    let provider = build_id_provider_for_static_root(tmp.clone());
    assert_eq!(provider().as_deref(), Some("main-AbCd1234.js"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn text_response_sets_no_store_and_nosniff() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        let resp = text_response(status, "denied");
        assert_eq!(resp.status(), status);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE),
            Some(&HeaderValue::from_static("text/plain; charset=utf-8"))
        );
        assert_eq!(
            resp.headers().get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store")),
            "status {status}"
        );
        assert_eq!(
            resp.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff")),
            "status {status}"
        );
    }
}

#[test]
fn json_response_sets_no_store_and_nosniff() {
    for status in [StatusCode::UNAUTHORIZED, StatusCode::SERVICE_UNAVAILABLE] {
        let resp = json_response(status, serde_json::json!({"ok": false}));
        assert_eq!(resp.status(), status);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json; charset=utf-8"))
        );
        assert_eq!(
            resp.headers().get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store")),
            "status {status}"
        );
        assert_eq!(
            resp.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff")),
            "status {status}"
        );
    }
}

#[test]
fn finalize_response_defaults_nosniff_preserves_existing_and_skips_101() {
    let ok = finalize_response(
        Response::new(full_body(Bytes::new())),
        None,
        None,
        None,
        "req-1",
        &Method::GET,
        "/healthz",
        None,
        false,
    );
    assert_eq!(
        ok.headers().get(X_CONTENT_TYPE_OPTIONS),
        Some(&HeaderValue::from_static("nosniff"))
    );
    assert_eq!(
        ok.headers().get(&X_REQUEST_ID),
        Some(&HeaderValue::from_static("req-1"))
    );
    assert_eq!(ok.headers().get(CACHE_CONTROL), None);

    let mut custom = Response::new(full_body(Bytes::new()));
    custom
        .headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("custom"));
    let preserved = finalize_response(
        custom,
        None,
        None,
        None,
        "req-2",
        &Method::GET,
        "/healthz",
        None,
        false,
    );
    assert_eq!(
        preserved.headers().get(X_CONTENT_TYPE_OPTIONS),
        Some(&HeaderValue::from_static("custom"))
    );

    let policy = cors::CorsPolicy::parse("https://example.com");
    let mut req_headers = HeaderMap::new();
    req_headers.insert(
        http::header::ORIGIN,
        HeaderValue::from_static("https://example.com"),
    );
    let cors_match = cors::resolve_cors_match(policy.as_ref(), "/api/push", &req_headers)
        .expect("published WebSocket route matches the allowed origin");
    let mut upgrade = Response::new(full_body(Bytes::new()));
    *upgrade.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let upgraded = finalize_response(
        upgrade,
        None,
        policy.as_ref(),
        Some(&cors_match),
        "req-101",
        &Method::GET,
        "/api/push",
        None,
        false,
    );
    assert_eq!(upgraded.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(upgraded.headers().get(X_CONTENT_TYPE_OPTIONS), None);
    assert!(upgraded.headers().is_empty());
}

#[derive(Default)]
struct CapturingErrorLog {
    records: std::sync::Mutex<Vec<RequestErrorRecord>>,
}

impl CapturingErrorLog {
    fn take(&self) -> Vec<RequestErrorRecord> {
        std::mem::take(&mut *self.records.lock().unwrap())
    }
}

impl RequestErrorLog for CapturingErrorLog {
    fn record(&self, record: RequestErrorRecord) {
        self.records.lock().unwrap().push(record);
    }
}

fn finalize_for_test(
    log: &CapturingErrorLog,
    method: &Method,
    path: &str,
    resp: Response<BoxBody>,
) -> (Response<BoxBody>, Vec<RequestErrorRecord>) {
    let resp = finalize_response(
        resp,
        None,
        None,
        None,
        "rid-test",
        method,
        path,
        Some(log),
        false,
    );
    let records = log.take();
    (resp, records)
}

#[test]
fn finalize_response_emits_one_correlated_record_per_error_status() {
    let log = CapturingErrorLog::default();
    let method = Method::GET;
    let path = "/api/v4/conversations/conv-1/tail";
    let expected_route = "/api/v4/conversations/<conv_id>/tail";

    // 401
    let resp = gate_response(GateDecision::Unauthorized, path, "rid-test");
    let (resp, records) = finalize_for_test(&log, &method, path, resp);
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(records.len(), 1, "401 must emit exactly one record");
    assert_eq!(records[0].status, 401);
    assert_eq!(records[0].request_id, "rid-test");
    assert_eq!(
        resp.headers().get(&X_REQUEST_ID).unwrap().to_str().unwrap(),
        records[0].request_id
    );
    assert_eq!(records[0].method, "GET");
    assert_eq!(records[0].route, expected_route);
    assert_eq!(records[0].error_code, "permission");
    assert!(!records[0].error_message.is_empty());

    // 404
    let resp = not_found_response(&method, path, "rid-test");
    let (resp, records) = finalize_for_test(&log, &method, path, resp);
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(records.len(), 1, "404 must emit exactly one record");
    assert_eq!(records[0].status, 404);
    assert_eq!(records[0].route, expected_route);
    assert_eq!(records[0].error_code, "not_found");
    assert!(!records[0].error_message.is_empty());

    // 500 with a real cause that must not appear in the public body.
    let resp = crate::routes::attach_error_cause(
        crate::routes::v4_internal_error(&method, "Internal server error", path, "rid-test"),
        None,
        "io",
        "disk full while writing /secret/path",
    );
    let (resp, records) = finalize_for_test(&log, &method, path, resp);
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(records.len(), 1, "500 must emit exactly one record");
    assert_eq!(records[0].status, 500);
    assert_eq!(records[0].error_code, "internal_error");
    assert_eq!(records[0].error_kind, "io");
    assert_eq!(
        records[0].error_message,
        "disk full while writing /secret/path"
    );
    assert_eq!(records[0].route, expected_route);

    // 200 must not emit a record.
    let ok = finalize_for_test(&log, &method, path, Response::new(full_body(Bytes::new())));
    assert_eq!(ok.0.status(), StatusCode::OK);
    assert!(ok.1.is_empty(), "200 must not emit a record");
}

#[test]
fn finalize_response_keeps_static_storage_cause_and_redacts_secrets() {
    let log = CapturingErrorLog::default();
    let method = Method::GET;
    let path = "/api/v4/conversations/conv-1/tail";
    let error = crate::routes::RouteStorageError::new(
        "database_unavailable",
        "storage host disconnected Authorization: Bearer supersecret123",
        true,
        None,
        Some("conversation.tail".to_owned()),
    );
    let resp = crate::routes::v4_storage_problem(&method, &error, path, "rid-test", false);
    let (resp, records) = finalize_for_test(&log, &method, path, resp);
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.error_code, "storage_unavailable");
    assert_eq!(record.error_kind, "storage");
    assert!(record.error_message.contains("database_unavailable"));
    assert!(record.error_message.contains("storage host disconnected"));
    assert!(
        !record.error_message.contains("supersecret123"),
        "secret leaked into record: {}",
        record.error_message
    );
    assert!(record.error_message.contains("[redacted]"));
}

#[tokio::test]
async fn lib_manifest_and_index_reads_reject_symlink_fifo_and_oversize() {
    let tmp = tempfile::tempdir().unwrap();

    // Valid manifest works; oversized manifest returns None.
    let valid_root = tmp.path().join("valid");
    std::fs::create_dir_all(valid_root.join("vite")).unwrap();
    let valid_manifest = valid_root.join("vite/manifest.json");
    std::fs::write(
        &valid_manifest,
        r#"{"frontend/src/main.ts":{"file":"assets/main-Good1234.js"}}"#,
    )
    .unwrap();
    let provider = build_id_provider_for_static_root(valid_root);
    assert_eq!(provider().as_deref(), Some("main-Good1234.js"));

    let big_root = tmp.path().join("big");
    std::fs::create_dir_all(big_root.join("vite")).unwrap();
    let prefix = r#"{"pad":""#;
    let suffix = r#"","frontend/src/main.ts":{"file":"assets/main-Huge1234.js"}}"#;
    let pad = "a".repeat(MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
    std::fs::write(
        big_root.join("vite/manifest.json"),
        format!("{prefix}{pad}{suffix}"),
    )
    .unwrap();
    assert_eq!(build_id_provider_for_static_root(big_root)(), None);

    #[cfg(unix)]
    {
        let link_root = tmp.path().join("link");
        std::fs::create_dir_all(link_root.join("vite")).unwrap();
        std::os::unix::fs::symlink(&valid_manifest, link_root.join("vite/manifest.json")).unwrap();
        assert_eq!(build_id_provider_for_static_root(link_root)(), None);

        let fifo_root = tmp.path().join("fifo");
        std::fs::create_dir_all(fifo_root.join("vite")).unwrap();
        let fifo = fifo_root.join("vite/manifest.json");
        crate::test_fs_helpers::make_fifo(&fifo);
        let got = crate::test_fs_helpers::run_sync_no_fifo_block(
            &fifo,
            false,
            "build_id_provider_for_static_root",
            move || build_id_provider_for_static_root(fifo_root)(),
        );
        assert_eq!(got, None);
    }

    // serve_index_file: pre-rendered small index returns 200; oversized, symlink, and FIFO return None.
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let ok_index = tmp.path().join("ok.html");
    std::fs::write(&ok_index, "<!doctype html><p>static</p>").unwrap();
    let host_ok = FrontHost::new(Config {
        listen: addr,
        static_root: tmp.path().to_path_buf(),
        index_file: ok_index.clone(),
    })
    .unwrap();
    let resp = host_ok
        .serve_index_file(&Method::GET, &HeaderMap::new())
        .await
        .expect("small pre-rendered index served");
    assert_eq!(resp.status(), StatusCode::OK);

    let big_index = tmp.path().join("big.html");
    let mut big_html = "<!doctype html>".to_owned();
    big_html.push_str(&" ".repeat(MAX_NATIVE_JSON_BODY_BYTES + 1 - big_html.len()));
    std::fs::write(&big_index, big_html).unwrap();
    let host_big = FrontHost::new(Config {
        listen: addr,
        static_root: tmp.path().to_path_buf(),
        index_file: big_index,
    })
    .unwrap();
    assert!(host_big
        .serve_index_file(&Method::GET, &HeaderMap::new())
        .await
        .is_none());

    #[cfg(unix)]
    {
        let link_index = tmp.path().join("link.html");
        std::os::unix::fs::symlink(&ok_index, &link_index).unwrap();
        let host_link = FrontHost::new(Config {
            listen: addr,
            static_root: tmp.path().to_path_buf(),
            index_file: link_index,
        })
        .unwrap();
        assert!(host_link
            .serve_index_file(&Method::GET, &HeaderMap::new())
            .await
            .is_none());

        let fifo_index = tmp.path().join("fifo.html");
        crate::test_fs_helpers::make_fifo(&fifo_index);
        let host_fifo = FrontHost::new(Config {
            listen: addr,
            static_root: tmp.path().to_path_buf(),
            index_file: fifo_index.clone(),
        })
        .unwrap();
        let res = crate::test_fs_helpers::run_async_no_fifo_block(
            &fifo_index,
            false,
            "FrontHost::serve_index_file",
            host_fifo.serve_index_file(&Method::GET, &HeaderMap::new()),
        )
        .await;
        assert!(res.is_none());
    }
}

#[test]
fn session_cookie_redirect_enforces_token_safety_and_secure_flag() {
    let uri: Uri = "/?token=tofu_admin_valid123&next=chat".parse().unwrap();
    let ok_http = session_cookie_redirect(&uri, "tofu_admin_valid123", false);
    assert_eq!(ok_http.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        ok_http.headers().get(LOCATION).unwrap().to_str().unwrap(),
        "/?next=chat"
    );
    let cookie_http = ok_http.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(cookie_http.contains("tofu_session=tofu_admin_valid123"));
    assert!(!cookie_http.contains("; Secure"));

    let ok_https = session_cookie_redirect(&uri, "tofu_admin_valid123", true);
    let cookie_https = ok_https
        .headers()
        .get(SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(cookie_https.ends_with("; Secure"));

    // `;` attribute injection and whitespace/CTL tokens are rejected with 400.
    let bad = session_cookie_redirect(&uri, "tofu_admin_abc; Domain=evil.test", true);
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert!(bad.headers().get(SET_COOKIE).is_none());

    // X-Forwarded-Proto: https or tunneled host sets Secure.
    let mut xfp = HeaderMap::new();
    xfp.insert(
        http::header::HeaderName::from_static("x-forwarded-proto"),
        HeaderValue::from_static("https, http"),
    );
    assert!(request_is_https(&"/".parse().unwrap(), &xfp, false));
    assert!(request_is_https(
        &"/".parse().unwrap(),
        &HeaderMap::new(),
        true
    ));
    assert!(!request_is_https(
        &"/".parse().unwrap(),
        &HeaderMap::new(),
        false
    ));
}

#[cfg(all(test, unix))]
pub(crate) mod test_fs_helpers {
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    pub(crate) fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    pub(crate) fn unblock_fifo(fifo: &Path, unblock_writer: bool) {
        let flag = if unblock_writer {
            rustix::fs::OFlags::RDONLY
        } else {
            rustix::fs::OFlags::WRONLY
        };
        let _ = rustix::fs::open(
            fifo,
            flag | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        );
    }

    pub(crate) fn run_sync_no_fifo_block<T, F>(
        fifo: &Path,
        unblock_writer: bool,
        label: &str,
        f: F,
    ) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                unblock_fifo(fifo, unblock_writer);
                let _ = rx.recv_timeout(Duration::from_secs(2));
                panic!("{label} blocked on FIFO");
            }
        }
    }

    pub(crate) async fn run_async_no_fifo_block<T, F>(
        fifo: &Path,
        unblock_writer: bool,
        label: &str,
        fut: F,
    ) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                unblock_fifo(fifo, unblock_writer);
                panic!("{label} blocked on FIFO");
            }
        }
    }
}
