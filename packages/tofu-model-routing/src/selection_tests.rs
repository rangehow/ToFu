use super::*;
use serde_json::json;

fn mref(creator_id: &str, model_id: &str) -> ModelRef {
    ModelRef {
        creator_id: creator_id.into(),
        model_id: model_id.into(),
    }
}

fn sample_authority() -> CompiledAuthority {
    CompiledAuthority::from_normalized(json!({
        "revision": 3,
        "contract_version": "tofu.model-routing/v2",
        "creators": [
            {"creator_id": "openai", "name": "OpenAI"},
            {"creator_id": "anthropic", "name": "Anthropic"},
            {"creator_id": "acme", "name": "Acme"},
        ],
        "models": [
            {"creator_id": "openai", "model_id": "gpt-5.4", "capabilities": ["chat"], "context_window": 128000},
            {"creator_id": "openai", "model_id": "shared-name", "capabilities": ["chat"], "context_window": 64000},
            {"creator_id": "acme", "model_id": "shared-name", "capabilities": ["chat"], "context_window": 64000},
            {"creator_id": "anthropic", "model_id": "claude-4.5", "capabilities": ["chat"], "context_window": 200000},
        ],
        "providers": [
            {"provider_id": "openai", "name": "OpenAI"},
            {"provider_id": "openrouter", "name": "OpenRouter"},
        ],
        "provider_accesses": [
            {"provider_access_id": "acc-oa", "provider_id": "openai", "enabled": true},
            {"provider_access_id": "acc-or", "provider_id": "openrouter", "enabled": true},
        ],
        "connections": [
            {"connection_id": "conn-oa", "provider_access_id": "acc-oa", "base_url": "https://api.openai.com/v1", "protocol": "openai", "priority": 1, "enabled": true},
            {"connection_id": "conn-or", "provider_access_id": "acc-or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai", "priority": 1, "enabled": true},
        ],
        "credentials": [],
        "offerings": [
            {
                "offering_id": "off-gpt54-oa",
                "provider_access_id": "acc-oa",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
                "capabilities": ["chat"],
                "context_window": 128000,
                "enabled": true,
                "stale": false,
                "priority": 1,
            },
            {
                "offering_id": "off-pending-oa",
                "provider_access_id": "acc-oa",
                "identity_state": "pending_identity",
                "pending_model_id": "experimental-alpha",
                "capabilities": ["chat"],
                "context_window": 32768,
                "enabled": true,
                "stale": false,
                "priority": 1,
            },
            {
                "offering_id": "off-ambig-1",
                "provider_access_id": "acc-or",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
                "capabilities": ["chat"],
                "context_window": 128000,
                "enabled": true,
                "stale": false,
                "priority": 1,
            },
            {
                "offering_id": "off-ambig-2",
                "provider_access_id": "acc-or",
                "identity_state": "confirmed",
                "model": {"creator_id": "anthropic", "model_id": "claude-4.5"},
                "capabilities": ["chat"],
                "context_window": 200000,
                "enabled": true,
                "stale": false,
                "priority": 2,
            },
        ],
        "deployments": [
            {
                "deployment_id": "dep-oa-1",
                "offering_id": "off-gpt54-oa",
                "connection_id": "conn-oa",
                "wire_model_id": "gpt-5.4-wire",
                "effort_wire_ids": {"high": "gpt-5.4-wire-high"},
                "priority": 1,
            },
            {
                "deployment_id": "dep-or-1",
                "offering_id": "off-ambig-1",
                "connection_id": "conn-or",
                "wire_model_id": "dup-wire",
                "priority": 1,
            },
            {
                "deployment_id": "dep-or-2",
                "offering_id": "off-ambig-2",
                "connection_id": "conn-or",
                "wire_model_id": "dup-wire",
                "priority": 1,
            },
        ],
        "revocation_history": [],
    }))
    .unwrap()
}

#[test]
fn resolve_model_ref_and_id_handle_exact_respellings_ambiguity_and_missing() {
    let auth = sample_authority();
    assert_eq!(
        auth.resolve_model_ref(&mref("openai", "gpt-5.4")),
        Some(mref("openai", "gpt-5.4"))
    );
    // Canonical key respelling resolves within same creator, not across creators.
    assert_eq!(
        auth.resolve_model_ref(&mref("openai", "gpt_5_4")),
        Some(mref("openai", "gpt-5.4"))
    );
    assert_eq!(auth.resolve_model_ref(&mref("anthropic", "gpt_5_4")), None);

    assert_eq!(
        auth.resolve_model_id("gpt-5.4").unwrap(),
        mref("openai", "gpt-5.4")
    );
    let ambig = auth.resolve_model_id("shared-name").unwrap_err();
    assert_eq!(ambig.kind, "model_identity_ambiguous");
    let missing = auth.resolve_model_id("does-not-exist").unwrap_err();
    assert_eq!(missing.kind, "model_not_found");
}

#[test]
fn resolve_targets_enforces_provider_scope_offering_existence_and_model_registration() {
    let auth = sample_authority();

    // Confirmed provider-scoped offering resolves its bound model ref.
    let (offs, target_mref) = auth
        .resolve_targets(&NativeModelSelection {
            model: None,
            provider_offering: Some(ProviderOfferingRef {
                provider_id: "openai".into(),
                offering_id: "off-gpt54-oa".into(),
            }),
            preferred_provider_id: "openai".into(),
        })
        .unwrap();
    assert_eq!(offs.len(), 1);
    assert_eq!(offs[0]["offering_id"], "off-gpt54-oa");
    assert_eq!(target_mref, Some(mref("openai", "gpt-5.4")));

    // Pending provider-scoped offering preserves target_model=None.
    let (pending_offs, pending_mref) = auth
        .resolve_targets(&NativeModelSelection {
            model: None,
            provider_offering: Some(ProviderOfferingRef {
                provider_id: "openai".into(),
                offering_id: "off-pending-oa".into(),
            }),
            preferred_provider_id: "openai".into(),
        })
        .unwrap();
    assert_eq!(pending_offs[0]["offering_id"], "off-pending-oa");
    assert_eq!(pending_mref, None);

    // Wrong provider for existing offering -> provider_scope_violation.
    let scope_err = auth
        .resolve_targets(&NativeModelSelection {
            model: None,
            provider_offering: Some(ProviderOfferingRef {
                provider_id: "openrouter".into(),
                offering_id: "off-gpt54-oa".into(),
            }),
            preferred_provider_id: "openrouter".into(),
        })
        .unwrap_err();
    assert_eq!(scope_err.kind, "provider_scope_violation");

    // Missing offering -> offering_not_found.
    let missing_off = auth
        .resolve_targets(&NativeModelSelection {
            model: None,
            provider_offering: Some(ProviderOfferingRef {
                provider_id: "openai".into(),
                offering_id: "no-such-offering".into(),
            }),
            preferred_provider_id: "openai".into(),
        })
        .unwrap_err();
    assert_eq!(missing_off.kind, "offering_not_found");

    // Model-ref selection returns all offerings bound to that model (respelling resolved).
    let (model_offs, resolved_ref) = auth
        .resolve_targets(&NativeModelSelection {
            model: Some(mref("openai", "gpt_5_4")),
            provider_offering: None,
            preferred_provider_id: String::new(),
        })
        .unwrap();
    assert_eq!(resolved_ref, Some(mref("openai", "gpt-5.4")));
    let ids: Vec<&str> = model_offs
        .iter()
        .filter_map(|o| o["offering_id"].as_str())
        .collect();
    assert_eq!(ids, vec!["off-gpt54-oa", "off-ambig-1"]);

    // Unregistered model refused.
    let missing_model = auth
        .resolve_targets(&NativeModelSelection {
            model: Some(mref("openai", "unknown")),
            provider_offering: None,
            preferred_provider_id: String::new(),
        })
        .unwrap_err();
    assert_eq!(missing_model.kind, "model_not_found");

    // Empty selection refused.
    let empty = auth
        .resolve_targets(&NativeModelSelection {
            model: None,
            provider_offering: None,
            preferred_provider_id: String::new(),
        })
        .unwrap_err();
    assert_eq!(empty.message, "model selection is empty");
}

#[test]
fn resolve_compatible_model_handles_legacy_refusal_wires_efforts_pending_and_ambiguity() {
    let auth = sample_authority();

    // Empty and legacy @provider selectors refused.
    let empty = auth.resolve_compatible_model("  ", "", "").unwrap_err();
    assert_eq!(empty.field, "model");
    assert_eq!(empty.message, "model is required");

    let legacy = auth
        .resolve_compatible_model("gpt-5.4@openai", "", "")
        .unwrap_err();
    assert_eq!(legacy.kind, "legacy_model_selector_removed");
    assert_eq!(legacy.field, "model");

    // Preferred provider matches deployment wire_model_id and effort_wire_ids.
    let wire_sel = auth
        .resolve_compatible_model("gpt-5.4-wire-high", "", "openai")
        .unwrap();
    assert_eq!(wire_sel.model, Some(mref("openai", "gpt-5.4")));
    assert_eq!(wire_sel.preferred_provider_id, "openai");

    // Ambiguous wire within preferred provider returns candidates.
    let wire_ambig = auth
        .resolve_compatible_model("dup-wire", "", "openrouter")
        .unwrap_err();
    assert_eq!(wire_ambig.kind, "model_selector_ambiguous");
    assert_eq!(wire_ambig.candidates.len(), 2);

    // Preferred provider matches pending_identity offering.
    let pending_sel = auth
        .resolve_compatible_model("experimental-alpha", "", "openai")
        .unwrap();
    assert_eq!(pending_sel.model, None);
    assert_eq!(
        pending_sel.provider_offering,
        Some(ProviderOfferingRef {
            provider_id: "openai".into(),
            offering_id: "off-pending-oa".into(),
        })
    );

    // Ambiguous logical model across creators returns sorted candidates, disambiguated by creator_id.
    let logical_ambig = auth
        .resolve_compatible_model("shared-name", "", "")
        .unwrap_err();
    assert_eq!(logical_ambig.kind, "model_selector_ambiguous");
    assert_eq!(logical_ambig.candidates.len(), 2);
    assert_eq!(logical_ambig.candidates[0]["creator_id"], "acme");
    assert_eq!(logical_ambig.candidates[1]["creator_id"], "openai");

    let disambig = auth
        .resolve_compatible_model("shared-name", "acme", "")
        .unwrap();
    assert_eq!(disambig.model, Some(mref("acme", "shared-name")));

    // Fallback without preferred_provider resolves unique wire_model_id and pending_model_id.
    let fb_wire = auth
        .resolve_compatible_model("gpt-5.4-wire", "", "")
        .unwrap();
    assert_eq!(fb_wire.model, Some(mref("openai", "gpt-5.4")));
    assert_eq!(fb_wire.preferred_provider_id, "openai");

    let fb_pending = auth
        .resolve_compatible_model("experimental-alpha", "", "")
        .unwrap();
    assert_eq!(
        fb_pending.provider_offering,
        Some(ProviderOfferingRef {
            provider_id: "openai".into(),
            offering_id: "off-pending-oa".into(),
        })
    );

    // Completely unknown model -> model_not_found.
    let not_found = auth
        .resolve_compatible_model("totally-unknown", "", "")
        .unwrap_err();
    assert_eq!(not_found.kind, "model_not_found");
    assert_eq!(not_found.field, "model");
}
