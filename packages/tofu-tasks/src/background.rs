//! Background command identifiers, shell quoting, RFC 4122 UUIDv5 generation,
//! completion envelopes, and poll/kill formatting helpers.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::util::{is_truthy, opt_val_to_py_str, truncate_chars, value_to_py_str};

/// POSIX `shlex.quote` — exact byte parity with CPython `shlex.quote`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let all_safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if all_safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// Pure-Rust FIPS 180-4 SHA-1 (used strictly for RFC 4122 UUIDv5 namespace IDs).
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// RFC 4122 UUIDv5 with `uuid.NAMESPACE_URL` (`6ba7b811-9dad-11d1-80b4-00c04fd430c8`).
pub fn uuidv5_namespace_url(name: &str) -> String {
    const NAMESPACE_URL: [u8; 16] = [
        0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
        0xc8,
    ];
    let mut buf = Vec::with_capacity(16 + name.len());
    buf.extend_from_slice(&NAMESPACE_URL);
    buf.extend_from_slice(name.as_bytes());
    let hash = sha1_digest(&buf);
    let mut b = [0u8; 16];
    b.copy_from_slice(&hash[..16]);
    b[6] = (b[6] & 0x0f) | 0x50; // version 5
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Validate a background command handle (`bg_` + 12 lowercase hex characters).
pub fn is_background_command_id(val: &Value) -> bool {
    let Some(s) = val.as_str() else {
        return false;
    };
    s.len() == 15
        && s.starts_with("bg_")
        && s[3..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Wrap a shell command so stdout, stderr, and exit code are recorded to files.
pub fn wrap_for_record(
    command: &str,
    stdout_path: &str,
    stderr_path: &str,
    exit_path: &str,
) -> String {
    format!(
        "( {command}\n) > {} 2> {}; printf %s \"$?\" > {}",
        shlex_quote(stdout_path),
        shlex_quote(stderr_path),
        shlex_quote(exit_path),
    )
}

fn background_completion_prefix(command_id: &str) -> String {
    format!(
        "<background-command id=\"{command_id}\" status=\"completed\">\n\
         A background command has finished. This is its authoritative result; do not rerun it \
         merely to obtain the exit status.\n\n"
    )
}

const BACKGROUND_COMPLETION_SUFFIX: &str = "\n</background-command>";

/// Extract the body of a `<background-command>` completion envelope if it matches `command_id`.
pub fn background_completion_body<'a>(command_id: &str, payload: &'a str) -> Option<&'a str> {
    payload
        .strip_prefix(&background_completion_prefix(command_id))?
        .strip_suffix(BACKGROUND_COMPLETION_SUFFIX)
}

/// Build the durable completion payload, record, and queue item for a finished background command.
pub fn build_background_completion_envelope(
    command_id: &str,
    command: &str,
    result: &str,
    status_fields: &Value,
) -> Value {
    let body = if result.is_empty() {
        format!("$ {command}\n\n[no result returned]")
    } else {
        result.to_string()
    };
    let payload = format!(
        "{}{body}{BACKGROUND_COMPLETION_SUFFIX}",
        background_completion_prefix(command_id),
    );
    let mut record = Map::new();
    record.insert(
        "commandId".to_string(),
        Value::String(truncate_chars(command_id, 128)),
    );
    record.insert("status".to_string(), Value::String("completed".to_string()));
    record.insert(
        "command".to_string(),
        Value::String(truncate_chars(command, 2000)),
    );
    record.insert(
        "resultPreview".to_string(),
        Value::String(truncate_chars(result, 2000)),
    );
    record.insert(
        "resultTruncated".to_string(),
        Value::Bool(result.chars().count() > 2000),
    );
    if let Some(obj) = status_fields.as_object() {
        for (k, v) in obj {
            record.insert(k.clone(), v.clone());
        }
    }
    let rec_val = Value::Object(record);
    json!({
        "payload": payload,
        "record": rec_val,
        "item": {
            "value": payload,
            "mode": "background-command",
            "priority": "next",
            "commandId": command_id,
            "command": command,
            "backgroundCommand": rec_val,
        },
    })
}

/// Format the legacy `check_background_command` tool output object.
pub fn format_check_background_result(
    command_id: &str,
    info: &Value,
    live_commands: &[Value],
    wait_s: f64,
    wait_cap_s: f64,
    cap_advice: &str,
) -> Value {
    if info.is_null() {
        let tool_content = if !live_commands.is_empty() {
            let ids: Vec<String> = live_commands
                .iter()
                .take(8)
                .map(|c| {
                    format!(
                        "{} ({})",
                        opt_val_to_py_str(c.get("command_id")),
                        opt_val_to_py_str(c.get("status"))
                    )
                })
                .collect();
            format!(
                "Unknown background command: {command_id}. This session's background commands: {}",
                ids.join(", ")
            )
        } else {
            format!(
                "Unknown background command: {command_id}. No background commands exist for this session."
            )
        };
        return json!({
            "found": false,
            "tool_content": tool_content,
            "title": command_id,
            "snippet": "Not found or expired",
            "badge": "error",
        });
    }
    let status = opt_val_to_py_str(info.get("status"));
    let elapsed_s = info.get("elapsed_s").cloned().unwrap_or(json!(0));
    let elapsed_str = match &elapsed_s {
        Value::String(st) => st.clone(),
        other => other.to_string(),
    };
    let cmd = opt_val_to_py_str(info.get("command"));
    let result_raw = opt_val_to_py_str(info.get("result"));
    let mut tool_content = if status == "completed" {
        let result_text = if result_raw.is_empty() {
            "(no output)"
        } else {
            result_raw.as_str()
        };
        let elapsed = if elapsed_s.is_null() {
            String::new()
        } else {
            format!(" (elapsed {elapsed_str}s)")
        };
        format!("Background command {command_id} completed{elapsed}:\n\n{result_text}")
    } else {
        format!(
            "Background command {command_id} is still running (elapsed {elapsed_str}s). Command: {}",
            truncate_chars(&cmd, 200)
        )
    };
    if status != "completed" && wait_s != 0.0 {
        let waited = wait_s.min(wait_cap_s);
        let fmt_g = |x: f64| {
            if (x - x.trunc()).abs() < 1e-9 {
                format!("{}", x as i64)
            } else {
                format!("{x}")
            }
        };
        let clamp = if wait_s > wait_cap_s {
            format!(" (wait_s clamped to {}s)", fmt_g(wait_cap_s))
        } else {
            String::new()
        };
        tool_content.push_str(&format!(
            "\n\nWaited {}s{clamp}. {cap_advice}",
            fmt_g(waited)
        ));
    }
    json!({
        "found": true,
        "completed": status == "completed",
        "tool_content": tool_content,
        "title": format!("{command_id}: {status}"),
        "snippet": if elapsed_s.is_null() { status.clone() } else { format!("elapsed {elapsed_str}s") },
        "badge": if status == "completed" { "done" } else { "running" },
        "extra": {
            "commandId": command_id,
            "command": cmd,
            "status": status,
            "elapsedS": elapsed_s,
            "result": info.get("result").cloned().unwrap_or(Value::Null),
        },
    })
}

/// Format a per-handle kill result line and killed flag.
pub fn format_kill_handle_outcome(
    handle_id: &str,
    kind: &str,
    status: &str,
    killed_ok: bool,
    cancelled_pending: bool,
) -> Value {
    let (line, killed) = match kind {
        "command" => {
            if status == "completed" {
                (format!("{handle_id}: already finished."), false)
            } else if killed_ok {
                (
                    format!(
                        "{handle_id}: kill signalled (background command; process tree receives SIGTERM then SIGKILL)."
                    ),
                    true,
                )
            } else {
                (format!("{handle_id}: could not be killed."), false)
            }
        }
        "swarm" => {
            if matches!(status, "completed" | "failed" | "cancelled") {
                (format!("{handle_id}: already finished ({status})."), false)
            } else if status == "pending" && cancelled_pending {
                (
                    format!("{handle_id}: cancelled before it started (swarm agent)."),
                    true,
                )
            } else if !matches!(status, "running" | "retrying") {
                let st = if status.is_empty() { "pending" } else { status };
                (
                    format!(
                        "{handle_id}: cannot kill — the agent is {st}, not running. The whole swarm stops with the task's Stop."
                    ),
                    false,
                )
            } else if killed_ok {
                (format!("{handle_id}: kill signalled (swarm agent)."), true)
            } else {
                (format!("{handle_id}: could not be killed."), false)
            }
        }
        "task" => (
            format!(
                "{handle_id}: cannot kill a task in another conversation from here — use that conversation's Stop control."
            ),
            false,
        ),
        _ => (
            format!(
                "{handle_id}: unknown handle. Call poll with no arguments to list what is running."
            ),
            false,
        ),
    };
    json!({"line": line, "killed": killed})
}

/// Normalize and deduplicate handle IDs from `poll` tool arguments.
pub fn normalize_poll_ids(fn_args: &Value) -> Vec<String> {
    let Some(map) = fn_args.as_object() else {
        return Vec::new();
    };
    let mut raw = Vec::new();
    for key in ["id", "command_id", "agent_id", "task_id"] {
        if let Some(s) = map.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                raw.push(trimmed.to_string());
            }
        }
    }
    for key in ["ids", "agent_ids", "assignment_ids"] {
        if let Some(arr) = map.get(key).and_then(Value::as_array) {
            for v in arr {
                let s = match v {
                    Value::Null => String::new(),
                    Value::String(st) => st.trim().to_string(),
                    other => value_to_py_str(other).trim().to_string(),
                };
                if !s.is_empty() {
                    raw.push(s);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

/// Coerce and clamp `wait_s` / `timeout_seconds` from `poll` tool arguments.
pub fn coerce_wait_s(fn_args: &Value, cap_s: f64) -> f64 {
    let raw = fn_args
        .as_object()
        .and_then(|m| m.get("wait_s").or_else(|| m.get("timeout_seconds")));
    let parsed = match raw {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let requested = if parsed.is_nan() || parsed <= 0.0 {
        0.0
    } else {
        parsed
    };
    if requested > 0.0 {
        requested.min(cap_s)
    } else {
        0.0
    }
}

/// Format a single background command section for `poll`.
pub fn format_poll_command_section(
    info: &Value,
    waited: bool,
    wait_ended_text: Option<&str>,
    wait_cap_advice: Option<&str>,
) -> String {
    let Some(map) = info.as_object() else {
        return String::new();
    };
    let command_id = map.get("command_id").and_then(Value::as_str).unwrap_or("");
    let status = map.get("status").and_then(Value::as_str).unwrap_or("");
    let elapsed_s = map
        .get("elapsed_s")
        .map(value_to_py_str)
        .unwrap_or_else(|| "0".to_string());
    if status == "completed" {
        let result_text = map
            .get("result")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("(no output)");
        let elapsed = if map.get("elapsed_s").is_none_or(|value| !value.is_null()) {
            format!(" (elapsed {elapsed_s}s)")
        } else {
            String::new()
        };
        return format!(
            "== {command_id} (background command) ==\ncompleted{elapsed}:\n\n{result_text}"
        );
    }
    let state = if let Some(adm) = map
        .get("admission")
        .filter(|v| is_truthy(Some(v)))
        .map(value_to_py_str)
    {
        format!("not started (elapsed {elapsed_s}s): {adm}.")
    } else {
        format!("still running (elapsed {elapsed_s}s).")
    };
    let cmd = truncate_chars(
        map.get("command").and_then(Value::as_str).unwrap_or(""),
        200,
    );
    let mut text = format!("== {command_id} (background command) ==\n{state} Command: {cmd}");
    if let Some(ended) = wait_ended_text.filter(|s| !s.is_empty()) {
        text.push_str("\n\n");
        text.push_str(ended);
    } else if waited {
        text.push_str("\n\nWait cap reached. ");
        if let Some(adv) = wait_cap_advice {
            text.push_str(adv);
        }
    }
    text
}

/// Format the dashboard listing active background commands, swarm agents, and tasks.
pub fn format_poll_dashboard(
    commands: &[Value],
    swarm_agents: &[Value],
    tasks: &[Value],
) -> String {
    let mut lines = Vec::new();
    for cmd in commands {
        let Some(c) = cmd.as_object() else {
            continue;
        };
        let cid = c.get("command_id").and_then(Value::as_str).unwrap_or("");
        let status = c.get("status").and_then(Value::as_str).unwrap_or("");
        let elapsed = c.get("elapsed_s").map(value_to_py_str).unwrap_or_default();
        let conv = c
            .get("conv_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| format!(", conv {}", truncate_chars(s, 8)))
            .unwrap_or_default();
        let text = truncate_chars(c.get("command").and_then(Value::as_str).unwrap_or(""), 120);
        lines.push(format!(
            "- {cid} [command, {status}, {elapsed}s{conv}] {text}"
        ));
    }
    for agent in swarm_agents {
        let Some(a) = agent.as_object() else {
            continue;
        };
        let status = a.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "completed" | "failed" | "cancelled") {
            continue;
        }
        let aid = a.get("agent_id").and_then(Value::as_str).unwrap_or("");
        let role = a
            .get("role")
            .map(value_to_py_str)
            .unwrap_or_else(|| "None".to_string());
        let obj = truncate_chars(
            a.get("objective").and_then(Value::as_str).unwrap_or(""),
            120,
        );
        lines.push(format!(
            "- {aid} [swarm agent, {status}, role={role}] {obj}"
        ));
    }
    for task in tasks {
        let Some(t) = task.as_object() else {
            continue;
        };
        let tid = t.get("id").and_then(Value::as_str).unwrap_or("");
        let elapsed = t.get("elapsed").and_then(Value::as_i64).unwrap_or(0);
        let conv = truncate_chars(
            t.get("conv_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?"),
            12,
        );
        lines.push(format!(
            "- {tid} [task, running {elapsed}s] conversation {conv}"
        ));
    }
    if lines.is_empty() {
        "No background work is currently running.".to_string()
    } else {
        format!("Background handles:\n{}", lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shlex_quote_and_uuidv5_match_rfc_and_python() {
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(shlex_quote("/tmp/foo-1.txt"), "/tmp/foo-1.txt");
        assert_eq!(shlex_quote("a b'c"), "'a b'\"'\"'c'");
        // RFC 4122 / Python uuid.uuid5(uuid.NAMESPACE_URL, "https://example.com")
        assert_eq!(
            uuidv5_namespace_url("https://example.com"),
            "4fd35a71-71ef-5a55-a9d9-aa75c889a6d0"
        );
    }

    #[test]
    fn validates_command_ids_and_completion_envelope_roundtrip() {
        assert!(is_background_command_id(&json!("bg_0123456789ab")));
        assert!(!is_background_command_id(&json!("bg_0123456789AB")));
        assert!(!is_background_command_id(&json!("bg_short")));
        let env = build_background_completion_envelope(
            "bg_0123456789ab",
            "echo hi",
            "$ echo hi\nhi",
            &json!({"exitCode": 0}),
        );
        let payload = env["payload"].as_str().unwrap();
        assert_eq!(
            background_completion_body("bg_0123456789ab", payload),
            Some("$ echo hi\nhi")
        );
        assert_eq!(background_completion_body("bg_other0000000", payload), None);
    }

    #[test]
    fn normalizes_poll_args_and_formats_dashboard() {
        assert_eq!(
            normalize_poll_ids(&json!({"id": " bg_1 ", "ids": ["bg_1", "bg_2", ""]})),
            vec!["bg_1".to_string(), "bg_2".to_string()]
        );
        assert_eq!(coerce_wait_s(&json!({"wait_s": 5000}), 1500.0), 1500.0);
        assert_eq!(coerce_wait_s(&json!({"wait_s": -5}), 1500.0), 0.0);
        assert_eq!(
            format_poll_dashboard(&[], &[], &[]),
            "No background work is currently running."
        );
        let section = format_poll_command_section(
            &json!({"command_id": "bg_1", "status": "completed", "elapsed_s": null, "result": "ok"}),
            false,
            None,
            None,
        );
        assert_eq!(section, "== bg_1 (background command) ==\ncompleted:\n\nok");
        assert_eq!(
            format_kill_handle_outcome("bg_1", "command", "running", true, false)["killed"],
            true
        );
    }

    #[test]
    fn wrap_for_record_and_completion_envelope_handle_empty_and_truncation() {
        let wrapped = wrap_for_record("echo hi", "/tmp/a b/out.log", "/tmp/err's.log", "/tmp/exit");
        assert_eq!(
            wrapped,
            "( echo hi\n) > '/tmp/a b/out.log' 2> '/tmp/err'\"'\"'s.log'; printf %s \"$?\" > /tmp/exit"
        );

        let empty_env =
            build_background_completion_envelope("bg_0123456789ab", "ls -la", "", &Value::Null);
        assert_eq!(
            background_completion_body("bg_0123456789ab", empty_env["payload"].as_str().unwrap()),
            Some("$ ls -la\n\n[no result returned]")
        );
        assert_eq!(empty_env["record"]["resultTruncated"], false);

        let huge = "x".repeat(2500);
        let trunc_env = build_background_completion_envelope(
            "bg_0123456789ab",
            "cat big",
            &huge,
            &json!({"exitCode": 0}),
        );
        assert_eq!(trunc_env["record"]["resultTruncated"], true);
        assert_eq!(
            trunc_env["record"]["resultPreview"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            2000
        );
        assert_eq!(trunc_env["record"]["exitCode"], 0);
        assert_eq!(trunc_env["item"]["mode"], "background-command");
        assert!(!is_background_command_id(&json!(123)));
    }

    #[test]
    fn check_background_kill_outcomes_poll_sections_and_dashboard_cover_all_branches() {
        // Not found with empty vs populated live commands.
        let nf_empty =
            format_check_background_result("bg_missing0000", &Value::Null, &[], 0.0, 60.0, "");
        assert_eq!(nf_empty["found"], false);
        assert_eq!(nf_empty["badge"], "error");
        assert!(nf_empty["tool_content"]
            .as_str()
            .unwrap()
            .contains("No background commands exist"));

        let live: Vec<Value> = (0..10)
            .map(|i| json!({"command_id": format!("bg_{i:012x}"), "status": "running"}))
            .collect();
        let nf_list =
            format_check_background_result("bg_missing0000", &Value::Null, &live, 0.0, 60.0, "");
        assert!(nf_list["tool_content"]
            .as_str()
            .unwrap()
            .contains("bg_000000000000 (running)"));
        assert!(!nf_list["tool_content"]
            .as_str()
            .unwrap()
            .contains("bg_000000000009"));

        // Running with clamped wait_s vs completed without output.
        let running = format_check_background_result(
            "bg_000000000001",
            &json!({"status": "running", "elapsed_s": 12, "command": "cargo build"}),
            &[],
            120.0,
            60.0,
            "Poll again later.",
        );
        assert_eq!(running["completed"], false);
        assert_eq!(running["badge"], "running");
        assert!(running["tool_content"]
            .as_str()
            .unwrap()
            .contains("Waited 60s (wait_s clamped to 60s). Poll again later."));

        let done_empty = format_check_background_result(
            "bg_000000000001",
            &json!({"status": "completed", "elapsed_s": null, "command": "true", "result": ""}),
            &[],
            0.0,
            60.0,
            "",
        );
        assert_eq!(done_empty["completed"], true);
        assert_eq!(done_empty["badge"], "done");
        assert_eq!(done_empty["snippet"], "completed");
        assert!(done_empty["tool_content"]
            .as_str()
            .unwrap()
            .contains("(no output)"));

        // Every kill handle branch across command / swarm / task / unknown.
        assert_eq!(
            format_kill_handle_outcome("bg_1", "command", "completed", true, false),
            json!({"line": "bg_1: already finished.", "killed": false})
        );
        assert_eq!(
            format_kill_handle_outcome("bg_1", "command", "running", false, false),
            json!({"line": "bg_1: could not be killed.", "killed": false})
        );
        assert_eq!(
            format_kill_handle_outcome("a1", "swarm", "failed", true, false),
            json!({"line": "a1: already finished (failed).", "killed": false})
        );
        assert_eq!(
            format_kill_handle_outcome("a1", "swarm", "pending", false, true),
            json!({"line": "a1: cancelled before it started (swarm agent).", "killed": true})
        );
        assert_eq!(
            format_kill_handle_outcome("a1", "swarm", "", false, false)["killed"],
            false
        );
        assert_eq!(
            format_kill_handle_outcome("a1", "swarm", "retrying", true, false)["killed"],
            true
        );
        assert_eq!(
            format_kill_handle_outcome("a1", "swarm", "running", false, false)["killed"],
            false
        );
        assert_eq!(
            format_kill_handle_outcome("t1", "task", "running", true, false)["killed"],
            false
        );
        assert_eq!(
            format_kill_handle_outcome("u1", "unknown", "", false, false)["killed"],
            false
        );

        // coerce_wait_s & normalize_poll_ids edge cases.
        assert_eq!(normalize_poll_ids(&Value::Null), Vec::<String>::new());
        assert_eq!(
            normalize_poll_ids(&json!({"agent_id": "a1", "assignment_ids": [null, 7, "a1"]})),
            vec!["a1".to_string(), "7".to_string()]
        );
        assert_eq!(
            coerce_wait_s(&json!({"timeout_seconds": "12.5"}), 60.0),
            12.5
        );
        assert_eq!(coerce_wait_s(&json!({"wait_s": true}), 60.0), 1.0);
        assert_eq!(coerce_wait_s(&json!({"wait_s": false}), 60.0), 0.0);
        assert_eq!(coerce_wait_s(&json!({"wait_s": "NaN"}), 60.0), 0.0);

        // format_poll_command_section running with admission, wait_ended_text, and wait cap advice.
        assert_eq!(
            format_poll_command_section(&Value::Null, false, None, None),
            ""
        );
        let sec_adm = format_poll_command_section(
            &json!({"command_id": "bg_2", "status": "pending", "elapsed_s": 3, "admission": "waiting slot", "command": "make"}),
            true,
            None,
            Some("Keep polling."),
        );
        assert!(sec_adm.contains("not started (elapsed 3s): waiting slot."));
        assert!(sec_adm.contains("Wait cap reached. Keep polling."));

        let sec_ended = format_poll_command_section(
            &json!({"command_id": "bg_2", "status": "running", "elapsed_s": 5, "command": "make"}),
            true,
            Some("Stopped waiting due to steer."),
            None,
        );
        assert!(sec_ended.contains("Stopped waiting due to steer."));

        // Dashboard includes active commands, running swarm agents (skips terminal), and tasks.
        let dash = format_poll_dashboard(
            &[
                json!({"command_id": "bg_1", "status": "running", "elapsed_s": 4, "conv_id": "conv12345678", "command": "cargo check"}),
            ],
            &[
                json!({"agent_id": "ag_done", "status": "completed", "role": "reviewer"}),
                json!({"agent_id": "ag_live", "status": "running", "role": "tester", "objective": "run tests"}),
            ],
            &[json!({"id": "task_1", "elapsed": 9, "conv_id": ""})],
        );
        assert!(dash.contains("- bg_1 [command, running, 4s, conv conv1234] cargo check"));
        assert!(!dash.contains("ag_done"));
        assert!(dash.contains("- ag_live [swarm agent, running, role=tester] run tests"));
        assert!(dash.contains("- task_1 [task, running 9s] conversation ?"));
    }
}
