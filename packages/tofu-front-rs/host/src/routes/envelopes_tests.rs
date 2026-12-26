use super::*;

#[test]
fn if_none_match_handles_weak_strong_and_star() {
    let mut headers = HeaderMap::new();
    headers.insert(IF_NONE_MATCH, HeaderValue::from_static("W/\"abc123\""));
    assert!(if_none_match_matches(&headers, "abc123", true));
    assert!(!if_none_match_matches(&headers, "abc123", false));

    headers.insert(
        IF_NONE_MATCH,
        HeaderValue::from_static("\"xyz\", \"abc123\""),
    );
    assert!(if_none_match_matches(&headers, "abc123", true));
    assert!(if_none_match_matches(&headers, "abc123", false));

    headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
    assert!(if_none_match_matches(&headers, "anything", false));
}

#[test]
fn parse_json_body_enforces_exact_and_type_checks() {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let ok = parse_json_body(br#"{"name":"a"}"#, &headers, false, false, Some(&["name"]));
    assert!(ok.is_ok());

    let unknown = parse_json_body(
        br#"{"name":"a","extra":1,"bad":2}"#,
        &headers,
        false,
        false,
        Some(&["name"]),
    );
    assert_eq!(unknown.unwrap_err(), "Unexpected field(s): bad, extra");

    let array = parse_json_body(b"[1,2]", &headers, false, false, None);
    assert_eq!(array.unwrap_err(), "Request body must be a JSON object");

    let empty = parse_json_body(b"", &headers, false, false, Some(&["name"]));
    assert_eq!(empty.unwrap(), Map::new());
}

#[test]
fn require_principal_fails_closed_with_401() {
    let missing =
        require_principal(None, &Method::GET, "/api/v4/router/projects", "req-1").unwrap_err();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

    let make_auth = |owner_user_id: Option<i64>| AuthContext {
        key_id: "k1".to_owned(),
        name: "test".to_owned(),
        scopes: BTreeSet::new(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id,
        account_user_id: String::new(),
        tenant_id: None,
    };

    let zero_owner = make_auth(Some(0));
    let invalid = require_principal(
        Some(&zero_owner),
        &Method::POST,
        "/api/v4/project/coordination/assignments",
        "req-2",
    )
    .unwrap_err();
    assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);

    let valid = make_auth(Some(7));
    let ok = require_principal(
        Some(&valid),
        &Method::GET,
        "/api/v4/router/projects",
        "req-3",
    )
    .expect("positive owner principal");
    assert_eq!(ok.owner_user_id, Some(7));
}

#[tokio::test]
async fn v4_storage_problem_maps_conflict_without_tripping_storage_unavailable() {
    use http_body_util::BodyExt as _;

    let conflict = RouteStorageError::new(
        "database_conflict",
        "Conversation changed while reading deliverables",
        true,
        None,
        Some("turn.sync.page".to_owned()),
    );
    let resp = v4_storage_problem(
        &Method::GET,
        &conflict,
        "/api/v4/project/coordination/deliverables",
        "req-conflict",
        false,
    );
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "conflict");
    assert_ne!(body["code"], "storage_unavailable");

    let db_safe_resp = v4_storage_problem(
        &Method::GET,
        &conflict,
        "/api/v4/conversations/c1",
        "req-conflict-safe",
        true,
    );
    assert_eq!(db_safe_resp.status(), StatusCode::CONFLICT);
    let bytes = db_safe_resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "conflict");
    assert_eq!(body["detail"], "database_conflict");

    let outage = RouteStorageError::new(
        "database_unavailable",
        "storage host disconnected",
        true,
        None,
        Some("turn.sync.page".to_owned()),
    );
    let outage_resp = v4_storage_problem(
        &Method::GET,
        &outage,
        "/api/v4/project/coordination/deliverables",
        "req-outage",
        false,
    );
    assert_eq!(outage_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = outage_resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "storage_unavailable");
}

#[tokio::test]
async fn v4_storage_problem_keeps_request_timeouts_out_of_the_outage_shape() {
    use http_body_util::BodyExt as _;

    for code in ["database_timeout", "database_busy"] {
        let error = RouteStorageError::new(code, "request deadline elapsed", true, Some(25), None);
        for db_safe in [false, true] {
            let resp = v4_storage_problem(
                &Method::GET,
                &error,
                "/api/v4/project/coordination/conversations",
                "req-timeout",
                db_safe,
            );
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["code"], "service_unavailable");
            assert_ne!(body["code"], "storage_unavailable");
            if db_safe {
                assert_eq!(body["detail"], code);
            }
        }
    }
}

#[tokio::test]
async fn streaming_sorted_json_and_etag_match_legacy_reference_and_negotiate_gzip() {
    use flate2::read::GzDecoder;
    use http::header::ACCEPT_ENCODING;
    use http_body_util::BodyExt as _;
    use serde_json::json;
    use std::io::Read as _;

    let samples = vec![
        json!({
            "zeta": "中文测试\n\t\"quote\"\\slash\u{0007}\u{0008}\u{000c}\u{001f}🚀",
            "alpha": [1, -42, 3.25, true, false, null, {"b": 2, "a": 1}],
            "nested": {"中文key": "值😀", "m": {"z": 0, "a": 9}}
        }),
        json!({"ok": false, "b": "keep explicit ok", "a": 1}),
        json!({}),
        json!({"z": 1, "a": 2}),
        json!([1, "中文", {"k": "v"}]),
    ];

    for sample in samples {
        // 1. Streaming UTF-8 sorted JSON matches `serde_json::to_string(&sort_json_value(&sample))` byte-for-byte.
        let mut streamed = Vec::new();
        write_sorted_json_utf8(&sample, &mut streamed);
        let legacy = serde_json::to_string(&sort_json_value(&sample)).unwrap();
        assert_eq!(String::from_utf8(streamed).unwrap(), legacy);

        // 2. Streaming ASCII-escaped SHA-256 matches legacy `sort_json_value` + `escape_json_ascii` byte-for-byte.
        let mut fast_hasher = Sha256::new();
        hash_sorted_json_ascii(&sample, &mut fast_hasher, true);
        fast_hasher.update(b"\n");
        let fast_hex = hex::encode(fast_hasher.finalize());

        let sorted = sort_json_value(&sample);
        let pre_envelope = match &sorted {
            Value::Object(map) => {
                let mut with_ok = map.clone();
                with_ok.entry("ok".to_owned()).or_insert(Value::Bool(true));
                sort_json_value(&Value::Object(with_ok))
            }
            other => other.clone(),
        };
        let legacy_ascii = escape_json_ascii(&serde_json::to_string(&pre_envelope).unwrap());
        let mut legacy_hasher = Sha256::new();
        legacy_hasher.update(legacy_ascii.as_bytes());
        legacy_hasher.update(b"\n");
        let legacy_hex = hex::encode(legacy_hasher.finalize());
        assert_eq!(fast_hex, legacy_hex);

        // 2b. Single-pass envelope + ASCII ETag matches two-pass byte-for-byte.
        let (sp_env, sp_ascii_hex) = encode_v4_envelope_and_etag_ascii(&sample, "req-sp", 12345);
        assert_eq!(sp_ascii_hex, legacy_hex);
        assert_eq!(sp_env, build_v4_envelope_bytes(&sample, "req-sp", 12345));

        // 2c. Single-pass envelope + UTF-8 SHA-256 matches two-pass byte-for-byte.
        let (sp_utf8_env, sp_utf8_hex) =
            encode_v4_envelope_and_utf8_sha256(&sample, "req-sp", 12345);
        assert_eq!(sp_utf8_hex, sorted_json_sha256_hex(&sample));
        assert_eq!(sp_utf8_env, sp_env);
    }

    // 3. Large conditional read negotiates gzip and preserves identical weak ETag for instant 304.
    let large = json!({
        "items": (0..64).map(|i| json!({
            "id": format!("conv_{i}"),
            "title": "数据不出本地，交付逐项可溯源的私有 AI 团队工作台",
            "summary": "Zero-hallucination paper, bilingual PDF, Morph PPTX and motion deliverables"
        })).collect::<Vec<_>>()
    });
    let plain = v4_conditional_read_response(&Method::GET, &HeaderMap::new(), &large, "req-p");
    assert_eq!(plain.status(), StatusCode::OK);
    assert!(plain.headers().get(CONTENT_ENCODING).is_none());
    let etag = plain
        .headers()
        .get(ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let plain_bytes = plain.into_body().collect().await.unwrap().to_bytes();

    let mut gz_headers = HeaderMap::new();
    gz_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate"));
    let gz_resp = v4_conditional_read_response(&Method::GET, &gz_headers, &large, "req-g");
    assert_eq!(gz_resp.status(), StatusCode::OK);
    assert_eq!(gz_resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
    assert_eq!(gz_resp.headers().get(VARY).unwrap(), "Accept-Encoding");
    assert_eq!(gz_resp.headers().get(ETAG).unwrap().to_str().unwrap(), etag);
    let gz_bytes = gz_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        gz_bytes.len() * 3 < plain_bytes.len(),
        "expected >3x gzip ratio"
    );

    let mut decoded = String::new();
    GzDecoder::new(&gz_bytes[..])
        .read_to_string(&mut decoded)
        .unwrap();
    let decoded_json: Value = serde_json::from_str(&decoded).unwrap();
    assert_eq!(decoded_json["data"]["items"].as_array().unwrap().len(), 64);

    // Conditional 304 matches immediately on the same weak ETag
    gz_headers.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
    let not_mod = v4_conditional_read_response(&Method::GET, &gz_headers, &large, "req-304");
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
}

#[test]
fn v4_json_response_defaults_to_no_store_while_conditional_read_keeps_private_no_cache() {
    let mut_resp = v4_json_response(
        &Method::POST,
        StatusCode::CREATED,
        &serde_json::json!({ "token": "secret" }),
        "req-cc",
    );
    assert_eq!(
        mut_resp
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(mut_resp.headers().get(ETAG).is_none());

    let cond_resp = v4_conditional_read_response(
        &Method::GET,
        &HeaderMap::new(),
        &serde_json::json!({ "ok": 1 }),
        "req-cond",
    );
    assert_eq!(
        cond_resp
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-cache")
    );

    let explicit_none = v4_json_response_with_headers(
        &Method::GET,
        StatusCode::OK,
        &serde_json::json!({ "ok": 1 }),
        "req-exp",
        None,
        &[],
    );
    assert!(explicit_none.headers().get(CACHE_CONTROL).is_none());
}

#[test]
fn json_bytes_response_defaults_errors_to_private_no_store_and_sorted_nl_to_no_store() {
    for status in [
        StatusCode::BAD_REQUEST,
        StatusCode::CONFLICT,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        let resp = json_bytes_response(
            &Method::GET,
            status,
            Bytes::from_static(b"{\"ok\":false}\n"),
            None,
            &[],
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store"),
            "status={status}"
        );
    }

    let explicit_extra = json_bytes_response(
        &Method::GET,
        StatusCode::BAD_REQUEST,
        Bytes::from_static(b"{}"),
        None,
        &[(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
    );
    assert_eq!(
        explicit_extra
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let sorted_nl_ok = raw_json_response_sorted_nl(
        &Method::POST,
        StatusCode::OK,
        &serde_json::json!({ "b": 1, "a": 2 }),
    );
    assert_eq!(
        sorted_nl_ok
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let native_err =
        native_error_response(&Method::GET, StatusCode::BAD_REQUEST, "bad", None, "req-1");
    assert_eq!(
        native_err
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );

    let storage_err = native_storage_error_response(
        &Method::GET,
        &RouteStorageError::new("database_unavailable", "busy", true, Some(500), None),
        "op",
        "req-2",
    );
    assert_eq!(
        storage_err
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );

    let ok_none = v4_json_response_with_headers(
        &Method::GET,
        StatusCode::OK,
        &serde_json::json!({ "ok": 1 }),
        "req-ok-none",
        None,
        &[],
    );
    assert!(ok_none.headers().get(CACHE_CONTROL).is_none());
}

#[test]
fn redirect_see_other_sets_headers_and_rejects_crlf_without_panicking() {
    let ok = redirect_see_other(&Method::GET, "req-redir", "/settings?ok=1");
    assert_eq!(ok.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        ok.headers()
            .get(http::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/settings?ok=1")
    );
    assert_eq!(
        ok.headers()
            .get(http::header::REFERRER_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        ok.headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let bad = redirect_see_other(&Method::GET, "req-redir-bad", "/bad\r\nX-Injected: 1");
    assert_eq!(bad.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn parse_upstream_json_lossy_handles_empty_valid_and_malformed_payloads() {
    assert_eq!(parse_upstream_json_lossy(b"", "test"), Value::Null);
    assert_eq!(parse_upstream_json_lossy(b"  \n\t ", "test"), Value::Null);
    assert_eq!(
        parse_upstream_json_lossy(br#"{"ok":true,"code":0}"#, "test"),
        serde_json::json!({"ok": true, "code": 0})
    );
    assert_eq!(
        parse_upstream_json_lossy(b"<html>502 Bad Gateway</html>", "test"),
        Value::Null
    );
}

#[test]
fn suggested_redirect_uri_ignores_spoofed_origin_and_external_forwarded_host() {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::HOST,
        HeaderValue::from_static("127.0.0.1:15000"),
    );
    headers.insert(
        http::header::ORIGIN,
        HeaderValue::from_static("https://evil.attacker.test"),
    );
    headers.insert(
        http::header::HeaderName::from_static("x-forwarded-host"),
        HeaderValue::from_static("spoofed.attacker.test"),
    );
    assert_eq!(
        suggested_redirect_uri_for(&headers, "/oauth/cb"),
        "http://127.0.0.1:15000/oauth/cb"
    );

    // Without Host, external X-Forwarded-Host is still rejected.
    let mut only_xfh = HeaderMap::new();
    only_xfh.insert(
        http::header::HeaderName::from_static("x-forwarded-host"),
        HeaderValue::from_static("spoofed.attacker.test"),
    );
    assert_eq!(
        suggested_redirect_uri_for(&only_xfh, "/oauth/cb"),
        "http://localhost:15000/oauth/cb"
    );
}

#[tokio::test]
async fn native_storage_error_response_keeps_internal_message_server_side() {
    use http_body_util::BodyExt as _;

    for (code, expected_status) in [
        ("database_unavailable", StatusCode::SERVICE_UNAVAILABLE),
        ("internal_storage_panic", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let err = RouteStorageError::new(
            code,
            "SQLITE_CORRUPT: /var/lib/tofu/secret_internal_path.db page 42",
            true,
            Some(500),
            None,
        );
        let resp = native_storage_error_response(&Method::GET, &err, "op", "req-redact");
        assert_eq!(resp.status(), expected_status);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("secret_internal_path.db"),
            "raw internal storage error leaked on wire: {text}"
        );
    }
}
