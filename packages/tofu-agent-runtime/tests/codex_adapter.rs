#![cfg(unix)]
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tofu_agent_runtime::codex::CodexRuntime;
use tofu_agent_runtime::contracts::{
    EventKind, RuntimeBinding, RuntimeError, RuntimeEvent, TurnRequest, TurnStatus,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn script(tmp: &Path, name: &str) -> PathBuf {
    let target = tmp.join(name);
    fs::copy(fixture(name), &target).unwrap();
    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&target, permissions).unwrap();
    target
}

fn binding(script: &Path, tmp: &Path, mode: &str) -> RuntimeBinding {
    let home = tmp.join("home");
    let codex_home = tmp.join("codex-home");
    let workspace = tmp.join("workspace");
    for directory in [&home, &codex_home, &workspace] {
        fs::create_dir_all(directory).unwrap();
    }
    RuntimeBinding {
        runtime_instance_id: "codex-local".to_string(),
        driver: "codex_app_server".to_string(),
        environment_id: "local".to_string(),
        executable: script.to_string_lossy().to_string(),
        cwd: workspace.to_string_lossy().to_string(),
        model_provider: String::new(),
        options: BTreeMap::from([
            ("home".to_string(), json!(home.to_string_lossy())),
            (
                "codex_home".to_string(),
                json!(codex_home.to_string_lossy()),
            ),
            (
                "env".to_string(),
                json!({
                    "FAKE_CODEX_TRACE": tmp.join("trace.jsonl").to_string_lossy(),
                    "FAKE_CODEX_MODE": mode,
                }),
            ),
            (
                "mcp_servers".to_string(),
                json!({"tofu": {"command": "/bin/tofu-mcp", "args": []}}),
            ),
        ]),
    }
}

fn trace(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[test]
fn codex_session_turn_usage_and_denied_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let script = script(tmp.path(), "fake_codex.py");
    let binding = binding(&script, tmp.path(), "ok");
    let mut runtime = CodexRuntime::new(binding).unwrap();

    let probe = runtime.probe();
    assert_eq!(probe.state, "ready");
    assert_eq!(probe.models[0].id, "gpt-x");
    let capabilities = probe.capabilities.unwrap();
    assert!(capabilities.supports_native_resume);
    assert!(capabilities.supports_mcp);

    let metadata = BTreeMap::from([(
        "system_prompt".to_string(),
        Value::String("operator policy".to_string()),
    )]);
    let workspace = tmp.path().join("workspace");
    let session = runtime
        .open_session("conv-1", &workspace.to_string_lossy(), &metadata)
        .unwrap();
    assert_eq!(session.external_session_id, "thread-1");
    let mut events: Vec<RuntimeEvent> = Vec::new();
    let result = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text: "hello".to_string(),
                model: "gpt-x".to_string(),
                workspace: workspace.to_string_lossy().to_string(),
                approval_policy: "never".to_string(),
                metadata: BTreeMap::new(),
            },
            &mut |event| events.push(event.clone()),
        )
        .unwrap();
    assert_eq!(result.status, TurnStatus::Completed);
    assert_eq!(result.text, "fake reply");
    let usage = result.usage.unwrap();
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.total_tokens),
        (Some(10), Some(5), Some(15))
    );
    // Default approval mode denies without forwarding a resolvable event.
    assert!(!events
        .iter()
        .any(|event| event.kind == EventKind::ApprovalRequested));
    assert!(events
        .iter()
        .any(|event| event.kind == EventKind::TurnCompleted));
    assert!(events
        .iter()
        .all(|event| !event.payload.to_string().contains("echo secret")));

    let listed = runtime.list_sessions(json!({})).unwrap();
    assert_eq!(listed["data"][0]["id"].as_str(), Some("thread-1"));
    let read = runtime.read_session("thread-1").unwrap();
    assert_eq!(read["thread"]["id"].as_str(), Some("thread-1"));
    assert!(matches!(
        runtime.read_session("missing-thread"),
        Err(RuntimeError::Unavailable { .. })
    ));
    assert_eq!(
        runtime.resume(&session).unwrap().external_session_id,
        "thread-1"
    );
    assert_eq!(
        runtime.fork(&session).unwrap().external_session_id,
        "thread-fork"
    );
    assert!(runtime.compact(&session).unwrap());
    runtime.cancel(&session, "turn-1").unwrap();
    runtime.close_session(&session).unwrap();
    runtime.close();

    let rows = trace(&tmp.path().join("trace.jsonl"));
    let start = rows
        .iter()
        .find(|row| row.get("method").and_then(Value::as_str) == Some("thread/start"))
        .unwrap();
    assert_eq!(
        start["params"]["developerInstructions"].as_str(),
        Some("operator policy")
    );
    assert_eq!(
        start["params"]["config"]["mcp_servers"]["tofu"]["command"].as_str(),
        Some("/bin/tofu-mcp")
    );
    let read_index = rows
        .iter()
        .position(|row| row.get("method").and_then(Value::as_str) == Some("thread/read"))
        .expect("resume checks native thread existence");
    let resume_index = rows
        .iter()
        .position(|row| row.get("method").and_then(Value::as_str) == Some("thread/resume"))
        .expect("resume request recorded");
    assert!(read_index < resume_index);
    let turn = rows
        .iter()
        .find(|row| row.get("method").and_then(Value::as_str) == Some("turn/start"))
        .unwrap();
    assert_eq!(turn["params"]["input"][0]["text"].as_str(), Some("hello"));
    assert!(rows.iter().any(|row| {
        row.get("reply")
            .and_then(|reply| reply.get("result"))
            .and_then(|result| result.get("decision"))
            .and_then(Value::as_str)
            == Some("decline")
    }));
}

#[test]
fn codex_adapter_reports_failed_turn_without_fake_success() {
    let tmp = tempfile::tempdir().unwrap();
    let script = script(tmp.path(), "fake_codex.py");
    let binding = binding(&script, tmp.path(), "fail");
    let mut runtime = CodexRuntime::new(binding).unwrap();
    let workspace = tmp.path().join("workspace");
    let session = runtime
        .open_session("conv-1", &workspace.to_string_lossy(), &BTreeMap::new())
        .unwrap();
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
            &mut |_event| {},
        )
        .unwrap();
    assert_eq!(result.status, TurnStatus::Failed);
    assert_eq!(
        result.metadata.get("error_code").and_then(Value::as_str),
        Some("usageLimitExceeded")
    );
    assert!(result.error.contains("limit reached"));
}

#[test]
fn codex_resume_rejects_missing_native_thread_before_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let script = script(tmp.path(), "fake_codex.py");
    let binding = binding(&script, tmp.path(), "ok");
    let mut runtime = CodexRuntime::new(binding).unwrap();
    let workspace = tmp.path().join("workspace");
    let session = runtime
        .open_session("conv-1", &workspace.to_string_lossy(), &BTreeMap::new())
        .unwrap();
    let missing = tofu_agent_runtime::contracts::RuntimeSession {
        external_session_id: "missing-thread".to_string(),
        ..session
    };
    assert!(matches!(
        runtime.resume(&missing),
        Err(RuntimeError::Unavailable { .. })
    ));
    let rows = trace(&tmp.path().join("trace.jsonl"));
    assert!(rows
        .iter()
        .any(|row| row.get("method").and_then(Value::as_str) == Some("thread/read")));
    assert!(!rows
        .iter()
        .any(|row| row.get("method").and_then(Value::as_str) == Some("thread/resume")));
}
