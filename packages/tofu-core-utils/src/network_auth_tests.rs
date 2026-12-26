use super::*;

fn sample_principal_map() -> Map<String, Value> {
    json!({
        "account_user_id": "acct-42",
        "key_id": "key-7",
        "name": "primary-key",
        "owner_user_id": 7,
        "rate_limit_rpm": 120,
        "rate_limit_tpd": 500000,
        "scopes": ["chat:write", "chat:read"],
        "tenant_id": "tenant-a",
        "via_open_mode": false,
    })
    .as_object()
    .unwrap()
    .clone()
}

#[test]
fn loopback_peer_and_hmac_peer_claim_signing_and_tamper_refusal() {
    assert!(is_loopback_peer(&json!("127.0.0.1")));
    assert!(is_loopback_peer(&json!("127.255.0.1")));
    assert!(is_loopback_peer(&json!("::1")));
    assert!(is_loopback_peer(&json!("::ffff:127.0.0.1")));
    assert!(!is_loopback_peer(&json!("::ffff:1.1.1.1")));
    assert!(!is_loopback_peer(&json!("::ffff:10.0.0.1")));
    assert!(is_loopback_peer(&json!("127.0.0.1%lo0")));
    assert!(is_loopback_peer(&json!("<local>")));
    assert!(is_loopback_peer(&json!(["127.0.0.1", 8080])));
    assert!(!is_loopback_peer(&json!("192.168.1.1")));
    assert!(!is_loopback_peer(&json!("10.0.0.1")));
    assert!(!is_loopback_peer(&json!("")));
    assert!(!is_loopback_peer(&json!("not-an-ip")));

    let secret = "test-proxy-hmac-secret";
    let ts = 1_700_000_000_i64;
    let proof = sign_peer(secret, "203.0.113.5", ts);
    assert_eq!(proof.len(), 64);
    assert_eq!(hmac_sign_hex(secret, &format!("203.0.113.5|{ts}")), proof);

    // Valid within skew window
    assert_eq!(
        claimed_peer(
            &[" 203.0.113.5 ".into()],
            &[ts.to_string()],
            std::slice::from_ref(&proof),
            secret,
            ts as f64 + 30.0,
        ),
        Some("203.0.113.5".to_owned())
    );

    // Tampered proof, wrong secret, exceeded skew, duplicate header, non-int ts all refused
    let mut tampered = proof.clone();
    let replacement = if tampered.starts_with('a') { 'b' } else { 'a' };
    tampered.replace_range(0..1, &replacement.to_string());
    assert_eq!(
        claimed_peer(
            &["203.0.113.5".into()],
            &[ts.to_string()],
            &[tampered],
            secret,
            ts as f64
        ),
        None
    );
    assert_eq!(
        claimed_peer(
            &["203.0.113.5".into()],
            &[ts.to_string()],
            std::slice::from_ref(&proof),
            "wrong-secret",
            ts as f64
        ),
        None
    );
    assert_eq!(
        claimed_peer(
            &["203.0.113.5".into()],
            &[ts.to_string()],
            std::slice::from_ref(&proof),
            secret,
            ts as f64 + 61.0
        ),
        None
    );
    assert_eq!(
        claimed_peer(
            &["203.0.113.5".into(), "198.51.100.1".into()],
            &[ts.to_string()],
            std::slice::from_ref(&proof),
            secret,
            ts as f64,
        ),
        None
    );
    assert_eq!(
        claimed_peer(
            &["203.0.113.5".into()],
            &["12.34".into()],
            &[proof],
            secret,
            ts as f64
        ),
        None
    );
}

#[test]
fn principal_claim_roundtrip_and_strict_validation_errors() {
    let secret = "principal-secret";
    let allowed = vec!["chat:read".to_owned(), "chat:write".to_owned()];
    let ts = 1_700_000_100_i64;
    let now = ts as f64 + 5.0;

    // Absent headers -> Ok(None)
    assert_eq!(
        verify_principal_claim(&[], &[], &[], secret, now, &allowed).unwrap(),
        None
    );

    // Canonical encode sorts scopes and round-trips through verify_principal_claim
    let payload = sample_principal_map();
    let encoded = encode_principal(&payload);
    let sig = sign_principal(secret, &encoded, ts);
    let verified = verify_principal_claim(
        std::slice::from_ref(&encoded),
        &[ts.to_string()],
        std::slice::from_ref(&sig),
        secret,
        now,
        &allowed,
    )
    .unwrap()
    .expect("valid principal should verify");
    assert_eq!(verified["owner_user_id"], 7);
    assert_eq!(verified["scopes"], json!(["chat:read", "chat:write"]));

    // Missing secret
    let err = verify_principal_claim(
        std::slice::from_ref(&encoded),
        &[ts.to_string()],
        std::slice::from_ref(&sig),
        "",
        now,
        &allowed,
    )
    .unwrap_err();
    assert_eq!(err.error_type, "ValueError");
    assert!(err.message.contains("proxy secret is not configured"));

    // Duplicate headers
    let err = verify_principal_claim(
        &[encoded.clone(), encoded.clone()],
        &[ts.to_string()],
        std::slice::from_ref(&sig),
        secret,
        now,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("duplicate principal claim header"));

    // Incomplete headers
    let err = verify_principal_claim(
        std::slice::from_ref(&encoded),
        &[],
        std::slice::from_ref(&sig),
        secret,
        now,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("incomplete principal claim headers"));

    // Non-integer ts
    let err = verify_principal_claim(
        std::slice::from_ref(&encoded),
        &["abc".into()],
        std::slice::from_ref(&sig),
        secret,
        now,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("not an integer"));

    // Malformed hex proof
    let err = verify_principal_claim(
        std::slice::from_ref(&encoded),
        &[ts.to_string()],
        &["not-hex".into()],
        secret,
        now,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("proof is malformed"));

    // Signature mismatch
    let err = verify_principal_claim(
        std::slice::from_ref(&encoded),
        &[ts.to_string()],
        &["0".repeat(64)],
        secret,
        now,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("signature mismatch"));

    // Skew window expired
    let err = verify_principal_claim(
        std::slice::from_ref(&encoded),
        &[ts.to_string()],
        std::slice::from_ref(&sig),
        secret,
        ts as f64 + 120.0,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("skew window"));

    // Non-canonical base64url (trailing bits modified) / malformed JSON / schema violations
    let sign_raw = |raw_bytes: &[u8]| -> (String, String) {
        let enc = URL_SAFE_NO_PAD.encode(raw_bytes);
        let s = sign_principal(secret, &enc, ts);
        (enc, s)
    };

    let (bad_json_enc, bad_json_sig) = sign_raw(b"{not-json");
    let err = verify_principal_claim(
        &[bad_json_enc],
        &[ts.to_string()],
        &[bad_json_sig],
        secret,
        now,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("invalid principal JSON payload"));

    // Extra / missing fields
    let (bad_schema_enc, bad_schema_sig) = sign_raw(br#"{"key_id":"k"}"#);
    let err = verify_principal_claim(
        &[bad_schema_enc],
        &[ts.to_string()],
        &[bad_schema_sig],
        secret,
        now,
        &allowed,
    )
    .unwrap_err();
    assert!(err.message.contains("do not match schema"));

    // Non-positive owner_user_id
    let mut bad_owner = sample_principal_map();
    bad_owner.insert("owner_user_id".into(), json!(0));
    let (enc, s) = sign_raw(serde_json::to_string(&bad_owner).unwrap().as_bytes());
    let err =
        verify_principal_claim(&[enc], &[ts.to_string()], &[s], secret, now, &allowed).unwrap_err();
    assert!(err.message.contains("owner_user_id"));

    // Negative rate limit
    let mut bad_rpm = sample_principal_map();
    bad_rpm.insert("rate_limit_rpm".into(), json!(-1));
    let (enc, s) = sign_raw(serde_json::to_string(&bad_rpm).unwrap().as_bytes());
    let err =
        verify_principal_claim(&[enc], &[ts.to_string()], &[s], secret, now, &allowed).unwrap_err();
    assert!(err.message.contains("rate_limit_rpm"));

    // Unknown or untrimmed scope
    let mut bad_scope = sample_principal_map();
    bad_scope.insert("scopes".into(), json!(["admin:all"]));
    let (enc, s) = sign_raw(serde_json::to_string(&bad_scope).unwrap().as_bytes());
    let err =
        verify_principal_claim(&[enc], &[ts.to_string()], &[s], secret, now, &allowed).unwrap_err();
    assert!(err.message.contains("scope is invalid or unknown"));
}

#[test]
fn private_host_normalization_and_store_sanitization() {
    assert_eq!(
        normalize_private_host(&json!("https://user:pass@Internal.Corp.LOCAL:8443/path")).unwrap(),
        "internal.corp.local"
    );
    assert_eq!(
        normalize_private_host(&json!("LOCALHOST.")).unwrap(),
        "localhost"
    );
    assert_eq!(
        normalize_private_host(&json!("api.svc.local:9000/v1")).unwrap(),
        "api.svc.local"
    );

    // Rejects empty, bare IPv4, bare IPv6, and unqualified single-label hosts
    let err = normalize_private_host(&json!("   ")).unwrap_err();
    assert!(err.message.contains("host is required"));
    let err = normalize_private_host(&json!("10.0.0.5")).unwrap_err();
    assert!(err.message.contains("bare IP addresses are not accepted"));
    let err = normalize_private_host(&json!("[::1]:8080")).unwrap_err();
    assert!(err.message.contains("bare IP addresses are not accepted"));
    let err = normalize_private_host(&json!("intranet")).unwrap_err();
    assert!(err.message.contains("not a qualified hostname"));

    let sanitized = sanitize_private_hosts_store(&json!({
        "hosts": [
            {"host": "https://DB.Internal.Local:5432/", "label": "Primary DB", "enabled": true, "updated_at": 100.0},
            {"host": "192.168.1.5", "label": "invalid ip"},
            {"host": "intranet", "label": "unqualified"},
            {"host": "api.internal.local", "enabled": false},
            "not-an-object",
        ]
    }));
    assert_eq!(sanitized.len(), 2);
    assert_eq!(sanitized[0]["host"], "db.internal.local");
    assert_eq!(sanitized[0]["label"], "Primary DB");
    assert_eq!(sanitized[0]["enabled"], true);
    assert_eq!(sanitized[0]["updated_at"], 100.0);
    assert_eq!(sanitized[1]["host"], "api.internal.local");
    assert_eq!(sanitized[1]["label"], "api.internal.local");
    assert_eq!(sanitized[1]["enabled"], false);
}

#[test]
fn auth_source_cookies_validation_and_redaction() {
    assert_eq!(
        normalize_domain(&json!("https://WWW.Example.COM:443/login")),
        "example.com"
    );
    assert!(host_matches_domain("api.example.com", "example.com"));
    assert!(host_matches_domain("example.com", "example.com"));
    assert!(!host_matches_domain("evil-example.com", "example.com"));

    let from_fields = cookies_from_fields(
        &json!({
            "sid": "abc123",
            "csrf": {"value": "tok-9", "domain": ".sub.example.com", "path": "/api", "secure": true},
            "empty": "   ",
        }),
        "www.example.com",
    );
    assert_eq!(from_fields.len(), 2);
    assert_eq!(from_fields[0]["domain"], "example.com");
    assert_eq!(from_fields[1]["path"], "/api");
    assert_eq!(from_fields[1]["secure"], true);

    let parsed = parse_cookie_header("Cookie: a=1; b=2=3; malformed; =noname", "www.Example.com");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0]["name"], "a");
    assert_eq!(parsed[1]["name"], "b");
    assert_eq!(parsed[1]["value"], "2=3");

    let storage_cookies = cookies_from_storage_state(
        &json!({
            "cookies": [
                {"name": "ok1", "value": "v1", "domain": ".example.com"},
                {"name": "ok2", "value": "v2", "domain": "sub.example.com"},
                {"name": "foreign", "value": "v3", "domain": "other.org"},
                {"name": "", "value": "v4", "domain": "example.com"},
            ]
        }),
        Some("example.com"),
    );
    assert_eq!(storage_cookies.len(), 2);

    let fields = json!([
        {"name": "ok1", "importance": "required"},
        {"name": "missing_req", "importance": "required"},
        {"name": "opt_field", "importance": "optional"},
    ]);
    assert_eq!(
        missing_required_fields(&Value::Array(storage_cookies), &fields),
        vec!["missing_req".to_owned()]
    );

    let validated = validate_auth_source_fields(Some("cookies_replay"), Some(&fields))
        .unwrap()
        .unwrap();
    assert_eq!(validated.len(), 3);
    let err = validate_auth_source_fields(Some("unknown_strat"), None).unwrap_err();
    assert!(err.message.contains("access_strategy"));
    let err = validate_auth_source_fields(
        None,
        Some(&json!([{"name": "dup", "importance": "required"}, {"name": "dup", "importance": "optional"}])),
    )
    .unwrap_err();
    assert!(err.message.contains("duplicate cookie field"));
    let err =
        validate_auth_source_fields(None, Some(&json!([{"name": "x", "importance": "bogus"}])))
            .unwrap_err();
    assert!(err.message.contains("importance must be one of"));

    let row = json!({
        "domain": "example.com",
        "cookies": [{"name": "sid", "value": "secret-cookie"}],
        "proxy": "http://user:pw@proxy.corp.local:8080",
    })
    .as_object()
    .unwrap()
    .clone();
    let spec = json!({
        "aliases": ["ex.com"],
        "access_strategy": "cookies_replay",
        "login_url": "https://example.com/login",
        "fields": [{"name": "sid", "importance": "required"}],
        "risk_note_key": "risk.auth",
    })
    .as_object()
    .unwrap()
    .clone();
    let redacted = redact_auth_source_row(&row, &spec);
    assert!(!redacted.contains_key("cookies"));
    assert!(!redacted.contains_key("proxy"));
    assert_eq!(redacted["cookie_count"], 1);
    assert_eq!(redacted["has_cookies"], true);
    assert_eq!(redacted["has_proxy"], true);
    assert_eq!(redacted["proxy_hint"], "proxy.corp.local");
    assert_eq!(redacted["access_strategy"], "cookies_replay");
    assert_eq!(redacted["login_url"], "https://example.com/login");

    let enriched = with_spec_auth_source_row(&row, &spec);
    assert_eq!(enriched["aliases"], json!(["ex.com"]));
    assert_eq!(enriched["access_strategy"], "cookies_replay");
    assert_eq!(enriched["risk_note_key"], "risk.auth");
}

#[test]
fn netpath_failover_hysteresis_persistence_and_summary() {
    assert_eq!(netpath_bounded_probe_interval(&json!(5.0), 180.0), 30.0);
    assert_eq!(
        netpath_bounded_probe_interval(&json!(999999.0), 180.0),
        6.0 * 3600.0
    );
    assert_eq!(netpath_bounded_probe_interval(&json!("bad"), 180.0), 180.0);
    assert!(netpath_is_ip_literal("127.0.0.1"));
    assert!(netpath_is_ip_literal("::1"));
    assert!(!netpath_is_ip_literal("api.example.com"));
    assert!(netpath_is_exempt_host("localhost"));
    assert!(netpath_is_exempt_host("LOCALHOST.LOCALDOMAIN"));
    assert!(netpath_is_exempt_host("127.0.0.1"));
    assert!(!netpath_is_exempt_host("api.openai.com"));

    // Start with fresh host state; direct gets 2 fast samples -> decision = direct
    let mut state = json!({
        "host": "api.example.com",
        "decision": null,
        "effective": "direct",
        "paths": {
            "direct": {"ewma_ms": null, "samples": 0, "fails": 0, "probe_failures": 0, "next_probe": 0.0},
            "proxy": {"ewma_ms": null, "samples": 0, "fails": 0, "probe_failures": 0, "next_probe": 0.0},
        }
    });
    let r1 = netpath_record_outcome(
        &state,
        true,
        Some(200.0),
        Some("direct"),
        None,
        true,
        1000.0,
        180.0,
        3600.0,
    );
    state = r1["state"].clone();
    assert_eq!(state["decision"], "direct");
    assert_eq!(r1["transition"][0], "default");
    assert_eq!(r1["transition"][1], "direct");

    // Proxy slightly faster (180ms vs 200ms) -> within 0.75 hysteresis margin, stays direct
    let r2 = netpath_record_outcome(
        &state,
        true,
        Some(180.0),
        Some("proxy"),
        None,
        true,
        1001.0,
        180.0,
        3600.0,
    );
    state = r2["state"].clone();
    let r3 = netpath_record_outcome(
        &state,
        true,
        Some(180.0),
        Some("proxy"),
        None,
        true,
        1002.0,
        180.0,
        3600.0,
    );
    state = r3["state"].clone();
    assert_eq!(state["decision"], "direct");
    assert!(r3["transition"].is_null());

    // Direct fails twice -> fails over to proxy and wakes prober
    let r4 = netpath_record_outcome(
        &state,
        false,
        None,
        Some("direct"),
        None,
        true,
        1003.0,
        180.0,
        3600.0,
    );
    assert_eq!(r4["wake_prober"], true);
    state = r4["state"].clone();
    let r5 = netpath_record_outcome(
        &state,
        false,
        None,
        Some("direct"),
        None,
        true,
        1004.0,
        180.0,
        3600.0,
    );
    state = r5["state"].clone();
    assert_eq!(state["decision"], "proxy");
    assert_eq!(r5["transition"][0], "direct");
    assert_eq!(r5["transition"][1], "proxy");

    // Probe failure applies exponential backoff on next_probe
    let r6 = netpath_record_outcome(
        &state,
        false,
        None,
        Some("direct"),
        Some(60.0),
        true,
        1100.0,
        180.0,
        3600.0,
    );
    assert_eq!(r6["state"]["paths"]["direct"]["probe_failures"], 1);
    assert_eq!(r6["state"]["paths"]["direct"]["next_probe"], 1160.0);

    // Restored timestamp clamps future values to `now`
    assert_eq!(
        netpath_restored_timestamp(Some(&json!(5000.0)), 1200.0, None),
        1200.0
    );
    assert_eq!(
        netpath_restored_timestamp(Some(&json!(-10.0)), 1200.0, None),
        0.0
    );

    // netpath_load_states validates store version, skips exempt/duplicate/malformed rows
    let loaded = netpath_load_states(
        &json!({
            "version": 2,
            "hosts": [
                {
                    "host": "API.Example.com",
                    "sample_url": "https://api.example.com/health",
                    "decision": "proxy",
                    "paths": {
                        "direct": {"ewma_ms": 210.5, "samples": 4, "fails": 2},
                        "proxy": {"ewma_ms": 88.2, "samples": 3, "fails": 0},
                    }
                },
                {"host": "localhost", "paths": {}},
                {"host": "already.seen", "paths": {}},
                {"host": "corrupt.host", "paths": {"direct": {"ewma_ms": "NaN"}}},
            ]
        }),
        &["already.seen".to_owned()],
        2000.0,
        2,
    );
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0]["host"], "api.example.com");
    assert_eq!(loaded[0]["decision"], "proxy");

    // Version mismatch returns empty
    assert!(netpath_load_states(&json!({"version": 99, "hosts": []}), &[], 2000.0, 2).is_empty());

    let summary = netpath_status_summary(&json!({"api.example.com": loaded[0]}), true);
    assert_eq!(summary["enabled"], true);
    assert_eq!(summary["hosts"]["api.example.com"]["decision"], "proxy");
    assert_eq!(summary["hosts"]["api.example.com"]["direct_ms"], 210.5);
    assert_eq!(summary["hosts"]["api.example.com"]["direct_fails"], 2);
}

#[test]
fn proxy_pool_credentials_bypass_domains_and_route_descriptions() {
    assert!(is_subscription_host("API.ANTHROPIC.COM"));
    assert!(!is_subscription_host("example.com"));

    // Sanitize proxy pool with embedded URL auth, structured creds, IPv6, minted ID collision
    let res = sanitize_proxy_pool(&json!([
        {"url": "http://u1:p%201@proxy.one:8080", "name": "US Proxy", "scope": "global"},
        {"url": "https://[2001:db8::1]:3128", "name": "US Proxy", "username": "u2", "password": "pw2"},
        {"url": "proxy.three:9000", "credential_vault": "proxy_keep_me", "clear_credential": false},
        {"url": "proxy.four:9000", "credential_vault": "proxy_drop_me", "clear_credential": true},
    ]));
    assert_eq!(res["error"], "");
    let entries = res["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0]["id"], "us-proxy");
    assert_eq!(entries[0]["url"], "http://proxy.one:8080");
    assert_eq!(res["creds"]["us-proxy"], "u1:p 1");
    assert_eq!(entries[1]["id"], "us-proxy-2");
    assert_eq!(entries[1]["url"], "https://[2001:db8::1]:3128");
    assert_eq!(res["creds"]["us-proxy-2"], "u2:pw2");
    assert_eq!(entries[2]["credential_vault"], "proxy_keep_me");
    assert!(entries[3].get("credential_vault").is_none());

    // Error cases in sanitize_proxy_pool
    assert!(sanitize_proxy_pool(&json!("not-array"))["error"]
        .as_str()
        .unwrap()
        .contains("must be an array"));
    assert!(
        sanitize_proxy_pool(&json!([{"url": "socks5://1.2.3.4:1080"}]))["error"]
            .as_str()
            .unwrap()
            .contains("http/https only")
    );
    assert!(
        sanitize_proxy_pool(&json!([{"url": "http://p:8080", "password": "only"}]))["error"]
            .as_str()
            .unwrap()
            .contains("username is required")
    );
    assert!(
        sanitize_proxy_pool(&json!([{"url": "http://p:8080", "scope": "invalid"}]))["error"]
            .as_str()
            .unwrap()
            .contains("scope must be one of")
    );
    assert!(sanitize_proxy_pool(&json!([
        {"id": "same", "url": "http://a:80"},
        {"id": "same", "url": "http://b:80"},
    ]))["error"]
        .as_str()
        .unwrap()
        .contains("duplicate id"));

    // Credential injection & scrubbing
    let injected = inject_proxy_credential("http://proxy.one:8080", "usr@a:p/w").unwrap();
    assert_eq!(injected, "http://usr%40a:p%2Fw@proxy.one:8080");
    assert_eq!(
        inject_proxy_credential("http://proxy.one:8080", ":pw"),
        None
    );
    assert_eq!(
        scrub_secret("token=sec123 and tok2", &["sec123".into(), "".into()]),
        "token=*** and tok2"
    );

    // Pool outcome health cooldown & recovery
    let o1 = pool_note_outcome_update(None, false, None, 100.0);
    assert_eq!(o1["marked_unhealthy"], false);
    let o2 = pool_note_outcome_update(Some(&o1["health"]), false, None, 101.0);
    assert_eq!(o2["marked_unhealthy"], true);
    assert_eq!(o2["health"]["cooldown_until"], 161.0);
    let o3 = pool_note_outcome_update(Some(&o2["health"]), true, Some(50.0), 170.0);
    assert_eq!(o3["recovered"], true);
    assert_eq!(o3["health"]["fails"], 0);
    assert_eq!(o3["health"]["ewma_ms"], 50.0);

    // Bypass domains sanitization & matching
    let bp = sanitize_bypass_domains(&json!([
        "*.Corp.Internal",
        ".corp.internal.",
        "https://Exact.Host:8443/x",
        "10.0.0.1",
        "[::1]",
        "",
    ]));
    assert_eq!(bp["error"], "");
    assert_eq!(
        bp["values"],
        json!([".corp.internal", "exact.host", "10.0.0.1", "::1"])
    );
    assert!(host_matches_bypass("svc.corp.internal.", &bp["values"]));
    assert!(host_matches_bypass("corp.internal", &bp["values"]));
    assert!(host_matches_bypass("exact.host", &bp["values"]));
    assert!(!host_matches_bypass("sub.exact.host", &bp["values"]));

    assert!(sanitize_bypass_domains(&json!(["*.10.0.0.1"]))["error"]
        .as_str()
        .unwrap()
        .contains("IP addresses cannot use suffix"));
    assert!(sanitize_bypass_domains(&json!(["bad_label.com"]))["error"]
        .as_str()
        .unwrap()
        .contains("invalid hostname"));

    // describe_proxy_route priority order
    assert_eq!(
        describe_proxy_route(
            "a.com",
            "http://p:80",
            "us",
            false,
            false,
            false,
            false,
            false,
            false,
            false
        ),
        json!({"routeId": "pool:us", "routeMode": "proxy", "decisionReason": "proxy_pool", "poolId": "us"})
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", true, false, false, false, false, false, true)
            ["decisionReason"],
        "local_bypass"
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", false, true, false, false, false, false, true)
            ["decisionReason"],
        "registered_bypass"
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", false, false, true, false, false, false, true)
            ["decisionReason"],
        "configured_bypass"
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", false, false, false, true, false, false, true)
            ["decisionReason"],
        "environment_bypass"
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", false, false, false, false, true, false, true)
            ["decisionReason"],
        "adaptive_direct"
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", false, false, false, false, false, true, true)
            ["decisionReason"],
        "adaptive_or_default_direct"
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", false, false, false, false, false, false, true)
            ["routeMode"],
        "proxy"
    );
    assert_eq!(
        describe_proxy_route("a.com", "", "", false, false, false, false, false, false, false)
            ["decisionReason"],
        "no_proxy_configured"
    );
}

#[test]
fn origin_key_route_ranking_fabric_observations_and_relay_settings() {
    assert_eq!(
        origin_key("wss://API.Example.com/v1"),
        "https://api.example.com:443"
    );
    assert_eq!(
        origin_key("ws://example.com:8080/s"),
        "http://example.com:8080"
    );
    assert_eq!(
        origin_key("https://[2001:db8::1]/x"),
        "https://[2001:db8::1]:443"
    );
    assert_eq!(origin_key("ftp://files.example.com"), "");

    // Preferred route kept when within 1.25x hysteresis of faster route with equal quality
    let routes = json!([
        {"route_id": "r-fast", "priority": 1},
        {"route_id": "r-pref", "priority": 2},
        {"route_id": "r-bad", "priority": 0},
    ]);
    let health = json!({
        "r-fast": {"quality": 2, "ewma_ms": 100.0},
        "r-pref": {"quality": 2, "ewma_ms": 120.0},
        "r-bad": {"quality": 0, "ewma_ms": 50.0},
    });
    let ranked = rank_route_ids(&routes, &health, "r-pref");
    assert_eq!(ranked["preferred"], "r-pref");
    assert_eq!(ranked["ordered"], json!(["r-pref", "r-fast", "r-bad"]));

    // Preferred route dropped when latency exceeds 1.25x hysteresis
    let slow_health = json!({
        "r-fast": {"quality": 2, "ewma_ms": 100.0},
        "r-pref": {"quality": 2, "ewma_ms": 140.0},
        "r-bad": {"quality": 0, "ewma_ms": 50.0},
    });
    let ranked2 = rank_route_ids(&routes, &slow_health, "r-pref");
    assert_eq!(ranked2["preferred"], "r-fast");

    let route_summary = network_routes_status_summary(&json!({
        "routes": {
            "https://api.example.com:443": {
                "direct": {"healthy": true, "ewma_ms": 42.3, "failures": 0},
                "proxy:slow": {"healthy": true, "ewma_ms": 180.0, "failures": 1},
                "proxy:fast": {"healthy": true, "ewma_ms": 90.0, "failures": 0},
            }
        },
        "preferred": {
            "https://api.example.com:443": "proxy:fast",
        }
    }));
    assert_eq!(route_summary["enabled"], true);
    let host_entry = &route_summary["hosts"]["https://api.example.com:443"];
    assert_eq!(host_entry["decision"], "proxy");
    assert_eq!(host_entry["direct_ms"], 42.3);
    assert_eq!(host_entry["proxy_ms"], 90.0);
    assert_eq!(host_entry["direct_fails"], 0);
    assert_eq!(host_entry["proxy_fails"], 0);

    // export_fabric_observations covers all 6 states and deduplicates per origin preferring reachable
    let obs = export_fabric_observations(
        &json!([
            {
                "origin": "https://api.example.com:443",
                "has_success": false,
                "consecutive_failures": 2,
                "last_failure": 1005.0,
            },
            {
                "origin": "https://api.example.com:443",
                "has_success": true,
                "consecutive_failures": 0,
                "circuit_until": 900.0,
                "ewma_ms": 45.67,
                "last_success": 1000.0,
                "samples": 3,
                "request_revision": 2,
            },
            {
                "origin": "https://policy.example.com:443",
                "failure_kind": "policy_blocked",
                "consecutive_failures": 1,
                "last_failure": 1010.0,
            },
            {
                "origin": "https://auth.example.com:443",
                "failure_kind": "proxy_auth",
                "consecutive_failures": 1,
            },
            {
                "origin": "http://degraded.example.com:80",
                "has_success": true,
                "consecutive_failures": 1,
            },
            {
                "origin": "https://down.example.com:443",
                "has_success": false,
                "consecutive_failures": 2,
            },
            {
                "origin": "https://fresh.example.com:443",
                "has_success": false,
                "consecutive_failures": 0,
            },
        ]),
        "node-home",
        60.0,
        1020.0,
        1_700_000_000.0,
    );
    assert_eq!(obs.len(), 6);
    assert_eq!(obs[0]["target"], "https://api.example.com:443");
    assert_eq!(obs[0]["source_node_id"], "node-home");
    assert_eq!(obs[0]["state"], "reachable");
    assert_eq!(obs[0]["evidence_source"], "real_request");
    assert_eq!(obs[0]["latency_ms"], 45.7);
    assert_eq!(obs[1]["state"], "policy_denied");
    assert_eq!(obs[2]["state"], "auth_required");
    assert_eq!(obs[3]["state"], "degraded");
    assert_eq!(obs[3]["protocol"], "http");
    assert_eq!(obs[4]["state"], "unavailable");
    assert_eq!(obs[5]["state"], "unknown");

    // merge_relay_settings applies defaults, file overrides, and env overrides
    let merged = merge_relay_settings(
        &json!({"signup_enabled": true, "signup_welcome_credit_micro": 5000, "billing_enabled": true}),
        Some(false),
        Some(true),
    );
    assert_eq!(merged["signup_enabled"], true);
    assert_eq!(merged["signup_welcome_credit_micro"], 5000);
    assert_eq!(merged["billing_enabled"], false);
    assert_eq!(merged["model_relay_enabled"], true);
}

#[test]
fn sanitize_proxy_pool_enforces_proxy_vault_namespace_and_bypass_accepts_wildcard_prefix() {
    let ok_res = sanitize_proxy_pool(&json!([
        {
            "id": "p-ok",
            "url": "http://127.0.0.1:7890",
            "credential_vault": "proxy_corp_1"
        }
    ]));
    assert_eq!(ok_res["error"], "");
    assert_eq!(
        ok_res["entries"][0]["credential_vault"],
        json!("proxy_corp_1")
    );

    let bad_res = sanitize_proxy_pool(&json!([
        {
            "id": "p-bad",
            "url": "http://127.0.0.1:7891",
            "credential_vault": "openai_live_key"
        }
    ]));
    assert!(
        bad_res["error"]
            .as_str()
            .unwrap()
            .contains("proxy_ namespace"),
        "non-proxy_ vault reference must be rejected: {bad_res}"
    );

    let patterns = json!(["*.internal.corp", ".example.org"]);
    assert!(host_matches_bypass("api.internal.corp", &patterns));
    assert!(host_matches_bypass("deep.api.internal.corp", &patterns));
    assert!(host_matches_bypass("internal.corp", &patterns));
    assert!(!host_matches_bypass("evil-internal.corp", &patterns));
}
