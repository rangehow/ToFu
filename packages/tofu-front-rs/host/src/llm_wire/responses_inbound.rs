//! Non-streaming Responses API response → OpenAI ChatCompletion conversion
//! and shared Responses helper predicates (`lib/llm/responses_outbound/_from_responses.py`,
//! `_url.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use super::responses_replay::{
    capture_custom_calls, capture_phase_messages, capture_replay_order_with_limits,
    custom_arguments, MAX_REPLAY_MESSAGE_TEXT_BYTES, MAX_REPLAY_ORDER_ENTRIES,
};
use super::support::{
    invalid_encrypted_content_error_object, normalize_invalid_encrypted_param,
    INVALID_ENCRYPTED_CONTENT_CODE,
};

pub const RESPONSES_INPUT_USAGE_KEY: &str = "_wire_responses_input_usage";
pub const MAX_RESPONSE_OUTPUT_INDEX: usize = 4095;
pub const MAX_RESPONSE_ITEM_ID_CHARS: usize = 512;
pub const MAX_RESPONSE_TOOL_NAME_CHARS: usize = 512;

pub fn responses_url(base_url: &str) -> String {
    format!("{}/responses", base_url.trim_end_matches('/'))
}

pub fn is_replay_response_item_type(t: &str) -> bool {
    matches!(
        t,
        "reasoning"
            | "program"
            | "program_output"
            | "tool_search_call"
            | "tool_search_output"
            | "multi_agent_call"
            | "multi_agent_call_output"
            | "agent_message"
            | "shell_call"
            | "shell_call_output"
            | "code_interpreter_call"
            | "web_search_call"
            | "file_search_call"
            | "computer_call"
    )
}

pub fn is_capture_item_type(t: &str) -> bool {
    is_replay_response_item_type(t) || t == "compaction"
}

pub fn retained_response_item(item: &Value, reasoning_replay: bool) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let Some(itype) = obj.get("type").and_then(Value::as_str) else {
        return false;
    };
    if !is_capture_item_type(itype) {
        return false;
    }
    if reasoning_replay || itype != "reasoning" {
        return true;
    }
    match obj.get("encrypted_content") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Bool(b)) => !*b,
        _ => false,
    }
}

fn token_count(val: Option<&Value>) -> i64 {
    match val {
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

pub fn responses_usage_to_openai(usage_val: Option<&Value>) -> Map<String, Value> {
    let Some(usage) = usage_val.and_then(Value::as_object) else {
        return Map::new();
    };
    if usage.is_empty() {
        return Map::new();
    }
    let input_tokens = token_count(usage.get("input_tokens"));
    let output_tokens = token_count(usage.get("output_tokens"));
    let total_tokens = if usage.contains_key("total_tokens") {
        token_count(usage.get("total_tokens"))
    } else {
        input_tokens + output_tokens
    };
    let mut out = Map::new();
    out.insert("prompt_tokens".into(), json!(input_tokens));
    out.insert("completion_tokens".into(), json!(output_tokens));
    out.insert("total_tokens".into(), json!(total_tokens));

    if let Some(itd) = usage.get("input_tokens_details").and_then(Value::as_object) {
        let mut details = Map::new();
        if itd.contains_key("cached_tokens") {
            details.insert(
                "cached_tokens".into(),
                json!(token_count(itd.get("cached_tokens"))),
            );
        }
        if itd.contains_key("cache_write_tokens") {
            let cw = token_count(itd.get("cache_write_tokens"));
            details.insert("cache_write_tokens".into(), json!(cw));
            out.insert("cache_write_tokens".into(), json!(cw));
        }
        if !details.is_empty() {
            out.insert("prompt_tokens_details".into(), Value::Object(details));
        }
    }
    if let Some(otd) = usage
        .get("output_tokens_details")
        .and_then(Value::as_object)
    {
        if otd.contains_key("reasoning_tokens") {
            out.insert(
                "completion_tokens_details".into(),
                json!({"reasoning_tokens": token_count(otd.get("reasoning_tokens"))}),
            );
        }
    }
    out
}

enum FieldProbe<'a> {
    Missing,
    Null,
    InvalidParent,
    Value(&'a Value),
}

fn probe_field<'a>(parent: FieldProbe<'a>, key: &str) -> FieldProbe<'a> {
    match parent {
        FieldProbe::Value(Value::Object(m)) => match m.get(key) {
            None => FieldProbe::Missing,
            Some(Value::Null) => FieldProbe::Null,
            Some(v) => FieldProbe::Value(v),
        },
        FieldProbe::Null => FieldProbe::Null,
        FieldProbe::Missing => FieldProbe::Missing,
        _ => FieldProbe::InvalidParent,
    }
}

fn probe_counter(val: FieldProbe<'_>) -> (Option<i64>, &'static str) {
    match val {
        FieldProbe::Missing => (None, "missing"),
        FieldProbe::Null => (None, "null"),
        FieldProbe::InvalidParent => (None, "invalid"),
        FieldProbe::Value(Value::Number(n)) => match n.as_i64() {
            Some(v) if v >= 0 => (Some(v), "observed"),
            _ => (None, "invalid"),
        },
        FieldProbe::Value(_) => (None, "invalid"),
    }
}

pub fn responses_input_usage_evidence(response: Option<&Value>) -> Value {
    let Some(resp) = response else {
        return json!({
            "input_tokens": null,
            "cache_read": null,
            "cache_write": null,
            "status": {
                "input_tokens": "unavailable",
                "cache_read": "unavailable",
                "cache_write": "unavailable",
            }
        });
    };
    let usage = probe_field(FieldProbe::Value(resp), "usage");
    let details = probe_field(usage_ref(&usage), "input_tokens_details");
    let (total, total_status) = probe_counter(probe_field(usage_ref(&usage), "input_tokens"));

    let mut status = Map::new();
    status.insert(
        "input_tokens".into(),
        Value::String(total_status.to_owned()),
    );
    let mut evidence = Map::new();
    evidence.insert(
        "input_tokens".into(),
        total.map(|n| json!(n)).unwrap_or(Value::Null),
    );
    for (field, key) in [
        ("cache_read", "cached_tokens"),
        ("cache_write", "cache_write_tokens"),
    ] {
        let (mut count, mut st) = probe_counter(probe_field(usage_ref(&details), key));
        if let Some(c) = count {
            match total {
                None => {
                    count = None;
                    st = "unverified";
                }
                Some(t) if c > t => {
                    count = None;
                    st = "invalid";
                }
                _ => {}
            }
        }
        evidence.insert(
            field.to_owned(),
            count.map(|n| json!(n)).unwrap_or(Value::Null),
        );
        status.insert(field.to_owned(), Value::String(st.to_owned()));
    }
    evidence.insert("status".into(), Value::Object(status));
    Value::Object(evidence)
}

fn usage_ref<'a>(p: &FieldProbe<'a>) -> FieldProbe<'a> {
    match p {
        FieldProbe::Missing => FieldProbe::Missing,
        FieldProbe::Null => FieldProbe::Null,
        FieldProbe::InvalidParent => FieldProbe::InvalidParent,
        FieldProbe::Value(v) => FieldProbe::Value(v),
    }
}

pub fn program_needs_followup(output: &[Value]) -> bool {
    let has_prog_out = output.iter().any(|i| {
        i.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("program_output")
    });
    let has_msg = output.iter().any(|i| {
        i.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("message")
    });
    has_prog_out && !has_msg
}

pub fn multi_agent_message_is_user_visible(item: &Map<String, Value>) -> bool {
    match item.get("agent") {
        None | Some(Value::Null) => true,
        Some(Value::Object(agent)) => {
            agent
                .get("agent_name")
                .and_then(Value::as_str)
                .is_some_and(|n| n == "/root")
                && item.get("phase").and_then(Value::as_str) == Some("final_answer")
        }
        _ => false,
    }
}

fn invalid_resp(msg: &str) -> Value {
    json!({"error": {"message": msg, "type": "invalid_response"}})
}

fn string_part(val: Option<&Value>, field: &str) -> Result<String, String> {
    match val {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(format!("{field} must be text or null")),
    }
}

pub fn responses_response_to_openai(
    data: &Value,
    tool_name_reverse: &HashMap<String, String>,
    reasoning_replay: bool,
    allowed_custom_names: &HashSet<String>,
) -> Value {
    responses_response_to_openai_with_limits(
        data,
        tool_name_reverse,
        reasoning_replay,
        allowed_custom_names,
        MAX_REPLAY_ORDER_ENTRIES,
        MAX_REPLAY_MESSAGE_TEXT_BYTES,
    )
}

pub fn responses_response_to_openai_with_limits(
    data: &Value,
    tool_name_reverse: &HashMap<String, String>,
    reasoning_replay: bool,
    allowed_custom_names: &HashSet<String>,
    max_entries: usize,
    max_text_bytes: usize,
) -> Value {
    let Some(obj) = data.as_object() else {
        return invalid_resp("top-level Responses payload must be an object");
    };

    let status = match obj.get("status") {
        None => "completed",
        Some(Value::String(s)) => s.as_str(),
        _ => return invalid_resp("Responses status must be text"),
    };

    if status == "failed" || obj.get("error").is_some_and(|v| !v.is_null()) {
        let empty = Map::new();
        let err = obj
            .get("error")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let err_val = Value::Object(err.clone());
        if invalid_encrypted_content_error_object(&err_val) {
            let param = normalize_invalid_encrypted_param(err.get("param").and_then(Value::as_str));
            return json!({
                "error": {
                    "code": INVALID_ENCRYPTED_CONTENT_CODE,
                    "param": param,
                    "message": "Responses encrypted state rejected (invalid_encrypted_content); stopped without replay or changes to conversation history.",
                    "type": "invalid_request_error",
                }
            });
        }
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("response failed");
        let code = err
            .get("code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("response_failed");
        let mut out_err = err.clone();
        out_err.insert(
            "message".into(),
            Value::String(format!("{code}: {message}")),
        );
        let err_type = err
            .get("type")
            .filter(|v| match v {
                Value::Null => false,
                Value::String(s) => !s.is_empty(),
                _ => true,
            })
            .cloned()
            .unwrap_or_else(|| Value::String(code.to_owned()));
        out_err.insert("type".into(), err_type);
        return json!({"error": Value::Object(out_err)});
    }

    if !matches!(status, "completed" | "incomplete") {
        return invalid_resp(&format!(
            "Responses returned non-terminal status '{status}'"
        ));
    }

    let output: &[Value] = match obj.get("output") {
        None | Some(Value::Null) => &[],
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return invalid_resp("Responses output must be an array or null"),
    };

    let mut content_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut response_items: Vec<Value> = Vec::new();

    for (item_index, item_val) in output.iter().enumerate() {
        let Some(item) = item_val.as_object() else {
            return invalid_resp(&format!("Responses output[{item_index}] must be an object"));
        };
        if let Some(item_agent) = item.get("agent") {
            if !item_agent.is_null() {
                let valid = item_agent
                    .as_object()
                    .and_then(|a| a.get("agent_name"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !valid {
                    return invalid_resp(&format!(
                        "Responses output[{item_index}].agent must carry a non-empty text agent_name"
                    ));
                }
            }
        }
        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
        if itype == "message" {
            if !multi_agent_message_is_user_visible(item) {
                continue;
            }
            let raw_parts: &[Value] = match item.get("content") {
                None | Some(Value::Null) => &[],
                Some(Value::Array(a)) => a.as_slice(),
                _ => {
                    return invalid_resp(&format!(
                        "Responses output[{item_index}].content must be an array"
                    ));
                }
            };
            for (part_index, part_val) in raw_parts.iter().enumerate() {
                let Some(part) = part_val.as_object() else {
                    return invalid_resp(&format!(
                        "Responses message content part[{part_index}] must be an object"
                    ));
                };
                match part.get("type").and_then(Value::as_str) {
                    Some("output_text") => {
                        match string_part(part.get("text"), "output_text.text") {
                            Ok(t) => content_parts.push(t),
                            Err(e) => return invalid_resp(&e),
                        }
                    }
                    Some("refusal") => match string_part(part.get("refusal"), "refusal.refusal") {
                        Ok(t) => content_parts.push(t),
                        Err(e) => return invalid_resp(&e),
                    },
                    _ => {}
                }
            }
        } else if itype == "reasoning" {
            if retained_response_item(item_val, reasoning_replay) {
                response_items.push(item_val.clone());
            }
            for field_name in ["summary", "content"] {
                let raw_parts: &[Value] = match item.get(field_name) {
                    None | Some(Value::Null) => &[],
                    Some(Value::Array(a)) => a.as_slice(),
                    _ => {
                        return invalid_resp(&format!(
                            "Responses reasoning.{field_name} must be an array"
                        ));
                    }
                };
                for part_val in raw_parts {
                    let Some(part) = part_val.as_object() else {
                        return invalid_resp("Responses reasoning part must be an object");
                    };
                    match string_part(part.get("text"), &format!("reasoning.{field_name}.text")) {
                        Ok(t) => {
                            if !t.is_empty() {
                                reasoning_parts.push(t);
                            }
                        }
                        Err(e) => return invalid_resp(&e),
                    }
                }
            }
        } else if itype == "function_call" || itype == "custom_tool_call" {
            let is_custom = itype == "custom_tool_call";
            let raw_name = item.get("name");
            if is_custom
                && !raw_name
                    .and_then(Value::as_str)
                    .is_some_and(|n| allowed_custom_names.contains(n))
            {
                return invalid_resp("unadvertised custom tool call");
            }
            if is_custom
                && !matches!(
                    item.get("status"),
                    None | Some(Value::Null) | Some(Value::String(_))
                )
            {
                return invalid_resp("custom tool call is not completed");
            }
            if is_custom {
                if let Some(Value::String(st)) = item.get("status") {
                    if st != "completed" {
                        return invalid_resp("custom tool call is not completed");
                    }
                }
                if !item.get("input").is_some_and(Value::is_string) {
                    return invalid_resp("custom tool input must be text");
                }
            }
            let call_id = match item.get("call_id") {
                None => "",
                Some(Value::String(s)) if s.chars().count() <= MAX_RESPONSE_ITEM_ID_CHARS => {
                    s.as_str()
                }
                _ => {
                    return invalid_resp(&format!(
                        "Responses output[{item_index}].function_call call_id must be bounded text"
                    ));
                }
            };
            let name_str = match raw_name {
                None => "",
                Some(Value::String(s)) if s.chars().count() <= MAX_RESPONSE_TOOL_NAME_CHARS => {
                    s.as_str()
                }
                _ => {
                    return invalid_resp(&format!(
                        "Responses output[{item_index}].function_call name must be bounded text"
                    ));
                }
            };
            let arg_val = if is_custom {
                item.get("input")
            } else {
                item.get("arguments")
            };
            let raw_arguments = match arg_val {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                _ => {
                    return invalid_resp(&format!(
                        "Responses output[{item_index}].function_call arguments must be text or null"
                    ));
                }
            };
            let arguments = if is_custom {
                custom_arguments(raw_arguments)
            } else {
                raw_arguments.to_owned()
            };
            let restored_name = tool_name_reverse
                .get(name_str)
                .map(String::as_str)
                .unwrap_or(name_str);

            let mut tool_call = Map::new();
            tool_call.insert("id".into(), Value::String(call_id.to_owned()));
            tool_call.insert("type".into(), Value::String("function".to_owned()));
            tool_call.insert(
                "function".into(),
                json!({
                    "name": restored_name,
                    "arguments": arguments,
                }),
            );
            if let Some(raw_caller) = item.get("caller") {
                if !raw_caller.is_null() {
                    tool_call.insert("caller".into(), raw_caller.clone());
                }
            }
            if let Some(agent_name) = item
                .get("agent")
                .and_then(Value::as_object)
                .and_then(|a| a.get("agent_name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !tool_call.contains_key("caller") {
                    tool_call.insert("caller".into(), json!({"type": "multi_agent"}));
                }
                if let Some(caller_obj) = tool_call.get_mut("caller").and_then(Value::as_object_mut)
                {
                    caller_obj.insert("agent_name".into(), Value::String(agent_name.to_owned()));
                }
            }
            tool_calls.push(Value::Object(tool_call));
        } else if is_capture_item_type(itype) {
            response_items.push(item_val.clone());
        }
    }

    let mut finish = if tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    if status == "incomplete" {
        let empty = Map::new();
        let details = match obj.get("incomplete_details") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(m)) => m,
            _ => return invalid_resp("Responses incomplete_details must be an object"),
        };
        let reason_str = match details.get("reason") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        if reason_str == "max_output_tokens" {
            finish = "length";
        } else if reason_str == "content_filter" {
            return json!({
                "error": {
                    "message": "Responses incomplete response: content_filter",
                    "type": "content_filter",
                }
            });
        } else if !reason_str.is_empty() {
            let clipped: String = reason_str.chars().take(120).collect();
            return invalid_resp(&format!("Responses incomplete response: {clipped}"));
        } else {
            return invalid_resp("Responses incomplete response omitted its reason");
        }
    }

    let content_joined = content_parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let mut message = Map::new();
    message.insert("role".into(), Value::String("assistant".to_owned()));
    message.insert("content".into(), Value::String(content_joined));
    response_items.extend(capture_phase_messages(output));
    if !reasoning_parts.is_empty() {
        message.insert(
            "reasoning_content".into(),
            Value::String(reasoning_parts.join("\n\n")),
        );
    }
    if !response_items.is_empty() {
        message.insert(
            "_responses_items".into(),
            Value::Array(response_items.clone()),
        );
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    let custom_marker = capture_custom_calls(output, &message, tool_name_reverse);
    if !response_items.is_empty() || custom_marker.is_some() {
        let mut final_items = capture_replay_order_with_limits(
            output,
            &message,
            &response_items,
            tool_name_reverse,
            max_entries,
            max_text_bytes,
        );
        if let Some(cm) = custom_marker {
            final_items.push(cm);
        }
        if !final_items.is_empty() {
            message.insert("_responses_items".into(), Value::Array(final_items));
        }
    }

    let mut usage = responses_usage_to_openai(obj.get("usage"));
    usage.insert(
        RESPONSES_INPUT_USAGE_KEY.into(),
        responses_input_usage_evidence(Some(data)),
    );
    if program_needs_followup(output) {
        usage.insert("_program_pending".into(), Value::Bool(true));
    }

    json!({
        "id": obj.get("id").cloned().unwrap_or_else(|| Value::String(String::new())),
        "object": "chat.completion",
        "model": obj.get("model").cloned().unwrap_or_else(|| Value::String(String::new())),
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish,
        }],
        "usage": Value::Object(usage),
    })
}
