#![cfg(unix)]
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::contracts::{
    EventKind, RuntimeBinding, RuntimeEvent, TurnRequest, TurnStatus,
};

fn script(tmp: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp.py");
    let target = tmp.join("fake_acp.py");
    fs::copy(source, &target).unwrap();
    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&target, permissions).unwrap();
    target
}

fn binding(script: &Path, tmp: &Path) -> RuntimeBinding {
    let home = tmp.join("home");
    let workspace = tmp.join("workspace");
    for directory in [&home, &workspace] {
        fs::create_dir_all(directory).unwrap();
    }
    RuntimeBinding {
        runtime_instance_id: "antigravity-local".to_string(),
        driver: "acp".to_string(),
        environment_id: "local".to_string(),
        executable: script.to_string_lossy().to_string(),
        cwd: workspace.to_string_lossy().to_string(),
        model_provider: String::new(),
        options: BTreeMap::from([
            ("home".to_string(), json!(home.to_string_lossy())),
            (
                "env".to_string(),
                json!({"FAKE_ACP_TRACE": tmp.join("trace.jsonl").to_string_lossy()}),
            ),
            (
                "mcp_servers".to_string(),
                json!([{"type": "http", "url": "http://127.0.0.1:9/mcp"}]),
            ),
        ]),
    }
}

#[test]
fn acp_probe_prompt_denial_and_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let script = script(tmp.path());
    let binding = binding(&script, tmp.path());
    let mut runtime = AcpRuntime::new(binding).unwrap();

    let probe = runtime.probe();
    assert_eq!(probe.state, "ready");
    assert_eq!(probe.models[0].id, "gemini-x");
    let capabilities = probe.capabilities.unwrap();
    assert!(capabilities.supports_native_resume);
    assert!(capabilities.supports_mcp);

    let workspace = tmp.path().join("workspace");
    let metadata = BTreeMap::from([(
        "system_prompt".to_string(),
        Value::String("operator policy".to_string()),
    )]);
    let session = runtime
        .open_session("conv-1", &workspace.to_string_lossy(), &metadata)
        .unwrap();
    assert_eq!(session.external_session_id, "acp-session-1");
    let mut events: Vec<RuntimeEvent> = Vec::new();
    let result = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text: "hello".to_string(),
                model: String::new(),
                workspace: String::new(),
                approval_policy: "never".to_string(),
                metadata: BTreeMap::new(),
            },
            &mut |event| events.push(event.clone()),
        )
        .unwrap();
    assert_eq!(result.status, TurnStatus::Completed);
    assert_eq!(result.text, "fake reply");
    assert!(events
        .iter()
        .any(|event| event.kind == EventKind::AgentMessageDelta));
    // Default approval mode denies without forwarding a resolvable event.
    assert!(!events
        .iter()
        .any(|event| event.kind == EventKind::ApprovalRequested));

    assert_eq!(
        runtime.resume(&session).unwrap().external_session_id,
        "acp-session-1"
    );
    runtime.cancel(&session, &result.turn_id).unwrap();
    runtime.close_session(&session).unwrap();
    runtime.close();

    let rows: Vec<Value> = fs::read_to_string(tmp.path().join("trace.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(rows.iter().any(|row| {
        row.get("method").and_then(Value::as_str) == Some("session/new")
            && row["params"]["_meta"]["antigravity"]["systemPrompt"]["append"].as_str()
                == Some("operator policy")
    }));
    assert!(rows.iter().any(|row| {
        row.get("method").and_then(Value::as_str) == Some("session/new")
            && row["params"]["mcpServers"][0]["type"].as_str() == Some("http")
    }));
    assert!(rows.iter().any(|row| {
        row.get("reply")
            .and_then(|reply| reply.get("result"))
            .and_then(|result| result.get("outcome"))
            .and_then(|outcome| outcome.get("optionId"))
            .and_then(Value::as_str)
            == Some("reject-1")
    }));
    assert!(rows
        .iter()
        .any(|row| { row.get("cancelled").and_then(Value::as_str) == Some("acp-session-1") }));
}

#[test]
fn acp_run_turn_selects_requested_model_and_streams_reasoning_text() {
    let tmp = tempfile::tempdir().unwrap();
    let script = script(tmp.path());
    let binding = binding(&script, tmp.path());
    let mut runtime = AcpRuntime::new(binding).unwrap();

    let workspace = tmp.path().join("workspace");
    let session = runtime
        .open_session("conv-model", &workspace.to_string_lossy(), &BTreeMap::new())
        .unwrap();

    let mut first_events: Vec<RuntimeEvent> = Vec::new();
    let first = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text: "turn 1".to_string(),
                model: "claude-opus-5-5-high".to_string(),
                workspace: String::new(),
                approval_policy: "never".to_string(),
                metadata: BTreeMap::new(),
            },
            &mut |event| first_events.push(event.clone()),
        )
        .unwrap();
    assert_eq!(first.status, TurnStatus::Completed);
    assert!(first_events.iter().any(|event| {
        event.kind == EventKind::Reasoning
            && event.payload.get("text").and_then(Value::as_str) == Some("plan step")
    }));

    // Repeating the same model must not send a redundant session/set_model RPC.
    let second = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text: "turn 2".to_string(),
                model: "claude-opus-5-5-high".to_string(),
                workspace: String::new(),
                approval_policy: "never".to_string(),
                metadata: BTreeMap::new(),
            },
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(second.status, TurnStatus::Completed);
    runtime.close();

    let rows: Vec<Value> = fs::read_to_string(tmp.path().join("trace.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let set_model_calls: Vec<&Value> = rows
        .iter()
        .filter(|row| row.get("method").and_then(Value::as_str) == Some("session/set_model"))
        .collect();
    assert_eq!(set_model_calls.len(), 1);
    assert_eq!(
        set_model_calls[0]["params"]["modelId"].as_str(),
        Some("claude-opus-5-5-high")
    );
}
