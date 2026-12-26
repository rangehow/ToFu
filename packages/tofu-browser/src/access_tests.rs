use super::*;

#[test]
fn access_policy_enforces_read_denial_precedence_subdomain_and_ip_boundaries() {
    let (doc, cnt) = mutate_replace_read_denials(
        &json!({}),
        "41",
        &[
            "WWW.Denied.Test.".into(),
            "denied.test".into(),
            "127.0.0.1:8080".into(),
            "[::1]:8443".into(),
            "".into(),
        ],
    );
    assert_eq!(cnt, 3);
    let pol = extract_access_policy(&doc, "41");
    assert!(!is_read_allowed_against(&pol, "https://denied.test/"));
    assert!(!is_read_allowed_against(&pol, "https://www.denied.test/p"));
    assert!(!is_read_allowed_against(&pol, "https://a.b.denied.test/x"));
    assert!(!is_read_allowed_against(
        &pol,
        "http://127.0.0.1:9000/admin"
    ));
    assert!(!is_read_allowed_against(&pol, "http://[::1]/local"));
    assert!(!is_read_allowed_against(&pol, ""));
    // Suffix lookalikes and sibling domains must NOT be denied.
    assert!(is_read_allowed_against(&pol, "https://notdenied.test/x"));
    assert!(is_read_allowed_against(
        &pol,
        "https://denied.test.evil.test/x"
    ));
    assert!(is_read_allowed_against(&pol, "https://allowed.test/x"));

    // Grant write on exact host; subdomains do NOT inherit write grants.
    let (doc2, host) =
        mutate_grant_write(&doc, "41", "https://a.test/p", "dev-1", "p1", "41", 100.0).unwrap();
    assert_eq!(host, "a.test");
    let pol2 = extract_access_policy(&doc2, "41");
    assert!(has_write_grant_against(
        &pol2,
        "https://a.test/q",
        "dev-1",
        "p1"
    ));
    assert!(!has_write_grant_against(
        &pol2,
        "https://sub.a.test/q",
        "dev-1",
        "p1"
    ));
    assert!(!has_write_grant_against(
        &pol2,
        "https://a.test/q",
        "dev-2",
        "p1"
    ));
    assert!(!has_write_grant_against(
        &pol2,
        "https://a.test/q",
        "dev-1",
        "p2"
    ));

    // Read denial ALWAYS overrides an existing write grant on the same or child host.
    let (doc_denied_write, _) = mutate_replace_read_denials(&doc2, "41", &["a.test".into()]);
    let pol_denied_write = extract_access_policy(&doc_denied_write, "41");
    assert!(!has_write_grant_against(
        &pol_denied_write,
        "https://a.test/q",
        "dev-1",
        "p1"
    ));

    // Grant touch updates last_used_at only for matching grant; revoke supports scoped & wildcard removal.
    let (doc3, _) = mutate_grant_write(&doc2, "41", "a.test", "dev-2", "p2", "41", 110.0).unwrap();
    let doc4 = mutate_touch_write_grant(&doc3, "41", "a.test", "dev-1", "p1", 250.0);
    let grants = extract_access_policy(&doc4, "41")["write_grants"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(grants.len(), 2);
    assert_eq!(
        grants.iter().find(|g| g["client_id"] == "dev-1").unwrap()["last_used_at"],
        250.0
    );
    assert_eq!(
        grants.iter().find(|g| g["client_id"] == "dev-2").unwrap()["last_used_at"],
        110.0
    );

    let (doc5, _) = mutate_revoke_write(&doc4, "41", "a.test", "dev-1", "p1");
    let pol5 = extract_access_policy(&doc5, "41");
    assert!(!has_write_grant_against(&pol5, "a.test", "dev-1", "p1"));
    assert!(has_write_grant_against(&pol5, "a.test", "dev-2", "p2"));

    let (doc6, _) = mutate_revoke_write(&doc5, "41", "a.test", "", "");
    assert!(extract_access_policy(&doc6, "41")["write_grants"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn write_grant_mutations_validate_fields_and_replace_supports_client_id_alias() {
    let bad_dom = mutate_grant_write(&json!({}), "41", "   ", "dev-1", "p1", "", 1.0).unwrap_err();
    assert_eq!(bad_dom.error_type, "BadRequest");
    assert_eq!(bad_dom.field(), Some("domain"));

    let bad_cid = mutate_grant_write(&json!({}), "41", "a.test", "", "p1", "", 1.0).unwrap_err();
    assert_eq!(bad_cid.error_type, "BadRequest");
    assert_eq!(bad_cid.field(), Some("client_id"));

    let (replaced, count) = mutate_replace_write_grants(
        &json!({}),
        "41",
        &json!([{"domain": "WWW.App.Test", "clientId": "dev-9", "profile": "Work"}]),
        "admin-1",
        500.0,
    )
    .unwrap();
    assert_eq!(count, 1);
    let pol = extract_access_policy(&replaced, "41");
    assert_eq!(pol["write_grants"][0]["domain"], "app.test");
    assert_eq!(pol["write_grants"][0]["client_id"], "dev-9");
    assert_eq!(pol["write_grants"][0]["granted_by"], "admin-1");
    assert_eq!(pol["write_grants"][0]["granted_at"], 500.0);

    for invalid in [
        json!("not-array"),
        json!(["not-obj"]),
        json!([{"domain": "a.test"}]),
    ] {
        let err = mutate_replace_write_grants(&json!({}), "41", &invalid, "", 1.0).unwrap_err();
        assert_eq!(err.error_type, "BadRequest");
        assert_eq!(err.field(), Some("write_grants"));
    }
}

#[test]
fn devtools_classification_precheck_site_scope_and_param_redaction() {
    assert!(BROWSER_DOMAIN_WRITE_TOOLS.windows(2).all(|w| w[0] < w[1]));
    assert!(DEVTOOLS_READ_OR_LIFECYCLE_ACTIONS
        .windows(2)
        .all(|w| w[0] < w[1]));

    assert!(!browser_tool_requires_write("browser_devtools", None));
    assert!(!browser_tool_requires_write(
        "browser_devtools",
        Some(&json!({"action": "console_read"}))
    ));
    assert!(browser_tool_requires_write(
        "browser_devtools",
        Some(&json!({"action": "evaluate"}))
    ));
    assert!(browser_tool_requires_write("browser_click", None));
    for write_tool in [
        "browser_batch",
        "browser_check",
        "browser_drag",
        "browser_eval",
        "browser_fill",
        "browser_scroll",
        "browser_select_option",
        "browser_upload",
    ] {
        assert!(
            browser_tool_requires_write(write_tool, None),
            "expected {write_tool} to require a browser write grant"
        );
    }
    assert!(!browser_tool_requires_write("browser_read_page", None));

    assert_eq!(
        plan_tool_access_precheck("browser_list_tabs", None, "41", "c1", "41").unwrap()["action"],
        "skip"
    );
    let wrong_owner =
        plan_tool_access_precheck("browser_click", None, "41", "c1", "99").unwrap_err();
    assert_eq!(wrong_owner.error_type, "BrowserAccessDenied");
    assert_eq!(
        wrong_owner.message,
        "Browser client is not connected for this user"
    );

    let no_owner =
        plan_tool_access_precheck("browser_read_page", None, "0", "c1", "0").unwrap_err();
    assert_eq!(no_owner.error_type, "BrowserAccessDenied");
    assert_eq!(
        no_owner.message,
        "Browser tool requires an authenticated owner"
    );

    let disconnected_write =
        plan_tool_access_precheck("browser_click", None, "41", "", "").unwrap_err();
    assert_eq!(
        disconnected_write.error_type,
        "BrowserWriteAuthorizationRequired"
    );
    assert_eq!(disconnected_write.domain(), Some("unknown-domain"));

    assert_eq!(
        plan_tool_access_precheck("browser_read_page", None, "41", "", "").unwrap()["action"],
        "skip"
    );

    let chk = plan_tool_access_precheck(
        "browser_devtools",
        Some(&json!({"action": "evaluate", "sourceUrl": "https://a.test/app.js"})),
        "41",
        "c1",
        "41",
    )
    .unwrap();
    assert_eq!(chk["requires_write"], true);
    assert_eq!(chk["source_url"], "https://a.test/app.js");
    assert_eq!(
        devtools_source_url(
            "browser_devtools",
            Some(&json!({"source_url": "chrome-extension://abc/bg.js"}))
        ),
        None
    );

    assert_eq!(
        browser_tool_domain_direct(
            "browser_get_cookies",
            Some(&json!({"domain": "WWW.Docs.Test"}))
        )
        .as_deref(),
        Some("docs.test")
    );
    assert_eq!(
        browser_tool_domain_from_tabs(
            &json!([
                {"id": 1, "active": true, "url": "https://active.test/a"},
                {"id": 2, "active": false, "url": "https://explicit.test/b"}
            ]),
            Some(&json!(2))
        ),
        "explicit.test"
    );

    let domains = vec!["example.test".to_owned()];
    assert_eq!(
        check_site_scope("https://sub.example.test/x", &domains, "ex", "", false).unwrap(),
        ()
    );
    let login_redirect = check_site_scope(
        "https://sso.other.test/auth",
        &domains,
        "ex",
        "https://example.test/login",
        true,
    )
    .unwrap_err();
    assert_eq!(login_redirect.error_type, "AdapterExecutionError");
    assert_eq!(login_redirect.code(), Some("login_required"));
    assert_eq!(login_redirect.retryable(), Some(true));

    let outside = check_site_scope(
        "https://evil.test/",
        &domains,
        "ex",
        "https://example.test/login",
        false,
    )
    .unwrap_err();
    assert_eq!(outside.error_type, "AdapterExecutionError");
    assert_eq!(outside.code(), Some("access_denied"));
    assert_eq!(outside.retryable(), Some(false));

    let summary = summarize_parameters(Some(&json!({
        "api_password": "s3cr3t",
        "cookieHeader": "sid=1",
        "long_label": "a".repeat(200),
        "items": [1, 2, 3],
        "nested": {"a": 1, "b": 2},
        "opaque": {"__nonjson__": "<bytes>"},
        "tab_id": 7,
    })));
    assert_eq!(summary["api_password"], "[redacted]");
    assert_eq!(summary["cookieHeader"], "[redacted]");
    assert_eq!(summary["long_label"].as_str().unwrap().chars().count(), 161);
    assert!(summary["long_label"].as_str().unwrap().ends_with('…'));
    assert_eq!(summary["items"], "[3 items]");
    assert_eq!(summary["nested"], "{2 fields}");
    assert_eq!(summary["opaque"], "<bytes>");
    assert_eq!(summary["tab_id"], 7);
}

#[test]
fn extract_access_policy_filters_non_finite_timestamps_to_zero() {
    let policy = extract_access_policy(
        &json!({
            "users": {
                "7": {
                    "write_grants": [{
                        "domain": "example.test",
                        "client_id": "dev-1",
                        "profile": "default",
                        "granted_at": "NaN",
                        "last_used_at": "inf"
                    }]
                }
            }
        }),
        "7",
    );
    let grant = &policy["write_grants"][0];
    assert_eq!(grant["granted_at"], json!(0.0));
    assert_eq!(grant["last_used_at"], json!(0.0));
}
