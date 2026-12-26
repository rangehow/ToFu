use super::tests::{test_fernet_key, MockModelRoutingStore};
use super::*;

#[test]
fn resolve_diverse_review_panel_excludes_legacy_speed_premium_variants_and_prefers_cheaper_equal_peers(
) {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-panel-price-fast", 7, "sec-1", &key, [19u8; 16], 100).unwrap();
    let authority = json!({
        "revision": 5,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 5,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "moonshot", "name": "Moonshot"},
                {"creator_id": "custom", "name": "Custom"}
            ],
            "models": [
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "capabilities": ["text"], "context_window": 1048576, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
                {"creator_id": "custom", "model_id": "deepseek-v4.1-flash-fast", "capabilities": ["text"], "context_window": 1000000},
                {"creator_id": "moonshot", "model_id": "kimi-k2.7-code", "capabilities": ["text"], "context_window": 262144, "list_pricing": {"input": 0.95, "output": 4.0, "currency": "USD"}},
                {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro", "capabilities": ["text"], "context_window": 1048576, "list_pricing": {"input": 2.0, "output": 10.0, "currency": "USD"}},
                {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro-fast", "capabilities": ["text"], "context_window": 1048576}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn-1", "provider_access_id": "pa-1", "base_url": "https://api.example.com/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["conn-1"],
                        "models": [
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                            {"creator_id": "custom", "model_id": "deepseek-v4.1-flash-fast"},
                            {"creator_id": "moonshot", "model_id": "kimi-k2.7-code"},
                            {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro"},
                            {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro-fast"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-ds-fast", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "custom", "model_id": "deepseek-v4.1-flash-fast"}, "capabilities": ["text"], "enabled": true, "priority": 1},
                {"offering_id": "off-kimi-fast", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro-fast"}, "capabilities": ["text"], "enabled": true, "priority": 2},
                {"offering_id": "off-kimi-pro", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro"}, "capabilities": ["text"], "enabled": true, "priority": 10},
                {"offering_id": "off-kimi-27", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k2.7-code"}, "capabilities": ["text"], "enabled": true, "priority": 20},
                {"offering_id": "off-ds-std", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "enabled": true, "priority": 100}
            ],
            "deployments": [
                {"deployment_id": "dep-ds-fast", "offering_id": "off-ds-fast", "connection_id": "conn-1", "wire_model_id": "deepseek-v4.1-flash-fast", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-kimi-fast", "offering_id": "off-kimi-fast", "connection_id": "conn-1", "wire_model_id": "kimi-k3.1-pro-fast", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-kimi-pro", "offering_id": "off-kimi-pro", "connection_id": "conn-1", "wire_model_id": "kimi-k3.1-pro", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-kimi-27", "offering_id": "off-kimi-27", "connection_id": "conn-1", "wire_model_id": "kimi-k2.7-code", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-ds-std", "offering_id": "off-ds-std", "connection_id": "conn-1", "wire_model_id": "deepseek-v4.1-flash", "identity_confidence": "high", "probe_status": "unprobed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));

    // 1. Auto-panel omits legacy `enablement_source: null` `-fast` offerings even when
    //    max_panel_size > standard count, and ranks cheaper priced peers ahead of costlier
    //    equal-AA peers (`deepseek-v4.1-flash-1214` < `kimi-k2.7-code` < `kimi-k3.1-pro`).
    let panel = resolver
        .resolve_diverse_review_panel_routes(7, "default", None, &[], 16)
        .expect("auto panel resolves");
    let ids: Vec<&str> = panel.iter().map(|(m, _, _)| m.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "deepseek-v4.1-flash-1214",
            "kimi-k2.7-code",
            "kimi-k3.1-pro"
        ]
    );

    // 2. Explicit request for a `-fast` model is still strictly honored.
    let explicit = resolver
        .resolve_diverse_review_panel_routes(
            7,
            "default",
            None,
            &["kimi-k3.1-pro-fast".to_owned()],
            4,
        )
        .expect("explicit -fast panel resolves");
    let explicit_ids: Vec<&str> = explicit.iter().map(|(m, _, _)| m.as_str()).collect();
    assert_eq!(explicit_ids, vec!["kimi-k3.1-pro-fast"]);

    // 3. When every standard model is circuit-broken, Pass 3 gracefully falls back to `-fast`.
    let cb = ProviderCircuitBreaker::new(1, std::time::Duration::from_secs(60));
    for (_, _, routes) in &panel {
        for r in routes {
            let target = WireEndpointTarget::from_resolved(r.clone(), 1);
            cb.record_transient_failure_for_owner(7, &target.endpoint_key());
        }
    }
    let degraded = resolver
        .resolve_diverse_review_panel_routes_with_health(7, "default", None, &[], 4, Some(&cb))
        .expect("degraded panel resolves");
    assert!(
        !degraded.is_empty()
            && degraded
                .iter()
                .all(|(m, _, _)| tofu_model_routing::creator_identity::is_speed_premium_model_id(m)),
        "expected speed-premium last-resort fallback when all standard routes are open, got {degraded:?}"
    );
}

#[test]
fn cheap_compaction_falls_back_to_strictly_cheaper_verified_model_and_skips_open_circuit() {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-cheap-fallback", 7, "sec-1", &key, [23u8; 16], 100).unwrap();
    let authority = json!({
        "revision": 3,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 3,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "google", "name": "Google"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "capabilities": ["text", "thinking"], "context_window": 1050000, "list_pricing": {"input": 8.0, "output": 40.0, "currency": "USD"}},
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "capabilities": ["text", "thinking"], "context_window": 1048576, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-3.5-flash", "capabilities": ["text", "thinking"], "context_window": 1000000, "list_pricing": {"input": 0.30, "output": 1.20, "currency": "USD"}}
            ],
            "providers": [
                {"provider_id": "oauth_codex", "name": "Codex", "scope": "owner"},
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-codex", "provider_access_id": "pa-codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "https://opencode.example/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-1",
                    "provider_access_id": "pa-oc",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["c-oc"],
                        "models": [
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                            {"creator_id": "google", "model_id": "gemini-3.5-flash"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-astra", "provider_access_id": "pa-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "thinking"], "actual_pricing": {"input": 0.0, "output": 0.0}, "enabled": true, "enablement_source": "owner_explicit", "priority": 10},
                {"offering_id": "off-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 20},
                {"offering_id": "off-gem", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 30}
            ],
            "deployments": [
                {"deployment_id": "d-ds", "offering_id": "off-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-gem", "offering_id": "off-gem", "connection_id": "c-oc", "wire_model_id": "gemini-3.5-flash", "identity_confidence": "high", "probe_status": "passed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));

    // 1. Even with zero manual `"cheap"` tags and `actual_pricing: 0` on
    //    the `oauth_codex` flagship offering, compaction selects the
    //    cheapest verified text offering (`deepseek-v4.1-flash-1214`).
    let (chosen, ds_routes) = resolver
        .resolve_cheap_compaction_routes_vs_main_with_health(7, "", Some("gpt-6.3-astra"), None)
        .expect("resolve cheap compaction")
        .expect("must pick strictly cheaper verified offering");
    assert_eq!(chosen, "deepseek-v4.1-flash-1214");
    assert!(!ds_routes.is_empty());

    // 2. When `deepseek-v4.1-flash-1214` is circuit-open, health-aware
    //    resolution skips it and selects the next healthy cheaper model.
    let cb = ProviderCircuitBreaker::new(1, std::time::Duration::from_secs(60));
    for r in &ds_routes {
        let target = WireEndpointTarget::from_resolved(r.clone(), 1);
        cb.record_transient_failure_for_owner(7, &target.endpoint_key());
    }
    let (fallback_chosen, _) = resolver
        .resolve_cheap_compaction_routes_vs_main_with_health(
            7,
            "",
            Some("gpt-6.3-astra"),
            Some(&cb),
        )
        .expect("resolve healthy cheap compaction")
        .expect("must fail over to healthy strictly cheaper model");
    assert_eq!(fallback_chosen, "gemini-3.5-flash");

    // 3. Without a main model floor, legacy `"cheap"`-tag-only behavior
    //    stays strict (does not arbitrarily pick an untagged model).
    assert!(resolver
        .resolve_cheap_compaction_routes_vs_main_with_health(7, "", None, None)
        .expect("resolve without main model")
        .is_none());
}

#[test]
fn cheap_compaction_excludes_zero_priced_subscription_main_model_and_ranks_all_healthy_candidates()
{
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-sub-paradox", 7, "sec-1", &key, [33u8; 16], 100).unwrap();
    let aa_dir = tempfile::tempdir().expect("temp aa dir");
    std::fs::create_dir_all(aa_dir.path().join("aa_index")).unwrap();
    std::fs::write(
        aa_dir.path().join("aa_index/models.json"),
        serde_json::to_vec(&json!({
            "schema": AA_CACHE_SCHEMA,
            "fetched_at": now_seconds_f64(),
            "models": [
                {
                    "aa_slug": "gpt-6-3-astra",
                    "aa_name": "GPT-6.3 Astra",
                    "aa_creator": "OpenAI",
                    "intelligence": 68.0,
                    "release_date": "2026-12-15"
                },
                {
                    "aa_slug": "claude-opus-5",
                    "aa_name": "Claude Opus 5",
                    "aa_creator": "Anthropic",
                    "intelligence": 67.0,
                    "release_date": "2026-12-10"
                },
                {
                    "aa_slug": "deepseek-v4-1-flash-1214",
                    "aa_name": "DeepSeek V4.1 Flash 1214",
                    "aa_creator": "DeepSeek",
                    "intelligence": 38.0,
                    "release_date": "2026-12-14"
                },
                {
                    "aa_slug": "gemini-3-8-flash",
                    "aa_name": "Gemini 3.8 Flash",
                    "aa_creator": "Google",
                    "intelligence": 36.0,
                    "release_date": "2026-09-02"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let authority = json!({
        "revision": 6,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 6,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "anthropic", "name": "Anthropic"},
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "google", "name": "Google"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "capabilities": ["text", "thinking"], "context_window": 1_050_000, "list_pricing": {"input": 8.0, "output": 40.0, "currency": "USD"}},
                {"creator_id": "anthropic", "model_id": "claude-opus-5", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "list_pricing": {"input": 15.0, "output": 75.0, "currency": "USD"}},
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-3.8-flash", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}}
            ],
            "providers": [
                {"provider_id": "oauth_codex", "name": "Codex", "scope": "owner"},
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-codex", "provider_access_id": "pa-codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "https://opencode.ai/inference/go/openai/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-codex",
                    "provider_access_id": "pa-codex",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["c-codex"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}]
                    }
                },
                {
                    "credential_id": "cred-oc",
                    "provider_access_id": "pa-oc",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["c-oc"],
                        "models": [
                            {"creator_id": "anthropic", "model_id": "claude-opus-5"},
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                            {"creator_id": "google", "model_id": "gemini-3.8-flash"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-astra", "provider_access_id": "pa-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "thinking"], "actual_pricing": {"input": 0.0, "output": 0.0}, "enabled": true, "enablement_source": "owner_explicit", "priority": 1},
                {"offering_id": "off-opus", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "anthropic", "model_id": "claude-opus-5"}, "capabilities": ["text", "thinking"], "actual_pricing": {"input": 0.0, "output": 0.0}, "enabled": true, "enablement_source": "owner_explicit", "priority": 2},
                {"offering_id": "off-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text", "thinking"], "actual_pricing": {"input": 0.0, "output": 0.0}, "enabled": true, "enablement_source": "owner_explicit", "priority": 20},
                {"offering_id": "off-gem", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"}, "capabilities": ["text", "thinking"], "actual_pricing": {"input": 0.0, "output": 0.0}, "enabled": true, "enablement_source": "owner_explicit", "priority": 30}
            ],
            "deployments": [
                {"deployment_id": "d-astra", "offering_id": "off-astra", "connection_id": "c-codex", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-opus", "offering_id": "off-opus", "connection_id": "c-oc", "wire_model_id": "claude-opus-5", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-ds", "offering_id": "off-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-gem", "offering_id": "off-gem", "connection_id": "c-oc", "wire_model_id": "gemini-3.8-flash", "identity_confidence": "high", "probe_status": "passed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key))
        .with_aa_cache_root(aa_dir.path().to_path_buf());

    let ranked = resolver
        .resolve_cheap_compaction_candidates_vs_main_with_health(7, "", Some("gpt-6.3-astra"), None)
        .expect("resolve ranked cheap candidates");
    let model_ids: Vec<&str> = ranked.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        model_ids,
        vec!["deepseek-v4.1-flash-1214", "gemini-3.8-flash"],
        "subscription `$0` actual_pricing must not let flagship self or pricier opus outrank flash models"
    );
}

#[test]
fn cheap_compaction_prefers_pareto_frontier_over_legacy_cheap_tagged_gemini_35_flash() {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-compaction-cap", 7, "sec-1", &key, [29u8; 16], 100).unwrap();
    let aa_dir = tempfile::tempdir().expect("temp aa dir");
    std::fs::create_dir_all(aa_dir.path().join("aa_index")).unwrap();
    std::fs::write(
        aa_dir.path().join("aa_index/models.json"),
        serde_json::to_vec(&json!({
            "schema": AA_CACHE_SCHEMA,
            "fetched_at": now_seconds_f64(),
            "models": [
                {
                    "aa_slug": "muse-ember-1-1",
                    "aa_name": "Muse Ember 1.1",
                    "aa_creator": "Meta",
                    "intelligence": 37.0,
                    "release_date": "2026-12-08"
                },
                {
                    "aa_slug": "deepseek-v4-1-flash-1214",
                    "aa_name": "DeepSeek V4.1 Flash 1214",
                    "aa_creator": "DeepSeek",
                    "intelligence": 38.0,
                    "release_date": "2026-12-14"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let authority = json!({
        "revision": 4,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 4,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "meta", "name": "Meta"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "capabilities": ["text", "thinking"], "context_window": 400_000, "list_pricing": {"input": 8.0, "output": 40.0, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-3.5-flash", "capabilities": ["text", "cheap"], "context_window": 1_048_576, "list_pricing": {"input": 1.49, "output": 8.95, "currency": "USD"}, "registration_metadata": {"release_date": "2026-05-19"}},
                {"creator_id": "google", "model_id": "gemini-3.5-flash-lite", "capabilities": ["text", "cheap"], "context_window": 1_048_576, "list_pricing": {"input": 0.30, "output": 2.49, "currency": "USD"}, "registration_metadata": {"release_date": "2026-07-21"}},
                {"creator_id": "google", "model_id": "gemini-3.8-flash", "capabilities": ["text", "cheap"], "context_window": 1_000_000, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}, "registration_metadata": {"release_date": "2026-09-02"}},
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "capabilities": ["text", "thinking"], "context_window": 131_072, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-14"}},
                {"creator_id": "meta", "model_id": "muse-ember-1.1", "capabilities": ["text", "thinking"], "context_window": 131_072, "list_pricing": {"input": 0.07, "output": 0.35, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-08"}}
            ],
            "providers": [
                {"provider_id": "relay", "name": "Relay", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "relay", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-1", "provider_access_id": "pa-1", "base_url": "https://relay.example/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["c-1"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                            {"creator_id": "google", "model_id": "gemini-3.5-flash"},
                            {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"},
                            {"creator_id": "google", "model_id": "gemini-3.8-flash"},
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                            {"creator_id": "meta", "model_id": "muse-ember-1.1"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "o-astra", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 1},
                {"offering_id": "o-35", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash"}, "capabilities": ["text", "cheap"], "enabled": true, "enablement_source": "owner_explicit", "priority": 2},
                {"offering_id": "o-35l", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"}, "capabilities": ["text", "cheap"], "enabled": true, "enablement_source": "owner_explicit", "priority": 3},
                {"offering_id": "o-38", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"}, "capabilities": ["text", "cheap"], "enabled": true, "enablement_source": "owner_explicit", "priority": 20},
                {"offering_id": "o-ds", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 50},
                {"offering_id": "o-muse", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 60}
            ],
            "deployments": [
                {"deployment_id": "d-astra", "offering_id": "o-astra", "connection_id": "c-1", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-35", "offering_id": "o-35", "connection_id": "c-1", "wire_model_id": "gemini-3.5-flash", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-35l", "offering_id": "o-35l", "connection_id": "c-1", "wire_model_id": "gemini-3.5-flash-lite", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-38", "offering_id": "o-38", "connection_id": "c-1", "wire_model_id": "gemini-3.8-flash", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-ds", "offering_id": "o-ds", "connection_id": "c-1", "wire_model_id": "deepseek-v4.1-flash-1214", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-muse", "offering_id": "o-muse", "connection_id": "c-1", "wire_model_id": "muse-ember-1.1", "identity_confidence": "high", "probe_status": "passed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key))
        .with_aa_cache_root(aa_dir.path().to_path_buf());

    let cb = ProviderCircuitBreaker::new(1, std::time::Duration::from_secs(60));
    let (first, muse_routes) = resolver
        .resolve_cheap_compaction_routes_vs_main_with_health(
            7,
            "",
            Some("gpt-6.3-astra"),
            Some(&cb),
        )
        .unwrap()
        .expect("muse-ember-1.1 must beat legacy cheap-tagged gemini-3.5-flash");
    assert_eq!(first, "muse-ember-1.1");

    // Trip `muse-ember-1.1` -> next must be `deepseek-v4.1-flash-1214`, still not 3.5-flash.
    for r in &muse_routes {
        cb.record_transient_failure_for_owner(
            7,
            &WireEndpointTarget::from_resolved(r.clone(), 1).endpoint_key(),
        );
    }
    let (second, ds_routes) = resolver
        .resolve_cheap_compaction_routes_vs_main_with_health(
            7,
            "",
            Some("gpt-6.3-astra"),
            Some(&cb),
        )
        .unwrap()
        .expect("deepseek must be second");
    assert_eq!(second, "deepseek-v4.1-flash-1214");

    // Trip `deepseek` & `gemini-3.5-flash-lite` -> between `gemini-3.5-flash`
    // and `gemini-3.8-flash`, `gemini-3.8-flash` must win via lineage supersession.
    for r in &ds_routes {
        cb.record_transient_failure_for_owner(
            7,
            &WireEndpointTarget::from_resolved(r.clone(), 1).endpoint_key(),
        );
    }
    for r in resolver
        .resolve_all(&RouteLookup::for_model(7, "gemini-3.5-flash-lite"))
        .unwrap()
    {
        cb.record_transient_failure_for_owner(
            7,
            &WireEndpointTarget::from_resolved(r, 1).endpoint_key(),
        );
    }
    let (third, _) = resolver
        .resolve_cheap_compaction_routes_vs_main_with_health(
            7,
            "",
            Some("gpt-6.3-astra"),
            Some(&cb),
        )
        .unwrap()
        .expect("gemini-3.8-flash must supersede gemini-3.5-flash");
    assert_eq!(third, "gemini-3.8-flash");
}

#[test]
fn review_panel_ranks_aa_frontier_models_ahead_of_unscored_legacy_and_local_tail() {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-panel-aa-cap", 7, "sec-1", &key, [31u8; 16], 100).unwrap();
    let aa_dir = tempfile::tempdir().expect("temp aa dir");
    std::fs::create_dir_all(aa_dir.path().join("aa_index")).unwrap();
    std::fs::write(
        aa_dir.path().join("aa_index/models.json"),
        serde_json::to_vec(&json!({
            "schema": AA_CACHE_SCHEMA,
            "fetched_at": now_seconds_f64(),
            "models": [
                {"aa_slug": "gemini-4-neon", "aa_name": "Gemini 4 Neon", "aa_creator": "Google", "intelligence": 59.0, "release_date": "2026-11-12"},
                {"aa_slug": "gpt-6-2-sol", "aa_name": "GPT-6.2 Sol", "aa_creator": "OpenAI", "intelligence": 54.0, "release_date": "2026-11-15"},
                {"aa_slug": "gemini-4-hydrogen", "aa_name": "Gemini 4 Hydrogen", "aa_creator": "Google", "intelligence": 50.0, "release_date": "2026-11-12"},
                {"aa_slug": "deepseek-v4-1-flash-1214", "aa_name": "DeepSeek V4.1 Flash 1214", "aa_creator": "DeepSeek", "intelligence": 38.0, "release_date": "2026-12-14"},
                {"aa_slug": "step-5", "aa_name": "Step 5", "aa_creator": "StepFun", "intelligence": 36.0, "release_date": "2026-12-01"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let authority = json!({
        "revision": 5,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 5,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "stepfun", "name": "StepFun"},
                {"creator_id": "custom", "name": "Custom"},
                {"creator_id": "qwen", "name": "Qwen"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol", "capabilities": ["text", "thinking"], "context_window": 400_000, "list_pricing": {"input": 2.0, "output": 10.0, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "list_pricing": {"input": 3.0, "output": 15.0, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-4-hydrogen", "display_name": "Gemini 4 Hydrogen", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-3.5-flash", "capabilities": ["text"], "context_window": 1_048_576, "list_pricing": {"input": 1.49, "output": 8.95, "currency": "USD"}, "registration_metadata": {"release_date": "2026-05-19"}},
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash 1214", "capabilities": ["text"], "context_window": 131_072, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
                {"creator_id": "stepfun", "model_id": "step-5", "display_name": "Step 5", "capabilities": ["text"], "context_window": 262_144, "list_pricing": {"input": 1.0, "output": 2.70, "currency": "USD"}},
                {"creator_id": "stepfun", "model_id": "step-5-preview", "capabilities": ["text"], "context_window": 262_144, "list_pricing": {"input": 1.0, "output": 2.70, "currency": "USD"}},
                {"creator_id": "custom", "model_id": "iceman", "capabilities": ["text"], "context_window": 131_072},
                {"creator_id": "qwen", "model_id": "qwen2.5-7b-instruct", "capabilities": ["text"], "context_window": 131_072, "list_pricing": {"input": 0.0, "output": 0.0, "currency": "USD"}}
            ],
            "providers": [
                {"provider_id": "relay", "name": "Relay", "scope": "owner"},
                {"provider_id": "local_vllm", "name": "Local vLLM", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "relay", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-loc", "provider_id": "local_vllm", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-1", "provider_access_id": "pa-1", "base_url": "https://relay.example/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c-loc", "provider_access_id": "pa-loc", "base_url": "http://127.0.0.1:8000/v1", "protocol": "local", "enabled": true, "priority": 1, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["c-1"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-6.2-sol"},
                            {"creator_id": "google", "model_id": "gemini-4-neon"},
                            {"creator_id": "google", "model_id": "gemini-4-hydrogen"},
                            {"creator_id": "google", "model_id": "gemini-3.5-flash"},
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                            {"creator_id": "stepfun", "model_id": "step-5"},
                            {"creator_id": "stepfun", "model_id": "step-5-preview"},
                            {"creator_id": "custom", "model_id": "iceman"}
                        ]
                    }
                },
                {
                    "credential_id": "cred-loc",
                    "provider_access_id": "pa-loc",
                    "kind": "none",
                    "enabled": true,
                    "secret_reference": "",
                    "authorization": {
                        "connection_ids": ["c-loc"],
                        "models": [{"creator_id": "qwen", "model_id": "qwen2.5-7b-instruct"}]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "o-iceman", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "custom", "model_id": "iceman"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 1},
                {"offering_id": "o-step-pre", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "stepfun", "model_id": "step-5-preview"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 2},
                {"offering_id": "o-35", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 3},
                {"offering_id": "o-qwen7b", "provider_access_id": "pa-loc", "identity_state": "confirmed", "model": {"creator_id": "qwen", "model_id": "qwen2.5-7b-instruct"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 1},
                {"offering_id": "o-sol", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.2-sol"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 50},
                {"offering_id": "o-neon", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-neon"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 50},
                {"offering_id": "o-hydro", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-hydrogen"}, "capabilities": ["text", "thinking"], "enabled": true, "enablement_source": "owner_explicit", "priority": 50},
                {"offering_id": "o-ds", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 50},
                {"offering_id": "o-step", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "stepfun", "model_id": "step-5"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 50}
            ],
            "deployments": [
                {"deployment_id": "d-iceman", "offering_id": "o-iceman", "connection_id": "c-1", "wire_model_id": "iceman", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-step-pre", "offering_id": "o-step-pre", "connection_id": "c-1", "wire_model_id": "step-5-preview", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-35", "offering_id": "o-35", "connection_id": "c-1", "wire_model_id": "gemini-3.5-flash", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-qwen7b", "offering_id": "o-qwen7b", "connection_id": "c-loc", "wire_model_id": "qwen2.5-7b-instruct", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-sol", "offering_id": "o-sol", "connection_id": "c-1", "wire_model_id": "gpt-6.2-sol", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-neon", "offering_id": "o-neon", "connection_id": "c-1", "wire_model_id": "gemini-4-neon", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-hydro", "offering_id": "o-hydro", "connection_id": "c-1", "wire_model_id": "gemini-4-hydrogen", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-ds", "offering_id": "o-ds", "connection_id": "c-1", "wire_model_id": "deepseek-v4.1-flash-1214", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-step", "offering_id": "o-step", "connection_id": "c-1", "wire_model_id": "step-5", "identity_confidence": "high", "probe_status": "passed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key))
        .with_aa_cache_root(aa_dir.path().to_path_buf());

    let panel = resolver
        .resolve_diverse_review_panel_routes_with_health(7, "", None, &[], 5, None)
        .expect("resolve review panel");
    let panel_ids: Vec<&str> = panel.iter().map(|(id, _, _)| id.as_str()).collect();
    // Pass 1a picks the top AA-scored model per creator family (Google, OpenAI,
    // DeepSeek, StepFun), then Pass 1b fills `gemini-4-hydrogen` (AA=50)
    // strictly BEFORE `iceman`, `step-5-preview`, `gemini-3.5-flash`, or `qwen2.5-7b-instruct`.
    assert_eq!(
        panel_ids,
        vec![
            "gemini-4-neon",
            "gpt-6.2-sol",
            "deepseek-v4.1-flash-1214",
            "step-5",
            "gemini-4-hydrogen",
        ]
    );
}

#[test]
fn cheap_compaction_prefers_owner_enabled_over_auto_admitted_local_endpoints() {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-comp-auto", 7, "sec-1", &key, [41u8; 16], 100).unwrap();
    let authority = json!({
        "revision": 6,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 6,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "qwen", "name": "Qwen"}
            ],
            "models": [
                {
                    "creator_id": "deepseek",
                    "model_id": "deepseek-v4.1-flash-1214",
                    "display_name": "DeepSeek V4.1 Flash",
                    "capabilities": ["text", "cheap"],
                    "context_window": 131_072,
                    "list_pricing": {"input": 0.15, "output": 0.6, "currency": "USD"}
                },
                {
                    "creator_id": "qwen",
                    "model_id": "qwen2.5-7b-instruct",
                    "display_name": "Qwen 2.5 7B",
                    "capabilities": ["text", "cheap"],
                    "context_window": 32_768,
                    "list_pricing": {"input": 0.0, "output": 0.0, "currency": "USD"}
                }
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "owner"},
                {"provider_id": "auto_vllm_8000", "name": "Auto vLLM 8000", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-cloud", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-local", "provider_id": "auto_vllm_8000", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-cloud", "provider_access_id": "pa-cloud", "base_url": "https://opencode.ai/zen/go/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c-local", "provider_access_id": "pa-local", "base_url": "http://127.0.0.1:8000/v1", "protocol": "local_serve", "enabled": true, "priority": 1, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-cloud",
                    "provider_access_id": "pa-cloud",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["c-cloud"],
                        "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}]
                    }
                }
            ],
            "offerings": [
                {
                    "offering_id": "o-ds",
                    "provider_access_id": "pa-cloud",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                    "capabilities": ["text", "cheap"],
                    "enabled": true,
                    "enablement_source": "owner_explicit",
                    "priority": 10
                },
                {
                    "offering_id": "o-vllm",
                    "provider_access_id": "pa-local",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "qwen", "model_id": "qwen2.5-7b-instruct"},
                    "capabilities": ["text", "cheap"],
                    "enabled": true,
                    "enablement_source": "auto_admitted",
                    "priority": 1
                }
            ],
            "deployments": [
                {"deployment_id": "d-ds", "offering_id": "o-ds", "connection_id": "c-cloud", "wire_model_id": "deepseek-v4.1-flash-1214", "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-vllm", "offering_id": "o-vllm", "connection_id": "c-local", "wire_model_id": "qwen2.5-7b-instruct", "identity_confidence": "high", "probe_status": "passed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));
    let cb = ProviderCircuitBreaker::new(1, std::time::Duration::from_secs(60));

    let candidates = resolver
        .resolve_cheap_compaction_candidates_vs_main_with_health(
            7,
            "",
            Some("gpt-6.3-astra"),
            Some(&cb),
        )
        .unwrap();
    let model_ids: Vec<&str> = candidates.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        model_ids,
        vec!["deepseek-v4.1-flash-1214"],
        "auto_admitted local endpoint must be omitted when an owner-enabled cheap model is healthy"
    );
}

#[test]
fn codex_account_grants_filters_subscription_accounts_to_authorized_allowlist() {
    let key = test_fernet_key();
    let sec_a = seal_secret(
        r#"{"access_token":"tok-a","account_id":"acct-a","expire":4102444800.0,"type":"codex"}"#,
        7,
        "sec-a",
        &key,
        [51u8; 16],
        100,
    )
    .unwrap();
    let sec_b = seal_secret(
        r#"{"access_token":"tok-b","account_id":"acct-b","expire":4102444800.0,"type":"codex"}"#,
        7,
        "sec-b",
        &key,
        [52u8; 16],
        100,
    )
    .unwrap();
    let fp_a = tofu_oauth::jwt::account_fingerprint("acct-a");
    let fp_b = tofu_oauth::jwt::account_fingerprint("acct-b");
    let authority = json!({
        "revision": 4,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 4,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5.4", "display_name": "GPT-5.4", "capabilities": ["text"], "context_window": 400000}
            ],
            "providers": [
                {"provider_id": "oauth_codex", "name": "Codex", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn-codex", "provider_access_id": "pa-codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [{
                "credential_id": "cred-codex",
                "provider_access_id": "pa-codex",
                "kind": "oauth",
                "enabled": true,
                "secret_reference": "sec-a",
                "authorization": {
                    "connection_ids": ["conn-codex"],
                    "models": [],
                    "codex_account_grants": {
                        (fp_a.clone()): [{"creator_id": "openai", "model_id": "gpt-5.4", "wire_model_id": "gpt-5.4"}]
                    }
                }
            }],
            "subscription_accounts": [
                {"provider": "codex", "account_id": "acct-a", "subject_fingerprint": fp_a, "secret_reference": "sec-a", "is_default": false},
                {"provider": "codex", "account_id": "acct-b", "subject_fingerprint": fp_b, "secret_reference": "sec-b", "is_default": true}
            ],
            "offerings": [{
                "offering_id": "off-codex",
                "provider_access_id": "pa-codex",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
                "capabilities": ["text"],
                "enabled": true,
                "stale": false,
                "priority": 10
            }],
            "deployments": [{
                "deployment_id": "dep-codex",
                "offering_id": "off-codex",
                "connection_id": "conn-codex",
                "wire_model_id": "gpt-5.4",
                "identity_confidence": "high",
                "probe_status": "passed"
            }],
            "revocation_history": []
        }
    });

    struct MapOAuthStore(HashMap<String, String>);
    impl crate::engine::oauth::OAuthSecretStore for MapOAuthStore {
        fn read_ciphertext(
            &self,
            _: u64,
            _: &str,
            secret_ref: &str,
        ) -> Result<Option<String>, RouteResolveError> {
            Ok(self.0.get(secret_ref).cloned())
        }
        fn write_ciphertext(
            &self,
            _: u64,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), RouteResolveError> {
            Ok(())
        }
    }
    struct NoopTransport;
    impl crate::engine::oauth::OAuthRefreshTransport for NoopTransport {
        fn post_refresh(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: &[(String, String)],
        ) -> Result<crate::engine::oauth::OAuthHttpResponse, String> {
            Err("unexpected refresh".into())
        }
    }
    let oauth_store = Arc::new(MapOAuthStore(HashMap::from([
        ("sec-a".into(), sec_a.clone()),
        ("sec-b".into(), sec_b.clone()),
    ])));
    let oauth_mgr = crate::engine::oauth::OAuthTokenManager::new(
        oauth_store,
        Arc::new(NoopTransport),
        SecretKeySource::Explicit(key.clone()),
    );
    let store =
        MockModelRoutingStore::new(7, Some(authority), vec![("sec-a", sec_a), ("sec-b", sec_b)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key))
        .with_oauth_manager(oauth_mgr);
    let routes = resolver
        .resolve_all(&RouteLookup {
            owner_user_id: 7,
            tenant_id: String::new(),
            model_id: "gpt-5.4".into(),
            creator_id: None,
            preferred_provider_id: None,
            offering_id: None,
            deployment_id: None,
        })
        .expect("resolve authorized codex account");
    let acct_ids: Vec<&str> = routes.iter().map(|r| r.account_id.as_str()).collect();
    assert_eq!(
        acct_ids,
        vec!["acct-a"],
        "unauthorized sibling account acct-b must never leak past codex_account_grants"
    );
}

#[test]
fn cached_model_routing_store_invalidates_secret_after_oauth_rotation() {
    use std::sync::Mutex;

    struct LiveStore(Mutex<HashMap<String, String>>);
    impl ModelRoutingStore for Arc<LiveStore> {
        fn get_authority(&self, _: u64, _: &str) -> Result<Option<Value>, RouteResolveError> {
            Ok(None)
        }
        fn get_secret(
            &self,
            _: u64,
            _: &str,
            secret_ref: &str,
        ) -> Result<Option<String>, RouteResolveError> {
            Ok(self.0.lock().unwrap().get(secret_ref).cloned())
        }
    }
    impl crate::engine::oauth::OAuthSecretStore for LiveStore {
        fn read_ciphertext(
            &self,
            _: u64,
            _: &str,
            secret_ref: &str,
        ) -> Result<Option<String>, RouteResolveError> {
            Ok(self.0.lock().unwrap().get(secret_ref).cloned())
        }
        fn write_ciphertext(
            &self,
            _: u64,
            _: &str,
            secret_ref: &str,
            ct: &str,
        ) -> Result<(), RouteResolveError> {
            self.0
                .lock()
                .unwrap()
                .insert(secret_ref.to_owned(), ct.to_owned());
            Ok(())
        }
    }
    struct RotateTransport;
    impl crate::engine::oauth::OAuthRefreshTransport for RotateTransport {
        fn post_refresh(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: &[(String, String)],
        ) -> Result<crate::engine::oauth::OAuthHttpResponse, String> {
            Ok(crate::engine::oauth::OAuthHttpResponse {
                status: 200,
                body: r#"{"access_token":"rotated-at","refresh_token":"rotated-rt","expires_in":3600}"#
                    .into(),
            })
        }
    }

    let key = test_fernet_key();
    let now = 1_800_000_000.0;
    let initial_ct = seal_secret(
        &json!({"provider":"claude","access_token":"stale-at","refresh_token":"rt-1","expire":now - 10.0}).to_string(),
        9,
        "sec-rot",
        &key,
        [61u8; 16],
        now as u64,
    )
    .unwrap();
    let live = Arc::new(LiveStore(Mutex::new(HashMap::from([(
        "sec-rot".into(),
        initial_ct.clone(),
    )]))));
    let cached = CachedModelRoutingStore::new(Arc::clone(&live));
    assert_eq!(
        cached.get_secret(9, "", "sec-rot").unwrap().as_deref(),
        Some(initial_ct.as_str())
    );
    let mgr = crate::engine::oauth::OAuthTokenManager::with_clock(
        Arc::clone(&live) as Arc<dyn crate::engine::oauth::OAuthSecretStore>,
        Arc::new(RotateTransport),
        SecretKeySource::Explicit(key.clone()),
        Arc::new(move || now),
    );
    let rotated = mgr
        .resolve_access_token(
            9,
            "",
            "sec-rot",
            crate::engine::oauth::OAuthProviderKind::Claude,
            None,
        )
        .unwrap();
    assert_eq!(rotated.access_token, "rotated-at");
    let after_ct = cached
        .get_secret(9, "", "sec-rot")
        .unwrap()
        .expect("rotated secret");
    assert_ne!(
        after_ct, initial_ct,
        "CachedModelRoutingStore must invalidate cached secret on OAuth rotation"
    );
    let after_pt = open_secret(&after_ct, 9, "sec-rot", &key).unwrap();
    assert!(after_pt.contains("rotated-at"));
}
