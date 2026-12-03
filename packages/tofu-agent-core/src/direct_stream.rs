//! Pure-Rust direct-stream configuration, OpenAI SSE chunk/final formatting,
//! error classification, and provider-attempt restart decisions.
//!
//! Mirrors `lib/agent_core/direct_stream.py`.

use serde_json::{json, Map, Value};

use crate::events::py_repr_str;
use crate::CoreError;

pub const DIRECT_DEFAULT_TIMEOUT_S: i64 = 600;
pub const DIRECT_MAX_TIMEOUT_S: i64 = 900;

fn openai_finish_reason(raw_finish: &str) -> Result<&'static str, CoreError> {
    match raw_finish {
        "stop" | "done" | "completed" | "end_turn" => Ok("stop"),
        "length" | "max_tokens" | "context_length" | "budget_exceeded" | "incomplete"
        | "max_turns" | "aborted" | "interrupted" => Ok("length"),
        "tool_calls" | "tool_use" => Ok("tool_calls"),
        "function_call" => Ok("function_call"),
        "content_filter" => Ok("content_filter"),
        other => Err(CoreError::value(format!(
            "unsupported verified finish reason: {}",
            py_repr_str(other)
        ))),
    }
}

fn value_as_i64_loose(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if v.is_null() {
        return None;
    }
    if let Some(b) = v.as_bool() {
        return Some(if b { 1 } else { 0 });
    }
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() {
            return Some(f as i64);
        }
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().ok();
    }
    None
}

fn project_completion_usage(usage: &Map<String, Value>) -> Value {
    let prompt = value_as_i64_loose(usage.get("prompt_tokens"))
        .or_else(|| value_as_i64_loose(usage.get("input_tokens")))
        .unwrap_or(0);
    let completion = value_as_i64_loose(usage.get("completion_tokens"))
        .or_else(|| value_as_i64_loose(usage.get("output_tokens")))
        .unwrap_or(0);
    let total = value_as_i64_loose(usage.get("total_tokens")).unwrap_or(prompt + completion);
    let mut public_usage = Map::new();
    for (k, v) in usage {
        if !k.starts_with('_') {
            public_usage.insert(k.clone(), v.clone());
        }
    }
    public_usage.insert("prompt_tokens".into(), Value::from(prompt));
    public_usage.insert("completion_tokens".into(), Value::from(completion));
    public_usage.insert("total_tokens".into(), Value::from(total));
    Value::Object(public_usage)
}

fn build_chunk_value(
    completion_id: &str,
    model: &str,
    created: i64,
    delta: Value,
    finish_reason: Value,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), Value::String(completion_id.to_owned()));
    m.insert(
        "object".into(),
        Value::String("chat.completion.chunk".into()),
    );
    m.insert("created".into(), Value::from(created));
    m.insert("model".into(), Value::String(model.to_owned()));
    m.insert(
        "choices".into(),
        json!([{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]),
    );
    m
}

fn sse_data_line(val: &Value) -> String {
    let encoded = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_owned());
    format!("data: {encoded}\n\n")
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn prepare_config(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let queue_maxsize = p.get("queue_maxsize").and_then(Value::as_i64).unwrap_or(0);
    if queue_maxsize < 1 {
        return Err(CoreError::value("queue_maxsize must be positive"));
    }
    let dispatch_timeout_s = p
        .get("dispatch_timeout_s")
        .and_then(Value::as_i64)
        .unwrap_or(DIRECT_DEFAULT_TIMEOUT_S);
    let timeout_s = dispatch_timeout_s.clamp(1, DIRECT_MAX_TIMEOUT_S);

    let empty = Map::new();
    let cfg = p.get("cfg").and_then(Value::as_object).unwrap_or(&empty);
    let has_client_tools = p
        .get("has_client_tools")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let generation_options = if has_client_tools {
        let mut opts = Map::new();
        for (key, wire) in [
            ("topP", "top_p"),
            ("seed", "seed"),
            ("stop", "stop"),
            ("responseFormat", "response_format"),
            ("user", "user"),
            ("parallelToolCalls", "parallel_tool_calls"),
        ] {
            if let Some(v) = cfg.get(key) {
                opts.insert(wire.to_owned(), v.clone());
            }
        }
        Some(Value::Object(opts))
    } else {
        None
    };

    let max_tokens = cfg
        .get("maxTokens")
        .filter(|v| is_truthy(Some(v)))
        .and_then(|v| value_as_i64_loose(Some(v)))
        .unwrap_or(4096);
    let temperature = cfg
        .get("temperature")
        .filter(|v| is_truthy(Some(v)))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let thinking_enabled = cfg.get("thinkingEnabled").cloned().unwrap_or(Value::Null);
    let thinking_depth = cfg
        .get("thinkingDepth")
        .filter(|v| is_truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let preset = cfg
        .get("preset")
        .filter(|v| is_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String("medium".into()));
    let effort = cfg.get("effort").cloned().unwrap_or(Value::Null);
    let capability = cfg
        .get("capability")
        .filter(|v| is_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String("text".into()));
    let model = p
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    Ok(json!({
        "timeout_s": timeout_s,
        "generation_options": generation_options,
        "dispatch_kwargs": {
            "max_tokens": max_tokens,
            "temperature": temperature,
            "thinking_enabled": thinking_enabled,
            "thinking_depth": thinking_depth,
            "preset": preset,
            "effort": effort,
            "capability": capability,
            "prefer_model": model,
            "strict_model": model.is_some(),
        },
    }))
}

pub fn format_chunk(p: &Map<String, Value>) -> String {
    let completion_id = p.get("completion_id").and_then(Value::as_str).unwrap_or("");
    let model = p.get("model").and_then(Value::as_str).unwrap_or("");
    let created = p.get("created").and_then(Value::as_i64).unwrap_or(0);
    let mut delta = Map::new();
    if p.get("role").and_then(Value::as_bool).unwrap_or(false) {
        delta.insert("role".into(), Value::String("assistant".into()));
    }
    if let Some(c) = p.get("content").filter(|v| !v.is_null()) {
        delta.insert("content".into(), c.clone());
    }
    if let Some(t) = p.get("thinking").filter(|v| !v.is_null()) {
        delta.insert("reasoning_content".into(), t.clone());
    }
    let chunk = build_chunk_value(
        completion_id,
        model,
        created,
        Value::Object(delta),
        Value::Null,
    );
    sse_data_line(&Value::Object(chunk))
}

pub fn format_final(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let completion_id = p.get("completion_id").and_then(Value::as_str).unwrap_or("");
    let model = p.get("model").and_then(Value::as_str).unwrap_or("");
    let created = p.get("created").and_then(Value::as_i64).unwrap_or(0);
    let emitted_role = p
        .get("emitted_role")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let provider_finish = p
        .get("provider_finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mapped_finish = openai_finish_reason(provider_finish)?;

    let mut frames: Vec<String> = Vec::new();
    if !emitted_role {
        let role_chunk = build_chunk_value(
            completion_id,
            model,
            created,
            json!({ "role": "assistant" }),
            Value::Null,
        );
        frames.push(sse_data_line(&Value::Object(role_chunk)));
    }

    if let Some(calls) = p
        .get("tool_calls")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let indexed: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(idx, call)| {
                let mut obj = call.as_object().cloned().unwrap_or_default();
                obj.insert("index".into(), Value::from(idx));
                Value::Object(obj)
            })
            .collect();
        let tool_chunk = build_chunk_value(
            completion_id,
            model,
            created,
            json!({ "tool_calls": indexed }),
            Value::Null,
        );
        frames.push(sse_data_line(&Value::Object(tool_chunk)));
    }

    let mut final_chunk = build_chunk_value(
        completion_id,
        model,
        created,
        json!({}),
        Value::String(mapped_finish.to_owned()),
    );
    if let Some(usage) = p
        .get("usage")
        .and_then(Value::as_object)
        .filter(|u| !u.is_empty())
    {
        let project = p
            .get("project_usage")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let usage_val = if project {
            project_completion_usage(usage)
        } else {
            Value::Object(usage.clone())
        };
        final_chunk.insert("usage".into(), usage_val);
    }
    if let Some(meta) = p.get("terminal_metadata").and_then(Value::as_object) {
        if let Some(billing) = meta.get("billing").filter(|v| is_truthy(Some(v))) {
            final_chunk.insert("billing".into(), billing.clone());
        }
        if let Some(bs) = meta.get("billing_status").filter(|v| is_truthy(Some(v))) {
            final_chunk.insert("billing_status".into(), bs.clone());
        }
    }
    frames.push(sse_data_line(&Value::Object(final_chunk)));
    frames.push("data: [DONE]\n\n".to_owned());

    Ok(json!({ "frames": frames }))
}

pub fn classify_error(p: &Map<String, Value>) -> Value {
    let exc_kind = p.get("exc_kind").and_then(Value::as_str).unwrap_or("other");
    let mut failure_cause = p
        .get("default_cause")
        .and_then(Value::as_str)
        .unwrap_or("generation_error")
        .to_owned();
    let mut envelope_kind = p
        .get("default_envelope_kind")
        .and_then(Value::as_str)
        .unwrap_or("internal")
        .to_owned();
    let mut failure_detail = String::new();

    match exc_kind {
        "terminal_task_failure" => {
            if let Some(vc) = p.get("verdict_cause").and_then(Value::as_str) {
                failure_cause = vc.to_owned();
            }
            envelope_kind = "upstream_error".to_owned();
        }
        "timeout" => {
            failure_cause = "timeout".to_owned();
            envelope_kind = "timeout".to_owned();
        }
        "local_request_preparation" => {
            failure_cause = "request_prepare".to_owned();
            if let Some(rk) = p.get("reasoning_kind").and_then(Value::as_str) {
                failure_cause = rk.to_owned();
                failure_detail = p
                    .get("reasoning_detail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }
        "direct_relay" => {
            if let Some(rc) = p.get("relay_cause").and_then(Value::as_str) {
                failure_cause = rc.to_owned();
            }
            if let Some(ek) = p.get("relay_envelope_kind").and_then(Value::as_str) {
                envelope_kind = ek.to_owned();
            }
        }
        _ => {}
    }

    json!({
        "failure_cause": failure_cause,
        "envelope_kind": envelope_kind,
        "failure_detail": failure_detail,
    })
}

pub fn on_restart(consumer_attached: bool, emitted_delta: bool, reason: &str) -> Value {
    if !consumer_attached {
        return json!({ "action": "ignore" });
    }
    if emitted_delta {
        return json!({
            "action": "fail_relay",
            "cause": "provider_attempt_restarted_after_output",
            "envelope_kind": "upstream_error",
        });
    }
    let truncated: String = reason.chars().take(120).collect();
    json!({
        "action": "clear_queue",
        "log_reason": truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_stream_config_and_final_frames() {
        let cfg = prepare_config(
            json!({
                "queue_maxsize": 100,
                "dispatch_timeout_s": 5000,
                "cfg": {"maxTokens": 1024, "topP": 0.9},
                "model": "gpt-test",
                "has_client_tools": true,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(cfg["timeout_s"], json!(900));
        assert_eq!(cfg["generation_options"]["top_p"], json!(0.9));
        assert_eq!(cfg["dispatch_kwargs"]["strict_model"], json!(true));

        let fin = format_final(
            json!({
                "completion_id": "cmpl-1",
                "model": "gpt-test",
                "created": 123,
                "emitted_role": false,
                "provider_finish_reason": "tool_use",
                "tool_calls": [{"id": "c1", "function": {"name": "f"}}],
                "usage": {"input_tokens": 5, "output_tokens": 7, "_secret": 1},
                "project_usage": true,
                "terminal_metadata": {"billing_status": "ok"},
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        let frames = fin["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 4); // role, tool_calls, final, [DONE]
        assert!(frames[2].as_str().unwrap().contains("\"tool_calls\""));
        assert!(!frames[2].as_str().unwrap().contains("_secret"));
        assert_eq!(frames[3], json!("data: [DONE]\n\n"));
    }

    #[test]
    fn direct_stream_restart_and_error_classification() {
        assert_eq!(
            on_restart(true, true, "retry")["action"],
            json!("fail_relay")
        );
        assert_eq!(
            on_restart(true, false, "retry")["action"],
            json!("clear_queue")
        );
        let err = classify_error(json!({"exc_kind": "timeout"}).as_object().unwrap());
        assert_eq!(err["failure_cause"], json!("timeout"));
        assert_eq!(err["envelope_kind"], json!("timeout"));
    }
}
