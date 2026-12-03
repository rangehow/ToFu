//! Pure-Rust OpenAI Responses API WebSocket continuation, URL/handshake
//! construction, event classification, and turn finalization helpers
//! (`lib/llm/responses_websocket.py`).

use std::collections::{BTreeMap, HashSet};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::wire_utils;

pub const CODEX_WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";

const CODEX_HTTP_ONLY_HEADERS: &[&str] = &[
    "accept",
    "content-encoding",
    "content-length",
    "content-type",
    "openai-beta",
    "x-codex-turn-state",
];

const CONTINUATION_VARIABLE_FIELDS: &[&str] = &[
    "previous_response_id",
    "stream",
    "client_metadata",
    "generate",
];

const APPLICATION_ITEM_TYPES: &[&str] = &[
    "function_call_output",
    "custom_tool_call_output",
    "tool_search_output",
];

const APPLICATION_ROLES: &[&str] = &["user", "developer", "system"];

const CODEX_METADATA_EVENTS: &[&str] = &[
    "codex.rate_limits",
    "codex.response.metadata",
    "responsesapi.websocket_timing",
];

const CHAIN_RESET_CODES: &[&str] = &[
    "previous_response_not_found",
    "websocket_connection_limit_reached",
];

const RESET_FRAME_REASONS: &[&str] = &["provider_reconnect"];

const PRE_OUTPUT_EVENTS: &[&str] = &[
    "response.created",
    "response.in_progress",
    "response.queued",
    "response.metadata",
];

/// Convert an HTTP(S) URL to a WS(S) URL matching Python `urlsplit` / `urlunsplit`.
pub fn ws_url(http_url: &str) -> String {
    let bytes = http_url.as_bytes();
    let mut colon_pos = None;
    if !bytes.is_empty() && bytes[0].is_ascii_alphabetic() {
        for (i, &b) in bytes.iter().enumerate() {
            if b == b':' {
                colon_pos = Some(i);
                break;
            }
            if !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
                break;
            }
        }
    }
    if let Some(idx) = colon_pos {
        let scheme = http_url[..idx].to_ascii_lowercase();
        let next_scheme = if scheme == "https" { "wss" } else { "ws" };
        format!("{next_scheme}{}", &http_url[idx..])
    } else {
        format!("ws:{http_url}")
    }
}

pub fn ws_handshake_headers(headers: &Map<String, Value>, is_codex: bool) -> Map<String, Value> {
    if !is_codex {
        return headers.clone();
    }
    let mut out = Map::new();
    for (name, val) in headers {
        if !CODEX_HTTP_ONLY_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
            out.insert(name.clone(), val.clone());
        }
    }
    out.insert(
        "OpenAI-Beta".to_owned(),
        Value::String(CODEX_WEBSOCKET_BETA.to_owned()),
    );
    out
}

fn canonical_sorted_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonical_sorted_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_sorted_value).collect()),
        other => other.clone(),
    }
}

fn canonical_json(val: &Value) -> String {
    let sorted = canonical_sorted_value(val);
    serde_json::to_string(&sorted).unwrap_or_default()
}

pub fn output_signature(item: &Value) -> Value {
    let Some(obj) = item.as_object() else {
        return json!(["invalid", canonical_json(item)]);
    };
    let kind = obj.get("type").cloned().unwrap_or(Value::Null);
    match kind.as_str() {
        Some("reasoning") => json!([
            "reasoning",
            obj.get("encrypted_content").cloned().unwrap_or(Value::Null),
            canonical_json(obj.get("summary").unwrap_or(&Value::Null)),
        ]),
        Some("function_call") => json!([
            "function_call",
            obj.get("call_id").cloned().unwrap_or(Value::Null),
            obj.get("name").cloned().unwrap_or(Value::Null),
            obj.get("arguments").cloned().unwrap_or(Value::Null),
        ]),
        Some("custom_tool_call") => json!([
            "custom_tool_call",
            obj.get("call_id").cloned().unwrap_or(Value::Null),
            obj.get("name").cloned().unwrap_or(Value::Null),
            obj.get("input").cloned().unwrap_or(Value::Null),
        ]),
        Some("message") => {
            let parts: Vec<Value> = obj
                .get("content")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .map(|part| {
                            let ptype = part.get("type").cloned().unwrap_or(Value::Null);
                            let pval = if let Some(t) = part.get("text") {
                                t.clone()
                            } else {
                                part.get("refusal").cloned().unwrap_or(Value::Null)
                            };
                            json!([ptype, pval])
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!([
                "message",
                obj.get("role").cloned().unwrap_or(Value::Null),
                obj.get("phase").cloned().unwrap_or(Value::Null),
                parts,
            ])
        }
        _ => {
            let mut stripped = Map::new();
            for (k, v) in obj {
                if k != "id" && k != "status" {
                    stripped.insert(k.clone(), v.clone());
                }
            }
            json!([kind, canonical_json(&Value::Object(stripped))])
        }
    }
}

pub fn is_application_item(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return false;
    };
    if APPLICATION_ITEM_TYPES.contains(&kind) {
        return true;
    }
    kind == "message"
        && obj
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| APPLICATION_ROLES.contains(&r))
}

fn values_equal_sig(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            x == y || (x.as_f64().is_some() && x.as_f64() == y.as_f64())
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(i, j)| values_equal_sig(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, vx)| y.get(k).is_some_and(|vy| values_equal_sig(vx, vy)))
        }
        _ => false,
    }
}

pub struct WsPrepareInput<'a> {
    pub transport_body: &'a Map<String, Value>,
    pub previous_response_id: &'a str,
    pub last_request: Option<&'a Value>,
    pub last_output: &'a [Value],
    pub force_full: bool,
    pub is_codex: bool,
    pub turn_state_header: &'a str,
    pub routing_state: &'a str,
}

pub fn ws_prepare_request(input: &WsPrepareInput<'_>) -> Value {
    let mut request = input.transport_body.clone();
    request.remove("stream");
    request.remove("previous_response_id");

    let mut payload = request.clone();
    let (delta, full_reason): (Option<Vec<Value>>, String) = if input.force_full {
        (None, "provider_reconnect".to_owned())
    } else {
        let previous = if !input.previous_response_id.is_empty() {
            input.last_request
        } else {
            None
        };
        let var_fields: HashSet<String> = CONTINUATION_VARIABLE_FIELDS
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let req_val = Value::Object(request.clone());
        let comparison =
            wire_utils::compare_request_prefix(previous, &req_val, "input", &var_fields);
        let cmp_reason = comparison
            .get("full_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !cmp_reason.is_empty() {
            (None, cmp_reason.to_owned())
        } else {
            let rest = comparison
                .get("suffix")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let produced: Vec<Value> = input.last_output.iter().map(output_signature).collect();
            let replayed_len = produced.len().min(rest.len());
            let replayed: Vec<Value> = rest[..replayed_len].iter().map(output_signature).collect();
            let same_output = produced.len() == replayed.len()
                && produced
                    .iter()
                    .zip(replayed.iter())
                    .all(|(a, b)| values_equal_sig(a, b));
            if !same_output {
                (None, "previous_output_changed".to_owned())
            } else {
                let tail = &rest[produced.len()..];
                if tail.is_empty() {
                    (None, "empty_delta".to_owned())
                } else if !tail.iter().all(is_application_item) {
                    (None, "non_application_delta".to_owned())
                } else {
                    (Some(tail.to_vec()), String::new())
                }
            }
        }
    };

    let continuation = delta.is_some();
    if let Some(delta_items) = delta {
        payload.insert(
            "previous_response_id".to_owned(),
            Value::String(input.previous_response_id.to_owned()),
        );
        payload.insert("input".to_owned(), Value::Array(delta_items));
    } else {
        payload.insert("previous_response_id".to_owned(), Value::Null);
    }

    if input.is_codex && !input.routing_state.is_empty() && !input.turn_state_header.is_empty() {
        let mut metadata = payload
            .get("client_metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        metadata.insert(
            input.turn_state_header.to_owned(),
            Value::String(input.routing_state.to_owned()),
        );
        payload.insert("client_metadata".to_owned(), Value::Object(metadata));
    }

    let (frame_kind, frame_reason): (&str, &str) = if continuation {
        ("incremental", "")
    } else if RESET_FRAME_REASONS.contains(&full_reason.as_str()) {
        ("reset", full_reason.as_str())
    } else {
        ("full", full_reason.as_str())
    };

    let mut frame_obj = Map::new();
    frame_obj.insert(
        "type".to_owned(),
        Value::String("response.create".to_owned()),
    );
    for (k, v) in &payload {
        frame_obj.insert(k.clone(), v.clone());
    }
    let frame_json = serde_json::to_string(&Value::Object(frame_obj)).unwrap_or_default();
    let sent_items = payload
        .get("input")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    json!({
        "payload": Value::Object(payload),
        "request": Value::Object(request),
        "full_reason": full_reason,
        "continuation": continuation,
        "frame_kind": frame_kind,
        "frame_reason": frame_reason,
        "frame_json": frame_json,
        "sent_items": sent_items,
    })
}

pub fn loggable_provider_id(value: Option<&Value>) -> String {
    let Some(s) = value.and_then(Value::as_str) else {
        return "-".to_owned();
    };
    if !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        s.to_owned()
    } else {
        "-".to_owned()
    }
}

pub fn chain_reset_reason(event: &Map<String, Value>, continuation: bool) -> String {
    let Some(error) = event.get("error").and_then(Value::as_object) else {
        return String::new();
    };
    if let Some(code) = error.get("code").and_then(Value::as_str) {
        if CHAIN_RESET_CODES.contains(&code) {
            return code.to_owned();
        }
    }
    let param = match error.get("param") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let message = match error.get("message") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let text = format!("{param} {message}");
    if continuation && text.contains("previous_response_id") {
        return "previous_response_rejected".to_owned();
    }
    String::new()
}

pub fn ws_classify_event(
    raw_text: Option<&str>,
    raw_bytes_b64: Option<&str>,
    codex: bool,
    continuation: bool,
    output_started: bool,
) -> Value {
    let (message, byte_count) = if let Some(b64) = raw_bytes_b64 {
        let raw = match BASE64_STANDARD.decode(b64) {
            Ok(b) => b,
            Err(_) => {
                return json!({
                    "action": "malformed",
                    "byte_count": 0,
                    "malformed_diagnostic": "invalid_utf8: websocket event error=UnicodeDecodeError",
                    "close_reason": "invalid UTF-8",
                    "output_started": output_started,
                });
            }
        };
        let n = raw.len();
        match String::from_utf8(raw) {
            Ok(s) => (s, n),
            Err(_) => {
                return json!({
                    "action": "malformed",
                    "byte_count": n,
                    "malformed_diagnostic": "invalid_utf8: websocket event error=UnicodeDecodeError",
                    "close_reason": "invalid UTF-8",
                    "output_started": output_started,
                });
            }
        }
    } else if let Some(txt) = raw_text {
        (txt.to_owned(), txt.len())
    } else {
        return json!({
            "action": "malformed",
            "byte_count": 0,
            "malformed_diagnostic": "invalid_json: websocket event error=TypeError",
            "close_reason": "invalid JSON",
            "output_started": output_started,
        });
    };

    let parsed: Value = match serde_json::from_str(&message) {
        Ok(v) => v,
        Err(_) => {
            return json!({
                "action": "malformed",
                "byte_count": byte_count,
                "malformed_diagnostic": "invalid_json: websocket event error=JSONDecodeError",
                "close_reason": "invalid JSON",
                "output_started": output_started,
            });
        }
    };
    let Some(event_obj) = parsed.as_object() else {
        return json!({
            "action": "malformed",
            "byte_count": byte_count,
            "malformed_diagnostic": "invalid_shape: websocket event must be an object",
            "close_reason": "invalid event shape",
            "output_started": output_started,
        });
    };

    let event_type = event_obj.get("type").and_then(Value::as_str);
    if codex {
        if let Some(et) = event_type {
            if CODEX_METADATA_EVENTS.contains(&et) {
                return json!({
                    "action": "codex_metadata",
                    "byte_count": byte_count,
                    "event_type": et,
                    "event": parsed,
                    "output_started": output_started,
                });
            }
        }
    }

    if event_type == Some("error") && !output_started {
        let reset = chain_reset_reason(event_obj, continuation);
        if !reset.is_empty() {
            return json!({
                "action": "chain_reset",
                "byte_count": byte_count,
                "reset_reason": reset,
                "output_started": output_started,
            });
        }
    }

    let next_output_started =
        output_started || !matches!(event_type, Some(t) if PRE_OUTPUT_EVENTS.contains(&t));
    let response_id_loggable = loggable_provider_id(
        event_obj
            .get("response")
            .and_then(Value::as_object)
            .and_then(|r| r.get("id")),
    );
    let request_id_loggable = loggable_provider_id(event_obj.get("request_id"));

    json!({
        "action": "feed",
        "byte_count": byte_count,
        "message": message,
        "event": parsed,
        "output_started": next_output_started,
        "response_id_loggable": response_id_loggable,
        "request_id_loggable": request_id_loggable,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn ws_finalize_turn(
    sent_items: usize,
    continuation: bool,
    full_reason: &str,
    reused_connection: bool,
    reused_idle_connection: bool,
    result_state: &str,
    is_verified_complete: bool,
    finish_reason: &str,
    program_pending: bool,
    response_id: &str,
    conversation_key: &str,
) -> Value {
    let websocket_frame = json!({
        "sent_items": sent_items,
        "incremental": continuation,
        "full_reason": full_reason,
        "reused_connection": reused_connection,
        "reused_idle_connection": reused_idle_connection,
    });
    let set_failure_stage = if result_state == "premature_close" {
        Some("midstream_close")
    } else {
        None
    };

    let (session_action, close_reason, update_continuation) = if !is_verified_complete {
        ("close", Some(format!("unverified {result_state}")), false)
    } else if response_id.is_empty() {
        ("close", Some("missing response id".to_owned()), false)
    } else if finish_reason != "tool_calls" && !program_pending {
        if !conversation_key.is_empty() && finish_reason == "stop" {
            ("park", None, true)
        } else {
            (
                "close",
                Some("terminal assistant response".to_owned()),
                true,
            )
        }
    } else {
        ("keep", None, true)
    };

    json!({
        "websocket_frame": websocket_frame,
        "set_failure_stage": set_failure_stage,
        "session_action": session_action,
        "close_reason": close_reason,
        "update_continuation": update_continuation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ws_url_and_handshake() {
        assert_eq!(
            ws_url("https://api.openai.com/v1/responses"),
            "wss://api.openai.com/v1/responses"
        );
        assert_eq!(
            ws_url("http://127.0.0.1:8080/v1/responses"),
            "ws://127.0.0.1:8080/v1/responses"
        );

        let hdrs = json!({
            "Authorization": "Bearer tok",
            "Content-Type": "application/json",
            "x-codex-turn-state": "old",
            "User-Agent": "tofu"
        });
        let hs = ws_handshake_headers(hdrs.as_object().unwrap(), true);
        assert!(hs.get("Content-Type").is_none());
        assert!(hs.get("x-codex-turn-state").is_none());
        assert_eq!(hs["OpenAI-Beta"], CODEX_WEBSOCKET_BETA);
        assert_eq!(hs["Authorization"], "Bearer tok");
    }

    #[test]
    fn test_ws_prepare_continuation_and_classify() {
        let prev = json!({
            "model": "gpt-5",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });
        let last_out = vec![json!({
            "id": "fc_1",
            "status": "completed",
            "type": "function_call",
            "call_id": "call_1",
            "name": "read_file",
            "arguments": "{}"
        })];
        let next_body = json!({
            "model": "gpt-5",
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
            ]
        });
        let prep = ws_prepare_request(&WsPrepareInput {
            transport_body: next_body.as_object().unwrap(),
            previous_response_id: "resp_1",
            last_request: Some(&prev),
            last_output: &last_out,
            force_full: false,
            is_codex: true,
            turn_state_header: "x-codex-turn-state",
            routing_state: "ts_abc",
        });
        assert_eq!(prep["continuation"], true);
        assert_eq!(prep["frame_kind"], "incremental");
        assert_eq!(prep["sent_items"], 1);
        assert_eq!(prep["payload"]["previous_response_id"], "resp_1");
        assert_eq!(
            prep["payload"]["client_metadata"]["x-codex-turn-state"],
            "ts_abc"
        );

        let ev = ws_classify_event(
            Some(r#"{"type":"error","error":{"message":"Invalid `previous_response_id`."}}"#),
            None,
            true,
            true,
            false,
        );
        assert_eq!(ev["action"], "chain_reset");
        assert_eq!(ev["reset_reason"], "previous_response_rejected");

        let fin = ws_finalize_turn(
            1,
            true,
            "",
            true,
            false,
            "provider_finished",
            true,
            "stop",
            false,
            "resp_2",
            "conv_1",
        );
        assert_eq!(fin["session_action"], "park");
        assert_eq!(fin["update_continuation"], true);
    }
}
