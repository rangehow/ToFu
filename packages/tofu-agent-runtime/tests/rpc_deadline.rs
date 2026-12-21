//! A late ACP reply cannot complete another request after a deadline expires.
#![cfg(unix)]

use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::approval::ApprovalMode;
use tofu_agent_runtime::process::JsonLineProcess;
use tofu_agent_runtime::{RuntimeBinding, RuntimeError};

#[test]
fn an_expired_rpc_discards_its_late_response() {
    let child = r#"
while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*) ;;
        *'"method":"logout"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":"late-init"}'
            printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":"signed-out"}'
            ;;
        *) exit 70 ;;
    esac
done
"#;
    let cwd = std::env::current_dir().unwrap();
    let process = JsonLineProcess::spawn(
        "/bin/sh",
        &["-c".into(), child.into()],
        &cwd.to_string_lossy(),
        None,
        Some("2.0"),
        None,
        ApprovalMode::Deny,
    )
    .unwrap();
    let error = process
        .request_until(
            "initialize",
            json!({}),
            Instant::now() + Duration::from_millis(100),
        )
        .unwrap_err();
    assert!(
        matches!(error, RuntimeError::Unavailable { kind, .. } if kind == "agent_cli_request_timeout")
    );
    let result = process
        .request_until("logout", json!({}), Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_eq!(result, json!("signed-out"));
}

#[cfg(target_os = "linux")]
#[test]
fn closing_the_runtime_kills_a_child_that_outlives_its_leader() {
    let storage = tempfile::tempdir().unwrap();
    let command = r#"
(
    trap '' TERM
    : > child-started
    /bin/sleep 4
    : > child-finished
) &
wait
"#;
    let mut process = JsonLineProcess::spawn(
        "/bin/sh",
        &["-c".into(), command.into()],
        storage.path().to_str().unwrap(),
        None,
        Some("2.0"),
        None,
        ApprovalMode::Deny,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !storage.path().join("child-started").is_file() {
        assert!(
            Instant::now() < deadline,
            "child never installed its TERM handler"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    process.close();
    assert!(!storage.path().join("child-finished").exists());
}

#[test]
fn a_probe_reaps_a_cli_that_never_acknowledges_initialization() {
    let (storage, mut runtime) = stalled_cli("initialize");
    let probe = runtime.probe_until(Instant::now() + Duration::from_secs(1));
    assert_eq!(probe.state, "unavailable");
    assert!(storage.path().join("started").is_file());
    drop(runtime);
    assert!(!storage.path().join("naturally-exited").exists());
}

#[test]
fn a_prompt_deadline_covers_streaming_after_session_setup() {
    let (storage, mut runtime) = stalled_cli("response");
    let deadline = Instant::now() + Duration::from_secs(2);
    let error = runtime
        .prompt_once("One text turn".into(), deadline, deadline)
        .unwrap_err();
    assert!(
        matches!(error, RuntimeError::Unavailable { kind, .. } if kind == "agent_cli_request_timeout")
    );
    assert!(storage.path().join("prompted").is_file());
    drop(runtime);
    assert!(!storage.path().join("naturally-exited").exists());
}

#[test]
fn a_prompt_deadline_covers_a_child_that_stops_reading_stdin() {
    let (storage, mut runtime) = stalled_cli("input");
    let deadline = Instant::now() + Duration::from_secs(2);
    let error = runtime
        .prompt_once("🦀".repeat(16_384), deadline, deadline)
        .unwrap_err();
    assert!(storage.path().join("opened").is_file());
    assert!(
        matches!(&error, RuntimeError::Unavailable { kind, .. } if kind == "agent_cli_request_timeout"),
        "{error:?}"
    );
    drop(runtime);
    assert!(!storage.path().join("naturally-exited").exists());
}

#[test]
fn cancelling_a_prompt_reaps_a_child_with_blocked_stdin() {
    let (storage, runtime) = stalled_cli("input");
    let (register, handle) = std::sync::mpsc::channel();
    let reply = std::thread::spawn(move || {
        let mut runtime = runtime.observe_cancellation(move |cancel| {
            register.send(cancel).unwrap();
            Box::new(())
        });
        let connect = Instant::now() + Duration::from_secs(2);
        let deadline = Instant::now() + Duration::from_secs(10);
        runtime
            .prompt_once("🦀".repeat(16_384), connect, deadline)
            .unwrap()
            .0
            .status
    });
    let handle = handle.recv_timeout(Duration::from_secs(2)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !storage.path().join("prompted").is_file() {
        assert!(
            Instant::now() < deadline,
            "CLI never read the prompt prefix"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.request_cancel();
    assert_eq!(
        reply.join().unwrap(),
        tofu_agent_runtime::TurnStatus::Cancelled
    );
    assert!(!storage.path().join("naturally-exited").exists());
}

fn stalled_cli(scenario: &str) -> (tempfile::TempDir, AcpRuntime) {
    let storage = tempfile::tempdir().unwrap();
    let executable = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stalled_acp.sh");
    let runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "stalled-acp-test".into(),
        driver: "acp".into(),
        environment_id: "local".into(),
        executable: executable.to_str().unwrap().into(),
        cwd: storage.path().to_str().unwrap().into(),
        model_provider: String::new(),
        options: [("env".into(), json!({"TOFU_TEST_ACP_STALL": scenario}))].into(),
    })
    .unwrap();
    (storage, runtime)
}
