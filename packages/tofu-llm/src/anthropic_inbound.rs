//! Non-streaming Anthropic Messages response → OpenAI ChatCompletion, stop_reason
//! mapping, refusal details, replay-state block filtering, Anthropic usage +
//! compaction iterations conversion, and Anthropic URL/header builders
//! (`lib/llm/anthropic_outbound/_from_anthropic.py`, `_url.py`).

use serde_json::{json, Map, Value};

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const MAX_TOOL_USE_ID_CHARS: usize = 512;
pub const MAX_TOOL_NAME_CHARS: usize = 512;
const MAX_REFUSAL_CATEGORY_CHARS: usize = 64;
const MAX_REFUSAL_EXPLANATION_CHARS: usize = 500;

pub fn anthropic_messages_url(base_url: &str) -> String {
    let u = base_url.trim_end_matches('/');
    if u.ends_with("/messages") {
        u.to_owned()
    } else if u.ends_with("/v1") {
        format!("{u}/messages")
    } else {
        format!("{u}/v1/messages")
    }
}

pub fn anthropic_headers(
    api_key: &str,
    extra_headers: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut hdrs = Map::new();
    hdrs.insert(
        "Content-Type".into(),
        Value::String("application/json".to_owned()),
    );
    hdrs.insert(
        "anthropic-version".into(),
        Value::String(ANTHROPIC_VERSION.to_owned()),
    );
    if !api_key.is_empty() {
        hdrs.insert("x-api-key".into(), Value::String(api_key.to_owned()));
        hdrs.insert(
            "Authorization".into(),
            Value::String(format!("Bearer {api_key}")),
        );
    }
    if let Some(extra) = extra_headers {
        for (k, v) in extra {
            hdrs.insert(k.clone(), v.clone());
        }
    }
    hdrs
}

pub fn map_stop_reason(value: Option<&Value>) -> Option<String> {
    let val = value?;
    if val.is_null() {
        return None;
    }
    let raw = match val {
        Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            s.clone()
        }
        other => other.to_string(),
    };
    let mapped = match raw.as_str() {
        "end_turn" | "stop_sequence" | "pause_turn" => "stop",
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        "refusal" => "content_filter",
        other => other,
    };
    Some(mapped.to_owned())
}

pub fn model_refusal_details(
    stop_reason: Option<&Value>,
    stop_details: Option<&Value>,
) -> Option<Value> {
    if stop_reason.and_then(Value::as_str) != Some("refusal") {
        return None;
    }
    let empty = Map::new();
    let details = stop_details.and_then(Value::as_object).unwrap_or(&empty);
    let category = details
        .get("category")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.chars().take(MAX_REFUSAL_CATEGORY_CHARS).collect()))
        .unwrap_or(Value::Null);
    let explanation = details
        .get("explanation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.chars().take(MAX_REFUSAL_EXPLANATION_CHARS).collect()))
        .unwrap_or(Value::Null);
    Some(json!({
        "category": category,
        "explanation": explanation,
    }))
}

pub fn is_replay_state_block(block: &Value) -> bool {
    let Some(obj) = block.as_object() else {
        return false;
    };
    let Some(btype) = obj.get("type").and_then(Value::as_str) else {
        return false;
    };
    match btype {
        "thinking" => obj
            .get("signature")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "compaction" => obj
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty()),
        "server_tool_use" | "tool_search_tool_result" | "redacted_thinking" => true,
        _ => false,
    }
}

pub fn replayable_content_blocks(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .filter(|b| {
            let Some(obj) = b.as_object() else {
                return false;
            };
            !(obj.get("type").and_then(Value::as_str) == Some("compaction")
                && !is_replay_state_block(b))
        })
        .cloned()
        .collect()
}

pub fn format_python_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_default(),
                        format_python_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(format_python_json).collect();
            format!("[{}]", parts.join(", "))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

pub fn blocks_to_openai_message(content_blocks: &[Value]) -> Result<Map<String, Value>, String> {
    let mut text_parts: Vec<String> = Vec::new();
    let mut thinking_parts: Vec<String> = Vec::new();
    let mut thinking_signature = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    for (block_index, block) in content_blocks.iter().enumerate() {
        let Some(obj) = block.as_object() else {
            return Err(format!(
                "Anthropic content[{block_index}] must be an object"
            ));
        };
        let Some(btype) = obj.get("type").and_then(Value::as_str) else {
            return Err(format!(
                "Anthropic content[{block_index}].type must be non-empty text"
            ));
        };
        if btype.is_empty() {
            return Err(format!(
                "Anthropic content[{block_index}].type must be non-empty text"
            ));
        }
        if btype == "text" {
            let text = match obj.get("text") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                _ => return Err("Anthropic text block text must be text or null".to_owned()),
            };
            text_parts.push(text.to_owned());
        } else if btype == "thinking" {
            let thinking = match obj.get("thinking") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                _ => {
                    return Err("Anthropic thinking block thinking must be text or null".to_owned());
                }
            };
            thinking_parts.push(thinking.to_owned());
            match obj.get("signature") {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) => {
                    if !s.is_empty() {
                        thinking_signature = s.clone();
                    }
                }
                _ => {
                    return Err(
                        "Anthropic thinking block signature must be text or null".to_owned()
                    );
                }
            }
        } else if btype == "tool_use" {
            let tool_use_id = match obj.get("id") {
                Some(Value::String(s))
                    if !s.is_empty() && s.chars().count() <= MAX_TOOL_USE_ID_CHARS =>
                {
                    s.as_str()
                }
                _ => return Err("Anthropic tool_use id must be bounded non-empty text".to_owned()),
            };
            let tool_name = match obj.get("name") {
                Some(Value::String(s))
                    if !s.is_empty() && s.chars().count() <= MAX_TOOL_NAME_CHARS =>
                {
                    s.as_str()
                }
                _ => {
                    return Err("Anthropic tool_use name must be bounded non-empty text".to_owned())
                }
            };
            let empty_map = Value::Object(Map::new());
            let tool_input = match obj.get("input") {
                None | Some(Value::Null) => &empty_map,
                Some(v) if v.is_object() => v,
                _ => return Err("Anthropic tool_use input must be an object".to_owned()),
            };
            let arguments = format_python_json(tool_input);
            tool_calls.push(json!({
                "id": tool_use_id,
                "type": "function",
                "function": {
                    "name": tool_name,
                    "arguments": arguments,
                },
            }));
        }
    }

    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("assistant".to_owned()));
    if content_blocks.iter().any(is_replay_state_block) {
        msg.insert(
            "_anthropic_content_blocks".into(),
            Value::Array(replayable_content_blocks(content_blocks)),
        );
    }
    if !thinking_parts.is_empty() {
        msg.insert(
            "reasoning_content".into(),
            Value::String(thinking_parts.concat()),
        );
    }
    if !thinking_signature.is_empty() {
        msg.insert(
            "thinking_signature".into(),
            Value::String(thinking_signature),
        );
    }
    if !tool_calls.is_empty() {
        msg.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    msg.insert("content".into(), Value::String(text_parts.concat()));
    Ok(msg)
}

fn nonneg_int(row: &Map<String, Value>, key: &str) -> i64 {
    match row.get(key) {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    (f as i64).max(0)
                } else {
                    0
                }
            } else {
                0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

fn is_exact_nonneg_int(row: &Map<String, Value>, key: &str) -> bool {
    match row.get(key) {
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v >= 0),
        _ => false,
    }
}

pub fn convert_anthropic_usage(usage_val: Option<&Value>) -> Map<String, Value> {
    let empty = Map::new();
    let usage = usage_val.and_then(Value::as_object).unwrap_or(&empty);

    let top_inp = nonneg_int(usage, "input_tokens");
    let top_out = nonneg_int(usage, "output_tokens");
    let top_cw = nonneg_int(usage, "cache_creation_input_tokens");
    let top_cr = nonneg_int(usage, "cache_read_input_tokens");
    let top_thinking = nonneg_int(usage, "thinking_tokens");
    let effective_prompt = top_inp + top_cw + top_cr;

    let iterations: Vec<&Map<String, Value>> = usage
        .get("iterations")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();

    let (inp, out, cw, cr, thinking) = if !iterations.is_empty() {
        let inp: i64 = iterations
            .iter()
            .map(|r| nonneg_int(r, "input_tokens"))
            .sum();
        let out: i64 = iterations
            .iter()
            .map(|r| nonneg_int(r, "output_tokens"))
            .sum();
        let cw: i64 = iterations
            .iter()
            .map(|r| nonneg_int(r, "cache_creation_input_tokens"))
            .sum::<i64>()
            .max(top_cw);
        let cr: i64 = iterations
            .iter()
            .map(|r| nonneg_int(r, "cache_read_input_tokens"))
            .sum::<i64>()
            .max(top_cr);
        let thinking: i64 = iterations
            .iter()
            .map(|r| nonneg_int(r, "thinking_tokens"))
            .sum::<i64>()
            .max(top_thinking);
        (inp, out, cw, cr, thinking)
    } else {
        (top_inp, top_out, top_cw, top_cr, top_thinking)
    };

    let full_prompt = inp + cr + cw;
    let mut result = Map::new();
    result.insert("prompt_tokens".into(), json!(full_prompt));
    result.insert("completion_tokens".into(), json!(out));
    result.insert("total_tokens".into(), json!(full_prompt + out));
    result.insert("input_tokens".into(), json!(inp));
    result.insert("output_tokens".into(), json!(out));
    result.insert("cache_creation_input_tokens".into(), json!(cw));
    result.insert("cache_read_input_tokens".into(), json!(cr));
    result.insert("effective_prompt_tokens".into(), json!(effective_prompt));
    result.insert("effective_output_tokens".into(), json!(top_out));

    let sources: Vec<&Map<String, Value>> = if iterations.is_empty() {
        vec![usage]
    } else {
        iterations.clone()
    };
    if sources
        .iter()
        .any(|r| is_exact_nonneg_int(r, "input_tokens"))
    {
        result.insert("_wire_anthropic_input_tokens".into(), json!(full_prompt));
    }
    let mut all_sources = vec![usage];
    all_sources.extend(iterations.iter().copied());
    if all_sources
        .iter()
        .any(|r| is_exact_nonneg_int(r, "cache_read_input_tokens"))
    {
        result.insert("_wire_anthropic_cached_tokens".into(), json!(cr));
    }
    if thinking > 0 {
        result.insert("thinking_tokens".into(), json!(thinking));
        result.insert("reasoning_tokens".into(), json!(thinking));
    }
    if !iterations.is_empty() {
        let compaction_rows: Vec<&&Map<String, Value>> = iterations
            .iter()
            .filter(|r| r.get("type").and_then(Value::as_str) == Some("compaction"))
            .collect();
        result.insert("compaction_iterations".into(), json!(compaction_rows.len()));
        let comp_in: i64 = compaction_rows
            .iter()
            .map(|r| {
                nonneg_int(r, "input_tokens")
                    + nonneg_int(r, "cache_creation_input_tokens")
                    + nonneg_int(r, "cache_read_input_tokens")
            })
            .sum();
        let comp_out: i64 = compaction_rows
            .iter()
            .map(|r| nonneg_int(r, "output_tokens"))
            .sum();
        result.insert("compaction_input_tokens".into(), json!(comp_in));
        result.insert("compaction_output_tokens".into(), json!(comp_out));
    }
    let mut breakdowns: Vec<&Map<String, Value>> = iterations
        .iter()
        .filter_map(|r| r.get("cache_creation").and_then(Value::as_object))
        .collect();
    if breakdowns.is_empty() {
        if let Some(cc) = usage.get("cache_creation").and_then(Value::as_object) {
            breakdowns.push(cc);
        }
    }
    if !breakdowns.is_empty() {
        let e5m: i64 = breakdowns
            .iter()
            .map(|r| nonneg_int(r, "ephemeral_5m_input_tokens"))
            .sum();
        let e1h: i64 = breakdowns
            .iter()
            .map(|r| nonneg_int(r, "ephemeral_1h_input_tokens"))
            .sum();
        result.insert(
            "cache_creation".into(),
            json!({
                "ephemeral_5m_input_tokens": e5m,
                "ephemeral_1h_input_tokens": e1h,
            }),
        );
    }
    result
}

pub fn anthropic_response_to_openai(data: &Value) -> Value {
    let Some(obj) = data.as_object() else {
        return json!({
            "error": {
                "message": "top-level Anthropic payload must be an object",
                "type": "invalid_response",
            }
        });
    };
    if let Some(err) = obj.get("error") {
        if !err.is_null() {
            return json!({"error": err});
        }
    }
    let Some(content) = obj.get("content").and_then(Value::as_array) else {
        return json!({
            "error": {
                "message": "Anthropic content must be an array",
                "type": "invalid_response",
            }
        });
    };
    let stop_reason = obj.get("stop_reason");
    if let Some(sr) = stop_reason {
        if !sr.is_null() && !sr.is_string() {
            return json!({
                "error": {
                    "message": "Anthropic stop_reason must be text or null",
                    "type": "invalid_response",
                }
            });
        }
    }
    let msg = match blocks_to_openai_message(content) {
        Ok(m) => m,
        Err(exc) => {
            return json!({
                "error": {
                    "message": exc,
                    "type": "invalid_response",
                }
            });
        }
    };
    let finish = map_stop_reason(stop_reason);
    let mut usage = convert_anthropic_usage(obj.get("usage"));
    if let Some(refusal) = model_refusal_details(stop_reason, obj.get("stop_details")) {
        usage.insert("_model_refusal".into(), refusal);
    }
    json!({
        "id": obj.get("id").cloned().unwrap_or_else(|| Value::String(String::new())),
        "object": "chat.completion",
        "model": obj.get("model").cloned().unwrap_or_else(|| Value::String(String::new())),
        "choices": [{
            "index": 0,
            "message": Value::Object(msg),
            "finish_reason": finish,
        }],
        "usage": Value::Object(usage),
    })
}
