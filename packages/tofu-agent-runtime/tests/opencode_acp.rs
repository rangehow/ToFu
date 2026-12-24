//! Scripted-peer turn for the OpenCode ACP driver: catalog parsing from
//! `configOptions`, model selection via `session/set_config_option`, tool
//! and message events, and usage capture — no live vendor CLI required.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::Path;
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::contracts::{
    EventKind, RuntimeBinding, RuntimeEvent, TurnRequest, TurnStatus,
};

#[test]
fn opencode_driver_selects_model_and_completes_turn() {
    let storage = tempfile::tempdir().unwrap();
    let executable = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/opencode_acp.sh");
    let cwd = storage.path().to_str().unwrap().to_owned();
    let mut runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "opencode-fixture-test".into(),
        driver: "opencode_acp".into(),
        environment_id: "local".into(),
        executable: executable.to_str().unwrap().into(),
        cwd: cwd.clone(),
        model_provider: "opencode".into(),
        options: BTreeMap::new(),
    })
    .unwrap();

    let session = runtime
        .open_session("conv-opencode", &cwd, &BTreeMap::new())
        .unwrap();
    let catalog: Vec<&str> = runtime.models().iter().map(|m| m.id.as_str()).collect();
    assert!(
        catalog.contains(&"opencode/big-pickle"),
        "catalog missing free model: {catalog:?}"
    );

    let mut events: Vec<RuntimeEvent> = Vec::new();
    let outcome = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text: "Reply OK".into(),
                model: "opencode/big-pickle".into(),
                workspace: cwd.clone(),
                approval_policy: "never".into(),
                local_images: Vec::new(),
                metadata: BTreeMap::new(),
            },
            &mut |event| events.push(event.clone()),
        )
        .unwrap();
    runtime.close();

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.text, "OK");
    assert_eq!(
        outcome.usage.expect("usage reported").input_tokens,
        Some(10)
    );
    assert!(
        events.iter().any(|e| e.kind == EventKind::ToolCall),
        "tool call event must be projected: {events:?}"
    );
    let model_request = std::fs::read_to_string(storage.path().join("model-request.json"))
        .expect("fixture must record the set_config_option request");
    assert!(model_request.contains("session/set_config_option"));
    assert!(model_request.contains("opencode/big-pickle"));
}

#[test]
fn opencode_driver_classifies_structured_go_limit_rpc_error_with_retry_after() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use tofu_agent_runtime::contracts::RuntimeError;

    let storage = tempfile::tempdir().unwrap();
    let script_path = storage.path().join("opencode_go_limit.sh");
    let script = r#"#!/bin/sh
set -eu
read -r _init
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{},"close":{}}}}}'
read -r _new
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_go_limit","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"opencode-go/muse-ember-1.1","options":[{"value":"opencode-go/muse-ember-1.1","name":"OpenCode Go / Muse Ember 1.1"}]}]}}'
read -r _prompt
printf '%s\n' '{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"Internal error: OpenCode Go monthly usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.","data":{"service":"session","errorName":"provider.go-limit","status":429,"retryAfterMs":404229000}}}'
"#;
    {
        let mut f = std::fs::File::create(&script_path).unwrap();
        f.write_all(script.as_bytes()).unwrap();
        f.sync_all().unwrap();
    }
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();

    let cwd = storage.path().to_str().unwrap().to_owned();
    let mut runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "opencode-go-limit-test".into(),
        driver: "opencode_acp".into(),
        environment_id: "local".into(),
        executable: script_path.to_str().unwrap().into(),
        cwd: cwd.clone(),
        model_provider: "opencode".into(),
        options: BTreeMap::new(),
    })
    .unwrap();

    let session = runtime
        .open_session("conv-go-limit", &cwd, &BTreeMap::new())
        .unwrap();
    let err = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text: "hi".into(),
                model: "opencode-go/muse-ember-1.1".into(),
                workspace: cwd,
                approval_policy: "never".into(),
                local_images: Vec::new(),
                metadata: BTreeMap::new(),
            },
            &mut |_| {},
        )
        .unwrap_err();
    runtime.close();

    assert_eq!(
        err,
        RuntimeError::unavailable_with_retry("go_limit_exceeded", Some(404_229_000))
    );
    assert_eq!(err.retry_after_ms(), Some(404_229_000));
    assert!(!err.retryable());
}
