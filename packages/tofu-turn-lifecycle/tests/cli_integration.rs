//! Integration tests for `tofu-turn-lifecycle-cli` (single-shot + `jsonl` daemon)
//! and direct pure-Rust `tofu_turn_lifecycle` rlib embedding.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use tofu_turn_lifecycle::{batch, folders, progress, projection, review_loops, search_title, text};

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tofu-turn-lifecycle-cli")
}

#[test]
fn cli_ping_single_shot() {
    let out = Command::new(cli_bin())
        .arg("ping")
        .output()
        .expect("spawn cli");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(val["service"], "tofu-turn-lifecycle-cli");
    assert!(val["operations"].as_array().expect("ops").len() >= 15);
}

#[test]
fn cli_single_shot_projection_and_error() {
    let payload = json!({
        "action": "later_turn_preview",
        "projection": { "content": "  hello   world \n second line  " }
    });
    let out = Command::new(cli_bin())
        .args(["projection", "--json", &payload.to_string()])
        .output()
        .expect("spawn cli");
    assert!(out.status.success());
    let val: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(val, Value::String("hello   world".to_owned()));

    let bad = Command::new(cli_bin())
        .args(["nonexistent_op", "--json", "{}"])
        .output()
        .expect("spawn cli");
    assert!(!bad.status.success());
    let err: Value = serde_json::from_slice(&bad.stderr).expect("err json");
    assert_eq!(err["ok"], false);
    assert_eq!(err["error_kind"], "value_error");
}

#[test]
fn cli_jsonl_daemon_roundtrip() {
    let mut child = Command::new(cli_bin())
        .arg("jsonl")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn jsonl daemon");

    let requests = [
        json!({"id": 1, "op": "ping", "payload": {}}),
        json!({
            "id": 2,
            "op": "batch",
            "payload": {
                "action": "classify_batch_error",
                "code": "database_locked",
                "message": "locked",
                "request_not_dispatched": false,
                "chunk_len": 4,
                "allow_rebase": true
            }
        }),
        json!({
            "id": 3,
            "op": "folders",
            "payload": {
                "action": "validate_folder_updates",
                "body": {"name": "   "},
                "creating": true
            }
        }),
        json!({
            "id": 4,
            "op": "review_loops",
            "payload": {
                "action": "reviewer_verdict",
                "content": "Everything checks out.\nREVIEW_VERDICT: PASS"
            }
        }),
    ];

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        for req in &requests {
            writeln!(stdin, "{req}").expect("write request");
        }
    }

    let output = child.wait_with_output().expect("wait");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .expect("utf8")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("json line"))
        .collect();
    assert_eq!(lines.len(), 4);

    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[0]["result"]["service"], "tofu-turn-lifecycle-cli");

    assert_eq!(lines[1]["ok"], true);
    assert_eq!(lines[1]["result"], "unknown");

    assert_eq!(lines[2]["ok"], false);
    assert_eq!(lines[2]["error_kind"], "bad_request");

    assert_eq!(lines[3]["ok"], true);
    assert_eq!(lines[3]["result"], "pass");
}

#[test]
fn rlib_direct_pure_rust_apis() {
    assert_eq!(
        text::later_turn_preview("  first  line \nnext"),
        "first  line"
    );
    assert!(batch::authority_lacks_turn_event_batch(
        "unknown_operation",
        "Unknown storage operation"
    ));
    assert!(projection::is_frame_overflow_error(
        "database_protocol_error",
        "frame exceeds the size limit"
    ));
    assert_eq!(
        search_title::clean_title("  \"Hello World!\"  "),
        "Hello World!"
    );
    assert!(folders::is_valid_folder_color(&json!("#1a2b3c")));
    assert!(!folders::is_valid_folder_color(&json!("not-a-color")));
    assert_eq!(
        review_loops::reviewer_verdict("Looks broken.\nREVIEW_VERDICT: FAIL"),
        Some("fail".to_owned())
    );
    assert!(progress::generic_action("wait"));
    assert!(!progress::generic_action("run integration tests"));
}
