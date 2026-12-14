use super::*;

#[test]
fn provider_ids_bundle_dedup_sorting_and_status_readiness_matrix() {
    assert_eq!(
        dispatch(
            "desktop_adapter_provider_id",
            &json!({"agent_id": "abcdefgh1234"})
        )
        .unwrap(),
        json!("adapter_abcdefgh")
    );
    let r1 = dispatch(
        "desktop_adapter_stable_resource_id",
        &json!({"kind": "offering", "provider_id": "adapter_abcdefgh", "value": "gpt-5"}),
    )
    .unwrap();
    let r2 = dispatch(
        "desktop_adapter_stable_resource_id",
        &json!({"kind": "offering", "provider_id": "adapter_abcdefgh", "value": "claude"}),
    )
    .unwrap();
    assert_ne!(r1, r2);
    assert!(r1.as_str().unwrap().starts_with("adapter-offering-"));
    assert_eq!(r1.as_str().unwrap().len(), "adapter-offering-".len() + 20);

    // Bundle deduplicates, trims, drops blanks, and sorts model IDs canonically.
    let res = dispatch(
        "desktop_adapter_provider_bundle",
        &json!({
            "agent_id": "agent-99999999",
            "agent_name": "",
            "port": 9001,
            "model_ids": [" gpt-5 ", "", "claude-opus", "gpt-5", "   "],
            "unknown_context_budget": 200000,
        }),
    )
    .unwrap();
    let bundle = res["bundle"].clone();
    assert_eq!(
        bundle["providers"][0]["name"],
        json!("订阅适配器 · agent-99")
    );
    assert_eq!(bundle["offerings"].as_array().unwrap().len(), 2);
    assert_eq!(
        bundle["offerings"][0]["pending_model_id"],
        json!("claude-opus")
    );
    assert_eq!(bundle["offerings"][0]["priority"], json!(0));
    assert_eq!(bundle["offerings"][1]["pending_model_id"], json!("gpt-5"));
    assert_eq!(bundle["offerings"][1]["priority"], json!(1));
    assert_eq!(
        bundle["connections"][0]["base_url"],
        json!("http://127.0.0.1:9001/v1")
    );

    // Full bundle is ready.
    let ready = dispatch(
        "desktop_adapter_provider_status",
        &json!({"agent_id": "agent-99999999", "document": bundle}),
    )
    .unwrap();
    assert_eq!(ready["provider_ready"], json!(true));
    assert_eq!(ready["model_count"], json!(2));

    // Disabling credential marks provider not ready.
    let mut no_cred = bundle.clone();
    no_cred["credentials"][0]["enabled"] = json!(false);
    let status_no_cred = dispatch(
        "desktop_adapter_provider_status",
        &json!({"agent_id": "agent-99999999", "document": no_cred}),
    )
    .unwrap();
    assert_eq!(status_no_cred["provider_ready"], json!(false));

    // Clearing deployments marks provider not ready.
    let mut no_deploy = bundle.clone();
    no_deploy["deployments"] = json!([]);
    let status_no_deploy = dispatch(
        "desktop_adapter_provider_status",
        &json!({"agent_id": "agent-99999999", "document": no_deploy}),
    )
    .unwrap();
    assert_eq!(status_no_deploy["provider_ready"], json!(false));

    // Quota sync diff detects unchanged vs drifted model lists.
    let same = dispatch(
        "desktop_adapter_quota_sync_diff",
        &json!({"agent_id": "agent-99999999", "document": bundle, "models": ["gpt-5", "claude-opus"]}),
    )
    .unwrap();
    assert_eq!(same["should_provision"], json!(false));
    assert_eq!(same["agent_name"], json!("agent-99"));

    let drifted = dispatch(
        "desktop_adapter_quota_sync_diff",
        &json!({"agent_id": "agent-99999999", "document": bundle, "models": ["gpt-5"]}),
    )
    .unwrap();
    assert_eq!(drifted["should_provision"], json!(true));
}

#[test]
fn accounts_models_management_and_oauth_flows_filter_and_validate_errors() {
    // Account provider canonicalization and normalization.
    for (raw, expected) in [
        (json!({"provider": "Anthropic"}), "claude"),
        (json!({"type": "claude-code"}), "claude"),
        (json!({"provider": "OpenAI"}), "codex"),
        (json!({"type": "chatgpt"}), "codex"),
        (json!({"provider": "gemini"}), "gemini"),
        (json!({}), "other"),
    ] {
        assert_eq!(
            dispatch("desktop_adapter_account_provider", &json!({"item": raw})).unwrap(),
            json!(expected)
        );
    }

    let normalized = dispatch(
        "desktop_adapter_normalize_accounts",
        &json!({
            "data": {
                "files": [
                    {"name": " a1 ", "provider": "anthropic", "email": " a@x.com ", "disabled": false, "unavailable": false, "auth_index": 0},
                    {"id": "a2", "type": "codex-cli", "disabled": true, "unavailable": false},
                    {"name": "   ", "provider": "other"},
                    "not-an-object",
                ]
            }
        }),
    )
    .unwrap();
    assert_eq!(normalized.as_array().unwrap().len(), 2);
    assert_eq!(normalized[0]["name"], json!("a1"));
    assert_eq!(normalized[0]["provider"], json!("claude"));
    assert_eq!(normalized[1]["name"], json!("a2"));
    assert_eq!(normalized[1]["provider"], json!("codex"));

    let summary = dispatch(
        "desktop_adapter_status_summary",
        &json!({"accounts": normalized}),
    )
    .unwrap();
    assert_eq!(
        summary["provider_counts"],
        json!({"claude": 1, "codex": 1, "other": 0})
    );
    assert_eq!(summary["has_usable_accounts"], json!(true));

    let del_found = dispatch(
        "desktop_adapter_delete_account_plan",
        &json!({"accounts": normalized, "name": "a1", "auth_index": 0}),
    )
    .unwrap();
    assert_eq!(
        del_found,
        json!({"found": true, "path": "/v0/management/auth-files?name=a1&auth_index=0"})
    );
    let del_miss = dispatch(
        "desktop_adapter_delete_account_plan",
        &json!({"accounts": normalized, "name": "a1", "auth_index": 99}),
    )
    .unwrap();
    assert_eq!(del_miss, json!({"found": false}));

    // Management prepare & parse enforce path prefix, secret presence, and HTTP status codes.
    assert_eq!(
        dispatch(
            "desktop_adapter_management_prepare",
            &json!({"path": "/v1/evil", "policy": {"mgmt_secret": "s"}})
        )
        .unwrap_err()
        .message,
        "adapter management path is not allowed"
    );
    assert_eq!(
        dispatch(
            "desktop_adapter_management_prepare",
            &json!({"path": "/v0/management/status", "policy": {}})
        )
        .unwrap_err()
        .message,
        "subscription adapter is not configured for this agent"
    );
    let prep = dispatch(
        "desktop_adapter_management_prepare",
        &json!({"path": "/v0/management/status", "policy": {"mgmt_secret": "tok", "port": 9999}, "payload": {"a": 1}}),
    )
    .unwrap();
    assert_eq!(prep["port"], json!(9999));
    assert_eq!(prep["headers"]["Authorization"], json!("Bearer tok"));
    assert_eq!(prep["headers"]["Content-Type"], json!("application/json"));
    assert_eq!(
        B64.decode(prep["body_b64"].as_str().unwrap()).unwrap(),
        br#"{"a":1}"#
    );

    assert_eq!(
        dispatch(
            "desktop_adapter_management_parse",
            &json!({"status_code": 204, "body_b64": ""})
        )
        .unwrap(),
        json!({})
    );
    let http_err = dispatch(
        "desktop_adapter_management_parse",
        &json!({"status_code": 502, "body_b64": B64.encode(r#"{"message":"upstream down"}"#)}),
    )
    .expect_err("non-2xx must fail");
    assert_eq!(
        http_err.message,
        "adapter management API answered HTTP 502: upstream down"
    );

    // Model parsing filters truthy IDs and rejects empty lists or non-200 HTTP.
    let models = dispatch(
        "desktop_adapter_parse_models",
        &json!({"status_code": 200, "body_b64": B64.encode(r#"{"data":[{"id":"m1"},{"id":""},{"id":"m2"}]}"#)}),
    )
    .unwrap();
    assert_eq!(models, json!(["m1", "m2"]));
    let empty_models = dispatch(
        "desktop_adapter_parse_models",
        &json!({"status_code": 200, "body_b64": B64.encode(r#"{"data":[]}"#)}),
    )
    .expect_err("empty models must fail");
    assert!(empty_models.message.contains("returned an empty list"));

    // OAuth start/status/callback and policy helpers.
    assert_eq!(
        dispatch(
            "desktop_adapter_oauth_start_path",
            &json!({"provider": "claude"})
        )
        .unwrap(),
        json!("/v0/management/anthropic-auth-url?is_webui=true")
    );
    assert_eq!(
        dispatch(
            "desktop_adapter_oauth_start_path",
            &json!({"provider": "codex"})
        )
        .unwrap(),
        json!("/v0/management/codex-auth-url?is_webui=true")
    );
    assert_eq!(
        dispatch(
            "desktop_adapter_oauth_start_path",
            &json!({"provider": "bad"})
        )
        .unwrap_err()
        .message,
        "unsupported adapter OAuth provider"
    );

    let started = dispatch(
        "desktop_adapter_oauth_start_parse",
        &json!({"provider": "claude", "data": {"status": "ok", "url": "https://auth.example", "state": "s1"}}),
    )
    .unwrap();
    assert_eq!(started["status"], json!("started"));
    assert_eq!(started["state"], json!("s1"));
    assert_eq!(
        dispatch(
            "desktop_adapter_oauth_start_parse",
            &json!({"provider": "claude", "data": {"status": "err", "error": "rate_limited"}})
        )
        .unwrap_err()
        .message,
        "rate_limited"
    );
    assert_eq!(
        dispatch("desktop_adapter_oauth_status_url", &json!({"state": "a b"})).unwrap(),
        json!("/v0/management/get-auth-status?state=a+b")
    );
    assert_eq!(
        dispatch("desktop_adapter_oauth_status_parse", &json!({"data": {}})).unwrap(),
        json!({"status": "wait", "error": ""})
    );
    let cb = dispatch(
        "desktop_adapter_oauth_callback_payload",
        &json!({"provider": "claude", "state": "s1", "code": "c1", "error": ""}),
    )
    .unwrap();
    assert_eq!(
        cb,
        json!({"provider": "anthropic", "state": "s1", "code": "c1"})
    );

    let pub_pol = dispatch(
        "desktop_adapter_policy_public",
        &json!({"policy": {"port": 8317, "api_key": "secret", "desired_version": "1.2", "auto_update": false, "created_at": 10}}),
    )
    .unwrap();
    assert!(pub_pol.get("api_key").is_none());
    assert_eq!(pub_pol["port"], json!(8317));

    let ensure = dispatch(
        "desktop_adapter_ensure_params",
        &json!({"policy": {"api_key": "k", "mgmt_secret": "m"}}),
    )
    .unwrap();
    assert_eq!(ensure["port"], json!(8317));
    assert_eq!(ensure["version"], json!("latest"));
    assert_eq!(ensure["auto_update"], json!(true));
    assert_eq!(
        dispatch(
            "desktop_adapter_is_provider",
            &json!({"provider": {"adapter": {"port": 8317}}})
        )
        .unwrap(),
        json!({"port": 8317})
    );
}
