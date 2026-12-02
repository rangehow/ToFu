#![cfg(unix)]
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn script(tmp: &Path) -> PathBuf {
    let target = tmp.join("fake_codex_slow.py");
    fs::copy(fixture("fake_codex_slow.py"), &target).unwrap();
    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&target, permissions).unwrap();
    target
}

#[test]
fn stdio_service_cancels_a_running_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let script = script(tmp.path());
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let binding = json!({
        "runtime_instance_id": "codex-slow",
        "driver": "codex_app_server",
        "environment_id": "local",
        "executable": script.to_string_lossy(),
        "cwd": workspace.to_string_lossy(),
        "options": {
            "home": home.to_string_lossy(),
            "env": {"FAKE_CODEX_TRACE": trace.to_string_lossy()},
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-agent-runtime"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.as_mut().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for value in stdout.lines().map_while(Result::ok) {
            let _ = sender.send(value);
        }
    });

    let mut send = |value: Value| {
        stdin.write_all(format!("{value}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    send(json!({"id": 1, "method": "probe", "params": {"binding": binding}}));
    let probe: Value =
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
    assert_eq!(probe["result"]["state"].as_str(), Some("ready"));

    send(json!({
        "id": 2,
        "method": "open",
        "params": {
            "runtime_instance_id": "codex-slow",
            "conversation_id": "conv-1",
            "workspace": workspace.to_string_lossy(),
        }
    }));
    let opened: Value =
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
    let session = opened["result"]["session"].clone();
    assert_eq!(session["external_session_id"].as_str(), Some("thread-slow"));

    send(json!({
        "id": 3,
        "method": "run_turn",
        "params": {
            "runtime_instance_id": "codex-slow",
            "session": session,
            "request": {"text": "work", "approval_policy": "never"},
        }
    }));
    send(json!({
        "id": 4,
        "method": "request_cancel",
        "params": {"runtime_instance_id": "codex-slow"}
    }));

    let mut cancelled = false;
    let mut cancel_ack = false;
    for _ in 0..4 {
        let Ok(line) = receiver.recv_timeout(Duration::from_secs(10)) else {
            break;
        };
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["id"] == 4 {
            cancel_ack = value["result"]["cancel_requested"].as_bool() == Some(true);
        }
        if value["id"] == 3 {
            cancelled = value["result"]["status"].as_str() == Some("cancelled");
            break;
        }
    }
    assert!(cancel_ack, "cancel request was not acknowledged");
    assert!(cancelled, "turn did not return a cancelled status");
    let trace_text = fs::read_to_string(&trace).unwrap();
    assert!(trace_text.contains("turn/interrupt"));
    send(json!({"id": 5, "method": "shutdown", "params": {}}));
    let _ = child.wait();
}

#[test]
fn stdio_service_refuses_support_and_model_round_purpose_on_acp() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("fake_acp.py");
    fs::copy(fixture("fake_acp.py"), &target).unwrap();
    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&target, permissions).unwrap();
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let trace = tmp.path().join("trace.jsonl");
    let binding = json!({
        "runtime_instance_id": "acp-purpose",
        "driver": "acp",
        "environment_id": "local",
        "executable": target.to_string_lossy(),
        "cwd": workspace.to_string_lossy(),
        "options": {
            "home": home.to_string_lossy(),
            "env": {"FAKE_ACP_TRACE": trace.to_string_lossy()},
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-agent-runtime"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.as_mut().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for value in stdout.lines().map_while(Result::ok) {
            let _ = sender.send(value);
        }
    });
    let mut send = |value: Value| {
        stdin.write_all(format!("{value}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    send(json!({"id": 1, "method": "probe", "params": {"binding": binding}}));
    let probe: Value =
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
    assert_eq!(probe["result"]["state"].as_str(), Some("ready"));

    send(json!({
        "id": 2,
        "method": "open",
        "params": {
            "runtime_instance_id": "acp-purpose",
            "conversation_id": "conv-purpose",
            "workspace": workspace.to_string_lossy(),
        }
    }));
    let opened: Value =
        serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
    let session = opened["result"]["session"].clone();

    for (req_id, purpose) in [
        (3, "support_task"),
        (4, "model_round"),
        (5, "multi_agent_worker"),
    ] {
        send(json!({
            "id": req_id,
            "method": "run_turn",
            "params": {
                "runtime_instance_id": "acp-purpose",
                "session": session,
                "purpose": purpose,
                "request": {"text": "title", "model": "claude-opus-5-5-high", "approval_policy": "never"},
            }
        }));
        let reply: Value =
            serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert_eq!(reply["id"], req_id);
        assert_eq!(reply["error"]["kind"].as_str(), Some("runtime_unsupported"));
    }

    send(json!({"id": 6, "method": "shutdown", "params": {}}));
    let _ = child.wait();
}
