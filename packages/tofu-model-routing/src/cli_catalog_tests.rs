use super::*;
use crate::controls::reasoning_controls;
use crate::domain::{empty_document, normalize_document};
use crate::model_defaults::ModelDefaultsTable;
use crate::selection::CompiledAuthority;
use crate::traversal::{compile_candidates, CompileOptions};

#[test]
fn reconciles_opencode_free_and_go_duplicates_into_one_canonical_model() {
    let mut base = empty_document(1);
    base["creators"] = json!([
        {"creator_id": "deepseek", "name": "DeepSeek"},
        {"creator_id": "anthropic", "name": "Anthropic"}
    ]);
    base["models"] = json!([
        {
            "creator_id": "deepseek",
            "model_id": "deepseek-v4.1-flash",
            "display_name": "DeepSeek V4.1 Flash",
            "capabilities": ["text", "vision", "thinking"],
            "context_window": 1_000_000,
            "quality_rank": 1
        },
        {
            "creator_id": "anthropic",
            "model_id": "claude-haiku-5-5",
            "display_name": "Claude Haiku 5.5",
            "capabilities": ["text", "vision", "thinking"],
            "context_window": 1_000_000,
            "quality_rank": 1
        }
    ]);

    let input = CliCatalogInput {
        runtime: "opencode_acp".into(),
        subscription: "opencode".into(),
        label: "OpenCode (CLI)".into(),
        brand: "opencode".into(),
        models: vec![
            CliCatalogModel {
                wire_model_id: "opencode/muse-ember-1.1-free".into(),
                display_name: "OpenCode / Muse Ember 1.1 Free".into(),
                free: true,
            },
            CliCatalogModel {
                wire_model_id: "opencode-go/muse-ember-1.1-free".into(),
                display_name: "OpenCode Go / Muse Ember 1.1 Free".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "opencode/deepseek-v4.1-flash-free".into(),
                display_name: "OpenCode / DeepSeek V4.1 Flash Free".into(),
                free: true,
            },
            CliCatalogModel {
                wire_model_id: "opencode-go/deepseek-v4.1-flash".into(),
                display_name: "OpenCode Go / DeepSeek V4.1 Flash".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "opencode-go/claude-haiku-5-5".into(),
                display_name: "OpenCode Go / Claude Haiku 5.5".into(),
                free: false,
            },
        ],
    };

    let reconciled = reconcile_local_cli_catalog(&base, &input);
    let normalized =
        normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();

    // Muse Ember 1.1 collapses into ONE canonical meta/muse-ember-1.1 Model,
    // with TWO cleanly separated Offerings: one `free` tier (`free_tier: true`)
    // and one `subscription` tier (`free_tier` absent — never tainted as Free!).
    let muse_models: Vec<&Value> = normalized["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["model_id"] == "muse-ember-1.1")
        .collect();
    assert_eq!(muse_models.len(), 1);
    assert_eq!(muse_models[0]["creator_id"], "meta");
    assert_eq!(muse_models[0]["display_name"], "Muse Ember 1.1");
    assert_eq!(muse_models[0]["registration_state"], "pending_metadata");

    let muse_offerings: Vec<&Value> = normalized["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["model"]["model_id"] == "muse-ember-1.1")
        .collect();
    assert_eq!(muse_offerings.len(), 2);
    let free_off = muse_offerings
        .iter()
        .find(|o| o["service_tier"] == "free")
        .expect("free offering");
    let sub_off = muse_offerings
        .iter()
        .find(|o| o["service_tier"] == "subscription")
        .expect("subscription offering");
    assert_eq!(free_off["free_tier"], true);
    assert!(sub_off.get("free_tier").is_none());

    // DeepSeek V4.1 Flash also keeps paid/subscription separate from free AND
    // preserves `"thinking"` capability from its bound official Model!
    let ds_offerings: Vec<&Value> = normalized["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["model"]["model_id"] == "deepseek-v4.1-flash")
        .collect();
    assert_eq!(ds_offerings.len(), 2);
    for ds_off in &ds_offerings {
        let caps: Vec<&str> = ds_off["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            caps.contains(&"thinking"),
            "expected thinking on CLI offering: {caps:?}"
        );
    }

    let authority = CompiledAuthority::from_normalized(normalized.clone()).unwrap();
    let sel = authority
        .resolve_compatible_model("opencode/muse-ember-1.1-free", "", "")
        .unwrap();
    let out = compile_candidates(
        &authority,
        &sel,
        &CompileOptions {
            required_capabilities: vec!["text".into()],
            required_context: 1,
            required_protocols: vec!["openai".into(), "local_cli".into()],
            ..CompileOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(out.candidates.len(), 2);
    // Free deployment ranks ahead of Go CLI deployment.
    assert_eq!(
        out.candidates[0].deployment["wire_model_id"],
        "opencode/muse-ember-1.1-free"
    );
    assert_eq!(out.candidates[0].deployment["free_tier"], true);
    assert_eq!(out.candidates[0].connection["protocol"], "local_cli");
}

#[test]
fn folds_antigravity_effort_variants_and_exposes_reasoning_depths() {
    let mut base = empty_document(1);
    base["creators"] = json!([{"creator_id": "anthropic", "name": "Anthropic"}]);
    base["models"] = json!([{
        "creator_id": "anthropic",
        "model_id": "claude-opus-5-5",
        "display_name": "Claude Opus 5.5",
        "capabilities": ["text", "vision", "thinking"],
        "context_window": 1_000_000,
        "quality_rank": 1
    }]);

    let input = CliCatalogInput {
        runtime: "acp".into(),
        subscription: "antigravity".into(),
        label: "Antigravity (CLI)".into(),
        brand: "antigravity".into(),
        models: vec![
            CliCatalogModel {
                wire_model_id: "gemini-4-neon-low".into(),
                display_name: "Gemini 4 Neon (Low)".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "gemini-4-neon-medium".into(),
                display_name: "Gemini 4 Neon (Medium)".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "gemini-4-neon-high".into(),
                display_name: "Gemini 4 Neon (High)".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "gemini-4-neon-xhigh".into(),
                display_name: "Gemini 4 Neon (XHigh)".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "claude-opus-5-5-low".into(),
                display_name: "Claude Opus 5.5 (Low)".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "claude-opus-5-5-high".into(),
                display_name: "Claude Opus 5.5 (High)".into(),
                free: false,
            },
        ],
    };

    let reconciled = reconcile_local_cli_catalog(&base, &input);
    let normalized =
        normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();

    // Only 2 offerings: google/gemini-4-neon and anthropic/claude-opus-5-5.
    assert_eq!(normalized["offerings"].as_array().unwrap().len(), 2);
    assert_eq!(normalized["deployments"].as_array().unwrap().len(), 2);

    let neon_dep = normalized["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["wire_model_id"] == "gemini-4-neon-high")
        .unwrap();
    assert_eq!(
        resolve_local_cli_wire_model(neon_dep, Some("xhigh")),
        "gemini-4-neon-xhigh"
    );
    assert_eq!(
        resolve_local_cli_wire_model(neon_dep, Some("max")),
        "gemini-4-neon-xhigh"
    );
    assert_eq!(
        resolve_local_cli_wire_model(neon_dep, Some("off")),
        "gemini-4-neon-low"
    );
    assert_eq!(
        resolve_local_cli_wire_model(neon_dep, Some("default")),
        "gemini-4-neon-high"
    );

    let (rows, _) = reasoning_controls(
        &normalized,
        &ModelDefaultsTable::default(),
        &[],
        &BTreeSet::new(),
        false,
        0.0,
    )
    .unwrap();
    let neon_auto = rows
        .iter()
        .find(|r| r["model_id"] == "gemini-4-neon" && r["provider_id"] == "")
        .unwrap();
    assert_eq!(neon_auto["availability"], "available");
    assert_eq!(neon_auto["support"], "supported");
    assert_eq!(
        neon_auto["depths"],
        json!(["default", "low", "medium", "high", "xhigh"])
    );
}

#[test]
fn non_opencode_cli_free_flags_are_never_promoted_to_free_supply() {
    let mut base = empty_document(1);
    base["creators"] = json!([{"creator_id": "google", "name": "Google"}]);
    base["models"] = json!([{
        "creator_id": "google",
        "model_id": "gemini-4-neon",
        "display_name": "Gemini 4 Neon",
        "capabilities": ["text", "thinking"],
        "context_window": 1_000_000,
        "quality_rank": 1
    }]);
    let input = CliCatalogInput {
        runtime: "acp".into(),
        subscription: "antigravity".into(),
        label: "Antigravity (CLI)".into(),
        brand: "antigravity".into(),
        models: vec![CliCatalogModel {
            wire_model_id: "gemini-4-neon-high".into(),
            display_name: "Gemini 4 Neon (High)".into(),
            // Even a mislabeled cached row must never become free supply
            // outside OpenCode's authoritative catalog.
            free: true,
        }],
    };
    let reconciled = reconcile_local_cli_catalog(&base, &input);
    let normalized =
        normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();
    let offering = normalized["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["model"]["model_id"] == "gemini-4-neon")
        .expect("antigravity offering");
    assert_eq!(offering["service_tier"], "subscription");
    assert!(
        offering.get("free_tier").is_none(),
        "Antigravity must not be promoted to free_tier: {offering}"
    );
    let deployment = normalized["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["wire_model_id"] == "gemini-4-neon-high")
        .expect("antigravity deployment");
    assert!(deployment.get("free_tier").is_none());
}

#[test]
fn auto_provider_prefers_native_http_over_local_cli_and_uses_cli_when_sole_route() {
    let mut base = empty_document(1);
    base["creators"] = json!([{"creator_id": "deepseek", "name": "DeepSeek"}]);
    base["models"] = json!([{
        "creator_id": "deepseek",
        "model_id": "deepseek-v4.1-flash",
        "display_name": "DeepSeek V4.1 Flash",
        "capabilities": ["text", "thinking"],
        "context_window": 1_000_000,
        "quality_rank": 1,
        "inference_profile": {
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "supported_efforts": ["low", "high"],
                "default_effort": "high"
            }
        }
    }]);
    base["providers"] = json!([{
        "provider_id": "deepseek_api",
        "name": "DeepSeek API",
        "scope": "public"
    }]);
    base["provider_accesses"] = json!([{
        "provider_access_id": "pa_ds",
        "provider_id": "deepseek_api",
        "enabled": true,
        "quota_policy": {}
    }]);
    base["connections"] = json!([{
        "connection_id": "conn_ds",
        "provider_access_id": "pa_ds",
        "base_url": "https://api.deepseek.com/v1",
        "protocol": "openai",
        "enabled": true,
        "priority": 100,
        "extra_headers": {}
    }]);
    base["credentials"] = json!([{
        "credential_id": "cred_ds",
        "provider_access_id": "pa_ds",
        "kind": "api_key",
        "secret_reference": "sec_ds",
        "key_hint": "sk-...1",
        "enabled": true,
        "authorization": {
            "connection_ids": ["conn_ds"],
            "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash"}]
        },
        "quota_policy": {}
    }]);
    base["offerings"] = json!([{
        "offering_id": "off_ds",
        "provider_access_id": "pa_ds",
        "identity_state": "confirmed",
        "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash"},
        "enabled": true,
        "capabilities": ["text", "thinking"],
        "context_window": 1_000_000,
        "priority": 200
    }]);
    base["deployments"] = json!([{
        "deployment_id": "dep_ds",
        "offering_id": "off_ds",
        "connection_id": "conn_ds",
        "wire_model_id": "deepseek-v4.1-flash",
        "identity_confidence": "high",
        "probe_status": "passed",
        "priority": 100
    }]);

    let input = CliCatalogInput {
        runtime: "opencode_acp".into(),
        subscription: "opencode".into(),
        label: "OpenCode (CLI)".into(),
        brand: "opencode".into(),
        models: vec![
            CliCatalogModel {
                wire_model_id: "opencode/deepseek-v4.1-flash-free".into(),
                display_name: "OpenCode / DeepSeek V4.1 Flash Free".into(),
                free: true,
            },
            CliCatalogModel {
                wire_model_id: "opencode/muse-ember-1.1-free".into(),
                display_name: "OpenCode / Muse Ember 1.1 Free".into(),
                free: true,
            },
        ],
    };
    let doc = normalize_document(
        &reconcile_local_cli_catalog(&base, &input),
        None,
        &ModelDefaultsTable::default(),
        &[],
    )
    .unwrap();
    let authority = CompiledAuthority::from_normalized(doc.clone()).unwrap();
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        required_context: 1,
        required_protocols: vec!["openai".into(), "local_cli".into()],
        ..CompileOptions::default()
    };

    // 1. Auto mode prefers native HTTP even when HTTP offering priority is lower (200 > 100).
    let auto_ds = authority
        .resolve_compatible_model("deepseek-v4.1-flash", "", "")
        .unwrap();
    let out_auto = compile_candidates(&authority, &auto_ds, &opts, None).unwrap();
    assert_eq!(
        out_auto.candidates[0].provider["provider_id"],
        "deepseek_api"
    );
    assert_eq!(
        out_auto.candidates[1].provider["provider_id"],
        "local_cli:opencode"
    );

    // 2. Explicit CLI provider selection wins.
    let cli_ds = authority
        .resolve_compatible_model("deepseek-v4.1-flash", "", "local_cli:opencode")
        .unwrap();
    let out_cli = compile_candidates(&authority, &cli_ds, &opts, None).unwrap();
    assert_eq!(
        out_cli.candidates[0].provider["provider_id"],
        "local_cli:opencode"
    );

    // 3. CLI-only model (`muse-ember-1.1`) automatically selects local_cli in auto mode.
    let auto_muse = authority
        .resolve_compatible_model("muse-ember-1.1", "", "")
        .unwrap();
    let out_muse = compile_candidates(&authority, &auto_muse, &opts, None).unwrap();
    assert_eq!(
        out_muse.candidates[0].provider["provider_id"],
        "local_cli:opencode"
    );

    // 4. Auto reasoning_controls for DeepSeek keeps native HTTP depths (`low`, `high`)
    //    instead of getting degraded by CLI's unknown reasoning profile!
    let (rows, _) = reasoning_controls(
        &doc,
        &ModelDefaultsTable::default(),
        &[],
        &BTreeSet::new(),
        false,
        0.0,
    )
    .unwrap();
    let ds_auto = rows
        .iter()
        .find(|r| r["model_id"] == "deepseek-v4.1-flash" && r["provider_id"] == "")
        .unwrap();
    assert_eq!(ds_auto["support"], "supported");
    assert_eq!(ds_auto["depths"], json!(["default", "low", "high"]));
}

#[test]
fn pending_metadata_and_pending_identity_are_callable_while_disabled_is_blocked() {
    let mut base = empty_document(1);
    base["creators"] = json!([{"creator_id": "acme", "name": "Acme"}]);
    base["models"] = json!([
        {
            "creator_id": "acme",
            "model_id": "draft-alpha",
            "display_name": "Draft Alpha",
            "capabilities": ["text"],
            "context_window": 128_000,
            "quality_rank": 0.5,
            "registration_state": "pending_metadata"
        },
        {
            "creator_id": "acme",
            "model_id": "retired-beta",
            "display_name": "Retired Beta",
            "capabilities": ["text"],
            "context_window": 128_000,
            "quality_rank": 0.5,
            "registration_state": "disabled"
        }
    ]);
    base["providers"] = json!([{
        "provider_id": "acme_custom",
        "name": "Acme Custom",
        "scope": "public"
    }]);
    base["provider_accesses"] = json!([{
        "provider_access_id": "pa_acme",
        "provider_id": "acme_custom",
        "enabled": true,
        "quota_policy": {}
    }]);
    base["connections"] = json!([{
        "connection_id": "conn_acme",
        "provider_access_id": "pa_acme",
        "base_url": "https://api.acme.example/v1",
        "protocol": "openai",
        "enabled": true,
        "priority": 100,
        "extra_headers": {}
    }]);
    base["credentials"] = json!([{
        "credential_id": "cred_acme",
        "provider_access_id": "pa_acme",
        "kind": "api_key",
        "secret_reference": "sec_acme",
        "key_hint": "sk-...a",
        "enabled": true,
        "authorization": {
            "connection_ids": ["conn_acme"],
            "models": [
                {"creator_id": "acme", "model_id": "draft-alpha"},
                {"creator_id": "acme", "model_id": "retired-beta"}
            ],
            "offering_ids": ["off_pending_allowed"]
        },
        "quota_policy": {}
    }]);
    base["offerings"] = json!([
        {
            "offering_id": "off_draft",
            "provider_access_id": "pa_acme",
            "identity_state": "confirmed",
            "model": {"creator_id": "acme", "model_id": "draft-alpha"},
            "enabled": true,
            "capabilities": ["text"],
            "context_window": 128_000,
            "priority": 100
        },
        {
            "offering_id": "off_disabled",
            "provider_access_id": "pa_acme",
            "identity_state": "confirmed",
            "model": {"creator_id": "acme", "model_id": "retired-beta"},
            "enabled": true,
            "capabilities": ["text"],
            "context_window": 128_000,
            "priority": 100
        },
        {
            "offering_id": "off_pending_allowed",
            "provider_access_id": "pa_acme",
            "identity_state": "pending_identity",
            "pending_model_id": "custom/unregistered-v1",
            "enabled": true,
            "capabilities": ["text"],
            "context_window": 128_000,
            "priority": 100
        },
        {
            "offering_id": "off_pending_denied",
            "provider_access_id": "pa_acme",
            "identity_state": "pending_identity",
            "pending_model_id": "custom/unregistered-denied",
            "enabled": true,
            "capabilities": ["text"],
            "context_window": 128_000,
            "priority": 100
        }
    ]);
    base["deployments"] = json!([
        {
            "deployment_id": "dep_draft",
            "offering_id": "off_draft",
            "connection_id": "conn_acme",
            "wire_model_id": "draft-alpha",
            "identity_confidence": "medium",
            "probe_status": "unprobed",
            "priority": 100
        },
        {
            "deployment_id": "dep_disabled",
            "offering_id": "off_disabled",
            "connection_id": "conn_acme",
            "wire_model_id": "retired-beta",
            "identity_confidence": "high",
            "probe_status": "passed",
            "priority": 100
        },
        {
            "deployment_id": "dep_pending_allowed",
            "offering_id": "off_pending_allowed",
            "connection_id": "conn_acme",
            "wire_model_id": "custom/unregistered-v1",
            "identity_confidence": "pending",
            "probe_status": "unprobed",
            "priority": 100
        },
        {
            "deployment_id": "dep_pending_denied",
            "offering_id": "off_pending_denied",
            "connection_id": "conn_acme",
            "wire_model_id": "custom/unregistered-denied",
            "identity_confidence": "pending",
            "probe_status": "unprobed",
            "priority": 100
        }
    ]);

    let doc = normalize_document(&base, None, &ModelDefaultsTable::default(), &[]).unwrap();
    let authority = CompiledAuthority::from_normalized(doc).unwrap();
    let opts = CompileOptions {
        required_capabilities: vec!["text".into()],
        required_context: 1,
        required_protocols: vec!["openai".into()],
        ..CompileOptions::default()
    };

    // 1. pending_metadata model is callable.
    let draft_sel = authority
        .resolve_compatible_model("draft-alpha", "acme", "")
        .unwrap();
    let draft_out = compile_candidates(&authority, &draft_sel, &opts, None).unwrap();
    assert_eq!(draft_out.candidates.len(), 1);
    assert_eq!(
        draft_out.candidates[0].deployment["wire_model_id"],
        "draft-alpha"
    );

    // 2. disabled model is rejected with model_disabled.
    let disabled_sel = authority
        .resolve_compatible_model("retired-beta", "acme", "")
        .unwrap();
    let disabled_out = compile_candidates(&authority, &disabled_sel, &opts, None).unwrap();
    assert!(disabled_out.candidates.is_empty());
    assert!(
        disabled_out.rejections.contains_key("model_disabled"),
        "expected model_disabled rejection, got {:?}",
        disabled_out.rejections
    );

    // 3. pending_identity offering listed in offering_ids is callable.
    let allowed_sel = authority
        .resolve_compatible_model("custom/unregistered-v1", "", "")
        .unwrap();
    let allowed_out = compile_candidates(&authority, &allowed_sel, &opts, None).unwrap();
    assert_eq!(allowed_out.candidates.len(), 1);
    assert_eq!(
        allowed_out.candidates[0].deployment["wire_model_id"],
        "custom/unregistered-v1"
    );

    // 4. pending_identity offering omitted from non-empty offering_ids is rejected.
    let denied_sel = authority
        .resolve_compatible_model("custom/unregistered-denied", "", "")
        .unwrap();
    let denied_out = compile_candidates(&authority, &denied_sel, &opts, None).unwrap();
    assert!(denied_out.candidates.is_empty());
}

#[test]
fn opencode_go_and_local_cli_opencode_converge_without_split_brain_or_free_tainting() {
    let mut base = empty_document(1);
    base["creators"] = json!([
        {"creator_id": "deepseek", "name": "DeepSeek"},
        {"creator_id": "meta", "name": "Meta"}
    ]);
    base["models"] = json!([
        {
            "creator_id": "deepseek",
            "model_id": "deepseek-v4.1-flash-1017",
            "display_name": "DeepSeek V4.1 Flash",
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "quality_rank": 92.0
        },
        {
            "creator_id": "meta",
            "model_id": "muse-ember-1.1",
            "display_name": "Muse Ember 1.1",
            "capabilities": ["text"],
            "context_window": 1_048_576,
            "quality_rank": 85.0,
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
    ]);
    base["providers"] = json!([{
        "provider_id": "opencode_go",
        "name": "OpenCode Go",
        "scope": "public",
        "brand": "opencode"
    }]);
    base["provider_accesses"] = json!([{
        "provider_access_id": "pa_ocgo",
        "provider_id": "opencode_go",
        "enabled": true,
        "quota_policy": {}
    }]);
    base["connections"] = json!([{
        "connection_id": "conn_ocgo",
        "provider_access_id": "pa_ocgo",
        "base_url": "https://opencode.ai/zen/go/v1",
        "protocol": "openai",
        "enabled": true,
        "priority": 100,
        "extra_headers": {}
    }]);
    base["credentials"] = json!([{
        "credential_id": "cred_ocgo",
        "provider_access_id": "pa_ocgo",
        "kind": "api_key",
        "secret_reference": "sec_ocgo",
        "key_hint": "sk-...g",
        "enabled": true,
        "authorization": {
            "connection_ids": ["conn_ocgo"],
            "models": [
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1017"},
                {"creator_id": "meta", "model_id": "muse-ember-1.1"}
            ]
        },
        "quota_policy": {}
    }]);
    base["offerings"] = json!([
        {
            "offering_id": "off_ocgo_ds",
            "provider_access_id": "pa_ocgo",
            "identity_state": "confirmed",
            "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1017"},
            "enabled": true,
            "service_tier": "subscription",
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "priority": 100
        },
        {
            "offering_id": "off_ocgo_muse",
            "provider_access_id": "pa_ocgo",
            "identity_state": "confirmed",
            "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"},
            "enabled": true,
            "service_tier": "subscription",
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "priority": 100
        }
    ]);
    base["deployments"] = json!([
        {
            "deployment_id": "dep_ocgo_ds",
            "offering_id": "off_ocgo_ds",
            "connection_id": "conn_ocgo",
            "wire_model_id": "deepseek-v4.1-flash",
            "identity_confidence": "high",
            "probe_status": "passed",
            "priority": 100
        },
        {
            "deployment_id": "dep_ocgo_muse",
            "offering_id": "off_ocgo_muse",
            "connection_id": "conn_ocgo",
            "wire_model_id": "muse-ember-1.1",
            "identity_confidence": "high",
            "probe_status": "passed",
            "priority": 100
        }
    ]);

    let input = CliCatalogInput {
        runtime: "opencode_acp".into(),
        subscription: "opencode".into(),
        label: "OpenCode (CLI)".into(),
        brand: "opencode".into(),
        models: vec![
            CliCatalogModel {
                wire_model_id: "opencode-go/deepseek-v4.1-flash".into(),
                display_name: "OpenCode Go / DeepSeek V4.1 Flash".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "opencode/deepseek-v4.1-flash-free".into(),
                display_name: "OpenCode / DeepSeek V4.1 Flash Free".into(),
                free: true,
            },
            CliCatalogModel {
                wire_model_id: "opencode-go/muse-ember-1.1".into(),
                display_name: "OpenCode Go / Muse Ember 1.1".into(),
                free: false,
            },
            CliCatalogModel {
                wire_model_id: "opencode/muse-ember-1.1-free".into(),
                display_name: "OpenCode / Muse Ember 1.1 Free".into(),
                free: true,
            },
        ],
    };

    let reconciled = reconcile_local_cli_catalog(&base, &input);
    let normalized =
        normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();

    // 1. ZERO split-brain: DeepSeek stays ONE canonical model row bound by BOTH
    //    `opencode_go` and `local_cli:opencode`.
    let ds_models: Vec<&Value> = normalized["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["creator_id"] == "deepseek")
        .collect();
    assert_eq!(ds_models.len(), 1);
    assert_eq!(ds_models[0]["model_id"], "deepseek-v4.1-flash-1017");

    // 2. Capability consistency: `meta::muse-ember-1.1` automatically gains `"thinking"`
    //    in `normalize_document` AND both CLI offerings carry `"thinking"`.
    let muse_model = normalized["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model_id"] == "muse-ember-1.1")
        .unwrap();
    let muse_caps: Vec<&str> = muse_model["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(muse_caps.contains(&"thinking"), "muse caps: {muse_caps:?}");

    // 3. ZERO free-tier tainting: `local_cli:opencode` separates paid/subscription
    //    and free channels into distinct Offerings for each model.
    let cli_ds_offs: Vec<&Value> = normalized["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| {
            o["provider_access_id"] == "pa_local_cli_opencode"
                && o["model"]["model_id"] == "deepseek-v4.1-flash-1017"
        })
        .collect();
    assert_eq!(cli_ds_offs.len(), 2);
    assert!(cli_ds_offs
        .iter()
        .any(|o| o["service_tier"] == "free" && o["free_tier"] == true));
    assert!(cli_ds_offs
        .iter()
        .any(|o| o["service_tier"] == "subscription" && o.get("free_tier").is_none()));

    // 4. Contradictory `service_tier: "paid"` + `free_tier: true` is rejected by domain validation.
    let mut conflicting = normalized.clone();
    conflicting["offerings"][0]["service_tier"] = json!("paid");
    conflicting["offerings"][0]["free_tier"] = json!(true);
    let err =
        normalize_document(&conflicting, None, &ModelDefaultsTable::default(), &[]).unwrap_err();
    assert_eq!(err.kind, "service_tier_conflict");

    // 5. Undated canonical model beats 4-digit MMDD dated snapshot (`1017`) during alias merge.
    let mut alias_doc = empty_document(1);
    alias_doc["creators"] = json!([{"creator_id": "deepseek", "name": "DeepSeek"}]);
    alias_doc["models"] = json!([
        {
            "creator_id": "deepseek",
            "model_id": "deepseek-v4.1-flash-1017",
            "display_name": "DeepSeek V4.1 Flash",
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "quality_rank": 90.0
        },
        {
            "creator_id": "deepseek",
            "model_id": "deepseek-v4.1-flash",
            "display_name": "DeepSeek V4.1 Flash",
            "capabilities": ["text", "thinking"],
            "context_window": 1_048_576,
            "quality_rank": 90.0
        }
    ]);
    let merged = normalize_document(&alias_doc, None, &ModelDefaultsTable::default(), &[]).unwrap();
    assert_eq!(merged["models"].as_array().unwrap().len(), 1);
    assert_eq!(merged["models"][0]["model_id"], "deepseek-v4.1-flash");
}

#[test]
fn empty_cli_probe_preserves_existing_offerings_deployments_and_grants() {
    let base = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [],
        "models": [],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "offerings": [],
        "deployments": [],
        "credentials": [],
        "revocation_history": [],
    });
    let initial = reconcile_local_cli_catalog(
        &base,
        &CliCatalogInput {
            runtime: "acp".into(),
            subscription: "antigravity".into(),
            label: "Antigravity".into(),
            brand: "google".into(),
            models: vec![CliCatalogModel {
                wire_model_id: "gemini-3-pro".into(),
                display_name: "Gemini 3 Pro".into(),
                free: false,
            }],
        },
    );
    let initial_deps = initial["deployments"].as_array().unwrap().len();
    assert!(initial_deps > 0);
    let initial_grants = initial["credentials"][0]["authorization"]["models"]
        .as_array()
        .unwrap()
        .len();
    assert!(initial_grants > 0);

    let after_empty = reconcile_local_cli_catalog(
        &initial,
        &CliCatalogInput {
            runtime: "acp".into(),
            subscription: "antigravity".into(),
            label: "Antigravity".into(),
            brand: "google".into(),
            models: Vec::new(),
        },
    );
    assert_eq!(
        after_empty["deployments"].as_array().unwrap().len(),
        initial_deps
    );
    assert_eq!(
        after_empty["credentials"][0]["authorization"]["models"]
            .as_array()
            .unwrap()
            .len(),
        initial_grants
    );
    assert!(after_empty["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .all(|o| o.get("stale").and_then(Value::as_bool) != Some(true)));
}
