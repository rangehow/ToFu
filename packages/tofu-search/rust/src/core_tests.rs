use super::*;

#[test]
fn dispatch_op_covers_core_contracts_and_aliases() {
    // query-plan & alias `plan`
    let qp = dispatch_op(
        "query-plan",
        &json_lite::parse(r#"{"query":"arxiv:2301.07041","domain":"academic"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(qp.get_str("inferred_category"), Some("academic"));
    assert_eq!(qp.get_array("domain_plans").unwrap().len(), 2);
    let qp_alias = dispatch_op(
        "plan",
        &json_lite::parse(r#"{"query":"site:rust-lang.org cargo"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(qp_alias.get_bool("has_web_operators"), Some(true));

    // quality
    let qual = dispatch_op(
        "quality",
        &json_lite::parse(
            r#"{"action":"classify","query":"rust tokio","result":{"title":"Tokio Rust","snippet":"Async runtime","url":"https://tokio.rs"}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(qual.get_str("status"), Some("lexical_match"));

    // format-results & alias `format`
    let fmt = dispatch_op(
        "format-results",
        &json_lite::parse(
            r#"{"query":"rust tokio","results":[{"title":"Tokio","url":"https://tokio.rs","source":"Bing","snippet":"Async runtime"}]}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(fmt.as_str().unwrap().contains("[1] Tokio"));
    let fmt_alias = dispatch_op(
        "format",
        &json_lite::parse(r#"{"query":"rust","results":[]}"#).unwrap(),
    )
    .unwrap();
    assert!(fmt_alias
        .as_str()
        .unwrap()
        .contains("No search results found"));

    // extract-html & alias `extract`
    let extracted = dispatch_op(
        "extract",
        &json_lite::parse(
            r#"{"action":"extract_readable","html":"<html><head><title>Doc</title></head><body><main><h1>Title</h1><p>Body paragraph with sufficient text.</p></main></body></html>","url":"https://example.com/doc"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(extracted
        .get_str("text")
        .unwrap()
        .contains("Body paragraph with sufficient text."));

    // safety: SSRF private IP blocked, public IP allowed
    let ssrf_priv = dispatch_op(
        "safety",
        &json_lite::parse(r#"{"action":"ip_is_blocked","ip":"169.254.169.254"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(ssrf_priv.as_bool(), Some(true));
    let ssrf_pub = dispatch_op(
        "safety",
        &json_lite::parse(r#"{"action":"ip_is_blocked","ip":"93.184.216.34"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(ssrf_pub.as_bool(), Some(false));

    // authority, lexical, dedup, citations, travel, readers, search-ops, fetch-ops
    let auth = dispatch_op(
        "authority",
        &json_lite::parse(
            r#"{"action":"classify_authority","url":"https://docs.rs/tokio","query":"tokio docs"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(auth.as_str(), Some("query_match"));
    let auth_gov = dispatch_op(
        "authority",
        &json_lite::parse(
            r#"{"action":"classify_authority","url":"https://www.nasa.gov/mission","query":"space"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(auth_gov.as_str(), Some("reference_host"));

    let lex = dispatch_op(
        "lexical",
        &json_lite::parse(r#"{"action":"tokenize","text":"Rust Tokio Async"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(lex.as_array().unwrap().len(), 3);

    let cite = dispatch_op(
        "citations",
        &json_lite::parse(
            r#"{"action":"parse_bibtex","text":"@article{k1, title={Attention}, year={2017}, doi={10.1000/a}}"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cite.as_array().unwrap().len(), 1);
    assert_eq!(
        cite.as_array().unwrap()[0].get_str("title"),
        Some("Attention")
    );

    let travel_res = dispatch_op(
        "travel",
        &json_lite::parse(r#"{"action":"looks_like_flight","query":"北京到上海机票"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(travel_res.as_bool(), Some(true));

    let reader_res = dispatch_op(
        "readers",
        &json_lite::parse(
            r#"{"action":"extract_hn_id","url":"https://news.ycombinator.com/item?id=9911"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(reader_res.as_str(), Some("9911"));

    let sops = dispatch_op(
        "search-ops",
        &json_lite::parse(
            r#"{"action":"extract_arxiv_id_inline","text":"See paper 2401.12345 for proof"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(sops.as_str(), Some("2401.12345"));

    let fops = dispatch_op(
        "fetch-ops",
        &json_lite::parse(r#"{"action":"preflight_url_check","url":"ftp://example.com/file"}"#)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(fops.get_bool("ok"), Some(false));
    assert_eq!(fops.get_str("reason"), Some("bad_scheme"));

    // is_async_op contract
    for async_op in ["search", "fetch", "vertical", "verify"] {
        assert!(is_async_op(async_op), "{async_op} must be async");
    }
    for sync_op in ["query-plan", "quality", "safety", "fetch-ops", "search-ops"] {
        assert!(!is_async_op(sync_op), "{sync_op} must be sync");
    }
}

#[test]
fn dispatch_op_error_matrix_rejects_unknown_ops_and_subactions() {
    let empty = JsonValue::Object(Vec::new());
    assert_eq!(
        dispatch_op("nonexistent-op", &empty).unwrap_err(),
        "unknown operation: nonexistent-op"
    );

    let bad_action = json_lite::parse(r#"{"action":"bogus_action"}"#).unwrap();
    for (op, expected_prefix) in [
        ("query-plan", "unknown query-plan action: bogus_action"),
        ("quality", "unknown quality action: bogus_action"),
        ("fuse-rank", "unknown fuse-rank action: bogus_action"),
        ("extract-html", "unknown extract-html action: bogus_action"),
        ("citations", "unknown citations action: bogus_action"),
        ("safety", "unknown safety action: bogus_action"),
        ("lexical", "unknown lexical action: bogus_action"),
        ("authority", "unknown authority action: bogus_action"),
        ("dedup", "unknown dedup action: bogus_action"),
        ("rerank", "unknown rerank action: bogus_action"),
        ("travel", "unknown travel action: bogus_action"),
        ("readers", "unknown readers action: bogus_action"),
        ("engine-ops", "unknown engine_ops action: bogus_action"),
        ("fetch-ops", "unknown fetch_ops action: bogus_action"),
        ("search-ops", "unknown search_ops action: bogus_action"),
        ("host-search", "unknown host_search action: bogus_action"),
    ] {
        assert_eq!(
            dispatch_op(op, &bad_action).unwrap_err(),
            expected_prefix,
            "op={op}"
        );
    }

    assert_eq!(
        dispatch_op(
            "parse-vertical",
            &json_lite::parse(r#"{"kind":"unknown_v"}"#).unwrap()
        )
        .unwrap_err(),
        "unknown vertical kind: unknown_v"
    );
    assert_eq!(
        dispatch_op(
            "parse-provider",
            &json_lite::parse(r#"{"provider":"unknown_p"}"#).unwrap()
        )
        .unwrap_err(),
        "unknown provider: unknown_p"
    );
}

#[cfg(feature = "http-runtime")]
#[tokio::test]
async fn dispatch_async_op_routes_safety_check_host_safe_async_and_wires_runtime_overrides() {
    let rt = SearchRuntime::new(RuntimeConfig::default()).unwrap();

    let priv_res = dispatch_async_op(
        "safety",
        &json_lite::parse(r#"{"action":"check_host_safe","host":"127.0.0.1"}"#).unwrap(),
        &rt,
    )
    .await
    .unwrap();
    assert_eq!(priv_res.as_bool(), Some(false));

    let meta_res = dispatch_async_op(
        "safety",
        &json_lite::parse(r#"{"action":"check_host_safe","host":"169.254.169.254"}"#).unwrap(),
        &rt,
    )
    .await
    .unwrap();
    assert_eq!(meta_res.as_bool(), Some(false));

    let pub_res = dispatch_async_op(
        "safety",
        &json_lite::parse(r#"{"action":"check_host_safe","host":"8.8.8.8"}"#).unwrap(),
        &rt,
    )
    .await
    .unwrap();
    assert_eq!(pub_res.as_bool(), Some(true));

    let allow_res = dispatch_async_op(
        "safety",
        &json_lite::parse(
            r#"{"action":"check_host_safe","host":"api.internal.corp","allow_private_hosts":["internal.corp"]}"#,
        )
        .unwrap(),
        &rt,
    )
    .await
    .unwrap();
    assert_eq!(allow_res.as_bool(), Some(true));

    let override_payload = json_lite::parse(
        r#"{"endpoints":{"exa_mcp_url":"https://exa.override.test/mcp","openalex_url":"https://openalex.override.test/works"}}"#,
    )
    .unwrap();
    let custom = build_runtime_override(&override_payload)
        .unwrap()
        .expect("endpoints override should build custom SearchRuntime");
    assert_eq!(
        custom.config.endpoints.exa_mcp_url.as_deref(),
        Some("https://exa.override.test/mcp")
    );
    assert_eq!(
        custom.config.endpoints.openalex_url.as_deref(),
        Some("https://openalex.override.test/works")
    );
}
