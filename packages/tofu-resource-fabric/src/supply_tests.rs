use super::*;

fn unit(id: &str, tier: SupplyTier) -> SupplyUnit {
    SupplyUnit {
        id: id.into(),
        label: id.into(),
        provider: id.into(),
        tier,
        runtime: None,
        model_id: Some(id.into()),
        family: None,
        local_only: tier == SupplyTier::LocalHosted,
        enabled: true,
        resets_at_ms: None,
        expires_at_ms: None,
        used_percent: None,
        unit_cost_usd_per_mtok: None,
    }
}

#[test]
fn free_first_ranks_free_then_local_then_soonest_expiring_then_credit_then_byo() {
    let now = 1_000_000;
    let mut exp_late = unit("sub-late", SupplyTier::ExpiringQuota);
    exp_late.resets_at_ms = Some(now + 7_200_000);
    let mut exp_soon = unit("sub-soon", SupplyTier::ExpiringQuota);
    exp_soon.resets_at_ms = Some(now + 1_800_000);
    let units = vec![
        unit("byo", SupplyTier::PaidByo),
        exp_late,
        unit("credit", SupplyTier::CompanionCredit),
        exp_soon,
        unit("local-4090", SupplyTier::LocalHosted),
        unit("opencode-free", SupplyTier::Free),
    ];
    let plan = plan_supply(
        &units,
        WorkClass::BulkFree,
        ResourceStrategy::FreeFirst,
        None,
        &SupplyHealthLedger::default(),
        now,
    );
    let ordered: Vec<&str> = plan
        .primary
        .iter()
        .chain(plan.fallbacks.iter())
        .map(|u| u.id.as_str())
        .collect();
    assert_eq!(
        ordered,
        vec![
            "opencode-free",
            "local-4090",
            "sub-soon",
            "sub-late",
            "credit",
            "byo"
        ]
    );
}

#[test]
fn circuit_breaker_rotates_around_failed_free_model_and_recovers_after_cooldown_or_success() {
    let now = 1_700_000_000_000;
    let mut ledger = SupplyHealthLedger::default();
    let rec = ledger.record_failure(
        "opencode:model-a",
        SupplyFailureClass::RateLimited,
        "429 Too Many Requests",
        None,
        now,
    );
    assert_eq!(rec.status, SupplyHealthStatus::Cooled);
    assert_eq!(rec.cooled_until_ms, Some(now + 5_000));
    assert!(!ledger.is_admissible("opencode:model-a", now + 1_000));
    assert!(ledger.is_admissible("opencode:model-a", now + 5_000));

    let units = vec![
        unit("opencode:model-a", SupplyTier::Free),
        unit("opencode:model-b", SupplyTier::Free),
        unit("codex", SupplyTier::Subscription),
    ];
    let plan = plan_supply(
        &units,
        WorkClass::BulkFree,
        ResourceStrategy::FreeFirst,
        None,
        &ledger,
        now + 1_000,
    );
    assert_eq!(plan.primary.as_ref().unwrap().id, "opencode:model-b");
    assert_eq!(plan.fallbacks[0].id, "codex");
    assert_eq!(plan.skipped_unhealthy, vec!["opencode:model-a"]);

    ledger.record_success("opencode:model-a", now + 5_100);
    assert!(ledger.is_admissible("opencode:model-a", now + 5_100));
    assert_eq!(ledger.entries["opencode:model-a"].consecutive_failures, 0);
}

#[test]
fn local_private_strictly_excludes_external_free_or_paid_models() {
    let units = vec![
        unit("opencode-free", SupplyTier::Free),
        unit("byo", SupplyTier::PaidByo),
        unit("ollama-qwen", SupplyTier::LocalHosted),
    ];
    let plan = plan_supply(
        &units,
        WorkClass::LocalPrivate,
        ResourceStrategy::FreeFirst,
        None,
        &SupplyHealthLedger::default(),
        1_000,
    );
    assert_eq!(plan.primary.as_ref().unwrap().id, "ollama-qwen");
    assert!(plan.fallbacks.is_empty());
}

#[test]
fn independent_review_prefers_different_model_family() {
    let mut same = unit("sub-claude", SupplyTier::Subscription);
    same.family = Some("anthropic".into());
    let mut diff = unit("sub-codex", SupplyTier::Subscription);
    diff.family = Some("openai".into());
    let plan = plan_supply(
        &[same, diff],
        WorkClass::IndependentReview,
        ResourceStrategy::Balanced,
        Some("anthropic"),
        &SupplyHealthLedger::default(),
        1_000,
    );
    assert_eq!(plan.primary.as_ref().unwrap().id, "sub-codex");
}

#[test]
fn failure_classification_separates_auth_quota_rate_limit_and_removal() {
    assert_eq!(
        classify_supply_failure("external_runtime_model_unavailable", "not in catalog", None),
        SupplyFailureClass::ModelRemoved
    );
    assert_eq!(
        classify_supply_failure("err", "HTTP 429 rate limit exceeded", Some(429)),
        SupplyFailureClass::RateLimited
    );
    assert_eq!(
        classify_supply_failure("err", "insufficient_quota", Some(402)),
        SupplyFailureClass::QuotaExhausted
    );
    assert_eq!(
        classify_supply_failure("external_runtime_admission_required", "denied", None),
        SupplyFailureClass::AuthOrPolicy
    );
    assert_eq!(
        classify_supply_failure(
            "go_limit_exceeded",
            "OpenCode Go 用量已达上限（预计 4 天 16 小时后重置）。",
            None,
        ),
        SupplyFailureClass::QuotaExhausted
    );
    assert_eq!(
        classify_supply_failure(
            "budget_limit_exceeded",
            "OpenCode Console 预算已用完。",
            None
        ),
        SupplyFailureClass::QuotaExhausted
    );
    assert_eq!(
        classify_supply_failure("free_limit_exceeded", "OpenCode 免费额度已用完。", None),
        SupplyFailureClass::QuotaExhausted
    );
    assert_eq!(
        classify_supply_failure("opencode_login_required", "本机登录已失效。", None),
        SupplyFailureClass::AuthOrPolicy
    );
    assert!(!SupplyFailureClass::AuthOrPolicy.allows_automatic_failover());
    assert!(SupplyFailureClass::RateLimited.allows_automatic_failover());
}

#[test]
fn http_429_with_insufficient_quota_classifies_as_quota_exhausted_not_rate_limited() {
    let bailian_body = r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
    assert_eq!(
        classify_supply_failure("insufficient_quota", bailian_body, Some(429)),
        SupplyFailureClass::QuotaExhausted
    );
    assert_eq!(
        classify_supply_failure("ratelimit", bailian_body, Some(429)),
        SupplyFailureClass::QuotaExhausted
    );
    let spend_rate = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your spend-based rate limit. Your spending rate has exceeded the allowed limit for your account's billing history and tier. Please reduce the rate of your requests or wait before retrying."}}]"#;
    assert_eq!(
        classify_supply_failure("err", spend_rate, Some(429)),
        SupplyFailureClass::RateLimited
    );
    let rpm_quota = "Quota exceeded for quota metric 'Generate Content API requests per minute'";
    assert_eq!(
        classify_supply_failure("err", rpm_quota, Some(429)),
        SupplyFailureClass::RateLimited
    );
    let temp_spend_cap = "Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying.";
    assert_eq!(
        classify_supply_failure("err", temp_spend_cap, Some(429)),
        SupplyFailureClass::RateLimited
    );
    assert_eq!(
        classify_supply_failure("err", temp_spend_cap, None),
        SupplyFailureClass::RateLimited
    );
    let temp_usage_limit = "Your project is temporarily rate-limited to prevent exceeding its monthly usage limit. Please wait before retrying.";
    assert_eq!(
        classify_supply_failure("err", temp_usage_limit, Some(429)),
        SupplyFailureClass::RateLimited
    );
}

#[test]
fn quota_exhausted_exact_reset_timestamp_circuits_until_exact_reset_time() {
    let mut ledger = SupplyHealthLedger::default();
    let now_ms: i64 = 1_797_316_800_000; // 2026-12-15T06:40:00Z
    let reset_at_ms: i64 = 1_798_128_000_000; // 2026-12-24T16:00:00Z
    let rec = ledger.record_quota_exhausted_until(
        "cred:bailian_token_plan:cred-1",
        "token-plan 1-month quota exhausted",
        Some(reset_at_ms),
        now_ms,
    );
    assert_eq!(rec.status, SupplyHealthStatus::Exhausted);
    assert_eq!(rec.cooled_until_ms, Some(reset_at_ms));
    assert!(!ledger.is_admissible("cred:bailian_token_plan:cred-1", now_ms + 3_600_000));
    assert!(!ledger.is_admissible("cred:bailian_token_plan:cred-1", reset_at_ms - 1));
    assert!(ledger.is_admissible("cred:bailian_token_plan:cred-1", reset_at_ms));
}

#[test]
fn is_local_hosted_provider_excludes_local_cli_subscriptions_and_url_prefix_bypasses() {
    assert!(!is_local_hosted_provider("local_cli:antigravity", None));
    assert!(!is_local_hosted_provider("local_cli:opencode", None));
    assert!(!is_local_hosted_provider(" local_cli:antigravity ", None));
    assert!(!is_local_hosted_provider(
        "LOCAL_CLI:Antigravity",
        Some("http://127.0.0.1:8080"),
    ));
    assert!(is_local_hosted_provider("local_ollama", None));
    assert!(is_local_hosted_provider("ollama", None));
    assert!(is_local_hosted_provider("auto_vllm_8000", None));
    assert!(is_local_hosted_provider(
        "custom_node",
        Some("http://127.0.0.1:11434"),
    ));
    assert!(is_local_hosted_provider(
        "custom_node",
        Some("https://localhost:8443/v1"),
    ));
    assert!(is_local_hosted_provider(
        "custom_node",
        Some("https://[::1]:8000/v1"),
    ));
    assert!(is_local_hosted_provider(
        "custom_node",
        Some("http://172.16.0.10:8000/v1"),
    ));
    assert!(is_local_hosted_provider(
        "custom_node",
        Some("https://[fd00::1]:8000/v1"),
    ));
    // Prefix & userinfo bypasses MUST be rejected.
    assert!(!is_local_hosted_provider(
        "custom_node",
        Some("http://localhost.evil.com/v1"),
    ));
    assert!(!is_local_hosted_provider(
        "custom_node",
        Some("http://127.0.0.1.evil.com/v1"),
    ));
    assert!(!is_local_hosted_provider(
        "custom_node",
        Some("http://localhost@evil.com/v1"),
    ));
    assert!(!is_local_hosted_provider(
        "custom_node",
        Some("http://127.0.0.1@evil.com/v1"),
    ));
    assert!(!is_local_hosted_provider(
        "custom_node",
        Some("http://user:pass@localhost:11434/v1"),
    ));
    assert!(!is_local_hosted_provider(
        "custom_node",
        Some("http://172.32.0.1:8000/v1"),
    ));
    assert!(!is_local_hosted_provider(
        "openrouter",
        Some("https://openrouter.ai/api/v1"),
    ));
    assert!(is_zero_cost_offering("glm", "glm-4-flash", None, None));
    assert!(is_zero_cost_offering("glm", "glm-4.5-flash", None, None));
    assert!(!is_zero_cost_offering("glm", "glm-5.3", None, None));
    for expected in ["mistral", "glm", "cloudflare", "ovhcloud", "modelscope"] {
        assert!(
            FREE_TIER_PROVIDER_IDS.contains(&expected),
            "missing free provider {expected}"
        );
    }
}

#[test]
fn unit_credential_providers_maps_opencode_and_antigravity_cli_units() {
    let now = 1_800_000_000_000i64;
    let mut ledger = SupplyHealthLedger::default();
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("local_cli:opencode", "cred-oc", ""),
        "opencode exhausted",
        Some(now + 60_000),
        now,
    );
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("local_cli:antigravity", "cred-ag", ""),
        "antigravity exhausted",
        Some(now + 60_000),
        now,
    );
    let units = vec![
        unit("opencode:big-pickle", SupplyTier::Free),
        unit("antigravity:gemini-pro", SupplyTier::Subscription),
    ];
    let plan = plan_supply(
        &units,
        WorkClass::BulkFree,
        ResourceStrategy::FreeFirst,
        None,
        &ledger,
        now + 1_000,
    );
    assert!(plan
        .skipped_unhealthy
        .contains(&"opencode:big-pickle".to_owned()));
    assert!(plan
        .skipped_unhealthy
        .contains(&"antigravity:gemini-pro".to_owned()));
}

#[test]
fn plan_and_waterfall_respect_credential_scoped_exhaustion_and_sibling_health() {
    let now = 1_800_000_000_000i64;
    let mut ledger = SupplyHealthLedger::default();
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("bailian_token_plan", "cred-1", "oa_1"),
        "token-plan exhausted",
        Some(now + 60_000),
        now,
    );
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("openrouter", "cred-or-1", ""),
        "free quota exhausted",
        Some(now + 60_000),
        now,
    );
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("local_cli:antigravity", "cred-ag", ""),
        "antigravity exhausted",
        Some(now + 60_000),
        now,
    );
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("openai_proxy", "cred-px", ""),
        "proxy exhausted",
        Some(now + 60_000),
        now,
    );
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("oauth_codex", "cred-shared", "acct-a"),
        "codex acct-a exhausted",
        Some(now + 60_000),
        now,
    );

    let mut free_or = unit("free_api:openrouter:m1:free", SupplyTier::Free);
    free_or.model_id = Some("m1:free".into());
    let mut free_ag = unit("free_api:local_cli:antigravity:g:free", SupplyTier::Free);
    free_ag.model_id = Some("g:free".into());
    let units = vec![
        unit("provider:bailian_token_plan", SupplyTier::Subscription),
        unit("provider:local_cli:antigravity", SupplyTier::Subscription),
        unit("provider:local_cli:opencode", SupplyTier::Subscription),
        unit("sub:codex", SupplyTier::Subscription),
        unit("provider:openai", SupplyTier::PaidByo),
        free_or.clone(),
        free_ag.clone(),
    ];

    let plan = plan_supply(
        &units,
        WorkClass::BulkFree,
        ResourceStrategy::FreeFirst,
        None,
        &ledger,
        now + 1_000,
    );
    assert!(plan
        .skipped_unhealthy
        .contains(&"provider:bailian_token_plan".to_owned()));
    assert!(plan
        .skipped_unhealthy
        .contains(&"free_api:openrouter:m1:free".to_owned()));
    assert!(plan
        .skipped_unhealthy
        .contains(&"provider:local_cli:antigravity".to_owned()));
    assert!(plan
        .skipped_unhealthy
        .contains(&"free_api:local_cli:antigravity:g:free".to_owned()));
    assert!(plan.skipped_unhealthy.contains(&"sub:codex".to_owned()));
    assert!(!plan
        .skipped_unhealthy
        .contains(&"provider:local_cli:opencode".to_owned()));
    assert!(!plan
        .skipped_unhealthy
        .contains(&"provider:openai".to_owned()));
    assert_eq!(
        plan.primary.as_ref().map(|u| u.id.as_str()),
        Some("provider:local_cli:opencode")
    );

    let wf = build_waterfall(&units, &ledger, now + 1_000);
    let free_tier = wf.iter().find(|t| t.tier == SupplyTier::Free).unwrap();
    assert_eq!(
        (free_tier.total, free_tier.healthy, free_tier.cooled),
        (2, 0, 2)
    );
    let sub_tier = wf
        .iter()
        .find(|t| t.tier == SupplyTier::Subscription)
        .unwrap();
    assert_eq!(
        (sub_tier.total, sub_tier.healthy, sub_tier.cooled),
        (4, 1, 3)
    );
    let byo_tier = wf.iter().find(|t| t.tier == SupplyTier::PaidByo).unwrap();
    assert_eq!(
        (byo_tier.total, byo_tier.healthy, byo_tier.cooled),
        (1, 1, 0)
    );

    let plan_recovered = plan_supply(
        &units,
        WorkClass::BulkFree,
        ResourceStrategy::FreeFirst,
        None,
        &ledger,
        now + 60_000,
    );
    assert!(plan_recovered.skipped_unhealthy.is_empty());
    let wf_recovered = build_waterfall(&units, &ledger, now + 60_000);
    let free_rec = wf_recovered
        .iter()
        .find(|t| t.tier == SupplyTier::Free)
        .unwrap();
    assert_eq!(
        (free_rec.total, free_rec.healthy, free_rec.cooled),
        (2, 2, 0)
    );

    ledger.record_success(
        SupplyHealthLedger::credential_supply_id("openrouter", "cred-or-2", ""),
        now + 500,
    );
    ledger.record_success(
        SupplyHealthLedger::credential_supply_id("oauth_codex", "cred-shared", "acct-b"),
        now + 500,
    );
    let plan_sibling = plan_supply(
        &units,
        WorkClass::BulkFree,
        ResourceStrategy::FreeFirst,
        None,
        &ledger,
        now + 1_000,
    );
    assert!(!plan_sibling
        .skipped_unhealthy
        .contains(&"free_api:openrouter:m1:free".to_owned()));
    assert!(!plan_sibling
        .skipped_unhealthy
        .contains(&"sub:codex".to_owned()));
    assert_eq!(
        plan_sibling.primary.as_ref().map(|u| u.id.as_str()),
        Some("free_api:openrouter:m1:free")
    );

    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("openrouter", "cred-or-2", ""),
        "also exhausted",
        Some(now + 120_000),
        now + 1_000,
    );
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id("openai", "cred-oa", ""),
        "openai exhausted soon",
        Some(now + 20_000),
        now + 1_000,
    );
    let only_two = vec![free_or, unit("provider:openai", SupplyTier::PaidByo)];
    let plan_all_hot = plan_supply(
        &only_two,
        WorkClass::BulkFree,
        ResourceStrategy::FreeFirst,
        None,
        &ledger,
        now + 1_000,
    );
    assert_eq!(plan_all_hot.skipped_unhealthy.len(), 2);
    assert_eq!(
        plan_all_hot.primary.as_ref().map(|u| u.id.as_str()),
        Some("provider:openai")
    );
}

#[test]
fn with_credentials_keeps_untouched_sibling_admissible_and_separates_prefixes() {
    let now = 1_800_000_000_000i64;
    let doc = serde_json::json!({
        "providers": [
            {"provider_id": "openrouter", "name": "OpenRouter", "enabled": true},
            {"provider_id": "oauth_codex", "name": "Codex", "enabled": true},
            {"provider_id": "bailian_token_plan", "name": "Bailian", "enabled": true},
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true},
            {"provider_access_id": "pa-cx", "provider_id": "oauth_codex", "enabled": true},
            {"provider_access_id": "pa-bl", "provider_id": "bailian_token_plan", "enabled": true},
        ],
        "credentials": [
            {"credential_id": "c1", "provider_access_id": "pa-or", "kind": "api_key", "enabled": true},
            {"credential_id": "c10", "provider_access_id": "pa-or", "kind": "api_key", "enabled": true},
            {"credential_id": "c-disabled", "provider_access_id": "pa-or", "kind": "api_key", "enabled": false},
            {"credential_id": "cx-shared", "provider_access_id": "pa-cx", "kind": "oauth", "enabled": true},
            {"credential_id": "bl-1", "provider_access_id": "pa-bl", "kind": "api_key", "enabled": true},
        ],
        "subscription_accounts": [
            {"provider": "codex", "account_id": "acct-a"},
            {"provider": "codex", "account_id": "acct-b"},
        ],
    });
    let projected =
        project_routing_provider_supply(&doc, |_| (RoutingProviderKind::Standalone, None));
    let known: BTreeMap<String, Vec<String>> = projected
        .into_iter()
        .map(|p| (p.provider_id, p.credential_health_keys))
        .collect();
    assert_eq!(
        known["openrouter"],
        vec!["cred:openrouter:c1:", "cred:openrouter:c10:"]
    );
    assert_eq!(
        known["oauth_codex"],
        vec![
            "cred:oauth_codex:cx-shared:acct-a",
            "cred:oauth_codex:cx-shared:acct-b",
        ]
    );

    let mut ledger = SupplyHealthLedger::default();
    ledger.record_success("cred:openrouter:c10:", now);
    ledger.record_quota_exhausted_until(
        "cred:openrouter:c1:oa_hash",
        "exhausted",
        Some(now + 60_000),
        now,
    );
    ledger.record_quota_exhausted_until(
        "cred:oauth_codex:cx-shared:acct-a",
        "exhausted",
        Some(now + 60_000),
        now,
    );
    ledger.record_quota_exhausted_until(
        "cred:bailian_token_plan:bl-1",
        "exhausted",
        Some(now + 60_000),
        now,
    );

    let units = vec![
        unit("provider:openrouter", SupplyTier::PaidByo),
        unit("sub:codex", SupplyTier::Subscription),
        unit("provider:bailian_token_plan", SupplyTier::Subscription),
    ];
    let wf = build_waterfall_with_credentials(&units, &ledger, Some(&known), now + 1_000);
    let byo = wf.iter().find(|t| t.tier == SupplyTier::PaidByo).unwrap();
    assert_eq!((byo.total, byo.healthy, byo.cooled), (1, 1, 0));
    let sub = wf
        .iter()
        .find(|t| t.tier == SupplyTier::Subscription)
        .unwrap();
    assert_eq!((sub.total, sub.healthy, sub.cooled), (2, 1, 1));

    ledger.record_quota_exhausted_until(
        "cred:openrouter:c10:",
        "exhausted",
        Some(now + 60_000),
        now,
    );
    let wf2 = build_waterfall_with_credentials(&units, &ledger, Some(&known), now + 1_000);
    let byo2 = wf2.iter().find(|t| t.tier == SupplyTier::PaidByo).unwrap();
    assert_eq!((byo2.total, byo2.healthy, byo2.cooled), (1, 0, 1));
}

#[test]
fn parse_credential_supply_id_handles_local_cli_standard_and_malformed_inputs() {
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:antigravity:c1:a1"),
        Some(("local_cli:antigravity", "c1", "a1"))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:opencode:c1:"),
        Some(("local_cli:opencode", "c1", ""))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:opencode:c1"),
        Some(("local_cli:opencode", "c1", ""))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id(
            "cred:local_cli:antigravity:c1:acct:with:colon"
        ),
        Some(("local_cli:antigravity", "c1", "acct:with:colon"))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2:a2"),
        Some(("openai", "c2", "a2"))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2:"),
        Some(("openai", "c2", ""))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2"),
        Some(("openai", "c2", ""))
    );
    assert_eq!(
        SupplyHealthLedger::parse_credential_supply_id(
            "cred:bailian_token_plan:cred-tp:bailian_token_plan:cred-tp"
        ),
        Some((
            "bailian_token_plan",
            "cred-tp",
            "bailian_token_plan:cred-tp"
        ))
    );
    for (provider, cred_id, acct_id) in [
        ("local_cli:antigravity", "c1", "a1"),
        ("local_cli:opencode", "c1", ""),
        ("openai", "c2", "a2"),
        ("oauth_codex", "shared", "acct-1"),
    ] {
        let formatted = SupplyHealthLedger::credential_supply_id(provider, cred_id, acct_id);
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id(&formatted),
            Some((provider, cred_id, acct_id)),
            "round-trip failed for {formatted}"
        );
    }
    for malformed in [
        "",
        "cred",
        "cred:",
        "cred:openai",
        "cred::c1:a1",
        "cred:local_cli:",
        "cred:local_cli:antigravity",
        "cred:local_cli::c1:a1",
        "provider:openai:c2:a2",
        "openai:c2:a2",
    ] {
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id(malformed),
            None,
            "expected None for malformed supply_id {malformed:?}"
        );
    }
}

#[test]
fn projected_provider_supply_aggregates_ordered_unique_model_ids() {
    let doc = serde_json::json!({
        "providers": [
            {"provider_id": "auto_vllm_8000", "name": "vLLM (auto)", "enabled": true}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-vllm", "provider_id": "auto_vllm_8000", "enabled": true}
        ],
        "connections": [
            {"connection_id": "c-vllm", "provider_access_id": "pa-vllm", "base_url": "http://127.0.0.1:8000/v1", "enabled": true}
        ],
        "offerings": [
            {"offering_id": "o1", "provider_access_id": "pa-vllm", "enabled": true, "model": {"model_id": "qwen2.5-7b-instruct"}},
            {"offering_id": "o2", "provider_access_id": "pa-vllm", "enabled": true, "model": {"model_id": "qwen2.5-7b-instruct"}},
            {"offering_id": "o3", "provider_access_id": "pa-vllm", "enabled": true, "wire_model_id": "llama-3.1-8b"},
            {"offering_id": "o4", "provider_access_id": "pa-vllm", "enabled": false, "model": {"model_id": "disabled-model"}},
            {"offering_id": "o5", "provider_access_id": "pa-vllm", "enabled": true, "stale": true, "model": {"model_id": "stale-model"}}
        ]
    });
    let projected =
        project_routing_provider_supply(&doc, |_| (RoutingProviderKind::Standalone, None));
    let vllm = projected
        .iter()
        .find(|p| p.provider_id == "auto_vllm_8000")
        .expect("vllm provider projected");
    assert!(vllm.is_local_hosted);
    assert_eq!(
        vllm.model_ids,
        vec!["qwen2.5-7b-instruct".to_owned(), "llama-3.1-8b".to_owned()]
    );
    assert_eq!(vllm.total_model_count, 3);
}

#[test]
fn cli_free_supply_requires_opencode_authoritative_marker_not_names_or_quota() {
    let doc = serde_json::json!({
        "providers": [
            {"provider_id": "local_cli:opencode", "name": "OpenCode CLI", "enabled": true},
            {"provider_id": "local_cli:antigravity", "name": "Antigravity CLI", "enabled": true},
            {"provider_id": "openrouter", "name": "OpenRouter", "enabled": true}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oc", "provider_id": "local_cli:opencode", "enabled": true},
            {"provider_access_id": "pa-ag", "provider_id": "local_cli:antigravity", "enabled": true},
            {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true}
        ],
        "connections": [
            {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "local-cli://opencode", "enabled": true},
            {"connection_id": "c-ag", "provider_access_id": "pa-ag", "base_url": "local-cli://antigravity", "enabled": true},
            {"connection_id": "c-or", "provider_access_id": "pa-or", "base_url": "https://openrouter.ai/api/v1", "enabled": true}
        ],
        "offerings": [
            {
                "offering_id": "oc-marked-free",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "service_tier": "free",
                "free_tier": true,
                "model": {"model_id": "big-pickle"}
            },
            {
                "offering_id": "oc-unmarked-suffix",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "model": {"model_id": "opencode/big-pickle-free"}
            },
            {
                "offering_id": "oc-subscription",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "service_tier": "subscription",
                "model": {"model_id": "opencode/paid:free"}
            },
            {
                "offering_id": "ag-neon",
                "provider_access_id": "pa-ag",
                "enabled": true,
                "model": {"model_id": "gemini-4-neon-high"}
            },
            {
                "offering_id": "ag-suffix-free",
                "provider_access_id": "pa-ag",
                "enabled": true,
                "model": {"model_id": "gemini-2.5-flash:free"}
            },
            {
                "offering_id": "or-free",
                "provider_access_id": "pa-or",
                "enabled": true,
                "model": {"model_id": "open-model:free"}
            }
        ]
    });
    let projected =
        project_routing_provider_supply(&doc, |_| (RoutingProviderKind::Standalone, None));
    let opencode = projected
        .iter()
        .find(|p| p.provider_id == "local_cli:opencode")
        .expect("opencode projected");
    assert_eq!(
        opencode.free_models,
        vec!["big-pickle".to_owned()],
        "only the explicitly free-marked OpenCode model is free"
    );
    let antigravity = projected
        .iter()
        .find(|p| p.provider_id == "local_cli:antigravity")
        .expect("antigravity projected");
    assert!(
        antigravity.free_models.is_empty(),
        "Antigravity models must never be labeled free: {:?}",
        antigravity.free_models
    );
    let openrouter = projected
        .iter()
        .find(|p| p.provider_id == "openrouter")
        .expect("openrouter projected");
    assert_eq!(openrouter.free_models, vec!["open-model:free".to_owned()]);

    assert!(!is_zero_cost_offering(
        "local_cli:opencode",
        "opencode/big-pickle-free",
        None,
        None
    ));
    assert!(!is_zero_cost_offering(
        "local_cli:antigravity",
        "gemini-2.5-flash:free",
        None,
        None
    ));
}
