use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{json, Map, Value};
use tofu_model_routing::auto_discovery::{
    build_builtin_catalog_snapshot, reconcile_document_with_builtin_and_curated_scoped,
    ReconcileScope,
};
use tofu_model_routing::inference::resolve_inference_profile;
use tofu_model_routing::model_defaults::ModelDefaultsTable;

fn load_repo_authorities() -> (
    Vec<Value>,
    ModelDefaultsTable,
    Map<String, Value>,
    BTreeMap<(String, String), Value>,
) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let defaults_text =
        std::fs::read_to_string(root.join("lib/model_info/model_inference_defaults.json"))
            .expect("read model_inference_defaults.json");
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

#[test]
fn curated_offering_reconciliation_propagates_provider_inference_profile_to_ready_and_wire_matched_offerings(
) {
    let (templates, defaults, pricing_rows, media_facts) = load_repo_authorities();
    let snapshot =
        build_builtin_catalog_snapshot(&templates, &defaults, &pricing_rows, &media_facts, None);
    let ds1214_model = snapshot
        .overlay
        .lookup_model("deepseek", "deepseek-v4.1-flash-1214")
        .expect("ds1214")
        .clone();
    assert_eq!(
        ds1214_model["inference_profile"]["reasoning"]["wire_format"],
        json!("thinking_type")
    );
    assert_eq!(
        ds1214_model["inference_profile"]["reasoning"]["can_disable"],
        json!(true)
    );

    // Existing `opencode_go` offering binds canonical `deepseek-v4.1-flash-1214`
    // behind deployment wire `deepseek-v4.1-flash` without an offering-level
    // `inference_profile`. Reconciliation must attach OpenCode Go's always-on
    // `reasoning_effort` profile via the wire match AND attach offering-level
    // profiles to newly surfaced `ready` offerings (`deepseek-v4-pro`, etc.).
    let mut doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "deepseek", "name": "DeepSeek"}],
        "models": [ds1214_model],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/inference/go/openai/v1", "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "cred_oc", "provider_access_id": "pa_oc", "kind": "api_key", "enabled": true, "authorization": {"mode": "all"}}
        ],
        "offerings": [
            {
                "offering_id": "off_ds1214",
                "provider_access_id": "pa_oc",
                "identity_state": "confirmed",
                "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_000_000,
                "max_output_tokens": 384_000,
                "metadata_provenance": "official_catalog",
                "enabled": true,
                "priority": 100
            }
        ],
        "deployments": [
            {
                "deployment_id": "dep_ds1214",
                "offering_id": "off_ds1214",
                "connection_id": "c_oc",
                "wire_model_id": "deepseek-v4.1-flash",
                "identity_confidence": "high",
                "probe_status": "passed",
                "enabled": true,
                "priority": 100
            }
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
    .expect("reconcile opencode_go");
    assert!(report.changed);

    let offerings = doc["offerings"].as_array().expect("offerings");
    let off_ds1214 = offerings
        .iter()
        .find(|o| o["offering_id"] == "off_ds1214")
        .expect("existing ds1214 offering");
    assert_eq!(
        off_ds1214["inference_profile"]["reasoning"]["wire_format"],
        json!("reasoning_effort"),
        "existing wire-matched offering must receive opencode_go reasoning_effort profile"
    );
    assert_eq!(
        off_ds1214["inference_profile"]["reasoning"]["can_disable"],
        json!(false)
    );
    assert_eq!(
        off_ds1214["inference_profile"]["reasoning"]["supported_efforts"],
        json!(["low", "high", "max"])
    );

    // Merging model (can_disable: true, thinking_type) -> offering (can_disable: false, reasoning_effort)
    // must validate cleanly and report can_disable: false.
    let model_row = doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model_id"] == "deepseek-v4.1-flash-1214")
        .expect("model row");
    let merged = resolve_inference_profile(Some(model_row), Some(off_ds1214), None, None)
        .expect("merged model->offering profile must validate");
    assert_eq!(merged["reasoning"]["can_disable"], json!(false));
    assert_eq!(
        merged["reasoning"]["wire_format"],
        json!("reasoning_effort")
    );

    // Newly surfaced `ready` offering on `opencode_go` (e.g. `deepseek-v4-pro`)
    // must also carry its curated provider offering `inference_profile`.
    if let Some(off_v4_pro) = offerings
        .iter()
        .find(|o| o["model"]["model_id"] == "deepseek-v4-pro")
    {
        assert_eq!(
            off_v4_pro["inference_profile"]["reasoning"]["can_disable"],
            json!(false)
        );
        assert_eq!(
            off_v4_pro["inference_profile"]["reasoning"]["wire_format"],
            json!("reasoning_effort")
        );
    }

    // Second pass must be idempotent.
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
    .expect("second reconcile");
    assert!(
        !report2.changed,
        "curated profile reconciliation must be idempotent"
    );
}
