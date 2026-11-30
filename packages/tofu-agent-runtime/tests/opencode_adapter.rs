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

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn script(tmp: &Path) -> PathBuf {
    let target = tmp.join("fake_opencode_acp.py");
    fs::copy(fixture("fake_opencode_acp.py"), &target).unwrap();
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
        runtime_instance_id: "opencode-local".to_string(),
        driver: "opencode_acp".to_string(),
        environment_id: "local".to_string(),
        executable: script.to_string_lossy().to_string(),
        cwd: workspace.to_string_lossy().to_string(),
        model_provider: String::new(),
        options: BTreeMap::from([
            ("home".to_string(), json!(home.to_string_lossy())),
            (
                "env".to_string(),
                json!({"FAKE_OPENCODE_TRACE": tmp.join("trace.jsonl").to_string_lossy()}),
            ),
        ]),
    }
}

#[test]
fn opencode_config_options_models_and_session_operations() {
    let tmp = tempfile::tempdir().unwrap();
    let script = script(tmp.path());
    let binding = binding(&script, tmp.path());
    let mut runtime = AcpRuntime::new(binding).unwrap();

    let probe = runtime.probe();
    assert_eq!(probe.state, "ready");
    assert_eq!(probe.driver, "opencode_acp");
    assert_eq!(probe.models.len(), 2);
    assert_eq!(probe.models[0].id, "opencode/model-a");
    assert!(probe.models[0].is_default);
    let capabilities = probe.capabilities.unwrap();
    assert!(capabilities.supports_native_resume);
    assert!(capabilities.supports_native_fork);
    assert!(!capabilities.supports_system_prompt);

    let workspace = tmp.path().join("workspace");
    let metadata = BTreeMap::from([(
        "system_prompt".to_string(),
        Value::String("ignored policy".to_string()),
    )]);
    let session = runtime
        .open_session("conv-1", &workspace.to_string_lossy(), &metadata)
        .unwrap();
    assert_eq!(session.external_session_id, "ses_opencode_1");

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
    assert_eq!(result.text, "opencode reply");
    assert!(events
        .iter()
        .any(|event| event.kind == EventKind::AgentMessageDelta));

    let forked = runtime.fork(&session).unwrap();
    assert_eq!(forked.external_session_id, "ses_opencode_fork");
    assert_eq!(forked.generation, 2);
    assert_eq!(
        runtime.list_sessions().unwrap()["sessions"][0]["sessionId"],
        "ses_opencode_1"
    );
    runtime.delete_session(&session).unwrap();
    assert_eq!(
        runtime.resume(&session).unwrap().external_session_id,
        "ses_opencode_1"
    );
    runtime.close_session(&session).unwrap();
    runtime.close();

    let trace: Vec<Value> = fs::read_to_string(tmp.path().join("trace.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let new_session = trace
        .iter()
        .find(|row| row.get("method").and_then(Value::as_str) == Some("session/new"))
        .unwrap();
    assert!(new_session["params"].get("_meta").is_none());
    assert!(trace
        .iter()
        .any(|row| { row.get("method").and_then(Value::as_str) == Some("session/fork") }));
    assert!(trace
        .iter()
        .any(|row| { row.get("method").and_then(Value::as_str) == Some("session/delete") }));
}
