//! End-to-end integration tests for every `tofu conv` CLI subcommand:
//! `snapshot`, `list`, `tail`, `create`, `send`, `steer`, `answer`, `resume`,
//! `stop`, and `watch` (chunked SSE streaming) — verifying `--json`, human text
//! output, Bearer token propagation, `X-Tofu-Caller-Conversation-Id`, local
//! `.first_run_token` auto-discovery, and HTTP conflict error codes.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

fn tofu_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tofu")
}

#[derive(Clone, Debug)]
struct CapturedReq {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

fn spawn_mock_v4_server() -> (u16, Arc<Mutex<Vec<CapturedReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::<CapturedReq>::new()));
    let seen_bg = Arc::clone(&seen);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("").to_owned();
            let mut headers = HashMap::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap_or(0);
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_owned();
                    if key == "content-length" {
                        content_len = val.parse().unwrap_or(0);
                    }
                    headers.insert(key, val);
                }
            }
            let mut body_bytes = vec![0u8; content_len];
            if content_len > 0 {
                let _ = reader.read_exact(&mut body_bytes);
            }
            let body = String::from_utf8_lossy(&body_bytes).into_owned();
            seen_bg.lock().unwrap().push(CapturedReq {
                method: method.clone(),
                path: path.clone(),
                headers: headers.clone(),
                body: body.clone(),
            });

            let mut out = stream;
            if path.starts_with("/api/v4/conversations/watch-events") {
                let ready = format!(
                    "event: ready\ndata: {}\n\n",
                    json!({"type": "ready", "snapshot_sig": "sig0", "counts": {"total": 1}})
                );
                let trans = format!(
                    "event: transition\ndata: {}\n\n",
                    json!({
                        "type": "transition",
                        "event": "waiting_for_user",
                        "conversation": {
                            "conv_id": "conv-b",
                            "title": "Worker B",
                            "run_state": "waiting_for_user",
                            "state_sig": "sig1",
                            "pending_questions": [{"guidance_id": "hg_1", "question": "Proceed?"}]
                        }
                    })
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                    ready.len(),
                    ready,
                    trans.len(),
                    trans
                );
                let _ = out.write_all(resp.as_bytes());
                let _ = out.flush();
                continue;
            }

            let (status, payload) = if method == "GET"
                && path.starts_with("/api/v4/conversations/snapshot")
            {
                (
                    200,
                    json!({
                        "data": {
                            "owner_id": 1,
                            "snapshot_sig": "snap1234",
                            "counts": {"total": 1, "running": 0, "waiting_bg": 0, "waiting_for_user": 1, "stalled": 0, "failed": 0, "idle": 0},
                            "conversations": [{
                                "conv_id": "conv-b",
                                "title": "Worker B",
                                "run_state": "waiting_for_user",
                                "state_sig": "sig1234",
                                "pending_questions": [{"guidance_id": "hg_1", "question": "Proceed?"}]
                            }]
                        },
                        "meta": {"requestId": "r1", "serverTimeMs": 1}
                    }),
                )
            } else if method == "GET" && path.starts_with("/api/v4/conversations/conv-b/tail") {
                (
                    200,
                    json!({
                        "data": {
                            "conv_id": "conv-b",
                            "title": "Worker B",
                            "run_state": "waiting_for_user",
                            "state_sig": "sig1234",
                            "pending_questions": [{"guidance_id": "hg_1", "tool_name": "ask_human", "question": "Proceed?"}],
                            "turns": [{"role": "user", "status": "done", "content": "Go"}]
                        },
                        "meta": {"requestId": "r2", "serverTimeMs": 1}
                    }),
                )
            } else if method == "POST" && path == "/api/v4/conversations" {
                (
                    201,
                    json!({
                        "data": {
                            "conv_id": "conv-new",
                            "title": "New Worker",
                            "dispatched": true,
                            "run_state": "running"
                        },
                        "meta": {"requestId": "r3", "serverTimeMs": 1}
                    }),
                )
            } else if method == "POST" && path == "/api/v4/conversations/conv-self/intervene" {
                (
                    409,
                    json!({
                        "code": "self_control_forbidden",
                        "detail": "Conversation `conv-self` cannot control itself"
                    }),
                )
            } else if method == "POST" && path.ends_with("/intervene") {
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                (
                    200,
                    json!({
                        "data": {
                            "conv_id": "conv-b",
                            "action": parsed["action"],
                            "delivery": "live_gate",
                            "audit_id": "aud-123",
                            "resumed": true
                        },
                        "meta": {"requestId": "r4", "serverTimeMs": 1}
                    }),
                )
            } else {
                (404, json!({"code": "not_found"}))
            };
            let body_str = payload.to_string();
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
                body_str.len()
            );
            let _ = out.write_all(resp.as_bytes());
            let _ = out.flush();
        }
    });

    (port, seen)
}

#[test]
fn tofu_conv_cli_covers_all_ten_subcommands_auth_and_chunked_sse_watch() {
    let (port, seen) = spawn_mock_v4_server();
    let api_url = format!("http://127.0.0.1:{port}");

    // Seed a private 0600 `.first_run_token` in a fake checkout to verify auto-discovery too.
    let tmp = std::env::temp_dir().join(format!("tofu-conv-cli-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("data/config")).unwrap();
    fs::write(tmp.join("VERSION"), "0.16.0\n").unwrap();
    fs::write(tmp.join("Cargo.toml"), "[workspace]\n").unwrap();
    let tok_path = tmp.join("data/config/.first_run_token");
    fs::write(&tok_path, "tofu_first_run_secret_token_123456\n").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&tok_path, fs::Permissions::from_mode(0o600)).unwrap();

    let run = |args: &[&str]| -> (i32, String, String) {
        let out = Command::new(tofu_bin())
            .arg("conv")
            .args(["--api-url", &api_url, "--project", &tmp.to_string_lossy()])
            .args(args)
            .env_remove("TOFU_API_TOKEN")
            .env_remove("TOFU_API_URL")
            .env_remove("TOFU_CONVERSATION_ID")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // 1. snapshot (--json & human text) + auto-discovered first-run token!
    let (code, stdout, stderr) = run(&["snapshot", "--active-only", "--json"]);
    assert_eq!(code, 0, "snapshot failed: {stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["snapshot_sig"], "snap1234");
    assert_eq!(v["conversations"][0]["run_state"], "waiting_for_user");

    // Verify Bearer header was automatically discovered from 0600 .first_run_token!
    {
        let reqs = seen.lock().unwrap();
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer tofu_first_run_secret_token_123456")
        );
    }

    // 2. list
    let (code, stdout, _) = run(&["list"]);
    assert_eq!(code, 0);
    assert!(
        stdout.contains("conv-b") && stdout.contains("waiting_for_user"),
        "{stdout}"
    );

    // 3. tail
    let (code, stdout, _) = run(&["tail", "conv-b", "--turns", "4", "--tools", "--json"]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["conv_id"], "conv-b");

    // 4. create
    let (code, stdout, _) = run(&[
        "create",
        "--title",
        "New Worker",
        "--project-path",
        "/tmp/demo",
        "--model",
        "test-model",
        "--message",
        "Build it",
        "--idempotency-key",
        "k1",
        "--json",
    ]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["conv_id"], "conv-new");

    // 5. send / 6. steer / 7. answer / 8. resume / 9. stop
    for (args, expected_action) in [
        (
            vec!["send", "conv-b", "hello", "world", "--json"],
            "follow_up",
        ),
        (
            vec![
                "steer", "conv-b", "change", "plan", "--reason", "pivot", "--json",
            ],
            "steer",
        ),
        (
            vec![
                "answer",
                "conv-b",
                "Yes proceed",
                "--guidance-id",
                "hg_1",
                "--reason",
                "approved",
                "--idempotency-key",
                "ans-1",
                "--caller-conv-id",
                "conv-a",
                "--json",
            ],
            "answer",
        ),
        (
            vec!["resume", "conv-b", "--reason", "revive", "--json"],
            "resume",
        ),
        (vec!["stop", "conv-b", "--reason", "halt", "--json"], "stop"),
    ] {
        let (code, stdout, stderr) = run(&args);
        assert_eq!(code, 0, "{args:?} failed: {stderr}");
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(v["action"], expected_action, "{v}");
    }

    // Verify caller header forwarded on answer call.
    {
        let reqs = seen.lock().unwrap();
        let ans_req = reqs
            .iter()
            .find(|r| r.body.contains("\"guidance_id\":\"hg_1\""))
            .expect("answer request recorded");
        assert_eq!(ans_req.method, "POST");
        assert_eq!(ans_req.path, "/api/v4/conversations/conv-b/intervene");
        assert_eq!(
            ans_req
                .headers
                .get("x-tofu-caller-conversation-id")
                .map(String::as_str),
            Some("conv-a")
        );
    }

    // 10. watch (chunked SSE streaming with --once --json!)
    let (code, stdout, stderr) = run(&[
        "watch",
        "--conv-ids",
        "conv-b",
        "--events",
        "waiting_for_user",
        "--once",
        "--json",
    ]);
    assert_eq!(code, 0, "watch failed: {stderr}");
    let lines: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(lines.iter().any(|v| v["type"] == "ready"), "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|v| v["type"] == "transition" && v["event"] == "waiting_for_user"),
        "{lines:?}"
    );

    // 11. Error handling (HTTP 409 self_control_forbidden exits non-zero with structured JSON).
    let (code, stdout, _) = run(&["send", "conv-self", "loop", "--json"]);
    assert_eq!(code, 1);
    let err_v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(err_v["httpStatus"], 409);
    assert_eq!(err_v["error"]["code"], "self_control_forbidden");

    let _ = fs::remove_dir_all(&tmp);
}
