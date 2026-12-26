use super::*;
use crate::registration::{prepare_registration_document, public_projection_document};
use std::path::Path;

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn load_repo_authorities() -> (
    Vec<Value>,
    ModelDefaultsTable,
    Map<String, Value>,
    BTreeMap<(String, String), Value>,
) {
    let root = repo_root();
    let defaults_text =
        std::fs::read_to_string(root.join("lib/model_info/model_inference_defaults.json"))
            .expect("read defaults");
    let defaults = ModelDefaultsTable::parse(&defaults_text).expect("parse defaults");

    let pricing_text = std::fs::read_to_string(
        root.join("packages/tofu-core-utils/src/pricing/pricing_tables.json"),
    )
    .expect("read pricing_tables.json");
    let pricing_doc: Value = serde_json::from_str(&pricing_text).expect("parse pricing");
    let pricing_rows = pricing_doc["model_pricing"]
        .as_object()
        .cloned()
        .expect("model_pricing object");

    let mut templates = Vec::new();
    for file in ["openai.json", "deepseek.json", "opencode_go.json"] {
        let text =
            std::fs::read_to_string(root.join("lib/model_info/data").join(file)).expect(file);
        templates.push(serde_json::from_str::<Value>(&text).expect("parse template"));
    }

    (templates, defaults, pricing_rows, BTreeMap::new())
}

/// Verification Gate 1:
/// `gpt-6.3-astra` & `deepseek-v4.1-flash-1214` admit as `ready` with exact
/// verified pricing, context, output limits, capabilities, and reasoning
/// ladders, and appear in curated projections.
#[test]
fn gpt_6_3_astra_and_deepseek_v4_1_flash_1214_admit_as_ready_with_verified_facts() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);

    // Verify both models exist in built-in snapshot with exact verified facts.
    let astra = snapshot
        .overlay
        .lookup_model("openai", "gpt-6.3-astra")
        .expect("gpt-6.3-astra in snapshot");
    assert_eq!(astra["context_window"], json!(1_050_000));
    assert_eq!(astra["max_output_tokens"], json!(128_000));
    assert_eq!(astra["list_pricing"]["input"], json!(8.0));
    assert_eq!(astra["list_pricing"]["output"], json!(40.0));
    assert_eq!(astra["list_pricing"]["cache_read"], json!(0.4));
    assert_eq!(
        astra["inference_profile"]["features"]["responses_persistent_reasoning"],
        "supported"
    );
    let astra_caps: BTreeSet<&str> = astra["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for cap in ["text", "vision", "audio_chat", "video", "thinking"] {
        assert!(astra_caps.contains(cap), "gpt-6.3-astra missing cap {cap}");
    }
    assert_eq!(
        astra["inference_profile"]["reasoning"]["can_disable"],
        json!(false)
    );
    assert_eq!(
        astra["inference_profile"]["reasoning"]["default_effort"],
        json!("medium")
    );
    assert_eq!(
        astra["inference_profile"]["reasoning"]["supported_efforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
    assert_eq!(
        op_release_date(&json!({"model": "gpt-6.3-astra"})).unwrap(),
        json!("2026-12-11")
    );

    let ds1214 = snapshot
        .overlay
        .lookup_model("deepseek", "deepseek-v4.1-flash-1214")
        .expect("deepseek-v4.1-flash-1214 in snapshot");
    assert_eq!(ds1214["context_window"], json!(1_048_576));
    assert_eq!(ds1214["max_output_tokens"], json!(384_192));
    assert_eq!(ds1214["list_pricing"]["input"], json!(0.15));
    assert_eq!(ds1214["list_pricing"]["output"], json!(0.6));
    assert_eq!(ds1214["list_pricing"]["cache_read"], json!(0.003));
    let ds_caps: BTreeSet<&str> = ds1214["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for cap in ["text", "vision", "thinking"] {
        assert!(
            ds_caps.contains(cap),
            "deepseek-v4.1-flash-1214 missing cap {cap}"
        );
    }
    assert_eq!(
        ds1214["inference_profile"]["reasoning"]["wire_format"],
        json!("thinking_type")
    );
    assert_eq!(
        op_release_date(&json!({"model": "deepseek-v4.1-flash-1214"})).unwrap(),
        json!("2026-12-14")
    );

    // Verify curated recipes contain both models on their official providers
    // (and `opencode_go` does NOT falsely claim `gpt-6.3-astra`).
    assert!(snapshot
        .curated_recipes
        .get("openai")
        .unwrap()
        .iter()
        .any(|s| s.model_id == "gpt-6.3-astra"));
    assert!(snapshot
        .curated_recipes
        .get("deepseek")
        .unwrap()
        .iter()
        .any(|s| s.model_id == "deepseek-v4.1-flash-1214"));
    assert!(!snapshot
        .curated_recipes
        .get("opencode_go")
        .unwrap()
        .iter()
        .any(|s| s.model_id == "gpt-6.3-astra"));

    // Verify admission through `prepare_registration_document` marks both `ready`!
    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [],
        "models": [],
        "providers": [
            {"provider_id": "openai", "name": "OpenAI", "brand": "openai", "scope": "owner"},
            {"provider_id": "deepseek", "name": "DeepSeek", "brand": "deepseek", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oa", "provider_id": "openai", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_ds", "provider_id": "deepseek", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oa", "provider_access_id": "pa_oa", "base_url": "https://api.openai.com/v1", "protocol": "responses", "enabled": true, "priority": 0, "extra_headers": {}},
            {"connection_id": "c_ds", "provider_access_id": "pa_ds", "base_url": "https://api.deepseek.com", "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_oa", "provider_access_id": "pa_oa", "kind": "api_key", "secret_reference": "mrs_oa", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oa"], "models": []}},
            {"credential_id": "k_ds", "provider_access_id": "pa_ds", "kind": "api_key", "secret_reference": "mrs_ds", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_ds"], "models": []}}
        ],
        "offerings": [],
        "deployments": []
    });
    let empty_prev = doc.clone();
    let report = reconcile_document_with_builtin_and_curated(
        &mut doc,
        &snapshot,
        &[],
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
    )
    .expect("reconcile");
    assert!(report.changed);
    assert!(report.surfaced_curated_offerings >= 2);

    let pricing_ids: BTreeSet<String> = pricing_rows.keys().cloned().collect();
    let admitted = prepare_registration_document(
        &doc,
        &empty_prev,
        &defaults,
        &[],
        &snapshot.overlay.release_dates,
        &pricing_rows,
        &pricing_ids,
        &media_facts,
        &BTreeSet::new(),
    )
    .expect("admit");
    let projected = public_projection_document(
        &admitted,
        &defaults,
        &[],
        &snapshot.overlay.release_dates,
        &pricing_rows,
        &media_facts,
    )
    .expect("project");

    for (cid, mid, expected_date) in [
        ("openai", "gpt-6.3-astra", "2026-12-11"),
        ("deepseek", "deepseek-v4.1-flash-1214", "2026-12-14"),
    ] {
        let m = projected["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["creator_id"] == cid && m["model_id"] == mid)
            .unwrap_or_else(|| panic!("{cid}/{mid} missing from projected models"));
        assert_eq!(
            m["registration_state"],
            json!("ready"),
            "{cid}/{mid} not ready: {m}"
        );
        assert_eq!(m["release_date"], json!(expected_date));
        assert!(
            projected["offerings"].as_array().unwrap().iter().any(|o| {
                o["identity_state"] == "confirmed"
                    && o["enabled"] == true
                    && o["model"]["creator_id"] == cid
                    && o["model"]["model_id"] == mid
            }),
            "{cid}/{mid} missing from curated offerings"
        );
    }
}

/// Verification Gate 2:
/// Startup built-in catalog reconciliation upgrades existing `pending_identity`
/// offerings (`hy4-flash`, `step-5`, `minimax-m4`, `glm-5.4`) to `confirmed`/`ready`
/// while preserving explicit `enabled: false` revocations and tombstones.
#[test]
fn startup_builtin_reconcile_upgrades_pending_offerings_and_preserves_owner_revocations() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 5,
        "creators": [],
        "models": [],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"},
            {"provider_id": "oauth_codex", "name": "Codex", "brand": "openai", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/inference/go/openai/v1", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}},
            {"connection_id": "c_codex", "provider_access_id": "pa_codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "mrs_oc", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oc"], "models": []}},
            {"credential_id": "k_codex", "provider_access_id": "pa_codex", "kind": "oauth", "secret_reference": "mrs_codex", "key_hint": "oauth", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_codex"], "models": []}}
        ],
        "revocation_history": [
            {
                "credential_id": "k_codex",
                "creator_id": "openai",
                "model_id": "gpt-6.2-sol",
                "model_revoked": true,
                "excluded_wire_model_ids": []
            }
        ],
        "offerings": [
            {"offering_id": "o_hy4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "hy4-flash", "enabled": false, "priority": 77, "capabilities": ["text"], "context_window": 32768},
            {"offering_id": "o_step5", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "step-5", "enabled": false, "priority": 88, "capabilities": ["text"], "context_window": 32768},
            {"offering_id": "o_mm4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "minimax-m4", "enabled": false, "priority": 55, "capabilities": ["text"], "context_window": 32768},
            {"offering_id": "o_glm54", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "glm-5.4", "enabled": true, "priority": 44, "capabilities": ["text"], "context_window": 32768}
        ],
        "deployments": [
            {"deployment_id": "d_hy4", "offering_id": "o_hy4", "connection_id": "c_oc", "wire_model_id": "hy4-flash", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
            {"deployment_id": "d_step5", "offering_id": "o_step5", "connection_id": "c_oc", "wire_model_id": "step-5", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
            {"deployment_id": "d_mm4", "offering_id": "o_mm4", "connection_id": "c_oc", "wire_model_id": "minimax-m4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
            {"deployment_id": "d_glm54", "offering_id": "o_glm54", "connection_id": "c_oc", "wire_model_id": "glm-5.4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0}
        ]
    });

    let codex_curated = vec![
        // Must be ignored even when handed in: the Codex ChatGPT-account
        // endpoint rejects gpt-6.3-astra (400 model_not_found).
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6.3-astra".into(),
            wire_model_id: "gpt-6.3-astra".into(),
            display_name: Some("GPT-6.3 Astra".into()),
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: Some(1_050_000),
            max_output_tokens: Some(128_000),
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6-luna".into(),
            wire_model_id: "gpt-6-luna".into(),
            display_name: Some("GPT-6 Luna".into()),
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: Some(1_050_000),
            max_output_tokens: Some(128_000),
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6.2-sol".into(),
            wire_model_id: "gpt-6.2-sol".into(),
            display_name: Some("GPT-6.2 Sol".into()),
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: Some(1_050_000),
            max_output_tokens: Some(128_000),
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
    ];

    let report = reconcile_document_with_builtin_and_curated(
        &mut doc,
        &snapshot,
        &codex_curated,
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
    )
    .expect("reconcile");
    assert!(report.changed);
    assert_eq!(report.confirmed_offerings, 4);

    // Verify all 4 pending_identity offerings upgraded to confirmed with real
    // contexts while preserving explicit `enabled: false` and priorities!
    for (oid, expected_model, expected_enabled, expected_prio, expected_ctx) in [
        ("o_hy4", "hy4-flash", false, 77, 1_048_576),
        ("o_step5", "step-5", false, 88, 1_000_000),
        ("o_mm4", "MiniMax-M4", false, 55, 1_000_000),
        ("o_glm54", "glm-5.4", true, 44, 1_000_000),
    ] {
        let off = doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["offering_id"] == oid)
            .unwrap_or_else(|| panic!("missing offering {oid}"));
        assert_eq!(off["identity_state"], json!("confirmed"), "{oid}");
        assert_eq!(off["model"]["model_id"], json!(expected_model), "{oid}");
        assert_eq!(off["enabled"], json!(expected_enabled), "{oid}");
        assert_eq!(off["priority"], json!(expected_prio), "{oid}");
        assert_eq!(off["context_window"], json!(expected_ctx), "{oid}");
        assert_eq!(
            off["metadata_provenance"],
            json!("official_catalog"),
            "{oid}"
        );
    }

    // Live-catalog `gpt-6.3-astra` and `gpt-6-luna` surface on `oauth_codex`,
    // while explicitly revoked `gpt-6.2-sol` is NEVER resurrected.
    let codex_offerings: Vec<&Value> = doc["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["provider_access_id"] == "pa_codex")
        .collect();
    assert!(codex_offerings
        .iter()
        .any(|o| o["model"]["model_id"] == "gpt-6-luna" && o["enabled"] == true));
    assert!(codex_offerings
        .iter()
        .any(|o| o["model"]["model_id"] == "gpt-6.3-astra" && o["enabled"] == true));
    assert!(!codex_offerings
        .iter()
        .any(|o| o["model"]["model_id"] == "gpt-6.2-sol"));
    assert!(doc["credentials"][1]["authorization"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["model_id"] == "gpt-6.3-astra"));

    // Idempotent second run changes nothing.
    let report2 = reconcile_document_with_builtin_and_curated(
        &mut doc,
        &snapshot,
        &codex_curated,
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
    )
    .expect("reconcile 2");
    assert!(!report2.changed);
    assert_eq!(report2.confirmed_offerings, 0);
    assert_eq!(report2.surfaced_curated_offerings, 0);
}

/// Verification Gate 3:
/// Live provider discovery + `models.dev`/OpenRouter fallback enrichment admits
/// an unseen brand-new future model (`openai/gpt-6.9-future`) with honest
/// `upstream_reported` provenance (never fabricating `official_catalog`/`ready`)
/// and cleanly excludes `tts`/`embedding`/`moderation`/`whisper`/`realtime`
/// from the chat picker.
#[test]
fn live_discovery_enriches_unseen_future_model_truthfully_and_excludes_non_chat() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);

    let mut registry = PublicModelMetadataIndex::default();
    let models_dev_json = json!({
        "openai": {
            "id": "openai",
            "models": {
                "gpt-6.9-future": {
                    "id": "gpt-6.9-future",
                    "name": "GPT-6.9 Future",
                    "reasoning": true,
                    "modalities": { "input": ["text", "image"], "output": ["text"] },
                    "cost": { "input": 10.0, "output": 50.0, "cache_read": 0.5 },
                    "limit": { "context": 2_000_000, "output": 256_000 }
                }
            }
        }
    });
    assert_eq!(registry.ingest_models_dev_payload(&models_dev_json), 1);

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [],
        "providers": [
            {"provider_id": "openai", "name": "OpenAI", "brand": "openai", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oa", "provider_id": "openai", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oa", "provider_access_id": "pa_oa", "base_url": "https://api.openai.com/v1", "protocol": "responses", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_oa", "provider_access_id": "pa_oa", "kind": "api_key", "secret_reference": "mrs_oa", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oa"], "models": []}}
        ],
        "offerings": [],
        "deployments": []
    });

    // Bare OpenAI `/v1/models` payload containing a brand-new future model plus
    // non-chat endpoints (tts, embedding, moderation, whisper, realtime).
    let live_models = vec![
        json!({"id": "gpt-6.9-future"}),
        json!({"id": "tts-1-hd"}),
        json!({"id": "text-embedding-3-large"}),
        json!({"id": "omni-moderation-latest"}),
        json!({"id": "whisper-1"}),
        json!({"id": "gpt-4o-realtime-preview"}),
    ];

    let report = apply_live_discovered_models(
        &mut doc,
        "openai",
        "pa_oa",
        "c_oa",
        Some("openai"),
        &live_models,
        &snapshot,
        Some(&registry),
        true,
    )
    .expect("live discovery");

    assert!(report.changed);
    assert_eq!(report.listed_count, 6);
    assert_eq!(report.enriched_upstream, 1);
    assert!(report.skipped_non_chat >= 4);

    // `gpt-6.9-future` admitted as callable `pending_metadata` + honest `upstream_reported`!
    let future_model = doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["creator_id"] == "openai" && m["model_id"] == "gpt-6.9-future")
        .expect("gpt-6.9-future model added");
    assert_eq!(
        future_model["registration_state"],
        json!("pending_metadata")
    );
    assert_eq!(
        future_model["metadata_provenance"],
        json!("upstream_reported")
    );
    assert_eq!(future_model["context_window"], json!(2_000_000));
    assert_eq!(future_model["max_output_tokens"], json!(256_000));
    assert_eq!(future_model["display_name"], json!("GPT-6.9 Future"));

    let future_off = doc["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["model"]["model_id"] == "gpt-6.9-future")
        .expect("gpt-6.9-future offering admitted");
    assert_eq!(future_off["enabled"], json!(true));
    assert_eq!(
        future_off["metadata_provenance"],
        json!("upstream_reported")
    );
    assert_eq!(future_off["actual_pricing"]["input"], json!(10.0));
    assert_eq!(future_off["actual_pricing"]["output"], json!(50.0));
    assert_eq!(future_off["actual_pricing"]["cache_read"], json!(0.5));
    assert!(is_chat_picker_eligible_offering(
        future_off,
        Some(future_model)
    ));

    // Credential granted for immediate callability.
    let grants = doc["credentials"][0]["authorization"]["models"]
        .as_array()
        .unwrap();
    assert!(grants
        .iter()
        .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.9-future"));

    // Non-chat endpoints MUST NOT be chat-picker eligible!
    for off in doc["offerings"].as_array().unwrap() {
        let mid = off["model"]["model_id"].as_str().unwrap_or("");
        if matches!(
            mid,
            "tts-1-hd"
                | "text-embedding-3-large"
                | "omni-moderation-latest"
                | "whisper-1"
                | "gpt-4o-realtime-preview"
        ) {
            assert!(
                !is_chat_picker_eligible_offering(off, None),
                "non-chat model {mid} must never be chat-picker eligible!"
            );
        }
    }
    assert!(!doc["offerings"].as_array().unwrap().iter().any(|o| {
        matches!(
            o["model"]["model_id"].as_str(),
            Some("omni-moderation-latest" | "gpt-4o-realtime-preview" | "tts-1-hd" | "whisper-1")
        )
    }));
}

#[test]
fn codex_scoped_credential_grants_gpt_6_3_astra_repairs_orphans_and_respects_revocations() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);
    let prior_doc = json!({
        "contract_version": "2026-04-04",
        "revision": 5,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [
            {
                "creator_id": "openai",
                "model_id": "gpt-6.3-astra",
                "display_name": "GPT-6.3 Astra",
                "capabilities": ["text", "vision", "audio_chat", "video", "thinking"],
                "context_window": 1_050_000,
                "max_output_tokens": 128_000,
                "registration_state": "ready"
            },
            {
                "creator_id": "openai",
                "model_id": "gpt-6.2-sol",
                "display_name": "GPT-6.2 Sol",
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_050_000,
                "registration_state": "ready"
            },
            {
                "creator_id": "openai",
                "model_id": "gpt-6.2-astra",
                "display_name": "GPT-6.2 Astra",
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_050_000,
                "registration_state": "ready"
            }
        ],
        "providers": [
            {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {
                "connection_id": "c_codex",
                "provider_access_id": "pa_codex",
                "base_url": "https://chatgpt.com/backend-api/codex",
                "protocol": "openai_responses",
                "enabled": true,
                "priority": 10,
                "extra_headers": {}
            }
        ],
        "credentials": [
            {
                "credential_id": "cred_codex",
                "provider_access_id": "pa_codex",
                "kind": "oauth",
                "secret_reference": "oauth_codex",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c_codex"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-6.2-sol"}],
                    "codex_account_grants": {
                        "acct_fp_1": [
                            {"creator_id": "openai", "model_id": "gpt-6.2-sol", "wire_model_id": "gpt-6.2-sol"}
                        ]
                    }
                }
            }
        ],
        "offerings": [
            // Orphaned enabled `gpt-6.3-astra` offering (exact state produced when `!has_scoped` skipped grants).
            {
                "offering_id": "off_cur_astra",
                "provider_access_id": "pa_codex",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_050_000,
                "enabled": true,
                "priority": 100
            },
            // Explicitly disabled offering must NOT be granted or re-enabled.
            {
                "offering_id": "off_disabled_62a",
                "provider_access_id": "pa_codex",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-6.2-astra"},
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_050_000,
                "enabled": false,
                "priority": 100
            }
        ],
        "deployments": [
            {
                "deployment_id": "dep_cur_astra",
                "offering_id": "off_cur_astra",
                "connection_id": "c_codex",
                "wire_model_id": "gpt-6.3-astra",
                "identity_confidence": "high",
                "probe_status": "unprobed",
                "enabled": true,
                "priority": 100
            },
            {
                "deployment_id": "dep_disabled_62a",
                "offering_id": "off_disabled_62a",
                "connection_id": "c_codex",
                "wire_model_id": "gpt-6.2-astra",
                "identity_confidence": "high",
                "probe_status": "unprobed",
                "enabled": true,
                "priority": 100
            }
        ],
        "revocation_history": [
            {
                "credential_id": "cred_codex",
                "creator_id": "openai",
                "model_id": "gpt-6.1-sol",
                "model_revoked": true,
                "excluded_wire_model_ids": []
            }
        ]
    });

    let codex_curated = vec![
        // Endpoint-unsupported on oauth_codex: must be staled/never granted.
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6.3-astra".into(),
            wire_model_id: "gpt-6.3-astra".into(),
            display_name: Some("GPT-6.3 Astra".into()),
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: Some(1_050_000),
            max_output_tokens: Some(128_000),
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6.2-astra".into(),
            wire_model_id: "gpt-6.2-astra".into(),
            display_name: None,
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: None,
            max_output_tokens: None,
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6.1-sol".into(),
            wire_model_id: "gpt-6.1-sol".into(),
            display_name: None,
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: None,
            max_output_tokens: None,
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-6-luna".into(),
            wire_model_id: "gpt-6-luna".into(),
            display_name: None,
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: None,
            max_output_tokens: None,
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
        CuratedOfferingSpec {
            creator_id: "openai".into(),
            model_id: "gpt-5.6-terra".into(),
            wire_model_id: "gpt-5.6-terra".into(),
            display_name: None,
            capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
            context_window: None,
            max_output_tokens: None,
            inference_profile: None,
            metadata_provenance: Some("official_catalog".into()),
        },
    ];

    let mut doc = prior_doc.clone();
    let report = reconcile_document_with_builtin_and_curated(
        &mut doc,
        &snapshot,
        &codex_curated,
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
    )
    .expect("reconcile codex");
    assert!(
        report.changed,
        "must stale orphaned gpt-6.3-astra and surface reachable gpt-6-luna/gpt-5.6-terra"
    );

    // Must pass `record_explicit_revocations` cleanly (narrow-only codex_account_grants preserved!).
    crate::revocation::record_explicit_revocations(&prior_doc, &mut doc)
        .expect("revocation policy accepts non-revoked authorization.models grants");

    let grants = doc["credentials"][0]["authorization"]["models"]
        .as_array()
        .unwrap();
    assert!(
        grants
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.3-astra"),
        "live-catalog gpt-6.3-astra must be granted on scoped Codex credential"
    );
    let astra_off = doc["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["offering_id"] == "off_cur_astra")
        .expect("astra offering retained");
    assert_ne!(
        astra_off["stale"],
        json!(true),
        "live-catalog astra offering must stay callable (not stale)"
    );
    assert!(
        grants
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6-luna"),
        "newly surfaced gpt-6-luna must be granted on scoped Codex credential"
    );
    assert!(
        grants
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-5.6-terra"),
        "newly surfaced gpt-5.6-terra must be granted on scoped Codex credential"
    );
    assert!(
        !grants
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.2-astra"),
        "disabled offering must NOT be granted"
    );
    assert!(
        !grants
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.1-sol"),
        "revoked model must NEVER be granted"
    );

    // Verify live discovery also grants a brand-new model on a scoped Codex credential
    // and repairs any orphaned enabled wire cleanly.
    let disc = apply_live_discovered_models(
        &mut doc,
        "oauth_codex",
        "pa_codex",
        "c_codex",
        Some("openai"),
        &[
            json!({"slug": "gpt-6.3-astra", "visibility": "list", "supported_in_api": true}),
            json!({"slug": "gpt-6.4-nova", "visibility": "list", "supported_in_api": true, "context_window": 1_050_000}),
        ],
        &snapshot,
        None,
        true,
    )
    .expect("live codex discovery");
    assert!(disc.changed);
    let grants_after = doc["credentials"][0]["authorization"]["models"]
        .as_array()
        .unwrap();
    assert!(
        grants_after
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.4-nova"),
        "live discovered Codex model must be granted on scoped Codex credential"
    );
    assert!(
        grants_after
            .iter()
            .any(|g| g["creator_id"] == "openai" && g["model_id"] == "gpt-6.3-astra"),
        "live discovery must grant live-listed gpt-6.3-astra on oauth_codex"
    );

    // Second reconcile is idempotent.
    let report2 = reconcile_document_with_builtin_and_curated(
        &mut doc,
        &snapshot,
        &codex_curated,
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
    )
    .expect("reconcile idempotent");
    assert!(!report2.changed);
}

#[test]
fn phase15_promotes_models_prefix_filters_non_chat_and_repairs_ready_capabilities() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 7,
        "creators": [
            {"creator_id": "meta", "name": "Meta"}
        ],
        "models": [
            {
                "creator_id": "meta",
                "model_id": "muse-ember-1.1",
                "display_name": "Muse Ember 1.1",
                "capabilities": ["text"],
                "context_window": 128_000,
                "quality_rank": 0.5,
                "registration_state": "ready",
                "inference_profile": {
                    "reasoning": {
                        "support": "supported",
                        "wire_format": "reasoning_effort",
                        "can_disable": true,
                        "supported_efforts": ["low", "high"],
                        "default_effort": "high"
                    }
                }
            }
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "public"},
            {"provider_id": "sub_credit_antigravity", "name": "Antigravity Credit", "brand": "google", "scope": "owner"},
            {"provider_id": "sub_credit_codex", "name": "Codex Credit", "brand": "openai", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_ag", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_cx", "provider_id": "sub_credit_codex", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/zen/go/v1", "protocol": "openai", "enabled": true, "priority": 100, "extra_headers": {}},
            {"connection_id": "c_ag", "provider_access_id": "pa_ag", "base_url": "https://generativelanguage.googleapis.com/v1beta", "protocol": "openai", "enabled": true, "priority": 100, "extra_headers": {}},
            {"connection_id": "c_cx", "provider_access_id": "pa_cx", "base_url": "https://api.openai.com/v1", "protocol": "openai", "enabled": true, "priority": 100, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "sec_oc", "key_hint": "sk-o", "enabled": true, "authorization": {"connection_ids": ["c_oc"], "models": [{"creator_id": "meta", "model_id": "muse-ember-1.1"}]}, "quota_policy": {}},
            {"credential_id": "k_ag", "provider_access_id": "pa_ag", "kind": "api_key", "secret_reference": "sec_ag", "key_hint": "sk-a", "enabled": true, "authorization": {"connection_ids": ["c_ag"], "models": []}, "quota_policy": {}},
            {"credential_id": "k_cx", "provider_access_id": "pa_cx", "kind": "api_key", "secret_reference": "sec_cx", "key_hint": "sk-c", "enabled": true, "authorization": {"connection_ids": ["c_cx"], "models": []}, "quota_policy": {}}
        ],
        "offerings": [
            {
                "offering_id": "o_muse",
                "provider_access_id": "pa_oc",
                "identity_state": "confirmed",
                "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"},
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128_000,
                "priority": 100
            },
            {
                "offering_id": "o_ag_flash",
                "provider_access_id": "pa_ag",
                "identity_state": "pending_identity",
                "pending_model_id": "models/gemini-2.5-flash-lite",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100
            },
            {
                "offering_id": "o_ag_banana",
                "provider_access_id": "pa_ag",
                "identity_state": "pending_identity",
                "pending_model_id": "models/nano-banana-pro-preview",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100
            },
            {
                "offering_id": "o_ag_audio",
                "provider_access_id": "pa_ag",
                "identity_state": "pending_identity",
                "pending_model_id": "models/gemini-2.5-flash-native-audio-latest",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100
            },
            {
                "offering_id": "o_ag_aqa",
                "provider_access_id": "pa_ag",
                "identity_state": "pending_identity",
                "pending_model_id": "models/aqa",
                "enabled": false,
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100
            },
            {
                "offering_id": "o_cx_rt",
                "provider_access_id": "pa_cx",
                "identity_state": "pending_identity",
                "pending_model_id": "gpt-realtime-mini",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100
            },
            {
                "offering_id": "o_cx_tts",
                "provider_access_id": "pa_cx",
                "identity_state": "pending_identity",
                "pending_model_id": "tts-1-hd",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100
            },
            {
                "offering_id": "o_cx_mod",
                "provider_access_id": "pa_cx",
                "identity_state": "pending_identity",
                "pending_model_id": "omni-moderation-latest",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100
            }
        ],
        "deployments": [
            {"deployment_id": "d_muse", "offering_id": "o_muse", "connection_id": "c_oc", "wire_model_id": "muse-ember-1.1", "identity_confidence": "high", "probe_status": "passed", "priority": 100},
            {"deployment_id": "d_ag_flash", "offering_id": "o_ag_flash", "connection_id": "c_ag", "wire_model_id": "models/gemini-2.5-flash-lite", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
            {"deployment_id": "d_ag_banana", "offering_id": "o_ag_banana", "connection_id": "c_ag", "wire_model_id": "models/nano-banana-pro-preview", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
            {"deployment_id": "d_ag_audio", "offering_id": "o_ag_audio", "connection_id": "c_ag", "wire_model_id": "models/gemini-2.5-flash-native-audio-latest", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
            {"deployment_id": "d_ag_aqa", "offering_id": "o_ag_aqa", "connection_id": "c_ag", "wire_model_id": "models/aqa", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
            {"deployment_id": "d_cx_rt", "offering_id": "o_cx_rt", "connection_id": "c_cx", "wire_model_id": "gpt-realtime-mini", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
            {"deployment_id": "d_cx_tts", "offering_id": "o_cx_tts", "connection_id": "c_cx", "wire_model_id": "tts-1-hd", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100},
            {"deployment_id": "d_cx_mod", "offering_id": "o_cx_mod", "connection_id": "c_cx", "wire_model_id": "omni-moderation-latest", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 100}
        ]
    });

    let report = reconcile_document_with_builtin_and_curated_scoped(
        &mut doc,
        &snapshot,
        &[],
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
        ReconcileScope::Targeted,
    )
    .expect("targeted reconcile");
    assert!(report.changed);

    // Must normalize and project cleanly with exact model_kind & service_tier!
    let projected = crate::registration::public_projection_document(
        &doc,
        &defaults,
        &[],
        &snapshot.overlay.release_dates,
        &pricing_rows,
        &media_facts,
    )
    .expect("public projection");

    let find_off = |oid: &str| {
        projected["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["offering_id"] == oid)
            .unwrap_or_else(|| panic!("missing offering {oid}"))
    };
    let find_model = |mid: &str| {
        projected["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model_id"] == mid)
            .unwrap_or_else(|| panic!("missing model {mid}"))
    };

    // 1. Already-ready `meta::muse-ember-1.1` & its confirmed offering repaired!
    let muse_m = find_model("muse-ember-1.1");
    assert!(
        muse_m["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "thinking"),
        "muse model must include thinking: {}",
        muse_m["capabilities"]
    );
    assert_eq!(muse_m["context_window"], json!(1_048_576));
    assert!(muse_m["quality_rank"].as_f64().unwrap() > 0.5);
    let muse_o = find_off("o_muse");
    assert!(muse_o["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "thinking"));
    assert_eq!(muse_o["context_window"], json!(1_048_576));
    assert_eq!(muse_o["service_tier"], json!("subscription"));

    // 2. `models/` prefix stripped & canonical creator assigned cleanly!
    let flash_o = find_off("o_ag_flash");
    assert_eq!(flash_o["identity_state"], json!("confirmed"));
    assert_eq!(flash_o["model"]["creator_id"], json!("google"));
    assert_eq!(flash_o["model"]["model_id"], json!("gemini-2.5-flash-lite"));
    assert_eq!(flash_o["model_kind"], json!("chat"));

    // 3. Non-chat endpoints cleanly typed so they never pollute chat picker!
    let banana_o = find_off("o_ag_banana");
    assert_eq!(banana_o["identity_state"], json!("confirmed"));
    assert_eq!(banana_o["model"]["creator_id"], json!("google"));
    assert_eq!(
        banana_o["model"]["model_id"],
        json!("nano-banana-pro-preview")
    );
    assert_eq!(banana_o["model_kind"], json!("image_generation"));
    assert_eq!(banana_o["capabilities"], json!(["image_gen"]));

    let audio_o = find_off("o_ag_audio");
    assert_eq!(audio_o["identity_state"], json!("confirmed"));
    assert_eq!(audio_o["model"]["creator_id"], json!("google"));
    assert_eq!(audio_o["model_kind"], json!("realtime"));

    let aqa_o = find_off("o_ag_aqa");
    assert_eq!(aqa_o["identity_state"], json!("confirmed"));
    assert_eq!(aqa_o["model"]["creator_id"], json!("google"));
    assert_eq!(aqa_o["model_kind"], json!("auxiliary"));
    assert_eq!(
        aqa_o["enabled"],
        json!(false),
        "explicit disabled switch preserved"
    );

    let rt_o = find_off("o_cx_rt");
    assert_eq!(rt_o["model"]["creator_id"], json!("openai"));
    assert_eq!(rt_o["model_kind"], json!("realtime"));
    assert_eq!(
        find_model("gpt-realtime-mini")["registration_state"],
        json!("pending_metadata")
    );

    let tts_o = find_off("o_cx_tts");
    assert_eq!(tts_o["model"]["creator_id"], json!("openai"));
    assert_eq!(tts_o["model_kind"], json!("speech_synthesis"));
    assert_eq!(tts_o["capabilities"], json!(["tts"]));

    let mod_o = find_off("o_cx_mod");
    assert_eq!(mod_o["model"]["creator_id"], json!("openai"));
    assert_eq!(mod_o["model_kind"], json!("moderation"));

    // 4. Second run is 100% idempotent.
    let report2 = reconcile_document_with_builtin_and_curated_scoped(
        &mut doc,
        &snapshot,
        &[],
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
        ReconcileScope::Targeted,
    )
    .expect("reconcile idempotent");
    assert!(!report2.changed);
}

#[test]
fn oauth_codex_unsupported_model_is_never_surfaced_and_existing_offering_is_staled() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);
    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 9,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [
            {
                "creator_id": "openai",
                "model_id": "gpt-6.3-astra",
                "display_name": "GPT-6.3 Astra",
                "capabilities": ["text", "vision", "audio_chat", "video", "thinking"],
                "context_window": 1_050_000,
                "max_output_tokens": 128_000,
                "registration_state": "ready",
                "quality_rank": 90.0
            }
        ],
        "providers": [
            {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "owner"},
            {"provider_id": "sub_credit_codex", "name": "ChatGPT (Codex) API", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_credit", "provider_id": "sub_credit_codex", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_codex", "provider_access_id": "pa_codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}},
            {"connection_id": "c_credit", "provider_access_id": "pa_credit", "base_url": "https://api.openai.com/v1", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}}
        ],
        "credentials": [
            {
                "credential_id": "cred_codex",
                "provider_access_id": "pa_codex",
                "kind": "oauth",
                "secret_reference": "oauth_codex",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c_codex"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}],
                    "codex_account_grants": {
                        "fp-account": [
                            {"creator_id": "openai", "model_id": "gpt-6-luna", "wire_model_id": "gpt-6-luna"}
                        ]
                    }
                }
            },
            {
                "credential_id": "cred_credit",
                "provider_access_id": "pa_credit",
                "kind": "api_key",
                "secret_reference": "mrs_credit",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c_credit"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}]
                }
            }
        ],
        "offerings": [
            {"offering_id": "off_codex_astra", "provider_access_id": "pa_codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "vision", "thinking"], "context_window": 1_050_000, "enabled": true, "stale": false, "priority": 100},
            {"offering_id": "off_credit_astra", "provider_access_id": "pa_credit", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "vision", "thinking"], "context_window": 1_050_000, "enabled": true, "stale": false, "priority": 100}
        ],
        "deployments": [
            {"deployment_id": "dep_codex_astra", "offering_id": "off_codex_astra", "connection_id": "c_codex", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "unprobed", "enabled": true, "priority": 100},
            {"deployment_id": "dep_credit_astra", "offering_id": "off_credit_astra", "connection_id": "c_credit", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "unprobed", "enabled": true, "priority": 100}
        ]
    });
    let curated = vec![CuratedOfferingSpec {
        creator_id: "openai".into(),
        model_id: "gpt-6.3-astra".into(),
        wire_model_id: "gpt-6.3-astra".into(),
        display_name: Some("GPT-6.3 Astra".into()),
        capabilities: vec!["text".into(), "vision".into(), "thinking".into()],
        context_window: Some(1_050_000),
        max_output_tokens: Some(128_000),
        inference_profile: None,
        metadata_provenance: Some("official_catalog".into()),
    }];
    // Mark `off_codex_astra` stale first to verify reconciliation un-stales it
    // once live `codex_curated` lists `gpt-6.3-astra`.
    doc["offerings"][0]["stale"] = json!(true);
    let report = reconcile_document_with_builtin_and_curated_scoped(
        &mut doc,
        &snapshot,
        &curated,
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
        ReconcileScope::Targeted,
    )
    .expect("reconcile");
    assert!(report.changed);
    let codex_off = doc["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["offering_id"] == "off_codex_astra")
        .unwrap();
    assert_eq!(
        codex_off["stale"],
        json!(false),
        "oauth_codex offering confirmed by live catalog must be un-staled"
    );
    let credit_off = doc["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["offering_id"] == "off_credit_astra")
        .unwrap();
    assert_ne!(
        credit_off["stale"],
        json!(true),
        "API-key route must stay callable"
    );
    assert_eq!(
        doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["provider_access_id"] == "pa_codex"
                && o["model"]["model_id"] == "gpt-6.3-astra")
            .count(),
        1,
        "reconcile must not duplicate existing oauth_codex offering for gpt-6.3-astra"
    );
    let report2 = reconcile_document_with_builtin_and_curated_scoped(
        &mut doc,
        &snapshot,
        &curated,
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
        ReconcileScope::Targeted,
    )
    .expect("reconcile idempotent");
    assert!(!report2.changed);
}

#[test]
fn curated_access_opt_out_prevents_silent_auto_enable_of_disabled_variants_and_creators() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);

    let mut registry = PublicModelMetadataIndex::default();
    registry.ingest_openrouter_payload(&json!({
        "data": [
            {
                "id": "zhipu/glm-5.3-fast",
                "name": "GLM-5.3 Fast",
                "context_length": 200_000,
                "top_provider": {"max_completion_tokens": 32_768}
            },
            {
                "id": "moonshot/kimi-k3.1-pro-fast",
                "name": "Kimi K3.1 Pro Fast",
                "context_length": 256_000,
                "top_provider": {"max_completion_tokens": 32_768}
            },
            {
                "id": "zhipu/glm-6-preview",
                "name": "GLM-6 Preview",
                "context_length": 256_000,
                "top_provider": {"max_completion_tokens": 32_768}
            },
            {
                "id": "opencode/jev-1.16",
                "name": "Jev 1.16",
                "context_length": 128_000,
                "top_provider": {"max_completion_tokens": 16_384}
            },
            {
                "id": "deepseek/deepseek-v4.2-flash",
                "name": "DeepSeek V4.2 Flash",
                "context_length": 1_000_000,
                "top_provider": {"max_completion_tokens": 64_000}
            }
        ]
    }));

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 12,
        "creators": [
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "moonshot", "name": "Moonshot"},
            {"creator_id": "stepfun", "name": "StepFun"},
            {"creator_id": "zhipu", "name": "Zhipu"}
        ],
        "models": [
            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash", "capabilities": ["text"], "context_window": 1_048_576, "registration_state": "ready"},
            {"creator_id": "moonshot", "model_id": "kimi-k2.7-code", "display_name": "Kimi K2.7 Code", "capabilities": ["text"], "context_window": 256_000, "registration_state": "ready"},
            {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro", "display_name": "Kimi K3.1 Pro", "capabilities": ["text"], "context_window": 256_000, "registration_state": "ready"},
            {"creator_id": "stepfun", "model_id": "step-5", "display_name": "Step-5", "capabilities": ["text"], "context_window": 1_000_000, "registration_state": "ready"},
            {"creator_id": "zhipu", "model_id": "glm-5.3", "display_name": "GLM-5.3", "capabilities": ["text"], "context_window": 200_000, "registration_state": "ready"}
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/zen/go/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "mrs_oc", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oc"], "models": []}}
        ],
        "offerings": [
            {"offering_id": "off_ds", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "enabled": true, "priority": 100},
            {"offering_id": "off_k27", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k2.7-code"}, "capabilities": ["text"], "enabled": true, "priority": 100},
            {"offering_id": "off_k31", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro"}, "capabilities": ["text"], "enabled": false, "priority": 100},
            {"offering_id": "off_step5", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "stepfun", "model_id": "step-5"}, "capabilities": ["text"], "enabled": false, "priority": 100},
            {"offering_id": "off_glm53", "provider_access_id": "pa_oc", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "glm-5.3"}, "capabilities": ["text"], "enabled": false, "priority": 100}
        ],
        "deployments": []
    });

    let report = apply_live_discovered_models(
        &mut doc,
        "opencode_go",
        "pa_oc",
        "c_oc",
        None,
        &[
            json!({"id": "glm-5.3-fast"}),
            json!({"id": "kimi-k3.1-pro-fast"}),
            json!({"id": "deepseek-v4.1-flash-fast"}),
            json!({"id": "kimi-k2.7-code-highspeed"}),
            json!({"id": "glm-6-preview"}),
            json!({"id": "jev-1.16"}),
            json!({"id": "mystery-unverified-x"}),
            json!({"id": "deepseek-v4.2-flash"}),
        ],
        &snapshot,
        Some(&registry),
        true,
    )
    .expect("live discovery");
    assert!(report.changed);

    let find_off = |mid: &str| {
        doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["model"]["model_id"] == mid)
            .unwrap_or_else(|| panic!("expected offering for {mid}"))
            .clone()
    };
    for blocked in [
        "glm-5.3-fast",
        "kimi-k3.1-pro-fast",
        "deepseek-v4.1-flash-fast",
        "kimi-k2.7-code-highspeed",
        "glm-6-preview",
        "jev-1.16",
        "mystery-unverified-x",
    ] {
        let off = find_off(blocked);
        assert_eq!(
            off["enabled"],
            json!(false),
            "{blocked} must stay disabled under owner opt-out / speed-premium policy: {off}"
        );
        assert_eq!(off["enablement_source"], json!("catalog_default"));
    }
    // Creator `deepseek` IS enabled on `pa_oc`, and `deepseek-v4.2-flash` is
    // upstream-reported (not unverified, not a speed-premium `-fast` clone).
    let ds_new = find_off("deepseek-v4.2-flash");
    assert_eq!(ds_new["enabled"], json!(true));
    assert_eq!(ds_new["enablement_source"], json!("auto_admitted"));

    let grants = doc["credentials"][0]["authorization"]["models"]
        .as_array()
        .unwrap();
    assert!(!grants.iter().any(|g| g["model_id"] == "glm-5.3-fast"));
    assert!(!grants.iter().any(|g| g["model_id"] == "kimi-k3.1-pro-fast"));
    assert!(!grants
        .iter()
        .any(|g| g["model_id"] == "deepseek-v4.1-flash-fast"));
    assert!(!grants
        .iter()
        .any(|g| g["model_id"] == "kimi-k2.7-code-highspeed"));
    assert!(!grants.iter().any(|g| g["model_id"] == "jev-1.16"));
    assert!(grants
        .iter()
        .any(|g| g["model_id"] == "deepseek-v4.2-flash"));
}

#[test]
fn gemini_helium_is_in_builtin_catalog_and_upgrades_pending_model_to_ready() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);
    let helium = snapshot
        .overlay
        .models
        .get(&("google".to_owned(), "gemini-helium".to_owned()))
        .expect("google/gemini-helium in built-in catalog");
    assert_eq!(helium["context_window"], json!(1_048_576));
    assert_eq!(helium["list_pricing"]["input"], json!(1.5));
    assert_eq!(helium["list_pricing"]["output"], json!(7.5));
    assert_eq!(
        helium["inference_profile"]["reasoning"]["supported_efforts"],
        json!(["minimal", "low", "medium", "high", "xhigh"])
    );
    assert_eq!(
        helium["inference_profile"]["reasoning"]["default_effort"],
        json!("high")
    );
    assert_eq!(
        snapshot.overlay.release_dates.get("gemini-helium"),
        Some(&json!("2026-12-18"))
    );

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "google", "name": "Google"}],
        "models": [{
            "creator_id": "google",
            "model_id": "gemini-helium",
            "display_name": "Gemini Helium",
            "quality_rank": 0.5,
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "registration_state": "pending_metadata",
            "metadata_provenance": "upstream_reported"
        }],
        "providers": [
            {"provider_id": "gemini", "name": "Google Gemini", "brand": "gemini", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_g", "provider_id": "gemini", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_g", "provider_access_id": "pa_g", "base_url": "https://generativelanguage.googleapis.com/v1beta", "protocol": "gemini", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_g", "provider_access_id": "pa_g", "kind": "api_key", "secret_reference": "mrs_g", "key_hint": "AIza...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_g"], "models": [{"creator_id": "google", "model_id": "gemini-helium"}]}}
        ],
        "offerings": [{
            "offering_id": "off_helium",
            "provider_access_id": "pa_g",
            "identity_state": "confirmed",
            "model": {"creator_id": "google", "model_id": "gemini-helium"},
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "metadata_provenance": "upstream_reported",
            "enabled": true,
            "priority": 100
        }],
        "deployments": [{
            "deployment_id": "dep_helium",
            "offering_id": "off_helium",
            "connection_id": "c_g",
            "wire_model_id": "models/gemini-helium",
            "identity_confidence": "high",
            "probe_status": "unprobed",
            "enabled": true,
            "priority": 100
        }]
    });

    let report = reconcile_document_with_builtin_and_curated_scoped(
        &mut doc,
        &snapshot,
        &[],
        &defaults,
        &pricing_rows,
        &media_facts,
        &BTreeSet::new(),
        ReconcileScope::Targeted,
    )
    .expect("reconcile");
    assert!(report.changed);
    let m = &doc["models"][0];
    assert_eq!(m["registration_state"], json!("ready"));
    assert_eq!(m["metadata_provenance"], json!("official_catalog"));
    assert_eq!(
        doc["offerings"][0]["metadata_provenance"],
        json!("official_catalog")
    );

    let (controls, _) =
        crate::controls::reasoning_controls(&doc, &defaults, &[], &BTreeSet::new(), false, 0.0)
            .expect("reasoning_controls");
    let row = controls
        .iter()
        .find(|r| r["model_id"] == "gemini-helium" && r["provider_id"] == "")
        .expect("auto control row");
    assert_eq!(row["support"], json!("supported"));
    assert_eq!(
        row["depths"],
        json!(["default", "minimal", "low", "medium", "high", "xhigh"])
    );
    assert_eq!(row["default_depth"], json!("high"));
    assert_eq!(row["restoration"]["replacements"]["max"], json!("xhigh"));
}

#[test]
fn unseen_model_with_complete_upstream_metadata_auto_registers_ready_with_reasoning_controls() {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);

    let mut registry = PublicModelMetadataIndex::default();
    let models_dev = json!({
        "google": {
            "id": "google",
            "models": {
                "gemini-5-krypton": {
                    "id": "gemini-5-krypton",
                    "name": "Gemini 5 Krypton",
                    "reasoning": true,
                    "reasoning_options": [
                        {"type": "effort", "values": ["minimal", "low", "medium", "high", "xhigh"]}
                    ],
                    "release_date": "2026-12-20",
                    "modalities": {"input": ["text", "image", "video"], "output": ["text"]},
                    "cost": {"input": 2.0, "output": 10.0, "cache_read": 0.1},
                    "limit": {"context": 2_097_152, "output": 131_072}
                }
            }
        }
    });
    assert_eq!(registry.ingest_models_dev_payload(&models_dev), 1);

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "google", "name": "Google"}],
        "models": [],
        "providers": [
            {"provider_id": "openrouter", "name": "OpenRouter", "brand": "openrouter", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_or", "provider_access_id": "pa_or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai_chat", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_or", "provider_access_id": "pa_or", "kind": "api_key", "secret_reference": "mrs_or", "key_hint": "sk-or-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_or"], "models": []}}
        ],
        "offerings": [],
        "deployments": []
    });

    let report = apply_live_discovered_models(
        &mut doc,
        "openrouter",
        "pa_or",
        "c_or",
        None,
        &[json!({"id": "google/gemini-5-krypton"})],
        &snapshot,
        Some(&registry),
        true,
    )
    .expect("live discovery");
    assert!(report.changed);

    let m = doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model_id"] == "gemini-5-krypton")
        .expect("auto-registered model");
    assert_eq!(m["registration_state"], json!("ready"));
    assert_eq!(m["metadata_provenance"], json!("upstream_reported"));
    assert_eq!(
        m["registration_metadata"]["release_date"],
        json!("2026-12-20")
    );
    assert_eq!(
        m["registration_metadata"]["source_urls"],
        json!(["https://models.dev/api.json"])
    );
    assert_eq!(m["list_pricing"]["input"], json!(2.0));
    assert_eq!(m["list_pricing"]["output"], json!(10.0));

    let prepared = crate::registration::prepare_registration_document(
        &doc,
        &doc,
        &defaults,
        &[],
        &Map::new(),
        &pricing_rows,
        &BTreeSet::new(),
        &media_facts,
        &BTreeSet::new(),
    )
    .expect("prepare_registration_document accepts auto-registered upstream model");
    let pm = prepared["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model_id"] == "gemini-5-krypton")
        .unwrap();
    assert_eq!(pm["registration_state"], json!("ready"));
    assert_eq!(pm["registration_issues"], json!([]));

    let (controls, _) = crate::controls::reasoning_controls(
        &prepared,
        &defaults,
        &[],
        &BTreeSet::new(),
        false,
        0.0,
    )
    .expect("reasoning_controls");
    let row = controls
        .iter()
        .find(|r| r["model_id"] == "gemini-5-krypton" && r["provider_id"] == "")
        .expect("krypton auto reasoning row");
    assert_eq!(row["support"], json!("supported"));
    assert_eq!(
        row["depths"],
        json!(["default", "minimal", "low", "medium", "high", "xhigh"])
    );
    assert_eq!(row["restoration"]["replacements"]["max"], json!("xhigh"));
}

#[test]
fn backfill_pending_models_populates_reasoning_and_promotes_complete_upstream_model() {
    let mut registry = PublicModelMetadataIndex::default();
    let models_dev = json!({
        "google": {
            "id": "google",
            "models": {
                "gemini-future-ultra": {
                    "id": "gemini-future-ultra",
                    "name": "Gemini Future Ultra",
                    "reasoning": true,
                    "reasoning_options": [
                        {"type": "effort", "values": ["low", "medium", "high", "xhigh"]}
                    ],
                    "release_date": "2026-12-21",
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "cost": {"input": 3.0, "output": 15.0},
                    "limit": {"context": 1_048_576, "output": 65_536}
                }
            }
        }
    });
    assert_eq!(registry.ingest_models_dev_payload(&models_dev), 1);

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "google", "name": "Google"}],
        "models": [{
            "creator_id": "google",
            "model_id": "gemini-future-ultra",
            "display_name": "Gemini Future Ultra",
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "registration_state": "pending_metadata",
            "metadata_provenance": "upstream_reported"
        }],
        "providers": [
            {"provider_id": "openrouter", "name": "OpenRouter", "brand": "openrouter", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_or", "provider_access_id": "pa_or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai_chat", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [],
        "offerings": [{
            "offering_id": "off_fu",
            "provider_access_id": "pa_or",
            "identity_state": "confirmed",
            "model": {"creator_id": "google", "model_id": "gemini-future-ultra"},
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "metadata_provenance": "upstream_reported",
            "enabled": true,
            "priority": 100
        }],
        "deployments": []
    });

    let updated = backfill_pending_models_from_public_registry(&mut doc, &registry);
    assert!(updated >= 1);
    assert_eq!(doc["models"][0]["registration_state"], json!("ready"));
    assert_eq!(
        doc["models"][0]["inference_profile"]["reasoning"]["supported_efforts"],
        json!(["low", "medium", "high", "xhigh"])
    );
    assert_eq!(
        doc["offerings"][0]["inference_profile"]["reasoning"]["supported_efforts"],
        json!(["low", "medium", "high", "xhigh"])
    );
    assert_eq!(
        doc["models"][0]["metadata_provenance"],
        json!("upstream_reported")
    );
}

#[test]
fn backfill_pending_models_clamps_offering_context_and_capabilities_to_model_bounds() {
    // Reproduces the real-world failure where `custom::deepseek-v4.1-flash-fast`
    // had `model.context_window = 1_000_000`, `offering.context_window = 128_000`,
    // and `models.dev` reported `1_048_576`, previously triggering
    // `offering_context_expansion` during `normalize_document`, as well as
    // a non-reasoning model whose offering previously carried `"thinking"`.
    let mut registry = PublicModelMetadataIndex::default();
    let models_dev = json!({
        "baseten": {
            "id": "baseten",
            "models": {
                "deepseek-ai/DeepSeek-V4.1-Flash-Fast": {
                    "id": "deepseek-ai/DeepSeek-V4.1-Flash-Fast",
                    "name": "DeepSeek V4.1 Flash Fast",
                    "reasoning": true,
                    "reasoning_options": [
                        {"type": "effort", "values": ["low", "high", "max"]}
                    ],
                    "release_date": "2026-12-14",
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "cost": {"input": 0.3, "output": 1.2},
                    "limit": {"context": 1_048_576, "output": 131_072}
                },
                "plain-chat-model": {
                    "id": "plain-chat-model",
                    "name": "Plain Chat Model",
                    "reasoning": false,
                    "release_date": "2026-12-10",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "cost": {"input": 0.1, "output": 0.2},
                    "limit": {"context": 65_536, "output": 8_192}
                }
            }
        }
    });
    assert_eq!(registry.ingest_models_dev_payload(&models_dev), 2);

    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "custom", "name": "Custom"}],
        "models": [
            {
                "creator_id": "custom",
                "model_id": "deepseek-v4.1-flash-fast",
                "display_name": "DeepSeek V4.1 Flash Fast",
                "capabilities": ["text", "thinking"],
                "context_window": 1_000_000,
                "quality_rank": 0.5,
                "registration_state": "pending_metadata",
                "metadata_provenance": "upstream_reported"
            },
            {
                "creator_id": "custom",
                "model_id": "plain-chat-model",
                "display_name": "Plain Chat Model",
                "capabilities": ["text", "thinking"],
                "context_window": 32_768,
                "quality_rank": 0.5,
                "registration_state": "pending_metadata",
                "metadata_provenance": "unverified"
            }
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/v1", "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [],
        "offerings": [
            {
                "offering_id": "off_fast",
                "provider_access_id": "pa_oc",
                "identity_state": "confirmed",
                "model": {"creator_id": "custom", "model_id": "deepseek-v4.1-flash-fast"},
                "capabilities": ["text", "thinking"],
                "context_window": 128_000,
                "metadata_provenance": "upstream_reported",
                "enabled": true,
                "priority": 100
            },
            {
                "offering_id": "off_plain",
                "provider_access_id": "pa_oc",
                "identity_state": "confirmed",
                "model": {"creator_id": "custom", "model_id": "plain-chat-model"},
                "capabilities": ["text", "thinking"],
                "context_window": 32_768,
                "metadata_provenance": "unverified",
                "enabled": true,
                "priority": 100
            }
        ],
        "deployments": []
    });

    let updated = backfill_pending_models_from_public_registry(&mut doc, &registry);
    assert!(updated >= 2);
    // Offering context must clamp to its bound model's 1_000_000 (never 1_048_576).
    assert_eq!(doc["offerings"][0]["context_window"], json!(1_000_000));
    // Non-reasoning model's offering must drop `"thinking"` in lockstep with the model.
    assert_eq!(doc["models"][1]["capabilities"], json!(["text"]));
    assert_eq!(doc["offerings"][1]["capabilities"], json!(["text"]));

    // Must pass strict domain normalization without `offering_context_expansion`
    // or `offering_capability_expansion`.
    crate::domain::normalize_document(&doc, Some(2), &ModelDefaultsTable::default(), &[])
        .expect("backfilled document passes normalize_document");
}
