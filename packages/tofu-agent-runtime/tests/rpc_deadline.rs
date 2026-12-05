//! A late ACP reply cannot complete another request after a deadline expires.
#![cfg(unix)]

use serde_json::json;
use std::time::{Duration, Instant};
use tofu_agent_runtime::approval::ApprovalMode;
use tofu_agent_runtime::process::JsonLineProcess;
use tofu_agent_runtime::RuntimeError;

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
        matches!(error, RuntimeError::Unavailable { kind } if kind == "agent_cli_request_timeout")
    );
    let result = process
        .request_until("logout", json!({}), Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_eq!(result, json!("signed-out"));
}

#[test]
fn a_probe_reaps_a_cli_that_never_acknowledges_initialization() {
    use std::os::unix::fs::PermissionsExt;
    use tofu_agent_runtime::{acp::AcpRuntime, RuntimeBinding};

    let storage = tempfile::tempdir().unwrap();
    let executable = storage.path().join("agy");
    std::fs::write(
        &executable,
        "#!/bin/sh\nread -r request\n: > started\n/bin/sleep 4\n: > finished\n",
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "stalled-test-probe".to_owned(),
        driver: "acp".to_owned(),
        environment_id: "local".to_owned(),
        executable: executable.to_str().unwrap().to_owned(),
        cwd: storage.path().to_str().unwrap().to_owned(),
        model_provider: String::new(),
        options: Default::default(),
    })
    .unwrap();
    let probe = runtime.probe_until(Instant::now() + Duration::from_secs(1));
    assert_eq!(probe.state, "unavailable");
    assert!(storage.path().join("started").is_file());
    drop(runtime);
    assert!(!storage.path().join("finished").exists());
}

#[test]
fn a_prompt_deadline_covers_streaming_after_session_setup() {
    use std::os::unix::fs::PermissionsExt;
    use tofu_agent_runtime::{acp::AcpRuntime, RuntimeBinding};

    let storage = tempfile::tempdir().unwrap();
    let executable = storage.path().join("agy");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}' ;;
        *'"method":"session/new"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"prompt-deadline"}}' ;;
        *'"method":"session/prompt"'*)
            : > prompted
            /bin/sleep 5
            : > finished ;;
        *) exit 70 ;;
    esac
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "stalled-test-prompt".into(),
        driver: "acp".into(),
        environment_id: "local".into(),
        executable: executable.to_str().unwrap().into(),
        cwd: storage.path().to_str().unwrap().into(),
        model_provider: String::new(),
        options: Default::default(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let error = runtime
        .prompt_once("One text turn".into(), deadline, deadline)
        .unwrap_err();
    assert!(
        matches!(error, RuntimeError::Unavailable { kind } if kind == "agent_cli_request_timeout")
    );
    assert!(storage.path().join("prompted").is_file());
    drop(runtime);
    assert!(!storage.path().join("finished").exists());
}

#[test]
fn a_prompt_deadline_covers_a_child_that_stops_reading_stdin() {
    let (storage, mut runtime) = blocked_input_fixture();
    let deadline = Instant::now() + Duration::from_secs(2);
    let error = runtime
        .prompt_once("🦀".repeat(16_384), deadline, deadline)
        .unwrap_err();
    assert!(storage.path().join("opened").is_file());
    assert!(
        matches!(&error, RuntimeError::Unavailable { kind } if kind == "agent_cli_request_timeout"),
        "{error:?}"
    );
    drop(runtime);
    assert!(!storage.path().join("naturally-exited").exists());
}

#[test]
fn cancelling_a_prompt_reaps_a_child_with_blocked_stdin() {
    let (storage, runtime) = blocked_input_fixture();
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

fn blocked_input_fixture() -> (tempfile::TempDir, tofu_agent_runtime::acp::AcpRuntime) {
    use std::os::unix::fs::PermissionsExt;
    use tofu_agent_runtime::{acp::AcpRuntime, RuntimeBinding};

    let storage = tempfile::tempdir().unwrap();
    let executable = storage.path().join("agy");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
IFS= read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
IFS= read -r session
: > opened
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"blocked-stdin"}}'
/bin/dd bs=1 count=1 >/dev/null 2>&1
: > prompted
/bin/sleep 5
: > naturally-exited
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "cli-not-reading-stdin".into(),
        driver: "acp".into(),
        environment_id: "local".into(),
        executable: executable.to_str().unwrap().into(),
        cwd: storage.path().to_str().unwrap().into(),
        model_provider: String::new(),
        options: Default::default(),
    })
    .unwrap();
    (storage, runtime)
}
