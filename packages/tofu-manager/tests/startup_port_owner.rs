#![cfg(target_os = "linux")]
//! A second manager started while another process owns the supervisor port must
//! fail closed with an attributable owner and leave no manager state behind.

use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn occupied_supervisor_port_refuses_with_owner_pid_and_no_state_is_created() {
    let root = std::env::temp_dir().join(format!(
        "tofu-manager-bind-owner-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");

    let held = TcpListener::bind("127.0.0.1:0").expect("bind occupied port");
    let port = held.local_addr().expect("occupied addr").port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-manager"))
        .arg("manager")
        .arg("--source-root")
        .arg(&root)
        .env("TOFU_SUPERVISOR_PORT", port.to_string())
        .env("TOFU_SUPERVISOR_HOST", "127.0.0.1")
        .env_remove("TOFU_SUPERVISOR_PROJECTS")
        .env_remove("TOFU_SUPERVISOR_OWNER_PID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn second manager");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("second manager did not refuse the occupied port");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let output = child.wait_with_output().expect("collect output");
    assert!(!status.success(), "second manager must fail closed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let log_path = root.join("logs/server-manager.log");
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    let message = format!("{stderr}{log}");
    assert!(
        message.contains(&format!("cannot bind 127.0.0.1:{port}:")),
        "refusal must keep the bind error: {message}"
    );
    assert!(
        message.contains(&format!("pid {}", std::process::id())),
        "refusal must attribute the listening owner pid: {message}"
    );
    assert!(
        !root.join("data/server-manager-state.json").exists(),
        "a refused manager must not create lifecycle state"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&root);
}
