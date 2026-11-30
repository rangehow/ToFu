#![cfg(unix)]
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

fn start(tmp: &Path) -> (Child, Receiver<String>, PathBuf) {
    let script = tmp.join("fake_codex.py");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_codex.py"),
        &script,
    )
    .unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    let workspace = tmp.join("workspace");
    let home = tmp.join("home");
    let codex_home = tmp.join("codex-home");
    for directory in [&workspace, &home, &codex_home] {
        fs::create_dir_all(directory).unwrap();
    }
    let trace = tmp.join("trace.jsonl");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-agent-runtime"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for value in stdout.lines().map_while(Result::ok) {
            let _ = sender.send(value);
        }
    });
    let binding = json!({
        "runtime_instance_id": "codex-local",
        "driver": "codex_app_server",
        "environment_id": "local",
        "executable": script.to_string_lossy(),
        "cwd": workspace.to_string_lossy(),
        "options": {
            "home": home.to_string_lossy(),
            "codex_home": codex_home.to_string_lossy(),
            "env": {"FAKE_CODEX_TRACE": trace.to_string_lossy()},
        }
    });
    send(
        &mut child,
        json!({"id": 1, "method": "probe", "params": {"binding": binding}}),
    );
    let probe = recv_until(&receiver, |value| value["id"] == 1);
    assert_eq!(probe["result"]["state"].as_str(), Some("ready"));
    (child, receiver, trace)
}

fn send(child: &mut Child, value: Value) {
    let stdin = child.stdin.as_mut().unwrap();
    stdin.write_all(format!("{value}\n").as_bytes()).unwrap();
    stdin.flush().unwrap();
}

fn recv_until(receiver: &Receiver<String>, predicate: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..60 {
        let line = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        if predicate(&value) {
            return value;
        }
    }
    panic!("expected frame not observed");
}

#[test]
fn handoff_delivers_once_then_resume_sends_only_new_input() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, receiver, trace) = start(tmp.path());
    let workspace = tmp.path().join("workspace");
    send(
        &mut child,
        json!({
            "id": 2,
            "method": "open",
            "params": {
                "runtime_instance_id": "codex-local",
                "owner_id": "7",
                "conversation_id": "conv-1",
                "workspace": workspace.to_string_lossy(),
                "context": {
                    "messages": [
                        {"role": "system", "content": "stable policy"},
                        {"role": "user", "content": "old request"}
                    ],
                    "estimated_tokens": 12
                },
                "handoff": {
                    "objective": "finish the migration",
                    "completed": ["schema drafted"],
                    "constraints": ["no token copying"],
                    "open_items": ["run regression"],
                    "covered_turn_ids": ["t1", "t2"]
                },
                "system_prompt": "operator policy"
            }
        }),
    );
    let opened = recv_until(&receiver, |value| value["id"] == 2);
    let result = &opened["result"];
    let session = result["session"].clone();
    assert_eq!(session["external_session_id"].as_str(), Some("thread-1"));
    let projection_digest = result["projection"]["digest"].as_str().unwrap().to_string();
    let handoff_id = result["handoff"]["handoff_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        result["binding"]["delivered_context_digest"].as_str(),
        Some(projection_digest.as_str())
    );
    assert_eq!(
        result["binding"]["handoff_record_id"].as_str(),
        Some(handoff_id.as_str())
    );
    assert!(result["projection"]["system_prompt"]
        .as_str()
        .unwrap()
        .contains("operator policy"));

    send(
        &mut child,
        json!({
            "id": 3,
            "method": "run_turn",
            "params": {
                "runtime_instance_id": "codex-local",
                "owner_id": "7",
                "session": session,
                "request": {"text": "first request", "approval_policy": "never"}
            }
        }),
    );
    let first = recv_until(&receiver, |value| value["id"] == 3);
    assert_eq!(first["result"]["status"].as_str(), Some("completed"));
    assert_eq!(
        first["binding"]["last_committed_turn_id"].as_str(),
        Some("turn-1")
    );
    assert_eq!(
        first["binding"]["handoff_record_id"].as_str(),
        Some(handoff_id.as_str())
    );

    send(
        &mut child,
        json!({
            "id": 4,
            "method": "resume",
            "params": {
                "runtime_instance_id": "codex-local",
                "session": session
            }
        }),
    );
    let resumed = recv_until(&receiver, |value| value["id"] == 4);
    let resumed_session = resumed["result"]["session"].clone();
    assert_eq!(
        resumed_session["external_session_id"].as_str(),
        Some("thread-1")
    );

    send(
        &mut child,
        json!({
            "id": 5,
            "method": "run_turn",
            "params": {
                "runtime_instance_id": "codex-local",
                "owner_id": "7",
                "session": resumed_session,
                "request": {"text": "second request", "approval_policy": "never"}
            }
        }),
    );
    let second = recv_until(&receiver, |value| value["id"] == 5);
    assert_eq!(second["result"]["status"].as_str(), Some("completed"));

    let rows: Vec<Value> = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let turn_texts: Vec<String> = rows
        .iter()
        .filter(|row| row.get("method").and_then(Value::as_str) == Some("turn/start"))
        .map(|row| {
            row["params"]["input"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(turn_texts.len(), 2);
    assert!(turn_texts[0].contains("## Objective"));
    assert!(turn_texts[0].contains("finish the migration"));
    assert!(turn_texts[0].ends_with("first request"));
    assert_eq!(turn_texts[1], "second request");

    send(
        &mut child,
        json!({"id": 6, "method": "shutdown", "params": {}}),
    );
    let _ = child.wait();
}

#[test]
fn handoff_delivers_once_to_acp_prompt_then_resume_sends_only_new_input() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("fake_acp.py");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp.py"),
        &script,
    )
    .unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    for directory in [&workspace, &home] {
        fs::create_dir_all(directory).unwrap();
    }
    let trace = tmp.path().join("acp-trace.jsonl");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-agent-runtime"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for value in stdout.lines().map_while(Result::ok) {
            let _ = sender.send(value);
        }
    });
    let binding = json!({
        "runtime_instance_id": "acp-local",
        "driver": "acp",
        "environment_id": "local",
        "executable": script.to_string_lossy(),
        "cwd": workspace.to_string_lossy(),
        "options": {
            "home": home.to_string_lossy(),
            "env": {"FAKE_ACP_TRACE": trace.to_string_lossy()},
        }
    });
    send(
        &mut child,
        json!({"id": 1, "method": "probe", "params": {"binding": binding}}),
    );
    let probe = recv_until(&receiver, |value| value["id"] == 1);
    assert_eq!(probe["result"]["state"].as_str(), Some("ready"));
    send(
        &mut child,
        json!({
            "id": 2,
            "method": "open",
            "params": {
                "runtime_instance_id": "acp-local",
                "owner_id": "7",
                "conversation_id": "conv-acp",
                "workspace": workspace.to_string_lossy(),
                "handoff": {
                    "objective": "finish ACP migration",
                    "constraints": ["no history replay"],
                    "covered_turn_ids": ["a1"]
                }
            }
        }),
    );
    let opened = recv_until(&receiver, |value| value["id"] == 2);
    let session = opened["result"]["session"].clone();
    assert_eq!(
        session["external_session_id"].as_str(),
        Some("acp-session-1")
    );
    assert!(opened["result"]["handoff"]["handoff_id"].is_string());
    send(
        &mut child,
        json!({
            "id": 3,
            "method": "run_turn",
            "params": {
                "runtime_instance_id": "acp-local",
                "owner_id": "7",
                "session": session,
                "request": {"text": "first ACP request", "approval_policy": "never"}
            }
        }),
    );
    let first = recv_until(&receiver, |value| value["id"] == 3);
    assert_eq!(first["result"]["status"].as_str(), Some("completed"));
    send(
        &mut child,
        json!({
            "id": 4,
            "method": "resume",
            "params": {
                "runtime_instance_id": "acp-local",
                "session": session
            }
        }),
    );
    let resumed = recv_until(&receiver, |value| value["id"] == 4);
    let resumed_session = resumed["result"]["session"].clone();
    send(
        &mut child,
        json!({
            "id": 5,
            "method": "run_turn",
            "params": {
                "runtime_instance_id": "acp-local",
                "owner_id": "7",
                "session": resumed_session,
                "request": {"text": "second ACP request", "approval_policy": "never"}
            }
        }),
    );
    let second = recv_until(&receiver, |value| value["id"] == 5);
    assert_eq!(second["result"]["status"].as_str(), Some("completed"));

    let rows: Vec<Value> = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let prompts: Vec<String> = rows
        .iter()
        .filter(|row| row.get("method").and_then(Value::as_str) == Some("session/prompt"))
        .map(|row| {
            row["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].contains("## Objective"));
    assert!(prompts[0].contains("finish ACP migration"));
    assert!(prompts[0].ends_with("first ACP request"));
    assert_eq!(prompts[1], "second ACP request");
    send(
        &mut child,
        json!({"id": 6, "method": "shutdown", "params": {}}),
    );
    let _ = child.wait();
}
