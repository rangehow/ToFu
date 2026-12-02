//! Pure-Rust deterministic `TaskStateSnapshotV1` derivation (mirrors `task_state.py`).

use std::collections::HashSet;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::crypto::{py_json_dumps, sha256_hex};
use crate::rpc::RpcError;

fn extract_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(Value::as_object)
            .map(|b| {
                let raw = b
                    .get("text")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .or_else(|| {
                        b.get("content")
                            .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    });
                match raw {
                    Some(Value::String(s)) => s.trim().to_string(),
                    Some(v) => v.to_string().trim().to_string(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

fn bounded_unique(values: Vec<String>, limit: usize, chars: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in values {
        let collapsed: String = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(chars)
            .collect();
        if collapsed.is_empty() || !seen.insert(collapsed.clone()) {
            continue;
        }
        out.push(collapsed);
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn call_name(call: &Map<String, Value>) -> String {
    if let Some(name) = call
        .get("function")
        .and_then(Value::as_object)
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    call.get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn call_arguments(call: &Map<String, Value>) -> Map<String, Value> {
    let raw = call
        .get("function")
        .and_then(Value::as_object)
        .and_then(|f| f.get("arguments"))
        .or_else(|| call.get("arguments"));
    match raw {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) => {
            let src = if s.is_empty() { "{}" } else { s.as_str() };
            serde_json::from_str::<Value>(src)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        }
        _ => Map::new(),
    }
}

fn collect_paths(value: &Value, key: &str, path_key_re: &Regex, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                collect_paths(v, k, path_key_re, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_paths(item, key, path_key_re, out);
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() && path_key_re.is_match(key) {
                out.push(trimmed.to_string());
            }
        }
        _ => {}
    }
}

fn value_as_str_lossy(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn list_of_strings(val: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(arr)) = val else {
        return Vec::new();
    };
    arr.iter().map(value_as_str_lossy).collect()
}

pub fn derive_task_state_snapshot(payload: &Value) -> Result<Value, RpcError> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let empty_map = Map::new();
    let task = payload
        .get("task")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    // Caller passes boolean flags from `is_request_message(m)` per message so we stay
    // 100% authoritative with `lib.tasks_pkg.message_semantics.is_request_message`.
    let req_flags: Vec<bool> = payload
        .get("request_message_flags")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
        .unwrap_or_default();

    let constraint_re = Regex::new(
        r"(?i)\b(must|must not|never|required|only|at most|no more than)\b|(必须|不得|不能|只允许|不超过|严禁)",
    )
    .expect("static regex");
    let test_cmd_re = Regex::new(
        r"(?i)(?:^|\s)(?:pytest|unittest|npm\s+(?:run\s+)?test|pnpm\s+test|yarn\s+test|go\s+test|cargo\s+test|mvn\s+test|gradle\s+test)",
    )
    .expect("static regex");
    let path_key_re = Regex::new(r"(?i)(?:^|_)(?:path|file|filename)$").expect("static regex");

    let mut user_texts = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        let is_req = req_flags.get(idx).copied().unwrap_or_else(|| {
            msg.as_object().is_some_and(|m| {
                m.get("role").and_then(Value::as_str) == Some("user")
                    && !m.get("_isMeta").and_then(Value::as_bool).unwrap_or(false)
                    && !m
                        .get("_contextComposer")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            })
        });
        if is_req {
            user_texts.push(extract_text(msg.get("content")));
        }
    }

    let goal: String = user_texts
        .iter()
        .find(|t| !t.is_empty())
        .cloned()
        .unwrap_or_default()
        .chars()
        .take(4000)
        .collect();
    let mut constraints: Vec<String> = user_texts
        .iter()
        .filter(|t| constraint_re.is_match(t))
        .cloned()
        .collect();
    constraints.extend(list_of_strings(task.get("_hardConstraints")));

    let decisions = list_of_strings(task.get("_decisions"));
    let mut completed = Vec::new();
    let mut files = Vec::new();
    let mut tests = Vec::new();
    let mut errors = Vec::new();
    let mut evidence = Vec::new();

    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if let Some(Value::Array(tcs)) = obj.get("tool_calls") {
            for call_v in tcs {
                let Some(call) = call_v.as_object() else {
                    continue;
                };
                let _name = call_name(call);
                let arguments = call_arguments(call);
                let args_val = Value::Object(arguments.clone());
                collect_paths(&args_val, "", &path_key_re, &mut files);
                let cmd = arguments
                    .get("command")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .or_else(|| {
                        arguments
                            .get("cmd")
                            .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    })
                    .map(value_as_str_lossy)
                    .unwrap_or_default();
                if !cmd.is_empty() && test_cmd_re.is_match(&cmd) {
                    tests.push(format!("requested:{cmd}"));
                }
                if let Some(cid) = call
                    .get("id")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    evidence.push(format!("tool-call:{}", value_as_str_lossy(cid)));
                }
            }
        }
        if obj.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let content = extract_text(obj.get("content"));
        let clip: String = content.chars().take(300).collect();
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("tool");
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if matches!(
            status.as_str(),
            "error" | "failed" | "rejected" | "cancelled"
        ) {
            errors.push(format!("{name}:{status}:{clip}"));
        } else if matches!(status.as_str(), "ok" | "success" | "completed" | "done") {
            completed.push(format!("{name}:{clip}"));
        }
        for key in ["evidenceId", "artifactRef", "tool_call_id"] {
            if let Some(v) = obj
                .get(key)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
            {
                evidence.push(format!("{key}:{}", value_as_str_lossy(v)));
            }
        }
    }

    if let Some(Value::Array(rounds)) = task.get("toolRounds") {
        for row_v in rounds {
            let Some(row) = row_v.as_object() else {
                continue;
            };
            let name = row
                .get("tool")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    row.get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("tool");
            let status = row
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let summary_raw = row
                .get("summary")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
                .or_else(|| {
                    row.get("result")
                        .filter(|v| !v.is_null() && v.as_str() != Some(""))
                })
                .map(value_as_str_lossy)
                .unwrap_or_default();
            let summary: String = summary_raw.chars().take(300).collect();
            if matches!(status.as_str(), "ok" | "success" | "completed" | "done") {
                completed.push(format!("{name}:{summary}"));
            } else if matches!(
                status.as_str(),
                "error" | "failed" | "rejected" | "cancelled"
            ) {
                errors.push(format!("{name}:{status}:{summary}"));
            }
            for key in ["evidenceId", "artifactRef"] {
                if let Some(v) = row
                    .get(key)
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    evidence.push(format!("{key}:{}", value_as_str_lossy(v)));
                }
            }
        }
    }

    tests.extend(list_of_strings(task.get("_tests")));
    let source_val = json!({
        "messages": messages,
        "toolRounds": task.get("toolRounds").cloned().unwrap_or(Value::Null),
    });
    let source_str = py_json_dumps(&source_val, true, false, true);
    let source_digest = sha256_hex(source_str.as_bytes())[..24].to_string();

    let observed_at_ms = task
        .get("_observedAtMs")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let world_version = task
        .get("_worldVersion")
        .filter(|v| !v.is_null())
        .map(value_as_str_lossy)
        .unwrap_or_default();

    Ok(json!({
        "contract_version": "tofu.task-state/v1",
        "goal": goal,
        "hard_constraints": bounded_unique(constraints, 32, 600),
        "decisions": bounded_unique(decisions, 32, 600),
        "completed_work": bounded_unique(completed, 32, 600),
        "files": bounded_unique(files, 64, 1000),
        "tests": bounded_unique(tests, 32, 600),
        "errors": bounded_unique(errors, 32, 600),
        "open_questions": bounded_unique(list_of_strings(task.get("_openQuestions")), 32, 600),
        "todos": bounded_unique(list_of_strings(task.get("_todos")), 32, 600),
        "evidence_refs": bounded_unique(evidence, 64, 600),
        "next_steps": bounded_unique(list_of_strings(task.get("_nextSteps")), 32, 600),
        "observed_at_ms": observed_at_ms,
        "world_version": world_version,
        "source_digest": source_digest,
    }))
}
