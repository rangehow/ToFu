use super::*;
use crate::candidate::QuotaWindow;

fn sample_doc_with_minimax_and_gemini() -> Map<String, Value> {
    let val = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [],
        "models": [],
        "providers": [
            {"provider_id": "minimax_mplan", "name": "MiniMax M Plan", "scope": "public"},
            {"provider_id": "sub_credit_minimax_mplan", "name": "MiniMax API", "scope": "public"},
            {"provider_id": "sub_credit_antigravity", "name": "Google Gemini API", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "acc-mm", "provider_id": "minimax_mplan", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "acc-mm-credit", "provider_id": "sub_credit_minimax_mplan", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "acc-gem", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c-mm", "provider_access_id": "acc-mm", "base_url": "https://api.minimax.cn/v1", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}},
            {"connection_id": "c-mm-c", "provider_access_id": "acc-mm-credit", "base_url": "https://api.minimax.cn/v1", "protocol": "openai", "enabled": true, "priority": 20, "extra_headers": {}},
            {"connection_id": "c-gem", "provider_access_id": "acc-gem", "base_url": "https://generativelanguage.googleapis.com/v1beta", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "cred-mm", "provider_access_id": "acc-mm", "kind": "subscription", "secret_reference": "sec_mm", "key_hint": "mm***", "enabled": true, "authorization": {"connection_ids": ["c-mm"], "models": []}, "quota_policy": {}},
            {"credential_id": "cred-mm-c", "provider_access_id": "acc-mm-credit", "kind": "api_key", "secret_reference": "sec_mmc", "key_hint": "mmc***", "enabled": true, "authorization": {"connection_ids": ["c-mm-c"], "models": []}, "quota_policy": {}},
            {"credential_id": "cred-gem", "provider_access_id": "acc-gem", "kind": "api_key", "secret_reference": "sec_gem", "key_hint": "AIza***", "enabled": true, "authorization": {"connection_ids": ["c-gem"], "models": []}, "quota_policy": {}}
        ],
        "offerings": [],
        "deployments": [],
        "subscription_accounts": [
            {
                "provider": "minimax_mplan",
                "account_id": "oa_11111111111111111111111111111111",
                "subject_fingerprint": "0000000000000000000000000000000000000000000000000000000000000001",
                "secret_reference": "",
                "alias": "Main Plan",
                "is_default": true,
                "expires_at": 0.0,
                "method": "api_key",
                "credential_id": "cred-mm"
            }
        ]
    });
    val.as_object().cloned().unwrap()
}

#[test]
fn single_subscription_unlocks_all_four_modalities_with_schemas() {
    let doc = sample_doc_with_minimax_and_gemini();
    let ctx = MediaDiscoveryContext::default();
    let (catalog, routes) = compile_media_routes(&doc, &ctx);

    assert_eq!(catalog.contract_version, CONTRACT_VERSION);
    assert_eq!(catalog.modalities.len(), 4);
    for summary in &catalog.modalities {
        assert!(
            summary.unlocked && summary.model_count > 0,
            "modality {:?} should be unlocked",
            summary.modality
        );
    }
    // MiniMax M Plan is tier 0 (included_in_subscription) and detects companion credit overflow.
    let mm_video = routes
        .iter()
        .find(|r| {
            r.capability.provider_id == "minimax_mplan"
                && r.capability.modality == MediaModality::Video
        })
        .expect("minimax video route");
    assert!(
        mm_video
            .capability
            .pricing_estimate
            .included_in_subscription
    );
    assert!(mm_video.capability.subscription_source.overflow_available);
    assert!(mm_video.capability.supports_first_last_frame);
    assert!(mm_video
        .capability
        .parameters
        .iter()
        .any(|p| p.key == "first_frame"));
    assert!(mm_video
        .capability
        .parameters
        .iter()
        .any(|p| p.key == "duration_s"));

    // Google Gemini unlocks Image, Video (Veo), Music (Lyria), and Speech (TTS).
    let gem_sub = catalog
        .subscriptions
        .iter()
        .find(|s| s.provider_id == "sub_credit_antigravity")
        .expect("gemini subscription summary");
    assert_eq!(gem_sub.unlocked_modalities.len(), 4);
}

#[test]
fn exhausted_subscription_overflows_to_companion_api_credit() {
    let doc = sample_doc_with_minimax_and_gemini();
    let mut quotas = HashMap::new();
    quotas.insert(
        "oa_11111111111111111111111111111111".to_owned(),
        QuotaSnapshot {
            captured_at: 990.0,
            windows: vec![QuotaWindow {
                used_percent: 100.0,
                resets_at: Some(9_999_999_999.0),
                window_minutes: Some(300.0),
            }],
        },
    );
    let ctx = MediaDiscoveryContext {
        now: 1000.0,
        health: None,
        account_quotas: Some(&quotas),
        extra_media_facts: None,
    };
    let candidates = select_media_routes(
        &doc,
        MediaModality::Video,
        Some("MiniMax-H3"),
        Some("minimax_mplan"),
        &ctx,
    );
    assert!(candidates.len() >= 2);
    // Exhausted primary falls behind healthy companion API credit!
    assert_eq!(
        candidates[0].capability.provider_id,
        "sub_credit_minimax_mplan"
    );
    assert_eq!(candidates[1].capability.provider_id, "minimax_mplan");
    assert_eq!(
        candidates[1].capability.subscription_source.quota_status,
        MediaQuotaStatus::Exhausted
    );
}

#[test]
fn revoked_model_is_never_auto_unlocked() {
    let mut doc = sample_doc_with_minimax_and_gemini();
    doc.insert(
        "revocation_history".into(),
        json!([{
            "credential_id": "cred-mm",
            "creator_id": "minimax",
            "model_id": "music-2.5",
            "model_revoked": true,
            "excluded_wire_model_ids": []
        }]),
    );
    let ctx = MediaDiscoveryContext::default();
    let (_, routes) = compile_media_routes(&doc, &ctx);
    assert!(!routes.iter().any(
        |r| r.capability.provider_id == "minimax_mplan" && r.capability.model_id == "music-2.5"
    ));
}

#[test]
fn disabled_offering_is_never_readmitted_by_auto_unlock_and_oauth_empty_cred_rows_survive() {
    let mut doc = sample_doc_with_minimax_and_gemini();
    doc.insert(
        "offerings".into(),
        json!([
            {
                "offering_id": "off-disabled-music",
                "provider_access_id": "acc-mm",
                "identity_state": "confirmed",
                "model": {"creator_id": "minimax", "model_id": "music-2.5"},
                "enabled": false,
                "capabilities": ["music_generation"]
            }
        ]),
    );
    // OAuth subscription_accounts rows carry `credential_id: ""` and must still attach
    // their quota status via provider fallback when paired with an OAuth credential.
    if let Some(creds) = doc.get_mut("credentials").and_then(Value::as_array_mut) {
        if let Some(first) = creds.first_mut().and_then(Value::as_object_mut) {
            first.insert("kind".into(), json!("oauth"));
        }
    }
    doc.insert(
        "subscription_accounts".into(),
        json!([
            {
                "provider": "minimax_mplan",
                "account_id": "oa_oauth_empty_cred",
                "subject_fingerprint": "0000000000000000000000000000000000000000000000000000000000000002",
                "secret_reference": "oauth_sec_mm",
                "alias": "OAuth Main",
                "is_default": true,
                "expires_at": 0.0,
                "method": "oauth",
                "credential_id": ""
            }
        ]),
    );
    let mut quotas = HashMap::new();
    quotas.insert(
        "oa_oauth_empty_cred".to_owned(),
        QuotaSnapshot {
            captured_at: 990.0,
            windows: vec![QuotaWindow {
                used_percent: 100.0,
                resets_at: Some(9_999_999_999.0),
                window_minutes: Some(300.0),
            }],
        },
    );
    let ctx = MediaDiscoveryContext {
        now: 1000.0,
        health: None,
        account_quotas: Some(&quotas),
        extra_media_facts: None,
    };
    let (_, routes) = compile_media_routes(&doc, &ctx);
    assert!(
        !routes
            .iter()
            .any(|r| r.capability.provider_id == "minimax_mplan"
                && r.capability.model_id == "music-2.5"),
        "disabled offering must not be re-admitted by Pass 2 auto-unlock"
    );
    let mm_video = routes
        .iter()
        .find(|r| {
            r.capability.provider_id == "minimax_mplan"
                && r.capability.modality == MediaModality::Video
        })
        .expect("minimax video route still present");
    assert_eq!(
        mm_video.capability.subscription_source.quota_status,
        MediaQuotaStatus::Exhausted,
        "OAuth subscription account with empty credential_id must attach its quota status"
    );
}
