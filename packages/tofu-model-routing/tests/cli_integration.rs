//! Integration tests for the pure-Rust `tofu-model-routing-cli` binary and
//! persistent JSON-lines RPC daemon (zero `libpython` linkage).

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tofu-model-routing-cli")
}

#[test]
fn cli_version_subcommand_returns_json_without_stdin() {
    let output = Command::new(cli_bin())
        .arg("version")
        .stdin(Stdio::null())
        .output()
        .expect("spawn tofu-model-routing-cli version");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(parsed["crate"], "tofu-model-routing");
    assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn cli_direct_subcommands_cover_display_name_subscriptions_and_parse_selection() {
    let display = Command::new(cli_bin())
        .args([
            "display-name",
            "--json",
            r#"{"value":"deepseek-v4.1-flash"}"#,
        ])
        .output()
        .expect("display-name");
    assert!(display.status.success());
    let name: Value = serde_json::from_slice(&display.stdout).unwrap();
    assert_eq!(name, json!("DeepSeek V4.1 Flash"));

    let sub = Command::new(cli_bin())
        .args([
            "subscriptions",
            "--json",
            r#"{"action":"canonical_subscription_id","value":"oauth_kimi"}"#,
        ])
        .output()
        .expect("subscriptions");
    assert!(sub.status.success());
    let sub_id: Value = serde_json::from_slice(&sub.stdout).unwrap();
    assert_eq!(sub_id, json!("kimi"));

    let sel = Command::new(cli_bin())
        .args([
            "parse-selection",
            "--json",
            r#"{"model":{"creator_id":"openai","model_id":"gpt-5.4"},"routing":{"preferred_provider_id":"openai"}}"#,
        ])
        .output()
        .expect("parse-selection");
    assert!(sel.status.success());
    let parsed_sel: Value = serde_json::from_slice(&sel.stdout).unwrap();
    assert_eq!(parsed_sel["model"]["creator_id"], "openai");
    assert_eq!(parsed_sel["model"]["model_id"], "gpt-5.4");
    assert_eq!(parsed_sel["preferred_provider_id"], "openai");
}

#[test]
fn jsonl_daemon_handles_stateful_compiler_health_and_typed_errors() {
    let mut child = Command::new(cli_bin())
        .arg("jsonl")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn jsonl daemon");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let mut rpc = |id: u64, op: &str, payload: Value| -> Value {
        let req = json!({"id": id, "op": op, "payload": payload});
        writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("daemon json line")
    };

    // 1. Version
    let v = rpc(1, "version", json!({}));
    assert_eq!(v["ok"], true);
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"]["crate"], "tofu-model-routing");

    // 2. Plan a migration from legacy config & normalize
    let mig = rpc(
        2,
        "plan_legacy_migration",
        json!({
            "server_config": {
                "providers": [{
                    "id": "demo",
                    "name": "Demo",
                    "base_url": "https://api.example.invalid/v1",
                    "api_key": "sk-demo-1234567890",
                    "models": [{
                        "model_id": "alpha-1",
                        "creator_id": "acme",
                        "capabilities": ["text"],
                        "context_window": 128000
                    }]
                }]
            },
            "official_directory": [{
                "creator_id": "acme",
                "model_id": "alpha-1",
                "display_name": "Alpha 1",
                "capabilities": ["text"],
                "context_window": 128000
            }]
        }),
    );
    assert_eq!(mig["ok"], true, "mig error: {mig}");
    let doc = mig["result"]["document"].clone();
    assert_eq!(doc["contract_version"], "tofu.model-routing/v2");
    assert_eq!(doc["offerings"].as_array().unwrap().len(), 1);

    // 3. Create stateful compiler & health handles
    let comp = rpc(
        3,
        "compiler_create",
        json!({"document": doc, "normalized": true}),
    );
    assert_eq!(comp["ok"], true, "compiler_create: {comp}");
    let comp_handle = comp["result"]["handle"].as_u64().unwrap();

    let hlth = rpc(
        4,
        "health_create",
        json!({"max_entries": 128, "ttl_seconds": 600.0}),
    );
    assert_eq!(hlth["ok"], true);
    let health_handle = hlth["result"]["handle"].as_u64().unwrap();

    let offering = &doc["offerings"][0];
    let provider_id = doc["providers"][0]["provider_id"].as_str().unwrap();
    let offering_id = offering["offering_id"].as_str().unwrap();
    let deployment_id = doc["deployments"][0]["deployment_id"].as_str().unwrap();

    let sel = json!({
        "model": null,
        "provider_offering": {"provider_id": provider_id, "offering_id": offering_id},
        "preferred_provider_id": provider_id
    });

    // 4. Compile candidates -> 1 eligible route
    let c1 = rpc(
        5,
        "compiler_compile",
        json!({
            "handle": comp_handle,
            "health_handle": health_handle,
            "health_now": 100.0,
            "now": 100.0,
            "selection": sel,
        }),
    );
    assert_eq!(c1["ok"], true, "compile: {c1}");
    assert_eq!(c1["result"]["candidates"].as_array().unwrap().len(), 1);

    // 5. Record failure on the deployment -> 0 eligible routes + health_unavailable rejection
    let rec = rpc(
        6,
        "health_record_failure",
        json!({
            "handle": health_handle,
            "target": {"scope": "deployment", "entity_id": deployment_id, "related_id": ""},
            "reason": "upstream_404",
            "cooldown_seconds": 60.0,
            "now": 100.0
        }),
    );
    assert_eq!(rec["ok"], true);

    let c2 = rpc(
        7,
        "compiler_compile",
        json!({
            "handle": comp_handle,
            "health_handle": health_handle,
            "health_now": 120.0,
            "now": 120.0,
            "selection": sel,
        }),
    );
    assert_eq!(c2["ok"], true);
    assert_eq!(c2["result"]["candidates"].as_array().unwrap().len(), 0);
    assert_eq!(c2["result"]["rejections"]["health_unavailable"], 1);

    // 6. Structured ModelRoutingError preservation on invalid legacy selector
    let err = rpc(
        8,
        "resolve_compatible_model",
        json!({
            "document": doc,
            "normalized": true,
            "model_id": "alpha-1@demo"
        }),
    );
    assert_eq!(err["ok"], false);
    assert_eq!(err["error_type"], "ModelRoutingError");
    assert_eq!(err["kind"], "legacy_model_selector_removed");
    assert_eq!(err["field"], "model");

    // 7. Drop handles and exit cleanly on EOF
    assert_eq!(
        rpc(9, "compiler_drop", json!({"handle": comp_handle}))["ok"],
        true
    );
    assert_eq!(
        rpc(10, "health_drop", json!({"handle": health_handle}))["ok"],
        true
    );
    drop(stdin);
    let status = child.wait().expect("wait jsonl daemon");
    assert!(status.success());
}
