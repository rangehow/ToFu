//! Host-side TofuHostAgent schemas, checkpoints, audit redaction, and turn reducer (`rootless_vm/harbor_tofu_agent.py`).

use std::collections::HashSet;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    atomic_write_private_json, opt_bool, opt_f64, opt_i64, opt_str, py_repr_str, req_str,
    sha256_bytes,
};
use super::host_paths::{private_temporary_root_inner, validate_host_path_inner, HostPathContext};
use super::trajectory::{redact_audit_text_inner, redact_audit_value_inner};

pub const SYSTEM_PROMPT: &str = "\
You are solving a Terminal-Bench task in an isolated Linux container.
Use run_command to inspect the environment, make the requested changes, and run relevant
checks. Continue autonomously until the task is complete. Network may be absent or limited
to a controlled public HTTP(S) proxy; never request credentials or attempt to reach host or
private services. Put a minimally functional deliverable at every path required by the task
early, then iterate on that deliverable in place; do not leave the only working copy under a
temporary or reference filename. Start required long-running computation as soon as its
prerequisites are known. During iteration prefer cheap representative smoke checks, then run
the required full-scale validation once for the final artifact. You may call submit_result
with a focused validation command, or finish normally once you have completed and checked
the task. Once a task-specific validation passes, submit promptly instead of making
unrelated improvements or repeating the check. Validation must exercise the produced
artifact through its real requested consumer or interface; file-existence, grep, and
log-only checks do not prove runtime compatibility.";

const TRUNCATION_NUDGE: &str = "\
Your previous response hit its output limit without taking action.
Do not continue the explanation. Invoke run_command now to create or update the requested
artifact, validate it, then call submit_result.";

const EMPTY_ASSISTANT_PLACEHOLDER: &str = "[The model response ended before a tool call.]";

const AUDIT_DISPATCH_FIELDS: &[&str] = &[
    "model",
    "provider_id",
    "protocol",
    "responses_profile",
    "latency_ms",
    "gate_wait_ms",
    "attempt",
    "429_retries",
    "slot_wait_cycles",
    "upstream_429_retries",
];

pub fn tofu_tools_json() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Run a POSIX shell command inside the isolated benchmark task container. Use this to inspect files, edit files with shell tools, and run tests.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to run." },
                        "timeout_sec": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 1800,
                            "description": "Command timeout in seconds.",
                        },
                    },
                    "required": ["command"],
                    "additionalProperties": false,
                },
            },
        },
        {
            "type": "function",
            "function": {
                "name": "submit_result",
                "description": "Finish the task only after running relevant checks. The harness reruns validation_command and accepts submission only when it exits zero.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "summary": {
                            "type": "string",
                            "description": "Concise description of the completed work.",
                        },
                        "validation_command": {
                            "type": "string",
                            "description": "A focused, non-interactive end-to-end command that executes the produced artifact through its requested consumer or interface. File existence, grep, or log-only checks are not sufficient.",
                        },
                        "timeout_sec": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 1800,
                        },
                    },
                    "required": ["summary", "validation_command"],
                    "additionalProperties": false,
                },
            },
        },
    ])
}

fn char_tail(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        chars[chars.len() - max_chars..].iter().collect()
    }
}

fn char_head(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn usage_prompt_tokens_inner(usage: &Map<String, Value>) -> i64 {
    let raw = match usage.get("input_tokens") {
        Some(v) if !is_falsy_usage(v) => Some(v),
        _ => match usage.get("prompt_tokens") {
            Some(v) if !is_falsy_usage(v) => Some(v),
            _ => None,
        },
    };
    let Some(v) = raw else {
        return 0;
    };
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    (f.trunc() as i64).max(0)
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        Value::Bool(b) => i64::from(*b),
        _ => 0,
    }
}

fn is_falsy_usage(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) == 0.0,
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}

pub fn audit_usage_inner(usage: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in usage {
        if k != "trace_id" && k != "_dispatch" {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(dispatch) = usage.get("_dispatch").and_then(Value::as_object) {
        let mut filtered = Map::new();
        for key in AUDIT_DISPATCH_FIELDS {
            if let Some(v) = dispatch.get(*key) {
                filtered.insert((*key).to_string(), v.clone());
            }
        }
        out.insert("_dispatch".into(), Value::Object(filtered));
    }
    Value::Object(out)
}

fn bounded_output_inner(stdout: Option<&str>, stderr: Option<&str>, return_code: i64) -> String {
    let mut rendered = format!("exit_code={return_code}\n");
    if let Some(out) = stdout.filter(|s| !s.is_empty()) {
        rendered.push_str("stdout:\n");
        rendered.push_str(out);
    }
    if let Some(err) = stderr.filter(|s| !s.is_empty()) {
        rendered.push_str("\nstderr:\n");
        rendered.push_str(err);
    }
    let chars: Vec<char> = rendered.chars().collect();
    let limit = 24 * 1024;
    if chars.len() <= limit {
        return rendered;
    }
    let half = limit / 2;
    let head: String = chars[..half].iter().collect();
    let tail: String = chars[chars.len() - half..].iter().collect();
    format!("{head}\n...[tool output truncated]...\n{tail}")
}

fn bounded_timeout_inner(requested: Option<&Value>, default: i64, multiplier: f64) -> i64 {
    let value = match requested {
        None | Some(Value::Null) => default,
        Some(v) => {
            let parsed = match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => None,
            };
            match parsed {
                Some(f) if f.is_finite() => (f * multiplier).ceil() as i64,
                _ => default,
            }
        }
    };
    value.clamp(1, 1800)
}

fn checkpoint_messages_inner(
    mode: &str,
    instruction: &str,
    transcript: &[Value],
    reason: &str,
) -> Value {
    let mut evidence: Vec<String> = Vec::new();
    for row in transcript.iter().rev() {
        if let Some(res) = row.get("result").and_then(Value::as_str) {
            if !res.trim().is_empty() {
                evidence.push(char_tail(res, 1500));
                if evidence.len() == 3 {
                    break;
                }
            }
        }
    }
    evidence.reverse();
    let body = if mode == "recovery" {
        let mut s = format!(
            "Recovery checkpoint: the previous trajectory became stuck \
             ({reason}). The container workspace and all files persist, but the old \
             reasoning has been discarded. Do not repeat the same syntax or command. \
             Use run_command immediately to inspect the current artifact and error, then \
             try a fundamentally different implementation. Validate both sides of every \
             multi-runtime or multi-interface contract before submitting."
        );
        if !evidence.is_empty() {
            s.push_str("\n\nRecent terminal evidence:\n");
            s.push_str(&evidence.join("\n\n---\n\n"));
        }
        s
    } else {
        let mut s = "Context checkpoint: the task container, workspace, processes, and all \
             files persist, but older chat turns were dropped before reaching the \
             model context limit. Continue from the current on-disk implementation. \
             Use run_command immediately to inspect status, diffs, artifacts, and \
             failing tests; do not restart completed work. Validate the requested \
             behavior before submitting."
            .to_string();
        if !evidence.is_empty() {
            s.push_str("\n\nRecent terminal evidence:\n");
            s.push_str(&evidence.join("\n\n---\n\n"));
        }
        s
    };
    let user_content = char_head(&format!("{instruction}\n\n{body}"), 12000);
    json!([
        { "role": "system", "content": SYSTEM_PROMPT },
        { "role": "user", "content": user_content },
    ])
}

pub fn op_tofu_agent_constants(_payload: &Value) -> OpsResult<Value> {
    Ok(json!({
        "tools": tofu_tools_json(),
        "system_prompt": SYSTEM_PROMPT,
        "truncation_nudge": TRUNCATION_NUDGE,
        "empty_assistant_placeholder": EMPTY_ASSISTANT_PLACEHOLDER,
    }))
}

pub fn op_tofu_agent_checkpoint_messages(payload: &Value) -> OpsResult<Value> {
    let mode = req_str(payload, "mode")?;
    let instruction = req_str(payload, "instruction")?;
    let transcript = payload
        .get("transcript")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let reason = opt_str(payload, "reason").unwrap_or("");
    Ok(json!({
        "messages": checkpoint_messages_inner(mode, instruction, transcript, reason)
    }))
}

pub fn op_tofu_agent_helpers(payload: &Value) -> OpsResult<Value> {
    let action = req_str(payload, "action")?;
    match action {
        "usage_prompt_tokens" => {
            let empty = Map::new();
            let usage = payload
                .get("usage")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(json!({ "tokens": usage_prompt_tokens_inner(usage) }))
        }
        "bounded_output" => {
            let stdout = opt_str(payload, "stdout");
            let stderr = opt_str(payload, "stderr");
            let rc = opt_i64(payload, "return_code").unwrap_or(0);
            Ok(json!({ "text": bounded_output_inner(stdout, stderr, rc) }))
        }
        "bounded_timeout" => {
            let default = opt_i64(payload, "default").unwrap_or(480);
            let mult = opt_f64(payload, "multiplier").unwrap_or(1.0);
            Ok(json!({
                "timeout": bounded_timeout_inner(payload.get("requested"), default, mult)
            }))
        }
        "audit_usage" => {
            let empty = Map::new();
            let usage = payload
                .get("usage")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(audit_usage_inner(usage))
        }
        "redact_audit_text" => {
            let value = req_str(payload, "value")?;
            Ok(Value::String(redact_audit_text_inner(value)))
        }
        "redact_audit_value" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(redact_audit_value_inner(value))
        }
        "persist_transcript" => {
            let logs_dir = req_str(payload, "logs_dir")?;
            let filename = opt_str(payload, "filename").unwrap_or("tofu-host-transcript.json");
            if !matches!(
                filename,
                "tofu-host-transcript.json" | "host-dispatch-transcript.json"
            ) {
                return Err(OpsError::value_error(format!(
                    "unsupported host transcript filename: {filename}"
                )));
            }
            let transcript = payload.get("transcript").unwrap_or(&Value::Null);
            let redacted = redact_audit_value_inner(transcript);
            let path = Path::new(logs_dir).join(filename);
            atomic_write_private_json(&path, &redacted, false, false)?;
            Ok(json!({ "path": path.to_string_lossy() }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown tofu agent helper action: {action}"
        ))),
    }
}

pub fn op_tofu_agent_init_validate(payload: &Value) -> OpsResult<Value> {
    let model_name = opt_str(payload, "model_name").unwrap_or("");
    if model_name.is_empty() {
        return Err(OpsError::value_error("TofuHostAgent requires --model"));
    }
    let max_rounds = opt_i64(payload, "max_rounds").unwrap_or(4096).max(1);
    let max_output_tokens = opt_i64(payload, "max_output_tokens")
        .unwrap_or(32768)
        .max(256);
    let dispatch_timeout_sec = opt_f64(payload, "dispatch_timeout_sec")
        .unwrap_or(300.0)
        .max(1.0);
    let dispatch_max_retries = opt_i64(payload, "dispatch_max_retries")
        .unwrap_or(8)
        .clamp(1, 32);
    let global_dispatch_concurrency = opt_i64(payload, "global_dispatch_concurrency").unwrap_or(0);
    if !(1..=32).contains(&global_dispatch_concurrency) {
        return Err(OpsError::value_error(
            "global_dispatch_concurrency must be between 1 and 32",
        ));
    }
    let ctx = HostPathContext::from_payload(payload)?;
    let gate_dir = match opt_str(payload, "dispatch_gate_dir") {
        Some(raw) => validate_host_path_inner(raw, &ctx)?,
        None => private_temporary_root_inner(None, &ctx)?.join("tofu-harbor-dispatch-gate"),
    };
    let context_checkpoint_tokens = opt_i64(payload, "context_checkpoint_tokens").unwrap_or(0);
    if !(1024..=1_000_000).contains(&context_checkpoint_tokens) {
        return Err(OpsError::value_error(
            "context_checkpoint_tokens must be between 1024 and 1000000",
        ));
    }
    let command_timeout_sec = opt_i64(payload, "command_timeout_sec")
        .unwrap_or(480)
        .clamp(1, 1800);
    let command_timeout_multiplier = opt_f64(payload, "command_timeout_multiplier");
    let Some(mult) = command_timeout_multiplier.filter(|v| v.is_finite() && *v >= 1.0) else {
        return Err(OpsError::value_error(
            "command_timeout_multiplier must be finite and at least 1",
        ));
    };
    let reasoning_effort = opt_str(payload, "reasoning_effort")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(reasoning_effort.as_str(), "low" | "high" | "max") {
        return Err(OpsError::value_error(
            "reasoning_effort must be low, high, or max",
        ));
    }
    let temperature = opt_f64(payload, "temperature").unwrap_or(1.0);
    let top_p = opt_f64(payload, "top_p").unwrap_or(-1.0);
    if !(0.0..=1.0).contains(&top_p) {
        return Err(OpsError::value_error("top_p must be between 0 and 1"));
    }
    Ok(json!({
        "max_rounds": max_rounds,
        "max_output_tokens": max_output_tokens,
        "dispatch_timeout_sec": dispatch_timeout_sec,
        "dispatch_max_retries": dispatch_max_retries,
        "global_dispatch_concurrency": global_dispatch_concurrency,
        "dispatch_gate_dir": gate_dir.to_string_lossy(),
        "context_checkpoint_tokens": context_checkpoint_tokens,
        "command_timeout_sec": command_timeout_sec,
        "command_timeout_multiplier": mult,
        "reasoning_effort": reasoning_effort,
        "temperature": temperature,
        "top_p": top_p,
    }))
}

pub fn op_tofu_agent_dispatch_plan(payload: &Value) -> OpsResult<Value> {
    let phase = req_str(payload, "phase")?;
    let model_name = req_str(payload, "model_name")?;
    match phase {
        "prepare" => {
            let physical: HashSet<String> = payload
                .get("physical_models")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if !physical.contains(model_name) {
                return Err(OpsError::runtime_error(format!(
                    "requested physical model is unavailable: {model_name}"
                )));
            }
            let mut excluded: Vec<String> =
                physical.into_iter().filter(|m| m != model_name).collect();
            excluded.sort();
            let top_p = opt_f64(payload, "top_p").unwrap_or(0.95);
            let reasoning_effort = opt_str(payload, "reasoning_effort").unwrap_or("max");
            let mut extra = Map::new();
            extra.insert("top_p".into(), json!(top_p));
            if model_name.to_ascii_lowercase().contains("deepseek-v4") {
                extra.insert("thinking".into(), json!({ "type": "enabled" }));
                extra.insert("reasoning_effort".into(), json!(reasoning_effort));
            }
            Ok(json!({
                "excluded_models": excluded,
                "extra": Value::Object(extra),
            }))
        }
        "verify" => {
            let served = opt_str(payload, "served_model");
            if served != Some(model_name) {
                let got = served.unwrap_or("None");
                return Err(OpsError::runtime_error(format!(
                    "physical model routing mismatch: requested {model_name}, got {got}"
                )));
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown dispatch_plan phase: {phase}"
        ))),
    }
}

pub fn op_tofu_agent_turn_step(payload: &Value) -> OpsResult<Value> {
    let phase = req_str(payload, "phase")?;
    match phase {
        "after_dispatch" => {
            let round_index = opt_i64(payload, "round_index").unwrap_or(0);
            let content = opt_str(payload, "content").unwrap_or("");
            let empty_map = Map::new();
            let usage_orig = payload
                .get("usage")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let mut usage = usage_orig.clone();
            let reported_calls = usage
                .remove("_tool_calls")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let reasoning_content = usage
                .remove("_reasoning_content")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default();
            let tool_calls: Vec<Value> = reported_calls
                .into_iter()
                .filter(Value::is_object)
                .take(8)
                .collect();
            let finish_reason = usage
                .get("finish_reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let latency_ms = usage
                .get("_dispatch")
                .and_then(Value::as_object)
                .and_then(|d| d.get("latency_ms"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let request_prompt_tokens = usage_prompt_tokens_inner(&usage);
            let completion_tokens = usage
                .get("output_tokens")
                .and_then(Value::as_i64)
                .filter(|&v| v != 0)
                .or_else(|| usage.get("completion_tokens").and_then(Value::as_i64))
                .unwrap_or(0);

            let mut assistant = Map::new();
            assistant.insert("role".into(), json!("assistant"));
            if !content.trim().is_empty() {
                assistant.insert("content".into(), json!(content));
            }
            if !tool_calls.is_empty() {
                assistant.insert("tool_calls".into(), Value::Array(tool_calls.clone()));
                if !reasoning_content.is_empty() {
                    assistant.insert("reasoning_content".into(), json!(reasoning_content));
                }
            }
            let mut audit_assistant = assistant.clone();
            if !reasoning_content.is_empty() {
                audit_assistant.insert(
                    "reasoning_content".into(),
                    json!({
                        "redacted": true,
                        "characters": reasoning_content.chars().count(),
                        "sha256": sha256_bytes(reasoning_content.as_bytes()),
                    }),
                );
            }
            let transcript_row = json!({
                "round": round_index,
                "assistant": Value::Object(audit_assistant),
                "usage": audit_usage_inner(&usage),
            });
            if !tool_calls.is_empty() {
                if let Some(text) = assistant
                    .get("content")
                    .and_then(Value::as_str)
                    .map(String::from)
                {
                    if text.chars().count() > 2048 {
                        assistant.insert("content".into(), json!(char_tail(&text, 2048)));
                    }
                }
            }
            let fingerprint = if !tool_calls.is_empty() {
                let fp_items: Vec<Value> = tool_calls
                    .iter()
                    .map(|c| {
                        let func = c.get("function").and_then(Value::as_object);
                        json!([
                            func.and_then(|f| f.get("name"))
                                .cloned()
                                .unwrap_or(Value::Null),
                            func.and_then(|f| f.get("arguments"))
                                .cloned()
                                .unwrap_or(Value::Null),
                        ])
                    })
                    .collect();
                Some(serde_json::to_string(&fp_items).unwrap_or_default())
            } else {
                None
            };
            let truncated_tail = {
                let t = char_tail(content, 2048);
                if t.is_empty() {
                    EMPTY_ASSISTANT_PLACEHOLDER.to_string()
                } else {
                    t
                }
            };
            let completed_summary = char_head(
                if content.is_empty() {
                    "Task completed."
                } else {
                    content
                }
                .trim(),
                4096,
            );
            Ok(json!({
                "tool_calls": tool_calls,
                "finish_reason": finish_reason,
                "latency_ms": latency_ms,
                "request_prompt_tokens": request_prompt_tokens,
                "completion_tokens": completion_tokens,
                "assistant": Value::Object(assistant),
                "transcript_row": transcript_row,
                "fingerprint": fingerprint,
                "truncated_tail": truncated_tail,
                "completed_summary": completed_summary,
            }))
        }
        "tool_call_prep" => {
            let round_index = opt_i64(payload, "round_index").unwrap_or(0);
            let call_index = opt_i64(payload, "call_index").unwrap_or(0);
            let ran_command = opt_bool(payload, "ran_command", false);
            let last_successful_command = opt_str(payload, "last_successful_command");
            let command_timeout_sec = opt_i64(payload, "command_timeout_sec").unwrap_or(480);
            let command_timeout_mult =
                opt_f64(payload, "command_timeout_multiplier").unwrap_or(1.0);
            let call = payload.get("call").and_then(Value::as_object);
            let call_id = call
                .and_then(|c| c.get("id"))
                .and_then(|v| match v {
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .unwrap_or_else(|| format!("round-{round_index}-call-{call_index}"));
            let func = call
                .and_then(|c| c.get("function"))
                .and_then(Value::as_object);
            let name = func
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_args = func.and_then(|f| f.get("arguments"));
            let parsed_args: Result<Value, String> = match raw_args {
                None | Some(Value::Null) => Ok(Value::Object(Map::new())),
                Some(Value::Object(m)) => Ok(Value::Object(m.clone())),
                Some(Value::String(s)) => {
                    let src = if s.is_empty() { "{}" } else { s.as_str() };
                    serde_json::from_str::<Value>(src)
                        .map_err(|_| "Error: tool arguments are not valid JSON".to_string())
                }
                Some(_) => Err("Error: tool arguments are not valid JSON".to_string()),
            };
            let arguments = match parsed_args {
                Err(msg) => {
                    return Ok(json!({
                        "action": "immediate",
                        "call_id": call_id,
                        "name": name,
                        "result_text": msg,
                        "submit_inc": 0,
                        "command_inc": 0,
                        "reuse_inc": 0,
                    }))
                }
                Ok(Value::Object(m)) => m,
                Ok(_) => {
                    return Ok(json!({
                        "action": "immediate",
                        "call_id": call_id,
                        "name": name,
                        "result_text": "Error: tool arguments must be a JSON object",
                        "submit_inc": 0,
                        "command_inc": 0,
                        "reuse_inc": 0,
                    }))
                }
            };

            if name == "submit_result" {
                let summary = arguments.get("summary").and_then(Value::as_str);
                let validation = arguments.get("validation_command").and_then(Value::as_str);
                let err = if !ran_command {
                    Some("Error: run_command must be used before submission")
                } else if summary.is_none_or(|s| s.trim().is_empty()) {
                    Some("Error: summary must be a non-empty string")
                } else if validation.is_none_or(|s| s.trim().is_empty()) {
                    Some("Error: validation_command must be non-empty")
                } else if validation.unwrap().chars().count() > 32 * 1024 {
                    Some("Error: validation_command exceeds 32 KiB")
                } else {
                    None
                };
                if let Some(msg) = err {
                    return Ok(json!({
                        "action": "immediate",
                        "call_id": call_id,
                        "name": name,
                        "result_text": msg,
                        "submit_inc": 1,
                        "command_inc": 0,
                        "reuse_inc": 0,
                    }));
                }
                let val_str = validation.unwrap();
                let sum_trimmed = char_head(summary.unwrap().trim(), 4096);
                if last_successful_command == Some(val_str) {
                    return Ok(json!({
                        "action": "immediate",
                        "call_id": call_id,
                        "name": name,
                        "result_text": "exit_code=0\nstdout:\nReused the immediately preceding successful validation result.",
                        "submit_inc": 1,
                        "command_inc": 0,
                        "reuse_inc": 1,
                        "submitted": true,
                        "validation_summary": sum_trimmed,
                    }));
                }
                let timeout_sec = bounded_timeout_inner(
                    arguments.get("timeout_sec"),
                    command_timeout_sec,
                    command_timeout_mult,
                );
                return Ok(json!({
                    "action": "exec",
                    "kind": "submit",
                    "call_id": call_id,
                    "name": name,
                    "command": val_str,
                    "timeout_sec": timeout_sec,
                    "summary": sum_trimmed,
                    "submit_inc": 1,
                    "command_inc": 0,
                }));
            }
            if name != "run_command" {
                return Ok(json!({
                    "action": "immediate",
                    "call_id": call_id,
                    "name": name,
                    "result_text": format!("Error: unsupported tool {}", py_repr_str(name)),
                    "submit_inc": 0,
                    "command_inc": 0,
                    "reuse_inc": 0,
                }));
            }
            let cmd = arguments.get("command").and_then(Value::as_str);
            if cmd.is_none_or(|s| s.trim().is_empty()) {
                return Ok(json!({
                    "action": "immediate",
                    "call_id": call_id,
                    "name": name,
                    "result_text": "Error: command must be a non-empty string",
                    "submit_inc": 0,
                    "command_inc": 0,
                    "reuse_inc": 0,
                }));
            }
            let cmd_str = cmd.unwrap();
            if cmd_str.chars().count() > 32 * 1024 {
                return Ok(json!({
                    "action": "immediate",
                    "call_id": call_id,
                    "name": name,
                    "result_text": "Error: command exceeds the 32 KiB safety limit",
                    "submit_inc": 0,
                    "command_inc": 0,
                    "reuse_inc": 0,
                }));
            }
            let timeout_sec = bounded_timeout_inner(
                arguments.get("timeout_sec"),
                command_timeout_sec,
                command_timeout_mult,
            );
            Ok(json!({
                "action": "exec",
                "kind": "run",
                "call_id": call_id,
                "name": name,
                "command": cmd_str,
                "timeout_sec": timeout_sec,
                "submit_inc": 0,
                "command_inc": 1,
            }))
        }
        "no_tool_step" => {
            let round_index = opt_i64(payload, "round_index").unwrap_or(0);
            let finish_reason = opt_str(payload, "finish_reason").unwrap_or("");
            let ran_command = opt_bool(payload, "ran_command", false);
            let request_prompt_tokens = opt_i64(payload, "request_prompt_tokens").unwrap_or(0);
            let context_checkpoint_tokens =
                opt_i64(payload, "context_checkpoint_tokens").unwrap_or(300_000);
            let max_output_tokens = opt_i64(payload, "max_output_tokens").unwrap_or(32768);
            let mut dispatch_output_budget =
                opt_i64(payload, "dispatch_output_budget").unwrap_or(max_output_tokens);
            let mut consecutive_lengths = opt_i64(payload, "consecutive_lengths").unwrap_or(0);
            let mut recovery_count = opt_i64(payload, "recovery_count").unwrap_or(0);
            let mut context_checkpoint_count =
                opt_i64(payload, "context_checkpoint_count").unwrap_or(0);
            let mut length_retry_count = opt_i64(payload, "length_retry_count").unwrap_or(0);
            let truncated_tail = opt_str(payload, "truncated_tail").unwrap_or("");
            let completed_summary = opt_str(payload, "completed_summary").unwrap_or("");
            let instruction = opt_str(payload, "instruction").unwrap_or("");
            let transcript = payload
                .get("transcript")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            if finish_reason == "length" {
                length_retry_count += 1;
                consecutive_lengths += 1;
                dispatch_output_budget =
                    max_output_tokens.min(4096_i64.max(dispatch_output_budget * 2));
                if request_prompt_tokens >= context_checkpoint_tokens {
                    context_checkpoint_count += 1;
                    return Ok(json!({
                        "outcome": "reset_messages",
                        "replace_last_content": truncated_tail,
                        "messages": checkpoint_messages_inner("checkpoint", instruction, transcript, ""),
                        "dispatch_succeeded_since_checkpoint": false,
                        "consecutive_lengths": 0,
                        "dispatch_output_budget": max_output_tokens,
                        "recovery_count": recovery_count,
                        "context_checkpoint_count": context_checkpoint_count,
                        "length_retry_count": length_retry_count,
                        "transcript_append": {
                            "round": round_index,
                            "control": "fresh_context_checkpoint",
                            "reason": "proactive_context_pressure",
                            "prompt_tokens": request_prompt_tokens,
                        },
                    }));
                } else if consecutive_lengths >= 2 && recovery_count < 3 {
                    recovery_count += 1;
                    return Ok(json!({
                        "outcome": "reset_messages",
                        "replace_last_content": truncated_tail,
                        "messages": checkpoint_messages_inner(
                            "recovery",
                            instruction,
                            transcript,
                            "repeated output-limit responses without a tool call",
                        ),
                        "dispatch_succeeded_since_checkpoint": true,
                        "consecutive_lengths": 0,
                        "dispatch_output_budget": max_output_tokens,
                        "recovery_count": recovery_count,
                        "context_checkpoint_count": context_checkpoint_count,
                        "length_retry_count": length_retry_count,
                        "transcript_append": {
                            "round": round_index,
                            "control": "fresh_context_recovery",
                            "reason": "repeated_length",
                        },
                    }));
                }
                return Ok(json!({
                    "outcome": "nudge",
                    "replace_last_content": truncated_tail,
                    "nudge_message": { "role": "user", "content": TRUNCATION_NUDGE },
                    "dispatch_succeeded_since_checkpoint": true,
                    "consecutive_lengths": consecutive_lengths,
                    "dispatch_output_budget": dispatch_output_budget,
                    "recovery_count": recovery_count,
                    "context_checkpoint_count": context_checkpoint_count,
                    "length_retry_count": length_retry_count,
                    "transcript_append": {
                        "round": round_index,
                        "control": "retry_after_length",
                    },
                }));
            }

            if ran_command && matches!(finish_reason, "stop" | "completed" | "end_turn") {
                return Ok(json!({
                    "outcome": "break",
                    "exit_reason": "completed",
                    "validation_summary": completed_summary,
                    "consecutive_lengths": 0,
                }));
            }
            if request_prompt_tokens >= context_checkpoint_tokens {
                context_checkpoint_count += 1;
                return Ok(json!({
                    "outcome": "reset_messages",
                    "replace_last_content": truncated_tail,
                    "messages": checkpoint_messages_inner("checkpoint", instruction, transcript, ""),
                    "dispatch_succeeded_since_checkpoint": false,
                    "consecutive_lengths": 0,
                    "dispatch_output_budget": dispatch_output_budget,
                    "recovery_count": recovery_count,
                    "context_checkpoint_count": context_checkpoint_count,
                    "length_retry_count": length_retry_count,
                    "transcript_append": {
                        "round": round_index,
                        "control": "fresh_context_checkpoint",
                        "reason": "proactive_context_pressure",
                        "prompt_tokens": request_prompt_tokens,
                    },
                }));
            }
            Ok(json!({
                "outcome": "nudge",
                "replace_last_content": truncated_tail,
                "nudge_message": { "role": "user", "content": "Use run_command or submit_result now." },
                "dispatch_succeeded_since_checkpoint": true,
                "consecutive_lengths": 0,
                "dispatch_output_budget": dispatch_output_budget,
                "recovery_count": recovery_count,
                "context_checkpoint_count": context_checkpoint_count,
                "length_retry_count": length_retry_count,
                "transcript_append": {
                    "round": round_index,
                    "control": "retry_without_tool",
                },
            }))
        }
        "post_round_step" => {
            let round_index = opt_i64(payload, "round_index").unwrap_or(0);
            let repeat_count = opt_i64(payload, "repeat_count").unwrap_or(0);
            let mut recovery_count = opt_i64(payload, "recovery_count").unwrap_or(0);
            let mut context_checkpoint_count =
                opt_i64(payload, "context_checkpoint_count").unwrap_or(0);
            let request_prompt_tokens = opt_i64(payload, "request_prompt_tokens").unwrap_or(0);
            let context_checkpoint_tokens =
                opt_i64(payload, "context_checkpoint_tokens").unwrap_or(300_000);
            let instruction = opt_str(payload, "instruction").unwrap_or("");
            let transcript = payload
                .get("transcript")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut recovery_reason = opt_str(payload, "recovery_reason");
            if repeat_count >= 3 && recovery_reason.is_none() {
                recovery_reason = Some("the same tool request was repeated four times");
            }
            if let Some(reason) = recovery_reason {
                if recovery_count >= 3 {
                    return Ok(json!({ "outcome": "break", "exit_reason": "no_progress" }));
                }
                recovery_count += 1;
                return Ok(json!({
                    "outcome": "recovery",
                    "recovery_count": recovery_count,
                    "context_checkpoint_count": context_checkpoint_count,
                    "messages": checkpoint_messages_inner("recovery", instruction, transcript, reason),
                    "transcript_append": {
                        "round": round_index,
                        "control": "fresh_context_recovery",
                        "reason": "repeated_tool_evidence",
                    },
                }));
            }
            if request_prompt_tokens >= context_checkpoint_tokens {
                context_checkpoint_count += 1;
                return Ok(json!({
                    "outcome": "checkpoint",
                    "recovery_count": recovery_count,
                    "context_checkpoint_count": context_checkpoint_count,
                    "messages": checkpoint_messages_inner("checkpoint", instruction, transcript, ""),
                    "transcript_append": {
                        "round": round_index,
                        "control": "fresh_context_checkpoint",
                        "reason": "proactive_context_pressure",
                        "prompt_tokens": request_prompt_tokens,
                    },
                }));
            }
            Ok(json!({ "outcome": "continue" }))
        }
        "final_metadata" => {
            let elapsed_sec =
                (opt_f64(payload, "elapsed_sec").unwrap_or(0.0) * 1000.0).round() / 1000.0;
            let latency_ms = opt_i64(payload, "provider_latency_ms").unwrap_or(0);
            let provider_latency_sec = ((latency_ms as f64 / 1000.0) * 1000.0).round() / 1000.0;
            Ok(json!({
                "exit_reason": opt_str(payload, "exit_reason").unwrap_or("round_limit"),
                "rounds": opt_i64(payload, "rounds").unwrap_or(0),
                "elapsed_sec": elapsed_sec,
                "model": payload.get("model").cloned().unwrap_or(Value::Null),
                "credential_boundary": "host-only",
                "validation_summary": payload.get("validation_summary").cloned().unwrap_or(Value::Null),
                "command_count": opt_i64(payload, "command_count").unwrap_or(0),
                "submit_count": opt_i64(payload, "submit_count").unwrap_or(0),
                "validation_reuse_count": opt_i64(payload, "validation_reuse_count").unwrap_or(0),
                "recovery_count": opt_i64(payload, "recovery_count").unwrap_or(0),
                "context_checkpoint_count": opt_i64(payload, "context_checkpoint_count").unwrap_or(0),
                "length_retry_count": opt_i64(payload, "length_retry_count").unwrap_or(0),
                "provider_latency_sec": provider_latency_sec,
                "max_output_tokens": opt_i64(payload, "max_output_tokens").unwrap_or(0),
                "context_checkpoint_tokens": opt_i64(payload, "context_checkpoint_tokens").unwrap_or(0),
                "command_timeout_sec": opt_i64(payload, "command_timeout_sec").unwrap_or(0),
                "command_timeout_multiplier": opt_f64(payload, "command_timeout_multiplier").unwrap_or(1.0),
                "reasoning_effort": opt_str(payload, "reasoning_effort").unwrap_or("max"),
                "temperature": opt_f64(payload, "temperature").unwrap_or(1.0),
                "top_p": opt_f64(payload, "top_p").unwrap_or(0.95),
                "physical_model_strict": true,
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown tofu_agent turn_step phase: {phase}"
        ))),
    }
}
