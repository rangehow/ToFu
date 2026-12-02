//! Anthropic Messages API request/response/SSE translator (Rust port of `lib/compat/anthropic.py`).

use serde_json::{json, Map, Value};

use crate::compat::common::{
    apply_thinking_cfg_to_map, apply_tools_defaults_to_map, common_cfg_updates,
};
use crate::compat::json_fmt::{
    bad_request, payload_object, py_int_or_chain, py_json_dumps, py_repr_str, py_str, py_to_float,
    py_truthy, short_id,
};
use crate::error::{CoreUtilsError, CoreUtilsResult};

/// Map a verified Tofu finish reason onto Anthropic's stop_reason vocabulary.
pub fn stop_reason(finish: &str) -> CoreUtilsResult<&'static str> {
    match finish {
        "stop" | "done" | "completed" | "end_turn" | "aborted" | "interrupted" => Ok("end_turn"),
        "length" | "max_tokens" | "budget_exceeded" | "incomplete" => Ok("max_tokens"),
        "context_length" => Ok("model_context_window_exceeded"),
        "max_turns" => Ok("pause_turn"),
        "tool_use" | "tool_calls" | "function_call" => Ok("tool_use"),
        "content_filter" => Ok("refusal"),
        other => Err(CoreUtilsError::value_error(format!(
            "unsupported verified finish reason: {}",
            py_repr_str(other)
        ))),
    }
}

/// Project verified task status + finish reason into Anthropic stop_reason.
pub fn terminal_stop_reason(task_status: &str, finish: &str) -> CoreUtilsResult<&'static str> {
    if matches!(task_status, "aborted" | "error") {
        return Ok("end_turn");
    }
    stop_reason(finish)
}

/// Flatten Anthropic's `system` string or text-block array into a single string.
pub fn system_to_text(system: Option<&Value>) -> CoreUtilsResult<String> {
    let Some(val) = system else {
        return Ok(String::new());
    };
    match val {
        Value::String(s) => Ok(s.clone()),
        Value::Array(blocks) => {
            let mut out = Vec::with_capacity(blocks.len());
            for block in blocks {
                if let Some(obj) = block.as_object() {
                    if obj.get("type").and_then(Value::as_str) == Some("text") {
                        match obj.get("text") {
                            None => out.push(String::new()),
                            Some(Value::String(t)) => out.push(t.clone()),
                            Some(_) => {
                                return Err(CoreUtilsError::type_error(
                                    "sequence item: expected str instance",
                                ))
                            }
                        }
                    }
                } else if let Some(s) = block.as_str() {
                    out.push(s.to_string());
                }
            }
            Ok(out.join("\n\n"))
        }
        _ => Ok(String::new()),
    }
}

/// Translate an Anthropic Messages API request body into `(messages, cfg, options)`.
pub fn translate_anthropic_request(payload: &Value) -> CoreUtilsResult<Value> {
    let body = payload_object(payload, "body")?;
    let is_opus47 = payload
        .get("is_claude_opus_47")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_cl = payload
        .get("is_claude")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let raw_messages: &[Value] = match body.get("messages") {
        Some(v) if py_truthy(v) => match v.as_array() {
            Some(arr) => arr.as_slice(),
            None => return Err(bad_request("messages must be an array", "messages")),
        },
        _ => &[],
    };

    let timeout_s = match body.get("timeout_s") {
        Some(v) if py_truthy(v) => {
            py_to_float(v).ok_or_else(|| bad_request("timeout_s must be a number", "timeout_s"))?
        }
        _ => 600.0,
    };

    let mut messages: Vec<Value> = Vec::with_capacity(raw_messages.len() + 1);
    let system_text = system_to_text(body.get("system"))?;
    if !system_text.is_empty() {
        messages.push(json!({"role": "system", "content": system_text}));
    }

    for item in raw_messages {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(role) = obj.get("role").and_then(Value::as_str) else {
            continue;
        };
        if role != "user" && role != "assistant" {
            continue;
        }
        let content = obj
            .get("content")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        messages.push(json!({"role": role, "content": content}));
    }

    let mut cfg = common_cfg_updates(body);
    if let Some(stops) = body.get("stop_sequences") {
        cfg.insert("stop".into(), stops.clone());
    }
    if let Some(meta) = body.get("metadata").and_then(Value::as_object) {
        if let Some(uid) = meta.get("user_id") {
            if py_truthy(uid) {
                cfg.insert("user".into(), uid.clone());
            }
        }
    }

    let ignored_effort = apply_thinking_cfg_to_map(&mut cfg, body, is_opus47, is_cl);
    apply_tools_defaults_to_map(&mut cfg, body);

    let stream = body.get("stream").is_some_and(py_truthy);
    let options = json!({
        "stream": stream,
        "timeout_s": timeout_s,
    });

    Ok(json!({
        "messages": messages,
        "cfg": cfg,
        "options": options,
        "ignored_effort": ignored_effort,
    }))
}

fn parse_tool_call_args(fn_obj: &Map<String, Value>) -> (Value, Option<String>) {
    match fn_obj.get("arguments") {
        None => (json!({}), None),
        Some(v) if !py_truthy(v) => (json!({}), None),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(parsed) => (parsed, None),
            Err(err) => (json!({}), Some(err.to_string())),
        },
        Some(_) => (
            json!({}),
            Some("the JSON object must be str, bytes or bytearray".to_string()),
        ),
    }
}

fn last_round_tool_calls(tool_rounds: Option<&Value>) -> Option<&[Value]> {
    let arr = tool_rounds?.as_array()?;
    let last = arr.last()?.as_object()?;
    let tcs = last.get("tool_calls")?.as_array()?;
    if tcs.is_empty() {
        None
    } else {
        Some(tcs.as_slice())
    }
}

/// Build Anthropic `content[]` blocks from deliverable text and final tool round.
pub fn content_blocks_from_task(
    answer: &str,
    tool_rounds: Option<&Value>,
) -> (Vec<Value>, Vec<String>) {
    let mut blocks = Vec::new();
    let mut warnings = Vec::new();
    if !answer.is_empty() {
        blocks.push(json!({"type": "text", "text": answer}));
    }
    if let Some(tcs) = last_round_tool_calls(tool_rounds) {
        for tc in tcs {
            let empty_map = Map::new();
            let tc_obj = tc.as_object().unwrap_or(&empty_map);
            let fn_obj = tc_obj
                .get("function")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let (args, warn) = parse_tool_call_args(fn_obj);
            if let Some(w) = warn {
                warnings.push(w);
            }
            let id = match tc_obj.get("id") {
                Some(v) if py_truthy(v) => v.clone(),
                _ => Value::String(short_id("toolu_", 16)),
            };
            let name = fn_obj
                .get("name")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            blocks.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": args,
            }));
        }
    }
    (blocks, warnings)
}

/// Build a full Anthropic Messages JSON response body.
pub fn build_anthropic_response(payload: &Value) -> CoreUtilsResult<Value> {
    let task_status = payload
        .get("task_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let finish = match payload.get("finish_reason") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let stop = terminal_stop_reason(task_status, &finish)?;
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let answer = payload.get("answer").and_then(Value::as_str).unwrap_or("");
    let (content, warnings) = content_blocks_from_task(answer, payload.get("tool_rounds"));

    let id_tail = match payload.get("task_id") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => short_id("", 16),
    };
    let empty_usage = Map::new();
    let usage = payload
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(&empty_usage);
    let input_tokens =
        py_int_or_chain(&[usage.get("input_tokens"), usage.get("prompt_tokens")], 0)?;
    let output_tokens = py_int_or_chain(
        &[usage.get("output_tokens"), usage.get("completion_tokens")],
        0,
    )?;

    let response = json!({
        "id": format!("msg_{id_tail}"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop,
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
        },
    });

    Ok(json!({
        "response": response,
        "warnings": warnings,
    }))
}

/// Format one named Anthropic SSE frame.
pub fn format_sse_event(name: &str, data: &Value) -> CoreUtilsResult<String> {
    let body = py_json_dumps(data)?;
    Ok(format!("event: {name}\ndata: {body}\n\n"))
}

/// Build an Anthropic SSE `error` frame.
pub fn build_anthropic_error_frame(message: &str, code: &str) -> CoreUtilsResult<String> {
    format_sse_event(
        "error",
        &json!({
            "type": "error",
            "error": {
                "type": "api_error",
                "message": message,
                "code": code,
            },
        }),
    )
}

/// Build the full sequence of verified terminal Anthropic SSE frames.
pub fn build_anthropic_terminal_frames(payload: &Value) -> CoreUtilsResult<Value> {
    let msg_id = payload.get("msg_id").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let answer = payload.get("answer").and_then(Value::as_str).unwrap_or("");
    let task_status = payload
        .get("task_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let finish = match payload.get("finish_reason") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    let stop = terminal_stop_reason(task_status, &finish)?;

    let empty_usage = Map::new();
    let usage = payload
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(&empty_usage);
    let input_tokens = py_int_or_chain(&[usage.get("input_tokens")], 0)?;
    let output_tokens = py_int_or_chain(&[usage.get("output_tokens")], 0)?;

    let mut frames = Vec::new();
    let mut warnings = Vec::new();
    let mut block_index: usize = 0;

    frames.push(format_sse_event(
        "message_start",
        &json!({
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": {"input_tokens": 0, "output_tokens": 0},
            },
        }),
    )?);

    if !answer.is_empty() {
        frames.push(format_sse_event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": block_index,
                "content_block": {"type": "text", "text": ""},
            }),
        )?);
        frames.push(format_sse_event(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": block_index,
                "delta": {"type": "text_delta", "text": answer},
            }),
        )?);
        frames.push(format_sse_event(
            "content_block_stop",
            &json!({
                "type": "content_block_stop",
                "index": block_index,
            }),
        )?);
    }

    if let Some(tcs) = last_round_tool_calls(payload.get("tool_rounds")) {
        if !answer.is_empty() {
            block_index += 1;
        }
        let empty_map = Map::new();
        for tc in tcs {
            let tc_obj = tc.as_object().unwrap_or(&empty_map);
            let fn_obj = tc_obj
                .get("function")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let (args, warn) = parse_tool_call_args(fn_obj);
            if let Some(w) = warn {
                warnings.push(w);
            }
            let id = match tc_obj.get("id") {
                Some(v) if py_truthy(v) => v.clone(),
                _ => Value::String(short_id("toolu_", 16)),
            };
            let name = fn_obj
                .get("name")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let partial_json = py_json_dumps(&args)?;

            frames.push(format_sse_event(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": block_index,
                    "content_block": {
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": {},
                    },
                }),
            )?);
            frames.push(format_sse_event(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": block_index,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": partial_json,
                    },
                }),
            )?);
            frames.push(format_sse_event(
                "content_block_stop",
                &json!({
                    "type": "content_block_stop",
                    "index": block_index,
                }),
            )?);
            block_index += 1;
        }
    }

    frames.push(format_sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": stop,
                "stop_sequence": Value::Null,
            },
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
            },
        }),
    )?);
    frames.push(format_sse_event(
        "message_stop",
        &json!({"type": "message_stop"}),
    )?);

    Ok(json!({
        "frames": frames,
        "warnings": warnings,
    }))
}

// ── RPC entry points ────────────────────────────────────────────────

pub fn op_stop_reason(payload: &Value) -> CoreUtilsResult<Value> {
    let finish = match payload.get("finish") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    Ok(Value::String(stop_reason(&finish)?.to_string()))
}

pub fn op_terminal_stop_reason(payload: &Value) -> CoreUtilsResult<Value> {
    let task_status = payload
        .get("task_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let finish = match payload.get("finish") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    Ok(Value::String(
        terminal_stop_reason(task_status, &finish)?.to_string(),
    ))
}

pub fn op_system_to_text(payload: &Value) -> CoreUtilsResult<Value> {
    Ok(Value::String(system_to_text(payload.get("system"))?))
}

pub fn op_content_blocks(payload: &Value) -> CoreUtilsResult<Value> {
    let answer = payload.get("answer").and_then(Value::as_str).unwrap_or("");
    let (blocks, warnings) = content_blocks_from_task(answer, payload.get("tool_rounds"));
    Ok(json!({
        "blocks": blocks,
        "warnings": warnings,
    }))
}

pub fn op_sse_event(payload: &Value) -> CoreUtilsResult<Value> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("name must be a string"))?;
    let data = payload
        .get("data")
        .ok_or_else(|| CoreUtilsError::type_error("data is required"))?;
    Ok(Value::String(format_sse_event(name, data)?))
}

pub fn op_error_frame(payload: &Value) -> CoreUtilsResult<Value> {
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(build_anthropic_error_frame(message, code)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reason_mapping_and_refusal() {
        assert_eq!(stop_reason("stop").unwrap(), "end_turn");
        assert_eq!(stop_reason("length").unwrap(), "max_tokens");
        assert_eq!(
            stop_reason("context_length").unwrap(),
            "model_context_window_exceeded"
        );
        assert_eq!(stop_reason("max_turns").unwrap(), "pause_turn");
        assert_eq!(stop_reason("tool_calls").unwrap(), "tool_use");
        assert_eq!(stop_reason("content_filter").unwrap(), "refusal");
        let err = stop_reason("unknown_finish").unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert_eq!(
            err.message,
            "unsupported verified finish reason: 'unknown_finish'"
        );
    }

    #[test]
    fn translate_anthropic_request_system_blocks_and_validation() {
        let res = translate_anthropic_request(&json!({
            "body": {
                "model": "claude-opus-5",
                "system": [
                    {"type": "text", "text": "Part 1."},
                    {"type": "text", "text": "Part 2."}
                ],
                "max_tokens": 100,
                "stop_sequences": ["END"],
                "metadata": {"user_id": "u1"},
                "messages": [
                    {"role": "user", "content": "Hi"},
                    {"role": "system", "content": "ignored"}
                ],
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": "xhigh"},
                "tools": [{"name": "foo"}]
            },
            "is_claude_opus_47": true,
            "is_claude": true
        }))
        .unwrap();
        assert_eq!(res["messages"].as_array().unwrap().len(), 2);
        assert_eq!(res["messages"][0]["role"], "system");
        assert_eq!(res["messages"][0]["content"], "Part 1.\n\nPart 2.");
        assert_eq!(res["cfg"]["stop"], json!(["END"]));
        assert_eq!(res["cfg"]["user"], "u1");
        assert_eq!(res["cfg"]["thinkingDepth"], "xhigh");
        assert_eq!(res["cfg"]["searchMode"], "off");

        let err = translate_anthropic_request(&json!({
            "body": {"model": "claude", "messages": "not-a-list"},
            "is_claude_opus_47": false,
            "is_claude": true
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "BadRequest");
        assert_eq!(
            err.extra.as_ref().and_then(|m| m.get("field")),
            Some(&json!("messages"))
        );
    }

    #[test]
    fn terminal_frames_preserve_python_json_spacing() {
        let out = build_anthropic_terminal_frames(&json!({
            "msg_id": "msg_1",
            "model": "claude",
            "answer": "Hi",
            "tool_rounds": [{"tool_calls": [{
                "id": "toolu_x",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"SF\"}"}
            }]}],
            "task_status": "done",
            "finish_reason": "tool_use",
            "usage": {"input_tokens": 5, "output_tokens": 8}
        }))
        .unwrap();
        let wire: String = out["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(wire.contains("\"text\": \"Hi\""));
        assert!(wire.contains("\"type\": \"tool_use\""));
        assert!(wire.contains(r#"{\"city\": \"SF\"}"#));
        assert!(wire.contains("\"stop_reason\": \"tool_use\""));
        assert!(wire.contains("event: message_stop"));
    }
}
