use super::*;
use crate::domain::ProviderOfferingRef;
use crate::health::HealthTarget;

fn make_score() -> CandidateScore {
    CandidateScore {
        preferred_rank: 1,
        offering_priority: 10,
        health_penalty: 0.0,
        channel_tier: 1,
        cache_rank: 1,
        connection_priority: 10,
        deployment_priority: 10,
        latency: 100.0,
        price_score: 5.0,
        provider_id: "p2".into(),
        deployment_id: "d2".into(),
        credential_id: "k2".into(),
        quota_rank: 1,
        account_default_rank: 1,
        account_id: "a2".into(),
    }
}

#[test]
fn account_quota_rank_and_pricing_filters_enforce_reset_and_budget_boundaries() {
    // Missing/empty snapshot is healthy rank 0.
    assert_eq!(account_quota_rank_val(None, 1000.0).unwrap(), (false, 0));
    assert_eq!(
        account_quota_rank_val(Some(&json!({})), 1000.0).unwrap(),
        (false, 0)
    );

    // Exhausted window (100% used) whose reset is in the future marks exhausted=true.
    let exhausted = json!({
        "captured_at": 900.0,
        "primary": {"used_percent": 100.0, "resets_at": 2000.0, "window_minutes": 300},
    });
    let (is_ex, rank_ex) = account_quota_rank_val(Some(&exhausted), 1000.0).unwrap();
    assert!(is_ex);
    assert!(rank_ex >= 1);

    // Once now >= resets_at, the expired window is no longer exhausted.
    assert_eq!(
        account_quota_rank_val(Some(&exhausted), 2000.0).unwrap(),
        (false, 0)
    );

    // Pricing filters: uncapped passes even without actual_pricing.
    assert!(pricing_allowed_val(&json!({}), None, None, "USD").unwrap());
    assert!(!pricing_allowed_val(&json!({}), Some(10.0), None, "USD").unwrap());

    let offering = json!({
        "actual_pricing": {"currency": "USD", "input": 3.0, "output": 15.0}
    });
    assert!(pricing_allowed_val(&offering, Some(3.0), Some(15.0), "USD").unwrap());
    assert!(!pricing_allowed_val(&offering, Some(2.99), None, "USD").unwrap());
    assert!(!pricing_allowed_val(&offering, None, Some(14.99), "USD").unwrap());
    assert!(!pricing_allowed_val(&offering, Some(100.0), None, "CNY").unwrap());
}

#[test]
fn credential_authorization_enforces_connection_model_wire_pending_and_revoked_codex_grants() {
    let empty_rev = BTreeMap::new();
    let api_cred = json!({
        "credential_id": "k1",
        "kind": "api_key",
        "authorization": {
            "connection_ids": ["c1"],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5", "excluded_wire_model_ids": ["gpt-5-blocked"]}
            ],
            "offering_ids": ["off-pending-ok"],
        }
    });

    assert_eq!(
        credential_authorization_val(
            &api_cred,
            "c-other",
            Some(("openai", "gpt-5")),
            "gpt-5",
            &empty_rev
        )
        .unwrap(),
        (Some("credential_connection_denied".to_owned()), Vec::new())
    );
    assert_eq!(
        credential_authorization_val(
            &api_cred,
            "c1",
            Some(("openai", "gpt-5")),
            "gpt-5",
            &empty_rev
        )
        .unwrap(),
        (None, Vec::new())
    );
    assert_eq!(
        credential_authorization_val(
            &api_cred,
            "c1",
            Some(("openai", "gpt-5")),
            "gpt-5-blocked",
            &empty_rev
        )
        .unwrap(),
        (Some("credential_wire_denied".to_owned()), Vec::new())
    );
    assert_eq!(
        credential_authorization_val(
            &api_cred,
            "c1",
            Some(("anthropic", "claude")),
            "claude",
            &empty_rev
        )
        .unwrap(),
        (Some("credential_model_denied".to_owned()), Vec::new())
    );

    // Pending offerings check offering_ids when present.
    assert_eq!(
        credential_authorization_for_offering_val(
            &api_cred,
            "c1",
            None,
            "off-pending-ok",
            "w",
            &empty_rev
        )
        .unwrap(),
        (None, Vec::new())
    );
    assert_eq!(
        credential_authorization_for_offering_val(
            &api_cred,
            "c1",
            None,
            "off-pending-denied",
            "w",
            &empty_rev
        )
        .unwrap(),
        (Some("credential_model_denied".to_owned()), Vec::new())
    );

    // Scoped Codex OAuth grants return sorted account fingerprints and enforce revocation_history.
    let oauth_cred = json!({
        "credential_id": "k-codex",
        "kind": "oauth",
        "authorization": {
            "connection_ids": ["c1"],
            "models": [],
            "codex_account_grants": {
                "fp-z": [{"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-codex"}],
                "fp-a": [{"creator_id": "openai", "model_id": "gpt-5", "wire_model_id": "gpt-5-codex"}],
            }
        }
    });
    assert_eq!(
        credential_authorization_val(
            &oauth_cred,
            "c1",
            Some(("openai", "gpt-5")),
            "gpt-5-codex",
            &empty_rev
        )
        .unwrap(),
        (None, vec!["fp-a".to_owned(), "fp-z".to_owned()])
    );
    // Pending offering denied when codex_account_grants is present.
    assert_eq!(
        credential_authorization_for_offering_val(
            &oauth_cred,
            "c1",
            None,
            "off-p",
            "w",
            &empty_rev
        )
        .unwrap(),
        (Some("credential_model_denied".to_owned()), Vec::new())
    );

    // Revoked wire blocks scoped OAuth grant.
    let mut rev_wire = BTreeMap::new();
    rev_wire.insert(
        (
            "k-codex".to_owned(),
            "openai".to_owned(),
            "gpt-5".to_owned(),
        ),
        json!({"model_revoked": false, "excluded_wire_model_ids": ["gpt-5-codex"]}),
    );
    assert_eq!(
        credential_authorization_val(
            &oauth_cred,
            "c1",
            Some(("openai", "gpt-5")),
            "gpt-5-codex",
            &rev_wire
        )
        .unwrap(),
        (Some("credential_wire_denied".to_owned()), Vec::new())
    );

    // Revoked model blocks scoped OAuth grant.
    let mut rev_model = BTreeMap::new();
    rev_model.insert(
        (
            "k-codex".to_owned(),
            "openai".to_owned(),
            "gpt-5".to_owned(),
        ),
        json!({"model_revoked": true, "excluded_wire_model_ids": []}),
    );
    assert_eq!(
        credential_authorization_val(
            &oauth_cred,
            "c1",
            Some(("openai", "gpt-5")),
            "gpt-5-codex",
            &rev_model
        )
        .unwrap(),
        (Some("credential_model_denied".to_owned()), Vec::new())
    );
}

#[test]
fn candidate_score_comparator_breaks_ties_deterministically_across_all_15_fields() {
    let base = make_score();
    let mut better_variants: Vec<(&str, CandidateScore)> = Vec::new();

    macro_rules! push_better {
        ($label:expr, $field:ident, $val:expr) => {{
            let mut s = base.clone();
            s.$field = $val;
            better_variants.push(($label, s));
        }};
    }
    push_better!("preferred_rank", preferred_rank, 0);
    push_better!("offering_priority", offering_priority, 1);
    push_better!("health_penalty", health_penalty, -1.0);
    push_better!("channel_tier", channel_tier, 0);
    push_better!("cache_rank", cache_rank, 0);
    push_better!("connection_priority", connection_priority, 1);
    push_better!("deployment_priority", deployment_priority, 1);
    push_better!("latency", latency, 50.0);
    push_better!("price_score", price_score, 1.0);
    push_better!("provider_id", provider_id, "p1".into());
    push_better!("deployment_id", deployment_id, "d1".into());
    push_better!("credential_id", credential_id, "k1".into());
    push_better!("quota_rank", quota_rank, 0);
    push_better!("account_default_rank", account_default_rank, 0);
    push_better!("account_id", account_id, "a1".into());

    // Each single-field improvement sorts strictly Less than base.
    for (label, better) in &better_variants {
        assert_eq!(
            better.cmp_score(&base),
            Ordering::Less,
            "field {label} did not break tie"
        );
        assert_eq!(base.cmp_score(better), Ordering::Greater);
    }
    // Earlier fields strictly outrank later fields when opposing each other.
    for i in 0..better_variants.len() - 1 {
        let (hi_name, ref hi) = better_variants[i];
        let (lo_name, ref lo) = better_variants[i + 1];
        assert_eq!(
            hi.cmp_score(lo),
            Ordering::Less,
            "{hi_name} must outrank {lo_name}"
        );
    }
    assert_eq!(base.cmp_score(&base), Ordering::Equal);
}

fn traversal_authority() -> CompiledAuthority {
    CompiledAuthority::from_normalized(json!({
        "revision": 5,
        "contract_version": "tofu.model-routing/v2",
        "creators": [
            {"creator_id": "openai", "name": "OpenAI"},
            {"creator_id": "anthropic", "name": "Anthropic"},
        ],
        "models": [
            {"creator_id": "openai", "model_id": "gpt-5", "capabilities": ["chat", "vision"], "context_window": 128000, "quality_rank": 90},
            {"creator_id": "anthropic", "model_id": "claude-4", "capabilities": ["chat"], "context_window": 200000, "quality_rank": 95},
        ],
        "providers": [
            {"provider_id": "openai", "name": "OpenAI", "scope": "public"},
            {"provider_id": "openrouter", "name": "OpenRouter", "scope": "public"},
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oa", "provider_id": "openai", "enabled": true},
            {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true},
        ],
        "connections": [
            {"connection_id": "c-oa", "provider_access_id": "pa-oa", "base_url": "https://api.openai.com/v1", "protocol": "openai_responses", "priority": 1, "enabled": true},
            {"connection_id": "c-or", "provider_access_id": "pa-or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai", "priority": 1, "enabled": true},
        ],
        "credentials": [
            {
                "credential_id": "k-oa-1",
                "provider_access_id": "pa-oa",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "mrs_oa1",
                "authorization": {
                    "connection_ids": ["c-oa"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-5"}]
                }
            },
            {
                "credential_id": "k-oa-2",
                "provider_access_id": "pa-oa",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "mrs_oa2",
                "authorization": {
                    "connection_ids": ["c-oa"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-5"}]
                }
            },
            {
                "credential_id": "k-or-1",
                "provider_access_id": "pa-or",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "mrs_or1",
                "authorization": {
                    "connection_ids": ["c-or"],
                    "models": [
                        {"creator_id": "openai", "model_id": "gpt-5"},
                        {"creator_id": "anthropic", "model_id": "claude-4"}
                    ]
                }
            },
        ],
        "offerings": [
            {
                "offering_id": "off-oa-gpt5",
                "provider_access_id": "pa-oa",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-5"},
                "capabilities": ["chat", "vision"],
                "context_window": 128000,
                "enabled": true,
                "stale": false,
                "priority": 2,
                "actual_pricing": {"currency": "USD", "input": 5.0, "output": 15.0}
            },
            {
                "offering_id": "off-or-gpt5",
                "provider_access_id": "pa-or",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-5"},
                "capabilities": ["chat", "vision"],
                "context_window": 128000,
                "enabled": true,
                "stale": false,
                "priority": 1,
                "actual_pricing": {"currency": "USD", "input": 2.0, "output": 8.0}
            },
            {
                "offering_id": "off-or-claude",
                "provider_access_id": "pa-or",
                "identity_state": "confirmed",
                "model": {"creator_id": "anthropic", "model_id": "claude-4"},
                "capabilities": ["chat"],
                "context_window": 200000,
                "enabled": true,
                "stale": false,
                "priority": 1,
                "actual_pricing": {"currency": "USD", "input": 3.0, "output": 15.0}
            },
        ],
        "deployments": [
            {"deployment_id": "d-oa-gpt5", "offering_id": "off-oa-gpt5", "connection_id": "c-oa", "wire_model_id": "gpt-5", "priority": 1},
            {"deployment_id": "d-or-gpt5", "offering_id": "off-or-gpt5", "connection_id": "c-or", "wire_model_id": "openai/gpt-5", "priority": 1},
            {"deployment_id": "d-or-claude", "offering_id": "off-or-claude", "connection_id": "c-or", "wire_model_id": "anthropic/claude-4", "priority": 1},
        ],
        "revocation_history": [],
    }))
    .unwrap()
}

#[test]
fn unused_account_and_connection_values_are_not_validated_during_traversal() {
    let mut auth = traversal_authority();
    auth.document["subscription_accounts"] = json!([{"expires_at": "invalid"}]);
    auth.connections.get_mut("c-oa").unwrap()["latency_ms"] = json!("invalid");
    let sel = NativeModelSelection {
        model: Some(ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-5".into(),
        }),
        provider_offering: None,
        preferred_provider_id: String::new(),
    };
    let mut opts = CompileOptions::default();
    opts.excluded_credential_ids
        .extend(["k-oa-1".to_owned(), "k-oa-2".to_owned()]);
    let result = traverse_candidates(&auth, &sel, &opts, None).unwrap();
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].score.provider_id, "openrouter");
    opts.excluded_credential_ids.clear();
    assert!(traverse_candidates(&auth, &sel, &opts, None).is_err());
}

#[test]
fn compile_candidates_and_fallbacks_enforce_preference_health_witness_and_quality_order() {
    let auth = traversal_authority();
    let sel = NativeModelSelection {
        model: Some(ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-5".into(),
        }),
        provider_offering: None,
        preferred_provider_id: "openai".into(),
    };

    // Preferred provider outranks openrouter despite higher priority number;
    // one_authorization_witness emits only 1 credential per deployment; track_credential_checks records checks.
    let mut opts = CompileOptions {
        required_capabilities: vec!["chat".into()],
        required_context: 64_000,
        one_authorization_witness: true,
        track_credential_checks: true,
        cache_affinity_connection_id: "c-oa".into(),
        health_now: Some(1000.0),
        ..Default::default()
    };
    let mut health = HealthTable::new(64, 600.0);
    let out = compile_candidates(&auth, &sel, &opts, Some(&mut health)).unwrap();
    assert_eq!(out.candidates.len(), 2);
    assert_eq!(out.candidates[0].score.provider_id, "openai");
    assert_eq!(out.candidates[0].score.credential_id, "k-oa-1");
    assert!(out.candidates[0]
        .selection_reasons
        .iter()
        .any(|r| r == "cache_affinity"));
    assert_eq!(out.candidates[1].score.provider_id, "openrouter");
    assert_eq!(out.credential_checks.len(), 2);

    // Cooldown on openai deployment filters it out with health_unavailable rejection.
    health.record_failure(
        HealthTarget::new("deployment", "d-oa-gpt5", ""),
        "upstream_500",
        Some(120.0),
        1000.0,
    );
    opts.one_authorization_witness = false;
    let out_unhealthy = compile_candidates(&auth, &sel, &opts, Some(&mut health)).unwrap();
    assert_eq!(out_unhealthy.candidates.len(), 1);
    assert_eq!(out_unhealthy.candidates[0].score.provider_id, "openrouter");
    assert_eq!(out_unhealthy.rejections.get("health_unavailable"), Some(&2));

    // Protocol filter & price cap filter out mismatched offerings with explicit rejection reasons.
    let filtered = compile_candidates(
        &auth,
        &sel,
        &CompileOptions {
            required_protocols: vec!["openai_responses".into()],
            max_input_price: Some(4.0),
            price_currency: "USD".into(),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    assert!(filtered.candidates.is_empty());
    assert_eq!(filtered.rejections.get("pricing_policy_denied"), Some(&1));
    assert_eq!(filtered.rejections.get("protocol_mismatch"), Some(&1));

    // compile_fallbacks excludes the failed model and returns claude-4 ranked by quality_rank.
    let fallbacks = compile_fallbacks(
        &auth,
        &sel,
        &CompileOptions {
            required_capabilities: vec!["chat".into()],
            required_context: 100_000,
            ..Default::default()
        },
        None,
        "openrouter",
        &[],
    )
    .unwrap();
    assert_eq!(fallbacks.len(), 1);
    assert_eq!(fallbacks[0].score.provider_id, "openrouter");
    assert_eq!(fallbacks[0].model.as_ref().unwrap()["model_id"], "claude-4");

    // Provider-scoped offering selection returns only that offering.
    let scoped = compile_candidates(
        &auth,
        &NativeModelSelection {
            model: None,
            provider_offering: Some(ProviderOfferingRef {
                provider_id: "openrouter".into(),
                offering_id: "off-or-claude".into(),
            }),
            preferred_provider_id: "openrouter".into(),
        },
        &CompileOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(scoped.candidates.len(), 1);
    assert_eq!(
        scoped.candidates[0].offering["offering_id"],
        "off-or-claude"
    );
}

#[test]
fn cost_optimal_fallbacks_skip_multi_day_exhausted_credential_and_rank_healthy_supply() {
    let auth = traversal_authority();
    let now_s = 1_797_316_800.0_f64; // 2026-12-15T06:40:00Z
    let nine_days_later_s = 1_798_128_000.0_f64; // 2026-12-24T16:00:00Z
    let mut health = HealthTable::new(1024, 3600.0);
    // Circuit-break OpenAI credential for 9 full days (must NOT be capped at 24h ttl_seconds).
    health.record_unavailable_until(
        HealthTarget::new("credential", "k-oa-1", ""),
        "insufficient_quota",
        nine_days_later_s,
        now_s,
    );
    // 5 days later: OpenAI credential must STILL be unavailable!
    let five_days_later_s = now_s + 5.0 * 86_400.0;
    let opts = CompileOptions {
        required_capabilities: vec!["chat".into()],
        required_context: 100_000,
        now: five_days_later_s,
        ..Default::default()
    };
    let sel = NativeModelSelection {
        model: Some(ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-5".into(),
        }),
        provider_offering: None,
        preferred_provider_id: "openai".into(),
    };
    let fallbacks =
        compile_cost_optimal_fallbacks(&auth, &sel, &opts, Some(&mut health), &[], false).unwrap();
    assert_eq!(fallbacks.len(), 1);
    assert_eq!(fallbacks[0].score.provider_id, "openrouter");
    assert_eq!(fallbacks[0].model.as_ref().unwrap()["model_id"], "claude-4");

    // After exact reset time passes, credential recovers automatically.
    let after_reset_opts = CompileOptions {
        required_capabilities: vec!["chat".into()],
        required_context: 100_000,
        now: nine_days_later_s + 1.0,
        ..Default::default()
    };
    let same_model = compile_candidates(&auth, &sel, &after_reset_opts, Some(&mut health)).unwrap();
    assert!(
        same_model
            .candidates
            .iter()
            .any(|c| c.score.credential_id == "k-oa-1"),
        "credential should be admissible once exact upstream reset passes"
    );
}

#[test]
fn diversify_fallback_candidates_deprioritizes_failed_provider_and_interleaves_others() {
    let make_cand = |provider: &str, model: &str, tier: u8, qual: f64| -> CompiledCandidate {
        let mut score = make_score();
        score.provider_id = provider.into();
        score.channel_tier = tier;
        score.deployment_id = format!("d-{provider}-{model}");
        CompiledCandidate {
            model: Some(json!({
                "creator_id": "c",
                "model_id": model,
                "quality_rank": qual,
            })),
            provider: json!({"provider_id": provider}),
            provider_access: json!({}),
            offering: json!({"offering_id": format!("off-{provider}-{model}")}),
            deployment: json!({"deployment_id": format!("d-{provider}-{model}")}),
            connection: json!({}),
            credential: json!({}),
            score,
            selection_reasons: Vec::new(),
            codex_account_fingerprints: Vec::new(),
            subscription_account_id: String::new(),
        }
    };

    // A second deployment of the first model keeps the same turn even
    // when another model of that provider intervenes in rank order.
    let mut duplicate = make_cand("a", "first", 0, -0.0);
    duplicate.score.deployment_id = "second-deployment".into();
    let ranked = vec![
        make_cand("a", "first", 0, 0.0),
        make_cand("a", "next", 0, 0.0),
        make_cand("b", "first", 0, 0.0),
        make_cand("b", "different-quality", 0, 1.0),
        duplicate,
        make_cand("b", "last", 0, 0.0),
    ];
    let out = diversify_fallback_candidates(ranked, "", false);
    assert_eq!(
        out.iter()
            .map(|c| c.score.deployment_id.as_str())
            .collect::<Vec<_>>(),
        [
            "d-a-first",
            "second-deployment",
            "d-b-first",
            "d-a-next",
            "d-b-last",
            "d-b-different-quality"
        ]
    );

    let input = vec![
        make_cand("bailian_token_plan", "qwen-a", 0, 50.0),
        make_cand("bailian_token_plan", "qwen-b", 0, 50.0),
        make_cand("oauth_codex", "gpt-a", 0, 50.0),
        make_cand("oauth_codex", "gpt-b", 0, 50.0),
        make_cand("opencode_go", "ds-a", 0, 50.0),
        make_cand("sub_credit_codex", "gpt-credit", 1, 50.0),
    ];

    let out = diversify_fallback_candidates(input, "bailian_token_plan", true);
    let labels: Vec<String> = out
        .iter()
        .map(|c| {
            format!(
                "{}:{}",
                c.score.provider_id,
                c.model.as_ref().unwrap()["model_id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        labels,
        vec![
            "oauth_codex:gpt-a",
            "opencode_go:ds-a",
            "oauth_codex:gpt-b",
            "sub_credit_codex:gpt-credit",
            "bailian_token_plan:qwen-a",
            "bailian_token_plan:qwen-b",
        ]
    );
}

#[test]
fn oauth_codex_live_grants_authorize_gpt_6_3_astra_alongside_scoped_accounts() {
    let empty_rev: BTreeMap<(String, String, String), Value> = BTreeMap::new();
    // A live-reconciled `authorization.models` grant authorizes newly launched
    // models (e.g. `gpt-6.3-astra`) even when a historical `codex_account_grants`
    // map only recorded older models, while account-scoped entries still bind
    // their specific accounts and revocations remain enforced.
    let scoped_with_live_astra = json!({
        "credential_id": "k-codex",
        "kind": "oauth",
        "authorization": {
            "connection_ids": ["c-codex"],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                {"creator_id": "openai", "model_id": "gpt-6-luna"}
            ],
            "codex_account_grants": {
                "fp-account": [
                    {"creator_id": "openai", "model_id": "gpt-6-luna", "wire_model_id": "gpt-6-luna"}
                ]
            }
        }
    });
    assert_eq!(
        credential_authorization_val(
            &scoped_with_live_astra,
            "c-codex",
            Some(("openai", "gpt-6.3-astra")),
            "gpt-6.3-astra",
            &empty_rev
        )
        .unwrap(),
        (None, Vec::new())
    );
    assert_eq!(
        credential_authorization_val(
            &scoped_with_live_astra,
            "c-codex",
            Some(("openai", "gpt-6-luna")),
            "gpt-6-luna",
            &empty_rev
        )
        .unwrap(),
        (None, vec!["fp-account".to_owned()])
    );
    // Unlisted model stays denied.
    assert_eq!(
        credential_authorization_val(
            &scoped_with_live_astra,
            "c-codex",
            Some(("openai", "gpt-9-unlisted")),
            "gpt-9-unlisted",
            &empty_rev
        )
        .unwrap(),
        (Some("credential_model_denied".to_owned()), Vec::new())
    );

    // Both native oauth_codex (subscription) and sub_credit_codex (API key)
    // remain eligible for gpt-6.3-astra, with subscription tier ranked first.
    let authority = CompiledAuthority::from_normalized(json!({
        "revision": 5,
        "contract_version": "tofu.model-routing/v2",
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [
            {"creator_id": "openai", "model_id": "gpt-6.3-astra", "capabilities": ["text"], "context_window": 1050000, "quality_rank": 90},
            {"creator_id": "openai", "model_id": "gpt-6-luna", "capabilities": ["text"], "context_window": 1050000, "quality_rank": 80}
        ],
        "providers": [
            {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "owner"},
            {"provider_id": "sub_credit_codex", "name": "ChatGPT (Codex) API", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-codex", "provider_id": "oauth_codex", "enabled": true},
            {"provider_access_id": "pa-credit", "provider_id": "sub_credit_codex", "enabled": true}
        ],
        "connections": [
            {"connection_id": "c-codex", "provider_access_id": "pa-codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "priority": 10, "enabled": true},
            {"connection_id": "c-credit", "provider_access_id": "pa-credit", "base_url": "https://api.openai.com/v1", "protocol": "openai_responses", "priority": 10, "enabled": true}
        ],
        "credentials": [
            {
                "credential_id": "k-codex",
                "provider_access_id": "pa-codex",
                "kind": "oauth",
                "enabled": true,
                "secret_reference": "oauth_codex",
                "authorization": {
                    "connection_ids": ["c-codex"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}],
                    "codex_account_grants": {
                        "fp-account": [
                            {"creator_id": "openai", "model_id": "gpt-6.3-astra", "wire_model_id": "gpt-6.3-astra"},
                            {"creator_id": "openai", "model_id": "gpt-6-luna", "wire_model_id": "gpt-6-luna"}
                        ]
                    }
                }
            },
            {
                "credential_id": "k-credit",
                "provider_access_id": "pa-credit",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "mrs_credit",
                "authorization": {
                    "connection_ids": ["c-credit"],
                    "models": [
                        {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                        {"creator_id": "openai", "model_id": "gpt-6-luna"}
                    ]
                }
            }
        ],
        "offerings": [
            {"offering_id": "off-codex-astra", "provider_access_id": "pa-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 100},
            {"offering_id": "off-codex-luna", "provider_access_id": "pa-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6-luna"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 100},
            {"offering_id": "off-credit-astra", "provider_access_id": "pa-credit", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 100}
        ],
        "subscription_accounts": [
            {"account_id": "acct-luna", "provider": "codex", "subject_fingerprint": "fp-account", "is_default": true, "expires_at": 1900000000.0}
        ],
        "deployments": [
            {"deployment_id": "d-codex-astra", "offering_id": "off-codex-astra", "connection_id": "c-codex", "wire_model_id": "gpt-6.3-astra", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
            {"deployment_id": "d-codex-luna", "offering_id": "off-codex-luna", "connection_id": "c-codex", "wire_model_id": "gpt-6-luna", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
            {"deployment_id": "d-credit-astra", "offering_id": "off-credit-astra", "connection_id": "c-credit", "wire_model_id": "gpt-6.3-astra", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"}
        ]
    })).expect("compiled authority");
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        now: 1_800_000_000.0,
        ..Default::default()
    };
    let astra_sel = NativeModelSelection {
        model: Some(crate::domain::ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-6.3-astra".into(),
        }),
        provider_offering: None,
        preferred_provider_id: String::new(),
    };
    let out = traverse_candidates(&authority, &astra_sel, &opts, None).unwrap();
    assert_eq!(out.candidates.len(), 2, "{:?}", out.candidates);
    assert_eq!(out.candidates[0].score.provider_id, "oauth_codex");
    assert_eq!(out.candidates[1].score.provider_id, "sub_credit_codex");

    let luna_sel = NativeModelSelection {
        model: Some(crate::domain::ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-6-luna".into(),
        }),
        provider_offering: None,
        preferred_provider_id: String::new(),
    };
    let luna = traverse_candidates(&authority, &luna_sel, &opts, None).unwrap();
    assert_eq!(luna.candidates.len(), 1);
    assert_eq!(luna.candidates[0].score.provider_id, "oauth_codex");
    assert_eq!(luna.candidates[0].score.account_id, "acct-luna");
}

#[test]
fn cost_optimal_fallbacks_exclude_auxiliary_unverified_and_auto_admitted_when_owner_supply_exists()
{
    let authority = CompiledAuthority::from_normalized(json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [
            {"creator_id": "google", "name": "Google"},
            {"creator_id": "openai", "name": "OpenAI"},
            {"creator_id": "zhipu", "name": "Zhipu"}
        ],
        "models": [
            {"creator_id": "openai", "model_id": "gpt-5.4", "display_name": "GPT-5.4", "capabilities": ["text"], "context_window": 256_000, "quality_rank": 90.0},
            {"creator_id": "google", "model_id": "gemini-3.5-pro", "display_name": "Gemini 3.5 Pro", "capabilities": ["text"], "context_window": 1_000_000, "quality_rank": 85.0},
            {"creator_id": "zhipu", "model_id": "glm-5.3-fast", "display_name": "GLM-5.3 Fast", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0},
            {"creator_id": "google", "model_id": "gemini-2.5-computer-use-preview-10-2025", "display_name": "Computer Use", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0},
            {"creator_id": "openai", "model_id": "gpt-6-luna-decision", "display_name": "Decision", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0},
            {"creator_id": "zhipu", "model_id": "mystery-model", "display_name": "Mystery", "capabilities": ["text"], "context_window": 200_000, "quality_rank": 99.0, "metadata_provenance": "unverified"}
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-1", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c-1", "provider_access_id": "pa-1", "base_url": "https://api.example.com/v1", "protocol": "openai_chat", "enabled": true, "priority": 10}
        ],
        "credentials": [
            {
                "credential_id": "k-1",
                "provider_access_id": "pa-1",
                "kind": "api_key",
                "secret_reference": "s-1",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-1"],
                    "models": [
                        {"creator_id": "openai", "model_id": "gpt-5.4"},
                        {"creator_id": "google", "model_id": "gemini-3.5-pro"},
                        {"creator_id": "zhipu", "model_id": "glm-5.3-fast"},
                        {"creator_id": "google", "model_id": "gemini-2.5-computer-use-preview-10-2025"},
                        {"creator_id": "openai", "model_id": "gpt-6-luna-decision"},
                        {"creator_id": "zhipu", "model_id": "mystery-model"}
                    ]
                }
            }
        ],
        "offerings": [
            {"offering_id": "off-main", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5.4"}, "capabilities": ["text"], "context_window": 256_000, "enabled": true, "stale": false, "priority": 10},
            {"offering_id": "off-owner", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-pro"}, "capabilities": ["text"], "context_window": 1_000_000, "enabled": true, "enablement_source": "owner_explicit", "stale": false, "priority": 20},
            {"offering_id": "off-auto", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "glm-5.3-fast"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "enablement_source": "auto_admitted", "stale": false, "priority": 1},
            {"offering_id": "off-cu", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-2.5-computer-use-preview-10-2025"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 1},
            {"offering_id": "off-dec", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6-luna-decision"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 1},
            {"offering_id": "off-unv", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "mystery-model"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "metadata_provenance": "unverified", "stale": false, "priority": 1}
        ],
        "deployments": [
            {"deployment_id": "d-main", "offering_id": "off-main", "connection_id": "c-1", "wire_model_id": "gpt-5.4", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
            {"deployment_id": "d-owner", "offering_id": "off-owner", "connection_id": "c-1", "wire_model_id": "gemini-3.5-pro", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
            {"deployment_id": "d-auto", "offering_id": "off-auto", "connection_id": "c-1", "wire_model_id": "glm-5.3-fast", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
            {"deployment_id": "d-cu", "offering_id": "off-cu", "connection_id": "c-1", "wire_model_id": "gemini-2.5-computer-use-preview-10-2025", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
            {"deployment_id": "d-dec", "offering_id": "off-dec", "connection_id": "c-1", "wire_model_id": "gpt-6-luna-decision", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"},
            {"deployment_id": "d-unv", "offering_id": "off-unv", "connection_id": "c-1", "wire_model_id": "mystery-model", "priority": 10, "identity_confidence": "high", "probe_status": "unprobed"}
        ]
    })).expect("compiled authority");
    let failed = NativeModelSelection {
        model: Some(crate::domain::ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-5.4".into(),
        }),
        provider_offering: None,
        preferred_provider_id: String::new(),
    };
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        now: 1_800_000_000.0,
        ..Default::default()
    };
    let ranked =
        compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], false).unwrap();
    let ids: Vec<&str> = ranked
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(ids, vec!["gemini-3.5-pro"]);

    // Brand-new user safety: if the only remaining non-excluded fallback is
    // `auto_admitted` (excluding `gemini-3.5-pro`), failover still succeeds
    // on `glm-5.3-fast` while continuing to exclude auxiliary/unverified rows.
    let excluded_owner = [crate::domain::ModelRef {
        creator_id: "google".into(),
        model_id: "gemini-3.5-pro".into(),
    }];
    let only_auto =
        compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &excluded_owner, false)
            .unwrap();
    let auto_ids: Vec<&str> = only_auto
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(auto_ids, vec!["glm-5.3-fast"]);
}

#[test]
fn cost_optimal_fallbacks_prefer_newer_generation_over_cheaper_legacy_model_at_equal_quality() {
    // Reproduces the coordinator failover regression: when equal-quality_rank
    // Gemini models coexist on `sub_credit_antigravity`, general failover
    // (`prefer_cheap_fast = false`) must prefer current-generation models
    // (`gemini-4-neon`, `gemini-4-hydrogen`, `gemini-3.8-flash`) ahead of
    // cheaper legacy `gemini-3.5-flash-lite` (2026-05), while explicit
    // low-cost workloads (`prefer_cheap_fast = true`) still sort by lowest
    // price first and break equal-price ties toward the newer generation.
    let authority = CompiledAuthority::from_normalized(json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "google", "name": "Google"}
        ],
        "models": [
            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash 1214", "capabilities": ["text", "thinking", "cheap"], "context_window": 1_048_576, "quality_rank": 50.0},
            {"creator_id": "google", "model_id": "gemini-3.5-flash-lite", "display_name": "Gemini 3.5 Flash-Lite", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "quality_rank": 50.0},
            {"creator_id": "google", "model_id": "gemini-3.8-flash", "display_name": "Gemini 3.8 Flash", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "quality_rank": 50.0},
            {"creator_id": "google", "model_id": "gemini-4-hydrogen", "display_name": "Gemini 4 Hydrogen", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0},
            {"creator_id": "google", "model_id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0},
            {"creator_id": "google", "model_id": "gemini-future-preview", "display_name": "Gemini Future Preview", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0, "registration_metadata": {"release_date": "2026-12-20", "checked_at": "2026-12-20", "source_urls": ["https://ai.google.dev"]}}
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"},
            {"provider_id": "sub_credit_antigravity", "name": "Antigravity Credit", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa-ag", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c-oc", "provider_access_id": "pa-oc", "protocol": "openai_chat", "base_url": "https://opencode.ai/inference/go/openai/v1", "enabled": true, "priority": 100},
            {"connection_id": "c-ag", "provider_access_id": "pa-ag", "protocol": "openai_chat", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "enabled": true, "priority": 100}
        ],
        "credentials": [
            {
                "credential_id": "k-oc",
                "provider_access_id": "pa-oc",
                "kind": "api_key",
                "secret_reference": "s-oc",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oc"],
                    "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}]
                }
            },
            {
                "credential_id": "k-ag",
                "provider_access_id": "pa-ag",
                "kind": "api_key",
                "secret_reference": "s-ag",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-ag"],
                    "models": [
                        {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"},
                        {"creator_id": "google", "model_id": "gemini-3.8-flash"},
                        {"creator_id": "google", "model_id": "gemini-4-hydrogen"},
                        {"creator_id": "google", "model_id": "gemini-4-neon"},
                        {"creator_id": "google", "model_id": "gemini-future-preview"}
                    ]
                }
            }
        ],
        "offerings": [
            {"offering_id": "off-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
            {"offering_id": "off-35-lite", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"}, "capabilities": ["text", "thinking"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.30, "output": 2.49, "currency": "USD"}},
            {"offering_id": "off-38", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"}, "capabilities": ["text", "thinking"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}},
            {"offering_id": "off-4-h", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-hydrogen"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}},
            {"offering_id": "off-4-n", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-neon"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 3.00, "output": 15.00, "currency": "USD"}},
            {"offering_id": "off-fut", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-future-preview"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 4.00, "output": 20.00, "currency": "USD"}}
        ],
        "deployments": [
            {"deployment_id": "d-ds", "offering_id": "off-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-35-lite", "offering_id": "off-35-lite", "connection_id": "c-ag", "wire_model_id": "models/gemini-3.5-flash-lite", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-38", "offering_id": "off-38", "connection_id": "c-ag", "wire_model_id": "models/gemini-3.8-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-4-h", "offering_id": "off-4-h", "connection_id": "c-ag", "wire_model_id": "models/gemini-4-hydrogen", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-4-n", "offering_id": "off-4-n", "connection_id": "c-ag", "wire_model_id": "models/gemini-4-neon", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-fut", "offering_id": "off-fut", "connection_id": "c-ag", "wire_model_id": "models/gemini-future-preview", "priority": 100, "identity_confidence": "high", "probe_status": "passed"}
        ]
    })).expect("compiled authority");
    let failed = NativeModelSelection {
        model: Some(ModelRef {
            creator_id: "deepseek".into(),
            model_id: "deepseek-v4.1-flash-1214".into(),
        }),
        provider_offering: None,
        preferred_provider_id: "opencode_go".into(),
    };
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        now: 1_800_000_000.0,
        ..Default::default()
    };

    let general =
        compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], false).unwrap();
    let general_ids: Vec<&str> = general
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(
        general_ids,
        vec![
            "gemini-future-preview",
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-3.8-flash",
            "gemini-3.5-flash-lite",
        ]
    );

    let cheap =
        compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], true).unwrap();
    let cheap_ids: Vec<&str> = cheap
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    // Cheapest first, with equal-price tie ($9.00) broken toward the newer
    // release (`gemini-4-hydrogen` 2026-11-12 ahead of `gemini-3.8-flash` 2026-09).
    assert_eq!(
        cheap_ids,
        vec![
            "gemini-3.5-flash-lite",
            "gemini-4-hydrogen",
            "gemini-3.8-flash",
            "gemini-4-neon",
            "gemini-future-preview",
        ]
    );
}

#[test]
fn cost_optimal_fallbacks_treat_unpriced_as_unknown_prefer_cheaper_equal_peers_and_demote_speed_premium(
) {
    // Reproduces live project failover hitting unpriced/expensive `-fast`
    // models (`deepseek-v4.1-flash-fast`, `kimi-k3.1-pro-fast`) ahead of
    // cheaper standard peers:
    // 1. Missing `actual_pricing` falls back to `model.list_pricing`, and
    //    models with neither (and not `free_tier`) get `f64::INFINITY`
    //    instead of `$0.0`.
    // 2. Speed-premium variants (`-fast`, `-highspeed`) always sort behind
    //    healthy standard models even with higher `quality_rank`, lower
    //    latency, or on another provider during round-robin diversification,
    //    while staying available at the tail if every standard model fails.
    // 3. Equal-quality, equal-tier, equal-generation standard models rank
    //    strictly by lower known price ahead of latency, while xAI budget
    //    `grok-4.1-fast` is NOT falsely penalized as speed-premium.
    let authority = CompiledAuthority::from_normalized(json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "moonshot", "name": "Moonshot"},
            {"creator_id": "openai", "name": "OpenAI"},
            {"creator_id": "xai", "name": "xAI"}
        ],
        "models": [
            {
                "creator_id": "openai",
                "model_id": "gpt-primary",
                "capabilities": ["text"],
                "context_window": 200_000,
                "quality_rank": 90.0
            },
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash-fast",
                "capabilities": ["text"],
                "context_window": 1_000_000,
                "quality_rank": 99.0,
                "registration_metadata": {"release_date": "2026-12-14"}
            },
            {
                "creator_id": "moonshot",
                "model_id": "kimi-k2.7-code-highspeed",
                "capabilities": ["text"],
                "context_window": 262_144,
                "quality_rank": 95.0,
                "list_pricing": {"input": 0.95, "output": 8.0, "currency": "USD"},
                "registration_metadata": {"release_date": "2026-12-14"}
            },
            {
                "creator_id": "moonshot",
                "model_id": "peer-expensive",
                "capabilities": ["text"],
                "context_window": 200_000,
                "quality_rank": 50.0,
                "list_pricing": {"input": 5.0, "output": 25.0, "currency": "USD"},
                "registration_metadata": {"release_date": "2026-12-14"}
            },
            {
                "creator_id": "deepseek",
                "model_id": "peer-cheap",
                "capabilities": ["text"],
                "context_window": 200_000,
                "quality_rank": 50.0,
                "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"},
                "registration_metadata": {"release_date": "2026-12-14"}
            },
            {
                "creator_id": "deepseek",
                "model_id": "peer-unpriced",
                "capabilities": ["text"],
                "context_window": 200_000,
                "quality_rank": 50.0,
                "registration_metadata": {"release_date": "2026-12-14"}
            },
            {
                "creator_id": "xai",
                "model_id": "grok-4.1-fast",
                "capabilities": ["text"],
                "context_window": 200_000,
                "quality_rank": 50.0,
                "list_pricing": {"input": 0.20, "output": 0.50, "currency": "USD"},
                "registration_metadata": {"release_date": "2026-12-14"}
            }
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"},
            {"provider_id": "kimi_code", "name": "Kimi Code", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa-kc", "provider_id": "kimi_code", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "https://opencode.ai/v1", "protocol": "openai_chat", "enabled": true, "priority": 100},
            {"connection_id": "c-kc", "provider_access_id": "pa-kc", "base_url": "https://api.kimi.example/v1", "protocol": "openai_chat", "enabled": true, "priority": 100}
        ],
        "credentials": [
            {
                "credential_id": "k-oc",
                "provider_access_id": "pa-oc",
                "kind": "api_key",
                "secret_reference": "s-oc",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oc"],
                    "models": [
                        {"creator_id": "openai", "model_id": "gpt-primary"},
                        {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-fast"},
                        {"creator_id": "moonshot", "model_id": "peer-expensive"},
                        {"creator_id": "deepseek", "model_id": "peer-cheap"},
                        {"creator_id": "deepseek", "model_id": "peer-unpriced"},
                        {"creator_id": "xai", "model_id": "grok-4.1-fast"}
                    ]
                }
            },
            {
                "credential_id": "k-kc",
                "provider_access_id": "pa-kc",
                "kind": "api_key",
                "secret_reference": "s-kc",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-kc"],
                    "models": [
                        {"creator_id": "moonshot", "model_id": "kimi-k2.7-code-highspeed"}
                    ]
                }
            }
        ],
        "offerings": [
            {"offering_id": "off-prim", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-primary"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 100},
            {"offering_id": "off-ds-fast", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-fast"}, "capabilities": ["text"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 1, "latency_ms": 10.0},
            {"offering_id": "off-kimi-hs", "provider_access_id": "pa-kc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k2.7-code-highspeed"}, "capabilities": ["text"], "context_window": 262_144, "enabled": true, "stale": false, "priority": 1, "latency_ms": 20.0},
            {"offering_id": "off-exp", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "peer-expensive"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 10, "latency_ms": 50.0},
            {"offering_id": "off-cheap", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "peer-cheap"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 100, "latency_ms": 400.0},
            {"offering_id": "off-unp", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "peer-unpriced"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 1, "latency_ms": 5.0},
            {"offering_id": "off-grok", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "xai", "model_id": "grok-4.1-fast"}, "capabilities": ["text"], "context_window": 200_000, "enabled": true, "stale": false, "priority": 100, "latency_ms": 500.0}
        ],
        "deployments": [
            {"deployment_id": "d-prim", "offering_id": "off-prim", "connection_id": "c-oc", "wire_model_id": "gpt-primary", "priority": 100},
            {"deployment_id": "d-ds-fast", "offering_id": "off-ds-fast", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash-fast", "priority": 1},
            {"deployment_id": "d-kimi-hs", "offering_id": "off-kimi-hs", "connection_id": "c-kc", "wire_model_id": "kimi-k2.7-code-highspeed", "priority": 1},
            {"deployment_id": "d-exp", "offering_id": "off-exp", "connection_id": "c-oc", "wire_model_id": "peer-expensive", "priority": 10},
            {"deployment_id": "d-cheap", "offering_id": "off-cheap", "connection_id": "c-oc", "wire_model_id": "peer-cheap", "priority": 100},
            {"deployment_id": "d-unp", "offering_id": "off-unp", "connection_id": "c-oc", "wire_model_id": "peer-unpriced", "priority": 1},
            {"deployment_id": "d-grok", "offering_id": "off-grok", "connection_id": "c-oc", "wire_model_id": "grok-4.1-fast", "priority": 100}
        ]
    })).expect("compiled authority");
    let failed = NativeModelSelection {
        model: Some(ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-primary".into(),
        }),
        provider_offering: None,
        preferred_provider_id: String::new(),
    };
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        now: 1_800_000_000.0,
        ..Default::default()
    };

    let general =
        compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], false).unwrap();
    let general_ids: Vec<&str> = general
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    // Standard models sorted by known price (`grok-4.1-fast` $0.70 < `peer-cheap` $0.75
    // < `peer-expensive` $30.00 < `peer-unpriced` INFINITY), and BOTH speed-premium
    // variants (`deepseek-v4.1-flash-fast`, `kimi-k2.7-code-highspeed`) strictly at the
    // tail despite higher quality_rank, lower latency, and another provider.
    assert_eq!(
        general_ids,
        vec![
            "grok-4.1-fast",
            "peer-cheap",
            "peer-expensive",
            "peer-unpriced",
            "deepseek-v4.1-flash-fast",
            "kimi-k2.7-code-highspeed",
        ]
    );
    // Unpriced candidate reports `price_score = INFINITY` (serialized as `null`, never `0.0`).
    let unpriced = general
        .iter()
        .find(|c| {
            c.model
                .as_ref()
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str)
                == Some("peer-unpriced")
        })
        .unwrap();
    assert!(unpriced.score.price_score.is_infinite());
    assert!(unpriced.score.to_json_array()[8].is_null());

    // Cheap mode also demotes speed-premium and ranks priced cheaper models before unpriced.
    let cheap =
        compile_cost_optimal_fallbacks(&authority, &failed, &opts, None, &[], true).unwrap();
    let cheap_ids: Vec<&str> = cheap
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(
        cheap_ids,
        vec![
            "grok-4.1-fast",
            "peer-cheap",
            "peer-expensive",
            "peer-unpriced",
            "kimi-k2.7-code-highspeed",
            "deepseek-v4.1-flash-fast",
        ]
    );

    // `compile_fallbacks` (OpenAI-compat `/v1/*`) also keeps standard models ahead of
    // speed-premium variants and prefers cheaper priced peers at equal quality.
    let compat = compile_fallbacks(&authority, &failed, &opts, None, "", &[]).unwrap();
    let compat_ids: Vec<&str> = compat
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(
        compat_ids,
        vec![
            "grok-4.1-fast",
            "peer-cheap",
            "peer-expensive",
            "peer-unpriced",
            "deepseek-v4.1-flash-fast",
            "kimi-k2.7-code-highspeed",
        ]
    );
}

#[test]
fn intelligence_fallbacks_demote_superseded_and_pareto_dominated_gemini_35_flash_across_goals_and_diversification(
) {
    let now = 1_800_000_000.0;
    let aa = AaCapabilitySnapshot::from_rows(
        vec![
            json!({
                "aa_slug": "gemini-4-neon",
                "aa_name": "Gemini 4 Neon",
                "aa_creator": "Google",
                "intelligence": 59.0,
                "release_date": "2026-11-12"
            }),
            json!({
                "aa_slug": "gemini-helium",
                "aa_name": "Gemini Helium",
                "aa_creator": "Google",
                "intelligence": 55.0,
                "release_date": "2026-12-18"
            }),
            json!({
                "aa_slug": "gpt-6-2-sol",
                "aa_name": "GPT-6.2 Sol",
                "aa_creator": "OpenAI",
                "intelligence": 54.0,
                "release_date": "2026-11-15"
            }),
            json!({
                "aa_slug": "kimi-k3-2-flash",
                "aa_name": "Kimi K3.2 Flash",
                "aa_creator": "Moonshot AI",
                "intelligence": 43.0,
                "release_date": "2026-12-21"
            }),
            json!({
                "aa_slug": "deepseek-v4-1-flash-1214",
                "aa_name": "DeepSeek V4.1 Flash 1214",
                "aa_creator": "DeepSeek",
                "intelligence": 38.0,
                "release_date": "2026-12-14"
            }),
            json!({
                "aa_slug": "muse-ember-1-1",
                "aa_name": "Muse Ember 1.1",
                "aa_creator": "Meta",
                "intelligence": 37.0,
                "release_date": "2026-12-08"
            }),
        ],
        now,
    );

    let authority = CompiledAuthority::from_normalized(json!({
        "revision": 1,
        "contract_version": "tofu.model-routing/v2",
        "creators": [
            {"creator_id": "openai", "name": "OpenAI"},
            {"creator_id": "google", "name": "Google"},
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "meta", "name": "Meta"},
            {"creator_id": "moonshot", "name": "Moonshot"}
        ],
        "models": [
            {"creator_id": "openai", "model_id": "gpt-6.3-astra", "capabilities": ["text"], "context_window": 400_000, "quality_rank": 90.0, "list_pricing": {"input": 8.0, "output": 40.0, "currency": "USD"}, "registration_metadata": {"release_date": "2026-11-15"}},
            {"creator_id": "openai", "model_id": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol", "capabilities": ["text"], "context_window": 400_000, "quality_rank": 50.0, "list_pricing": {"input": 2.0, "output": 10.0, "currency": "USD"}, "registration_metadata": {"release_date": "2026-11-15"}},
            {"creator_id": "google", "model_id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "capabilities": ["text"], "context_window": 1_048_576, "quality_rank": 50.0, "list_pricing": {"input": 3.0, "output": 15.0, "currency": "USD"}, "registration_metadata": {"release_date": "2026-11-12"}},
            {"creator_id": "google", "model_id": "gemini-helium", "display_name": "Gemini Helium", "capabilities": ["text"], "context_window": 1_048_576, "quality_rank": 50.0, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-18"}},
            {"creator_id": "google", "model_id": "gemini-3.8-flash", "display_name": "Gemini 3.8 Flash", "capabilities": ["text"], "context_window": 1_000_000, "quality_rank": 50.0, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}, "registration_metadata": {"release_date": "2026-09-02"}},
            {"creator_id": "google", "model_id": "gemini-3.5-flash", "display_name": "Gemini 3.5 Flash", "capabilities": ["text"], "context_window": 1_048_576, "quality_rank": 90.0, "list_pricing": {"input": 1.49, "output": 8.95, "currency": "USD"}, "registration_metadata": {"release_date": "2026-05-19"}},
            {"creator_id": "moonshot", "model_id": "kimi-k3.2-flash", "display_name": "Kimi K3.2 Flash", "capabilities": ["text"], "context_window": 262_144, "quality_rank": 50.0, "list_pricing": {"input": 0.30, "output": 1.20, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-21"}},
            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash 1214", "capabilities": ["text"], "context_window": 131_072, "quality_rank": 50.0, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-14"}},
            {"creator_id": "meta", "model_id": "muse-ember-1.1", "display_name": "Muse Ember 1.1", "capabilities": ["text"], "context_window": 131_072, "quality_rank": 50.0, "list_pricing": {"input": 0.07, "output": 0.35, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-08"}}
        ],
        "providers": [
            {"provider_id": "openai_byo", "name": "OpenAI", "scope": "public"},
            {"provider_id": "google_direct", "name": "Google", "scope": "public"},
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oai", "provider_id": "openai_byo", "enabled": true},
            {"provider_access_id": "pa-gem", "provider_id": "google_direct", "enabled": true},
            {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true}
        ],
        "connections": [
            {"connection_id": "c-oai", "provider_access_id": "pa-oai", "base_url": "https://api.openai.com/v1", "protocol": "openai", "priority": 10, "enabled": true},
            {"connection_id": "c-gem", "provider_access_id": "pa-gem", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "protocol": "openai", "priority": 10, "enabled": true},
            {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "https://opencode.ai/v1", "protocol": "openai", "priority": 10, "enabled": true}
        ],
        "credentials": [
            {
                "credential_id": "k-oai",
                "provider_access_id": "pa-oai",
                "kind": "api_key",
                "secret_reference": "s-oai",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oai"],
                    "models": [
                        {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                        {"creator_id": "openai", "model_id": "gpt-6.2-sol"}
                    ]
                }
            },
            {
                "credential_id": "k-gem",
                "provider_access_id": "pa-gem",
                "kind": "api_key",
                "secret_reference": "s-gem",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-gem"],
                    "models": [
                        {"creator_id": "google", "model_id": "gemini-4-neon"},
                        {"creator_id": "google", "model_id": "gemini-helium"},
                        {"creator_id": "google", "model_id": "gemini-3.8-flash"},
                        {"creator_id": "google", "model_id": "gemini-3.5-flash"}
                    ]
                }
            },
            {
                "credential_id": "k-oc",
                "provider_access_id": "pa-oc",
                "kind": "api_key",
                "secret_reference": "s-oc",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oc"],
                    "models": [
                        {"creator_id": "moonshot", "model_id": "kimi-k3.2-flash"},
                        {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                        {"creator_id": "meta", "model_id": "muse-ember-1.1"}
                    ]
                }
            }
        ],
        "offerings": [
            {"offering_id": "o-astra", "provider_access_id": "pa-oai", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 400_000, "enabled": true, "stale": false, "priority": 10},
            {"offering_id": "o-sol", "provider_access_id": "pa-oai", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.2-sol"}, "capabilities": ["text"], "context_window": 400_000, "enabled": true, "stale": false, "priority": 10},
            {"offering_id": "o-neon", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-neon"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 10},
            {"offering_id": "o-helium", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-helium"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 10},
            {"offering_id": "o-38", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"}, "capabilities": ["text"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 20},
            {"offering_id": "o-35", "provider_access_id": "pa-gem", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 1},
            {"offering_id": "o-kimi", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k3.2-flash"}, "capabilities": ["text"], "context_window": 262_144, "enabled": true, "stale": false, "priority": 30},
            {"offering_id": "o-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "context_window": 131_072, "enabled": true, "stale": false, "priority": 30},
            {"offering_id": "o-muse", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"}, "capabilities": ["text"], "context_window": 131_072, "enabled": true, "stale": false, "priority": 30}
        ],
        "deployments": [
            {"deployment_id": "d-astra", "offering_id": "o-astra", "connection_id": "c-oai", "wire_model_id": "gpt-6.3-astra", "priority": 10},
            {"deployment_id": "d-sol", "offering_id": "o-sol", "connection_id": "c-oai", "wire_model_id": "gpt-6.2-sol", "priority": 10},
            {"deployment_id": "d-neon", "offering_id": "o-neon", "connection_id": "c-gem", "wire_model_id": "gemini-4-neon", "priority": 10},
            {"deployment_id": "d-helium", "offering_id": "o-helium", "connection_id": "c-gem", "wire_model_id": "gemini-helium", "priority": 10},
            {"deployment_id": "d-38", "offering_id": "o-38", "connection_id": "c-gem", "wire_model_id": "gemini-3.8-flash", "priority": 20},
            {"deployment_id": "d-35", "offering_id": "o-35", "connection_id": "c-gem", "wire_model_id": "gemini-3.5-flash", "priority": 1},
            {"deployment_id": "d-kimi", "offering_id": "o-kimi", "connection_id": "c-oc", "wire_model_id": "kimi-k3.2-flash", "priority": 30},
            {"deployment_id": "d-ds", "offering_id": "o-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash-1214", "priority": 30},
            {"deployment_id": "d-muse", "offering_id": "o-muse", "connection_id": "c-oc", "wire_model_id": "muse-ember-1.1", "priority": 30}
        ]
    })).expect("compiled authority");

    let failed = NativeModelSelection {
        model: Some(ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-6.3-astra".into(),
        }),
        provider_offering: None,
        preferred_provider_id: String::new(),
    };
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        now,
        ..Default::default()
    };

    // 1. QualityFirst: AA-scored frontier models strictly lead in AA order
    //    (including `gpt-6.2-sol` ahead of cheaper `muse-ember-1.1`), while
    //    `gemini-3.8-flash` precedes superseded `gemini-3.5-flash` despite
    //    `gemini-3.5-flash` having placeholder `quality_rank: 90.0`.
    let quality = compile_cost_optimal_fallbacks_with_intelligence(
        &authority,
        &failed,
        &opts,
        None,
        &[],
        false,
        Some(&aa),
    )
    .unwrap();
    let quality_ids: Vec<&str> = quality
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(
        quality_ids,
        vec![
            "gemini-4-neon",
            "gemini-helium",
            "gpt-6.2-sol",
            "kimi-k3.2-flash",
            "deepseek-v4.1-flash-1214",
            "muse-ember-1.1",
            "gemini-3.8-flash",
            "gemini-3.5-flash",
        ]
    );

    // 2. ValueFirst: Pareto-frontier bargain models (`muse-ember-1.1`,
    //    `deepseek-v4.1-flash-1214`, `kimi-k3.2-flash`) strictly precede
    //    dominated/superseded legacy models, with `gemini-3.5-flash` last.
    let value = compile_cost_optimal_fallbacks_with_intelligence(
        &authority,
        &failed,
        &opts,
        None,
        &[],
        true,
        Some(&aa),
    )
    .unwrap();
    let value_ids: Vec<&str> = value
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(value_ids[0], "muse-ember-1.1");
    assert_eq!(value_ids[1], "deepseek-v4.1-flash-1214");
    assert_eq!(value_ids[2], "kimi-k3.2-flash");
    let pos_38 = value_ids
        .iter()
        .position(|&m| m == "gemini-3.8-flash")
        .unwrap();
    let pos_35 = value_ids
        .iter()
        .position(|&m| m == "gemini-3.5-flash")
        .unwrap();
    assert!(
        pos_38 < pos_35,
        "3.8-flash must precede 3.5-flash: {value_ids:?}"
    );
    assert_eq!(value_ids.last().copied(), Some("gemini-3.5-flash"));

    // 3. Offline (no AA cache): `gemini-3.8-flash` (SI 1_000_000) still
    //    supersedes `gemini-3.5-flash` (IEC 1_048_576) on lineage alone.
    let only_flash_excluded = vec![
        ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-6.2-sol".into(),
        },
        ModelRef {
            creator_id: "google".into(),
            model_id: "gemini-4-neon".into(),
        },
        ModelRef {
            creator_id: "google".into(),
            model_id: "gemini-helium".into(),
        },
        ModelRef {
            creator_id: "moonshot".into(),
            model_id: "kimi-k3.2-flash".into(),
        },
        ModelRef {
            creator_id: "deepseek".into(),
            model_id: "deepseek-v4.1-flash-1214".into(),
        },
        ModelRef {
            creator_id: "meta".into(),
            model_id: "muse-ember-1.1".into(),
        },
    ];
    let offline = compile_cost_optimal_fallbacks_with_intelligence(
        &authority,
        &failed,
        &opts,
        None,
        &only_flash_excluded,
        false,
        None,
    )
    .unwrap();
    let offline_ids: Vec<&str> = offline
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(offline_ids, vec!["gemini-3.8-flash", "gemini-3.5-flash"]);

    // 4. `/v1/*` fallback diversification keeps frontier models ahead of
    //    dominated/superseded legacy models while deprioritizing failed provider.
    let compat = compile_fallbacks_with_intelligence(
        &authority,
        &failed,
        &opts,
        None,
        "openai_byo",
        &[],
        Some(&aa),
    )
    .unwrap();
    let diversified = diversify_fallback_candidates_with_intelligence(
        compat,
        "openai_byo",
        CapabilityGoal::QualityFirst,
        Some(&aa),
        now,
    );
    let div_ids: Vec<&str> = diversified
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    let div_pos_muse = div_ids.iter().position(|&m| m == "muse-ember-1.1").unwrap();
    let div_pos_38 = div_ids
        .iter()
        .position(|&m| m == "gemini-3.8-flash")
        .unwrap();
    let div_pos_35 = div_ids
        .iter()
        .position(|&m| m == "gemini-3.5-flash")
        .unwrap();
    assert!(
        div_pos_muse < div_pos_38 && div_pos_38 < div_pos_35,
        "got {div_ids:?}"
    );

    // 5. Graceful last-resort fallback: if every newer/stronger model is
    //    excluded, `gemini-3.5-flash` is still returned instead of failing.
    let mut all_newer = only_flash_excluded;
    all_newer.push(ModelRef {
        creator_id: "google".into(),
        model_id: "gemini-3.8-flash".into(),
    });
    let last_resort = compile_cost_optimal_fallbacks_with_intelligence(
        &authority,
        &failed,
        &opts,
        None,
        &all_newer,
        false,
        Some(&aa),
    )
    .unwrap();
    let last_ids: Vec<&str> = last_resort
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(last_ids, vec!["gemini-3.5-flash"]);
}

#[test]
fn subscription_zero_actual_pricing_resolves_list_pricing_under_value_first_failover() {
    let authority = CompiledAuthority::from_normalized(json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "openai", "name": "OpenAI"},
            {"creator_id": "google", "name": "Google"},
        ],
        "models": [
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash-1214",
                "display_name": "DeepSeek V4.1 Flash",
                "capabilities": ["text", "thinking", "cheap"],
                "context_window": 1_048_576,
                "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"},
            },
            {
                "creator_id": "openai",
                "model_id": "gpt-6.3-astra",
                "display_name": "GPT-6.3 Astra",
                "capabilities": ["text", "thinking"],
                "context_window": 1_050_000,
                "list_pricing": {"input": 10.0, "output": 30.0, "currency": "USD"},
            },
            {
                "creator_id": "google",
                "model_id": "gemini-3.8-flash",
                "display_name": "Gemini 3.8 Flash",
                "capabilities": ["text", "thinking", "cheap"],
                "context_window": 1_048_576,
                "list_pricing": {"input": 0.30, "output": 2.50, "currency": "USD"},
            },
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"},
            {"provider_id": "oauth_codex", "name": "Codex", "scope": "owner"},
            {"provider_id": "google_byo", "name": "Google API", "scope": "public"},
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa-cx", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa-g", "provider_id": "google_byo", "enabled": true, "quota_policy": {}},
        ],
        "connections": [
            {"connection_id": "c-oc", "provider_access_id": "pa-oc", "protocol": "openai_chat", "base_url": "https://opencode.ai/v1", "enabled": true, "priority": 100},
            {"connection_id": "c-cx", "provider_access_id": "pa-cx", "protocol": "openai_responses", "base_url": "https://chatgpt.com/backend-api/codex", "enabled": true, "priority": 100},
            {"connection_id": "c-g", "provider_access_id": "pa-g", "protocol": "openai_chat", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "enabled": true, "priority": 100},
        ],
        "credentials": [
            {
                "credential_id": "k-oc",
                "provider_access_id": "pa-oc",
                "kind": "local_identity",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oc"],
                    "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}],
                },
            },
            {
                "credential_id": "k-cx",
                "provider_access_id": "pa-cx",
                "kind": "local_identity",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-cx"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}],
                },
            },
            {
                "credential_id": "k-g",
                "provider_access_id": "pa-g",
                "kind": "local_identity",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-g"],
                    "models": [{"creator_id": "google", "model_id": "gemini-3.8-flash"}],
                },
            },
        ],
        "offerings": [
            {
                "offering_id": "o-ds",
                "provider_access_id": "pa-oc",
                "identity_state": "confirmed",
                "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                "capabilities": ["text", "thinking", "cheap"],
                "context_window": 1_048_576,
                "enabled": true,
                "stale": false,
                "priority": 100,
                "actual_pricing": {"input": 0.0, "output": 0.0, "currency": "USD"},
            },
            {
                "offering_id": "o-astra",
                "provider_access_id": "pa-cx",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                "capabilities": ["text", "thinking"],
                "context_window": 1_050_000,
                "enabled": true,
                "stale": false,
                "priority": 100,
                "actual_pricing": {"input": 0.0, "output": 0.0, "currency": "USD"},
            },
            {
                "offering_id": "o-flash",
                "provider_access_id": "pa-g",
                "identity_state": "confirmed",
                "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"},
                "capabilities": ["text", "thinking", "cheap"],
                "context_window": 1_048_576,
                "enabled": true,
                "stale": false,
                "priority": 100,
                "actual_pricing": {"input": 0.30, "output": 2.50, "currency": "USD"},
            },
        ],
        "deployments": [
            {"deployment_id": "d-ds", "offering_id": "o-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-astra", "offering_id": "o-astra", "connection_id": "c-cx", "wire_model_id": "gpt-6.3-astra", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-flash", "offering_id": "o-flash", "connection_id": "c-g", "wire_model_id": "gemini-3.8-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
        ],
    }))
    .unwrap();

    // Direct helper checks: paid subscription `$0` actual_pricing must resolve list_pricing ($40 sum / $13 weighted),
    // while explicit `free_tier: true` keeps `$0.0`.
    let astra_off = authority
        .offerings_by_model
        .get(&ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-6.3-astra".into(),
        })
        .unwrap()[0]
        .as_object()
        .unwrap();
    let astra_model = authority
        .models
        .get(&ModelRef {
            creator_id: "openai".into(),
            model_id: "gpt-6.3-astra".into(),
        })
        .unwrap();
    assert!(
        effective_candidate_price(astra_off, Some(astra_model)).unwrap() > 10.0,
        "subscription $0 actual_pricing must not hide positive list_pricing"
    );
    assert!(
        crate::capability_rank::extract_weighted_usd_price(
            Some(astra_off),
            astra_model.as_object()
        )
        .unwrap()
            > 10.0,
        "weighted subscription price must resolve positive list_pricing"
    );
    let mut free_off = astra_off.clone();
    free_off.insert("free_tier".into(), json!(true));
    assert_eq!(
        effective_candidate_price(&free_off, Some(astra_model)).unwrap(),
        0.0
    );
    assert_eq!(
        crate::capability_rank::extract_weighted_usd_price(
            Some(&free_off),
            astra_model.as_object()
        ),
        Some(0.0)
    );

    // Under ValueFirst (`prefer_cheap_fast = true`, used by Watchdog / bulk_free / compaction),
    // genuinely cheap `gemini-3.8-flash` must rank strictly ahead of `$0`-subscription `gpt-6.3-astra`
    // even when `gpt-6.3-astra` has higher AA intelligence!
    let now = 1_800_000_000.0;
    let aa = crate::capability_rank::AaCapabilitySnapshot::from_rows(
        vec![
            json!({"id": "aa-1", "slug": "gpt-6-3-astra", "name": "GPT-6.3 Astra", "creator": "OpenAI", "evaluations": {"artificial_analysis_intelligence_index": 92.0}}),
            json!({"id": "aa-2", "slug": "gemini-3-8-flash", "name": "Gemini 3.8 Flash", "creator": "Google", "evaluations": {"artificial_analysis_intelligence_index": 74.0}}),
        ],
        now - 60.0,
    );
    let failed = NativeModelSelection {
        model: Some(ModelRef {
            creator_id: "deepseek".into(),
            model_id: "deepseek-v4.1-flash-1214".into(),
        }),
        provider_offering: None,
        preferred_provider_id: "opencode_go".into(),
    };
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        now,
        ..Default::default()
    };
    let value_ranked = compile_cost_optimal_fallbacks_with_intelligence(
        &authority,
        &failed,
        &opts,
        None,
        &[],
        true,
        Some(&aa),
    )
    .unwrap();
    let value_ids: Vec<&str> = value_ranked
        .iter()
        .filter_map(|c| c.model.as_ref()?.get("model_id")?.as_str())
        .collect();
    assert_eq!(
        value_ids,
        vec!["gemini-3.8-flash", "gpt-6.3-astra"],
        "ValueFirst must rank cheap flash ahead of $0-override subscription flagship: {value_ids:?}"
    );
}
