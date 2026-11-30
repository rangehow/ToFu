#![cfg(unix)]
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

fn install(tmp: &Path, name: &str) -> PathBuf {
    let target = tmp.join(name);
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
        &target,
    )
    .unwrap();
    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&target, permissions).unwrap();
    target
}

fn start_service(tmp: &Path, name: &str) -> (Child, Receiver<String>, PathBuf, PathBuf) {
    install(tmp, name);
    let workspace = tmp.join("workspace");
    let home = tmp.join("home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&home).unwrap();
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
    (child, receiver, trace, workspace)
}

fn send(child: &mut Child, value: Value) {
    let stdin = child.stdin.as_mut().unwrap();
    stdin.write_all(format!("{value}\n").as_bytes()).unwrap();
    stdin.flush().unwrap();
}

fn recv(receiver: &Receiver<String>) -> Value {
    serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap()
}

fn recv_until(receiver: &Receiver<String>, predicate: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..40 {
        let value = recv(receiver);
        if predicate(&value) {
            return value;
        }
    }
    panic!("expected frame not observed");
}

fn binding(script: &Path, workspace: &Path, home: &Path, trace: &Path, driver: &str) -> Value {
    json!({
        "runtime_instance_id": "runtime-1",
        "driver": driver,
        "environment_id": "local",
        "executable": script.to_string_lossy(),
        "cwd": workspace.to_string_lossy(),
        "options": {
            "home": home.to_string_lossy(),
            "approval_mode": "forward",
            "env": {
                "FAKE_CODEX_TRACE": trace.to_string_lossy(),
                "FAKE_ACP_TRACE": trace.to_string_lossy(),
            },
        }
    })
}

fn open_session(child: &mut Child, receiver: &Receiver<String>, workspace: &Path) -> Value {
    send(
        child,
        json!({
            "id": 2,
            "method": "open",
            "params": {
                "runtime_instance_id": "runtime-1",
                "conversation_id": "conv-1",
                "workspace": workspace.to_string_lossy(),
            }
        }),
    );
    let opened = recv_until(receiver, |value| value["id"] == 2);
    opened["result"]["session"].clone()
}

fn run_turn(child: &mut Child, session: Value) {
    send(
        child,
        json!({
            "id": 3,
            "method": "run_turn",
            "params": {
                "runtime_instance_id": "runtime-1",
                "session": session,
                "request": {"text": "work", "approval_policy": "never"},
            }
        }),
    );
}

#[test]
fn stdio_service_forwards_and_allows_codex_command_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, receiver, trace, workspace) = start_service(tmp.path(), "fake_codex.py");
    let home = tmp.path().join("home");
    let binding = binding(
        &tmp.path().join("fake_codex.py"),
        &workspace,
        &home,
        &trace,
        "codex_app_server",
    );
    send(
        &mut child,
        json!({"id": 1, "method": "probe", "params": {"binding": binding}}),
    );
    let probe = recv_until(&receiver, |value| value["id"] == 1);
    assert_eq!(probe["result"]["state"].as_str(), Some("ready"));
    let session = open_session(&mut child, &receiver, &workspace);
    run_turn(&mut child, session);

    let approval = recv_until(&receiver, |value| {
        value["event"]["kind"].as_str() == Some("approval.requested")
    });
    let approval_id = approval["event"]["payload"]["approval_id"]
        .as_u64()
        .expect("approval id");
    assert_eq!(
        approval["event"]["payload"]["method"].as_str(),
        Some("item/commandExecution/requestApproval")
    );
    send(
        &mut child,
        json!({
            "id": 4,
            "method": "resolve_approval",
            "params": {
                "runtime_instance_id": "runtime-1",
                "approval_id": approval_id,
                "decision": "allow",
            }
        }),
    );
    let resolved = recv_until(&receiver, |value| value["id"] == 4);
    assert_eq!(resolved["result"]["resolved"].as_bool(), Some(true));
    let turn = recv_until(&receiver, |value| value["id"] == 3);
    assert_eq!(turn["result"]["status"].as_str(), Some("completed"));
    assert!(fs::read_to_string(&trace)
        .unwrap()
        .contains("\"decision\": \"accept\""));
    send(
        &mut child,
        json!({"id": 5, "method": "shutdown", "params": {}}),
    );
    let _ = child.wait();
}

#[test]
fn stdio_service_selects_acp_allow_option() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, receiver, trace, workspace) = start_service(tmp.path(), "fake_acp.py");
    let home = tmp.path().join("home");
    let binding = binding(
        &tmp.path().join("fake_acp.py"),
        &workspace,
        &home,
        &trace,
        "acp",
    );
    send(
        &mut child,
        json!({"id": 1, "method": "probe", "params": {"binding": binding}}),
    );
    let probe = recv_until(&receiver, |value| value["id"] == 1);
    assert_eq!(probe["result"]["state"].as_str(), Some("ready"));
    let session = open_session(&mut child, &receiver, &workspace);
    run_turn(&mut child, session);

    let approval = recv_until(&receiver, |value| {
        value["event"]["kind"].as_str() == Some("approval.requested")
    });
    let approval_id = approval["event"]["payload"]["approval_id"]
        .as_u64()
        .expect("approval id");
    let options = approval["event"]["payload"]["options"]
        .as_array()
        .expect("options");
    assert!(options.iter().any(|option| {
        option["option_id"].as_str() == Some("allow-1")
            && option["kind"].as_str() == Some("allow_once")
    }));
    send(
        &mut child,
        json!({
            "id": 4,
            "method": "resolve_approval",
            "params": {
                "runtime_instance_id": "runtime-1",
                "approval_id": approval_id,
                "decision": {"select": "allow-1"},
            }
        }),
    );
    let resolved = recv_until(&receiver, |value| value["id"] == 4);
    assert_eq!(resolved["result"]["resolved"].as_bool(), Some(true));
    let turn = recv_until(&receiver, |value| value["id"] == 3);
    assert_eq!(turn["result"]["status"].as_str(), Some("completed"));
    assert!(fs::read_to_string(&trace)
        .unwrap()
        .contains("\"optionId\": \"allow-1\""));
    send(
        &mut child,
        json!({"id": 5, "method": "shutdown", "params": {}}),
    );
    let _ = child.wait();
}
