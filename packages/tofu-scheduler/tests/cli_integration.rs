//! End-to-end integration tests for the zero-libpython `tofu-scheduler-cli` binary.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_tofu-scheduler-cli")
}

#[test]
fn single_shot_cli_operations_succeed() {
    let out = Command::new(bin_path())
        .args([
            "cron.describe",
            "--json",
            r#"{"expression":"30 8,12,18 * * *"}"#,
        ])
        .output()
        .expect("spawn cli");
    assert!(out.status.success(), "{:?}", out);
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val, "at 08:30, 12:30, 18:30, daily");

    let out = Command::new(bin_path())
        .args(["--version"])
        .output()
        .expect("spawn --version");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("tofu-scheduler-cli "));
}

#[test]
fn persistent_jsonl_daemon_handles_mixed_operations_and_errors() {
    let mut child = Command::new(bin_path())
        .arg("jsonl")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn jsonl daemon");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let requests = vec![
        json!({"id": 1, "op": "ping", "payload": {}}),
        json!({
            "id": 2,
            "op": "calendar.next_after",
            "payload": {
                "expression": "30 2 * * *",
                "timezone": "America/New_York",
                "clock": [2026, 3, 8, 0, 0, 0, 0]
            }
        }),
        json!({
            "id": 3,
            "op": "authority.require_control",
            "payload": {
                "actor_role": "worker",
                "row": {"id": "sys-1", "task_type": "storage_backup"}
            }
        }),
        json!({
            "id": 4,
            "op": "tool_defs.all",
            "payload": {}
        }),
        json!({
            "id": 5,
            "op": "manager.evaluate_due_tasks",
            "payload": {
                "tasks": [
                    {"id": "a", "schedule": "0 9 * * *", "task_type": "prompt", "run_count": 0},
                    {"id": "b", "schedule": "once:2026-11-30 09:00", "task_type": "command", "run_count": 0}
                ],
                "startup_task_ids": [],
                "now_iso": "2026-11-30T09:00:00"
            }
        }),
    ];

    let mut responses = Vec::new();
    for req in &requests {
        writeln!(stdin, "{}", serde_json::to_string(req).unwrap()).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        responses.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());

    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["ok"], true);
    assert_eq!(responses[0]["result"]["pong"], true);

    assert_eq!(responses[1]["ok"], true);
    assert_eq!(responses[1]["result"], json!([2026, 3, 9, 6, 30, 0, 0]));

    assert_eq!(responses[2]["ok"], false);
    assert_eq!(responses[2]["error_type"], "SchedulerRefused");
    assert_eq!(responses[2]["code"], "scheduler_system_scope");

    assert_eq!(responses[3]["ok"], true);
    assert_eq!(
        responses[3]["result"]["SCHEDULE_TOOL_CREATE"]["function"]["name"],
        "schedule_create"
    );

    assert_eq!(responses[4]["ok"], true);
    assert_eq!(responses[4]["result"].as_array().unwrap().len(), 2);
}
