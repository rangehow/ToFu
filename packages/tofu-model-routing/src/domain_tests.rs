use super::*;

fn valid_doc() -> Value {
    json!({
        "contract_version": CONTRACT_VERSION,
        "revision": 1,
        "creators": [
            {"creator_id": "openai", "name": "OpenAI"}
        ],
        "models": [
            {
                "creator_id": "openai",
                "model_id": "gpt-5.4",
                "display_name": "GPT 5.4",
                "capabilities": ["vision", "chat"],
                "context_window": 128_000,
                "quality_rank": 95,
                "release_date": "2026-01-01",
                "official_pricing": {"input": 1.0}
            }
        ],
        "providers": [
            {"provider_id": "openai", "name": "OpenAI", "scope": "public"},
            {"provider_id": "openrouter", "name": "OpenRouter", "scope": "public"},
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oa", "provider_id": "openai", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}},
        ],
        "connections": [
            {
                "connection_id": "c-oa",
                "provider_access_id": "pa-oa",
                "base_url": "https://api.openai.com/v1/",
                "protocol": "openai",
                "enabled": true,
                "extra_headers": {"X-App": "Tofu"}
            },
            {
                "connection_id": "c-or",
                "provider_access_id": "pa-or",
                "base_url": "https://openrouter.ai/api/v1",
                "protocol": "openai",
                "enabled": true,
                "extra_headers": {}
            }
        ],
        "credentials": [
            {
                "credential_id": "k-oa",
                "provider_access_id": "pa-oa",
                "kind": "api_key",
                "secret_reference": "mrs_oa_1",
                "enabled": true,
                "experiment_reserved_for": "stale-field",
                "quota_policy": {},
                "authorization": {
                    "connection_ids": ["c-oa"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-5.4"}]
                }
            }
        ],
        "offerings": [
            {
                "offering_id": "off-oa",
                "provider_access_id": "pa-oa",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
                "inherited_model_fields": ["context_window", "capabilities"],
                "capabilities": ["chat"],
                "context_window": 32_768,
                "enabled": true
            }
        ],
        "deployments": [
            {
                "deployment_id": "dep-oa",
                "offering_id": "off-oa",
                "connection_id": "c-oa",
                "wire_model_id": "gpt-5.4",
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": 1
            }
        ]
    })
}

#[test]
fn parse_native_model_selection_accepts_structured_refs_and_rejects_legacy_and_scope_errors() {
    let model_sel = parse_native_model_selection(&json!({
        "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
        "routing": {"preferred_provider_id": "openai", "required_context": 32000}
    }))
    .unwrap();
    assert_eq!(
        model_sel.model,
        Some(ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-5.4".into(),
        })
    );
    assert_eq!(model_sel.provider_offering, None);
    assert_eq!(model_sel.preferred_provider_id, "openai");

    let off_sel = parse_native_model_selection(&json!({
        "model": {"provider_id": "openrouter", "offering_id": "off-1"},
        "routing": {"preferred_provider_id": "openrouter"}
    }))
    .unwrap();
    assert_eq!(off_sel.model, None);
    assert_eq!(
        off_sel.provider_offering,
        Some(ProviderOfferingRef {
            provider_id: "openrouter".into(),
            offering_id: "off-1".into(),
        })
    );

    // Legacy inline provider block rejected.
    let inline_err = parse_native_model_selection(&json!({
        "provider": {"base_url": "https://x"},
        "model": {"creator_id": "openai", "model_id": "gpt-5.4"}
    }))
    .unwrap_err();
    assert_eq!(inline_err.kind, "legacy_inline_provider_removed");
    assert_eq!(inline_err.field, "provider");

    // Legacy model@provider string rejected.
    let at_err = parse_native_model_selection(&json!({"model": "gpt-5@openai"})).unwrap_err();
    assert_eq!(at_err.kind, "legacy_model_selector_removed");
    assert_eq!(at_err.field, "model");

    // Bare string model rejected.
    let str_err = parse_native_model_selection(&json!({"model": "gpt-5"})).unwrap_err();
    assert_eq!(str_err.kind, "structured_model_ref_required");
    assert_eq!(str_err.field, "model");

    // Mixed or extra keys in model rejected.
    let mix_err = parse_native_model_selection(&json!({
        "model": {"creator_id": "openai", "model_id": "gpt-5", "provider_id": "openai"}
    }))
    .unwrap_err();
    assert_eq!(mix_err.field, "model");
    assert!(mix_err.message.contains("creator_id+model_id"));

    // Unknown routing field rejected.
    let unk_routing = parse_native_model_selection(&json!({
        "model": {"creator_id": "openai", "model_id": "gpt-5"},
        "routing": {"secret_knob": 1}
    }))
    .unwrap_err();
    assert_eq!(unk_routing.field, "routing");
    assert_eq!(unk_routing.message, "unknown routing fields: secret_knob");

    // Provider-scoped offering preferring a different provider -> provider_scope_violation.
    let scope_err = parse_native_model_selection(&json!({
        "model": {"provider_id": "openrouter", "offering_id": "off-1"},
        "routing": {"preferred_provider_id": "openai"}
    }))
    .unwrap_err();
    assert_eq!(scope_err.kind, "provider_scope_violation");
    assert_eq!(scope_err.field, "routing.preferred_provider_id");
}

#[test]
fn normalize_document_canonicalizes_strips_derived_fields_and_refuses_secrets_and_legacy() {
    let defaults = ModelDefaultsTable::default();
    let norm = normalize_document(&valid_doc(), Some(7), &defaults, &[]).unwrap();
    assert_eq!(norm["revision"], 7);
    // Trailing slash stripped from base_url.
    assert_eq!(
        norm["connections"][0]["base_url"],
        "https://api.openai.com/v1"
    );
    // Derived fields stripped from model; legacy experiment_reserved_for stripped from credential.
    assert!(norm["models"][0].get("release_date").is_none());
    assert!(norm["models"][0].get("official_pricing").is_none());
    assert!(norm["credentials"][0]
        .get("experiment_reserved_for")
        .is_none());
    // Inherited fields refreshed from model (capabilities sorted, context_window upgraded to 128000).
    assert_eq!(
        norm["offerings"][0]["capabilities"],
        json!(["chat", "vision"])
    );
    assert_eq!(norm["offerings"][0]["context_window"], 128_000);
    assert_eq!(
        norm["offerings"][0]["inherited_model_fields"],
        json!(["capabilities", "context_window"])
    );

    // Forbidden secret material anywhere in tree is refused.
    let mut with_secret = valid_doc();
    with_secret["credentials"][0]
        .as_object_mut()
        .unwrap()
        .insert("api_key".into(), json!("sk-raw-leak"));
    let sec_err = normalize_document(&with_secret, None, &defaults, &[]).unwrap_err();
    assert_eq!(sec_err.kind, "secret_material_forbidden");
    assert_eq!(sec_err.field, "document.credentials[0].api_key");

    // Forbidden legacy fields anywhere in tree are refused.
    let mut with_legacy = valid_doc();
    with_legacy["models"][0]
        .as_object_mut()
        .unwrap()
        .insert("aliases".into(), json!(["gpt5"]));
    let leg_err = normalize_document(&with_legacy, None, &defaults, &[]).unwrap_err();
    assert_eq!(leg_err.kind, "legacy_model_routing_state_removed");

    // Malformed / userinfo / fragment / non-http(s) connection base_url is rejected.
    for bad_url in [
        "file:///etc/passwd",
        "https://user:pass@api.openai.com/v1",
        "https://api.openai.com/v1#frag",
        "not a url",
    ] {
        let mut bad_doc = valid_doc();
        bad_doc["connections"][0]["base_url"] = json!(bad_url);
        let err = normalize_document(&bad_doc, None, &defaults, &[]).unwrap_err();
        assert_eq!(
            err.field, "connections[0].base_url",
            "bad url accepted: {bad_url}"
        );
    }
    // `local://identity` remains valid for local CLI providers.
    let mut local_doc = valid_doc();
    local_doc["connections"][0]["base_url"] = json!("local://identity");
    assert!(normalize_document(&local_doc, None, &defaults, &[]).is_ok());
    assert_eq!(leg_err.field, "document.models[0].aliases");

    // Unknown top-level field & negative revision refused.
    let mut with_unknown = valid_doc();
    with_unknown
        .as_object_mut()
        .unwrap()
        .insert("rogue_key".into(), json!(true));
    let unk_err = normalize_document(&with_unknown, None, &defaults, &[]).unwrap_err();
    assert_eq!(unk_err.message, "unknown model routing fields: rogue_key");

    let neg_rev = normalize_document(&valid_doc(), Some(-1), &defaults, &[]).unwrap_err();
    assert_eq!(neg_rev.field, "revision");
}

#[test]
fn normalize_document_enforces_scope_secret_ref_adapter_headers_and_offering_bounds() {
    let defaults = ModelDefaultsTable::default();

    // Duplicate ProviderAccess for the same provider refused.
    let mut dup_acc = valid_doc();
    dup_acc["provider_accesses"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "provider_access_id": "pa-oa-dup",
            "provider_id": "openai",
            "enabled": true,
            "quota_policy": {}
        }));
    let err = normalize_document(&dup_acc, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.kind, "duplicate_provider_access");

    // Credential using `oauth_` secret_reference refused.
    let mut bad_ref = valid_doc();
    bad_ref["credentials"][0]["secret_reference"] = json!("oauth_private");
    let err = normalize_document(&bad_ref, None, &defaults, &[]).unwrap_err();
    assert_eq!(
        err.message,
        "Private subscription reference is not a generic route credential"
    );

    // Non-local_identity credential without secret_reference refused.
    let mut missing_ref = valid_doc();
    missing_ref["credentials"][0]["secret_reference"] = json!("");
    let err = normalize_document(&missing_ref, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.field, "credentials[0].secret_reference");

    // Credential crossing provider_access via connection_ids refused.
    let mut cross_conn = valid_doc();
    cross_conn["credentials"][0]["authorization"]["connection_ids"] = json!(["c-or"]);
    let err = normalize_document(&cross_conn, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.kind, "credential_authorization_scope_violation");

    // Desktop adapter connection pointing to non-loopback host refused.
    let mut bad_adapter = valid_doc();
    bad_adapter["connections"][0]["adapter"] = json!({"agent_id": "ag1", "port": 8080});
    let err = normalize_document(&bad_adapter, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.kind, "desktop_adapter_connection_invalid");

    // Valid loopback desktop adapter succeeds.
    let mut ok_adapter = valid_doc();
    ok_adapter["connections"][0]["base_url"] = json!("http://127.0.0.1:8080/v1");
    ok_adapter["connections"][0]["adapter"] = json!({"agent_id": "ag1", "port": 8080});
    let norm_ok = normalize_document(&ok_adapter, None, &defaults, &[]).unwrap();
    assert_eq!(norm_ok["connections"][0]["adapter"]["port"], 8080);

    // Offering claiming capabilities absent from official model refused.
    let mut cap_expand = valid_doc();
    cap_expand["offerings"][0]
        .as_object_mut()
        .unwrap()
        .shift_remove("inherited_model_fields");
    cap_expand["offerings"][0]["capabilities"] = json!(["chat", "video_gen"]);
    let err = normalize_document(&cap_expand, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.kind, "offering_capability_expansion");

    // Offering context_window exceeding official model refused.
    let mut ctx_expand = valid_doc();
    ctx_expand["offerings"][0]
        .as_object_mut()
        .unwrap()
        .shift_remove("inherited_model_fields");
    ctx_expand["offerings"][0]["context_window"] = json!(999_999);
    let err = normalize_document(&ctx_expand, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.kind, "offering_context_expansion");

    // Deployment crossing provider_access between offering and connection refused.
    let mut dep_scope = valid_doc();
    dep_scope["deployments"][0]["connection_id"] = json!("c-or");
    let err = normalize_document(&dep_scope, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.kind, "deployment_scope_violation");

    // Duplicate wire_model_id within same provider_access refused.
    let mut dup_wire = valid_doc();
    dup_wire["deployments"].as_array_mut().unwrap().push(json!({
        "deployment_id": "dep-oa-2",
        "offering_id": "off-oa",
        "connection_id": "c-oa",
        "wire_model_id": "gpt-5.4",
        "identity_confidence": "high",
        "probe_status": "passed",
        "priority": 2
    }));
    let err = normalize_document(&dup_wire, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.kind, "duplicate_wire_model_id");

    // Invalid identity_confidence and probe_status on deployment refused.
    let mut bad_conf = valid_doc();
    bad_conf["deployments"][0]["identity_confidence"] = json!("bogus");
    let err = normalize_document(&bad_conf, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.field, "deployments[0].identity_confidence");

    let mut bad_probe = valid_doc();
    bad_probe["deployments"][0]["probe_status"] = json!("bogus");
    let err = normalize_document(&bad_probe, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.field, "deployments[0].probe_status");

    // Deployment carrying credential header in extra_headers refused.
    let mut dep_cred_hdr = valid_doc();
    dep_cred_hdr["deployments"][0]["extra_headers"] = json!({"X-Client-Token": "leak"});
    let err = normalize_document(&dep_cred_hdr, None, &defaults, &[]).unwrap_err();
    assert_eq!(err.field, "deployments[0].extra_headers");

    // Sole publisher-namespaced model (`openai/gpt-5.4`) is re-keyed to bare `gpt-5.4`.
    let mut namespaced = valid_doc();
    namespaced["models"][0]["model_id"] = json!("openai/gpt-5.4");
    namespaced["models"][0]["display_name"] = json!("openai/gpt-5.4");
    namespaced["credentials"][0]["authorization"]["models"][0]["model_id"] =
        json!("openai/gpt-5.4");
    namespaced["offerings"][0]["model"]["model_id"] = json!("openai/gpt-5.4");
    let rekeyed = normalize_document(&namespaced, None, &defaults, &[]).unwrap();
    assert_eq!(rekeyed["models"][0]["model_id"], "gpt-5.4");
    assert_eq!(rekeyed["models"][0]["display_name"], "gpt-5.4");
    assert_eq!(rekeyed["offerings"][0]["model"]["model_id"], "gpt-5.4");
    assert_eq!(
        rekeyed["credentials"][0]["authorization"]["models"][0]["model_id"],
        "gpt-5.4"
    );
}
