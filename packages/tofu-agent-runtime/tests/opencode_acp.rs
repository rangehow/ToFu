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
