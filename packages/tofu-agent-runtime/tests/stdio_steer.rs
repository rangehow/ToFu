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
    let script = tmp.join("fake_codex_steer.py");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_codex_steer.py"),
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
        "runtime_instance_id": "codex-steer",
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
fn steering_reaches_a_running_codex_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, receiver, trace) = start(tmp.path());
    let workspace = tmp.path().join("workspace");
    send(
        &mut child,
        json!({
            "id": 2,
            "method": "open",
            "params": {
                "runtime_instance_id": "codex-steer",
                "conversation_id": "conv-steer",
                "workspace": workspace.to_string_lossy(),
            }
        }),
    );
    let opened = recv_until(&receiver, |value| value["id"] == 2);
    let session = opened["result"]["session"].clone();
    send(
        &mut child,
        json!({
            "id": 3,
            "method": "run_turn",
            "params": {
                "runtime_instance_id": "codex-steer",
                "session": session,
                "request": {"text": "initial", "approval_policy": "never"}
            }
        }),
    );
    let started = recv_until(&receiver, |value| {
        value["event"]["kind"].as_str() == Some("turn.started")
    });
    let turn_id = started["event"]["turn_id"].as_str().unwrap().to_string();
    assert_eq!(turn_id, "turn-steer");
    send(
        &mut child,
        json!({
            "id": 4,
            "method": "steer",
            "params": {
                "runtime_instance_id": "codex-steer",
                "session": session,
                "turn_id": turn_id,
                "text": "focus on tests"
            }
        }),
    );
    let steered = recv_until(&receiver, |value| value["id"] == 4);
    assert_eq!(steered["result"]["steered"].as_bool(), Some(true));
    let final_turn = recv_until(&receiver, |value| value["id"] == 3);
    assert_eq!(final_turn["result"]["status"].as_str(), Some("completed"));
    assert_eq!(final_turn["result"]["text"].as_str(), Some("steered reply"));

    let rows: Vec<Value> = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let steer = rows
        .iter()
        .find(|row| {
            row.get("reply")
                .and_then(|reply| reply.get("method"))
                .and_then(Value::as_str)
                == Some("turn/steer")
        })
        .expect("turn/steer reached the peer");
    assert_eq!(
        steer["reply"]["params"]["expectedTurnId"].as_str(),
        Some("turn-steer")
    );
    assert_eq!(
        steer["reply"]["params"]["input"][0]["text"].as_str(),
        Some("focus on tests")
    );
    send(
        &mut child,
        json!({"id": 5, "method": "shutdown", "params": {}}),
    );
    let _ = child.wait();
}
