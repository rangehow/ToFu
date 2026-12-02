//! Host-side DeepSeek Harness Minimal validation, budget math, and turn reducer (`rootless_vm/harbor_deepseek_minimal_agent.py`).

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{opt_f64, opt_i64, opt_str, py_repr_str, req_str, sha256_bytes};
use super::harbor_tofu_agent::{audit_usage_inner, usage_prompt_tokens_inner};
use super::host_paths::{private_temporary_root_inner, validate_host_path_inner, HostPathContext};

const CONTEXT_ESTIMATE_RATIO_FLOOR: f64 = 1.50;
const CONTEXT_OBSERVED_RATIO_MARGIN: f64 = 1.05;
const CONTEXT_FIXED_MARGIN_TOKENS: i64 = 2_048;
const MIN_COMPLETION_TOKENS: i64 = 1_024;

pub fn op_deepseek_init_validate(payload: &Value) -> OpsResult<Value> {
    let model_name = opt_str(payload, "model_name").unwrap_or("");
    if model_name.is_empty() {
        return Err(OpsError::value_error(
            "DeepSeekMinimalHostAgent requires --model",
        ));
    }
    let max_rounds = opt_i64(payload, "max_rounds")
        .unwrap_or(4096)
        .clamp(1, 16_384);
    let max_output_tokens = opt_i64(payload, "max_output_tokens")
        .unwrap_or(256_000)
        .max(256);
    let context_window_tokens = opt_i64(payload, "context_window_tokens").unwrap_or(0);
    if context_window_tokens < 4_096 {
        return Err(OpsError::value_error(
            "context_window_tokens must be at least 4096",
        ));
    }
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
    let bash_timeout_sec = opt_i64(payload, "bash_timeout_sec")
        .unwrap_or(300)
        .clamp(1, 1800);
    let reasoning_effort = opt_str(payload, "reasoning_effort")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(reasoning_effort.as_str(), "low" | "high" | "max") {
        return Err(OpsError::value_error(
            "reasoning_effort must be low, high, or max",
        ));
    }
    let Some(temperature) = opt_f64(payload, "temperature").filter(|v| v.is_finite()) else {
        return Err(OpsError::value_error("temperature must be finite"));
    };
    let top_p = opt_f64(payload, "top_p").unwrap_or(-1.0);
    if !(0.0..=1.0).contains(&top_p) {
        return Err(OpsError::value_error("top_p must be between 0 and 1"));
    }
    Ok(json!({
        "max_rounds": max_rounds,
        "max_output_tokens": max_output_tokens,
        "context_window_tokens": context_window_tokens,
        "dispatch_timeout_sec": dispatch_timeout_sec,
        "dispatch_max_retries": dispatch_max_retries,
        "global_dispatch_concurrency": global_dispatch_concurrency,
        "dispatch_gate_dir": gate_dir.to_string_lossy(),
        "bash_timeout_sec": bash_timeout_sec,
        "reasoning_effort": reasoning_effort,
        "temperature": temperature,
        "top_p": top_p,
    }))
}

pub fn op_deepseek_output_budget(payload: &Value) -> OpsResult<Value> {
    let estimated_input_tokens = opt_i64(payload, "estimated_input_tokens").unwrap_or(0);
    let observed_input_ratio = opt_f64(payload, "observed_input_ratio").unwrap_or(1.0);
    let context_window_tokens = opt_i64(payload, "context_window_tokens").unwrap_or(393_216);
    let max_output_tokens = opt_i64(payload, "max_output_tokens").unwrap_or(256_000);

    let estimate_ratio =
        CONTEXT_ESTIMATE_RATIO_FLOOR.max(observed_input_ratio * CONTEXT_OBSERVED_RATIO_MARGIN);
    let reserved_input_tokens = ((estimated_input_tokens as f64) * estimate_ratio).ceil() as i64
        + CONTEXT_FIXED_MARGIN_TOKENS;
    let available_output_tokens = context_window_tokens - reserved_input_tokens;
    if available_output_tokens < MIN_COMPLETION_TOKENS {
        return Err(OpsError::runtime_error(format!(
            "DeepSeek Minimal prompt exhausted the configured physical \
             context window ({context_window_tokens} tokens)"
        )));
    }
    Ok(json!({
        "budget": max_output_tokens.min(available_output_tokens),
        "estimated_input_tokens": estimated_input_tokens,
    }))
}

pub fn op_deepseek_turn_process(payload: &Value) -> OpsResult<Value> {
    let phase = req_str(payload, "phase")?;
    match phase {
        "after_dispatch" => {
            let round_index = opt_i64(payload, "round_index").unwrap_or(0);
            let content = opt_str(payload, "content").unwrap_or("");
            let context_window_tokens =
                opt_i64(payload, "context_window_tokens").unwrap_or(393_216);
            let estimated_input_tokens = opt_i64(payload, "estimated_input_tokens").unwrap_or(0);
            let request_output_tokens =
                opt_i64(payload, "request_output_tokens").unwrap_or(256_000);
            let mut observed_input_ratio = opt_f64(payload, "observed_input_ratio").unwrap_or(1.0);

            let empty_map = Map::new();
            let mut usage = payload
                .get("usage")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map)
                .clone();
            let prompt_tokens = usage_prompt_tokens_inner(&usage);
            if prompt_tokens > 0 && estimated_input_tokens > 0 {
                observed_input_ratio = observed_input_ratio
                    .max((prompt_tokens as f64) / (estimated_input_tokens as f64));
            }
            let rounded_ratio = (observed_input_ratio * 1_000_000.0).round() / 1_000_000.0;
            usage.insert(
                "_harness_request".into(),
                json!({
                    "context_window_tokens": context_window_tokens,
                    "estimated_input_tokens": estimated_input_tokens,
                    "observed_input_ratio": rounded_ratio,
                    "max_output_tokens": request_output_tokens,
                }),
            );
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
                .collect();
            let completion_tokens = usage
                .get("output_tokens")
                .and_then(Value::as_i64)
                .filter(|&v| v != 0)
                .or_else(|| usage.get("completion_tokens").and_then(Value::as_i64))
                .unwrap_or(0);
            let latency_ms = usage
                .get("_dispatch")
                .and_then(Value::as_object)
                .and_then(|d| d.get("latency_ms"))
                .and_then(Value::as_i64)
                .unwrap_or(0);

            let mut assistant = Map::new();
            assistant.insert("role".into(), json!("assistant"));
            assistant.insert("content".into(), json!(content));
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

            let mut parsed_calls: Vec<Value> = Vec::with_capacity(tool_calls.len());
            for (idx, call) in tool_calls.iter().enumerate() {
                let cobj = call.as_object();
                let call_id = cobj
                    .and_then(|c| c.get("id"))
                    .and_then(|v| match v {
                        Value::String(s) if !s.is_empty() => Some(s.clone()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
                    .unwrap_or_else(|| format!("round-{round_index}-call-{idx}"));
                let func = cobj
                    .and_then(|c| c.get("function"))
                    .and_then(Value::as_object);
                let name = func
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let raw_args = func.and_then(|f| f.get("arguments"));
                let parsed: Result<Map<String, Value>, String> = match raw_args {
                    None | Some(Value::Null) => Ok(Map::new()),
                    Some(Value::Object(m)) => Ok(m.clone()),
                    Some(Value::String(s)) => {
                        let src = if s.is_empty() { "{}" } else { s.as_str() };
                        match serde_json::from_str::<Value>(src) {
                            Ok(Value::Object(m)) => Ok(m),
                            Ok(_) => Err("tool arguments must be a JSON object".to_string()),
                            Err(e) => Err(e.to_string()),
                        }
                    }
                    Some(_) => Err("tool arguments must be a JSON object".to_string()),
                };
                match parsed {
                    Err(err) => parsed_calls.push(json!({
                        "call_id": call_id,
                        "name": name,
                        "error": format!("Error: {err}"),
                    })),
                    Ok(args) => {
                        if name == "bash" {
                            match args.get("command").and_then(Value::as_str) {
                                Some(cmd) => parsed_calls.push(json!({
                                    "call_id": call_id,
                                    "name": "bash",
                                    "command": cmd,
                                })),
                                None => parsed_calls.push(json!({
                                    "call_id": call_id,
                                    "name": "bash",
                                    "error": "Error: Parameter `command` is required for command: bash",
                                })),
                            }
                        } else if name == "str_replace_editor" {
                            parsed_calls.push(json!({
                                "call_id": call_id,
                                "name": "str_replace_editor",
                                "arguments": Value::Object(args),
                            }));
                        } else {
                            parsed_calls.push(json!({
                                "call_id": call_id,
                                "name": name,
                                "error": format!("Error: unsupported tool {}", py_repr_str(name)),
                            }));
                        }
                    }
                }
            }

            Ok(json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "latency_ms": latency_ms,
                "observed_input_ratio": observed_input_ratio,
                "assistant": Value::Object(assistant),
                "transcript_row": transcript_row,
                "parsed_calls": parsed_calls,
            }))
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
                "harness_profile": "deepseek-minimal",
                "comparison_target": "DeepSeek Harness Minimal",
                "credential_boundary": "host-only",
                "tool_call_count": opt_i64(payload, "tool_call_count").unwrap_or(0),
                "tool_schema_sha256": opt_str(payload, "tool_schema_sha256").unwrap_or(""),
                "provider_latency_sec": provider_latency_sec,
                "max_output_tokens": opt_i64(payload, "max_output_tokens").unwrap_or(0),
                "context_window_tokens": opt_i64(payload, "context_window_tokens").unwrap_or(0),
                "max_rounds": opt_i64(payload, "max_rounds").unwrap_or(0),
                "bash_timeout_sec": opt_i64(payload, "bash_timeout_sec").unwrap_or(0),
                "reasoning_effort": opt_str(payload, "reasoning_effort").unwrap_or("max"),
                "temperature": opt_f64(payload, "temperature").unwrap_or(1.0),
                "top_p": opt_f64(payload, "top_p").unwrap_or(0.95),
                "physical_model_strict": true,
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown deepseek turn_process phase: {phase}"
        ))),
    }
}
