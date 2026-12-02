//! Local protocol conversion validation & reporting (`lib/llm/conversion.py`).

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Map, Value};

use crate::responses_replay::{CUSTOM_CALLS_TYPE, REPLAY_ORDER_TYPE, STATE_ORIGIN_TYPE};
use crate::rpc::RpcError;

pub const REPORT_COUNT_LIMIT: i64 = 2_147_483_647;

const RESPONSES_NATIVE_TOOLS: &[&str] = &[
    "web_search",
    "web_search_preview",
    "file_search",
    "computer_use_preview",
    "computer",
    "code_interpreter",
    "image_generation",
    "local_shell",
    "shell",
    "apply_patch",
    "mcp",
    "tool_search",
    "namespace",
    "programmatic_tool_calling",
];

fn conv_err(code: &str) -> RpcError {
    RpcError::coded(
        "ProtocolConversionError",
        code,
        format!("protocol_conversion:{code}"),
    )
}

pub fn object_arguments(value: &Value) -> Result<Value, RpcError> {
    match value {
        Value::String(s) => {
            let parsed: Value =
                serde_json::from_str(s).map_err(|_| conv_err("tool_arguments_invalid_json"))?;
            if !parsed.is_object() {
                return Err(conv_err("tool_arguments_object_required"));
            }
            check_finite_json(&parsed)?;
            Ok(parsed)
        }
        Value::Object(_) => {
            check_finite_json(value)?;
            Ok(value.clone())
        }
        _ => Err(conv_err("tool_arguments_object_required")),
    }
}

fn validate_object_arguments_value(value: &Value) -> Result<(), RpcError> {
    object_arguments(value).map(|_| ())
}

fn check_finite_json(value: &Value) -> Result<(), RpcError> {
    match value {
        Value::Number(n) => {
            if n.as_i64().is_none()
                && n.as_u64().is_none()
                && !n.as_f64().is_some_and(f64::is_finite)
            {
                return Err(conv_err("tool_arguments_invalid_json"));
            }
            Ok(())
        }
        Value::Array(arr) => {
            for item in arr {
                check_finite_json(item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for v in map.values() {
                check_finite_json(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn validate_native_blocks(blocks: &Value) -> Result<(), RpcError> {
    let Some(arr) = blocks.as_array() else {
        return Err(conv_err("native_content_list_required"));
    };
    for block in arr {
        let Some(obj) = block.as_object() else {
            return Err(conv_err("native_content_object_required"));
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            return Err(conv_err("native_content_object_required"));
        };
        if matches!(kind, "tool_use" | "server_tool_use") {
            let Some(inp) = obj.get("input") else {
                return Err(conv_err("tool_arguments_object_required"));
            };
            if !inp.is_object() {
                return Err(conv_err("tool_arguments_object_required"));
            }
            validate_object_arguments_value(inp)?;
            for k in ["name", "id"] {
                if obj.get(k).and_then(Value::as_str).is_none_or(str::is_empty) {
                    return Err(conv_err("native_tool_invalid"));
                }
            }
        }
        let fields: &[&str] = match kind {
            "thinking" => &["thinking", "signature"],
            "redacted_thinking" => &["data"],
            "text" => &["text"],
            _ => &[],
        };
        for &f in fields {
            if obj.get(f).and_then(Value::as_str).is_none() {
                return Err(conv_err("native_content_invalid"));
            }
        }
        if kind == "thinking"
            && obj
                .get("signature")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            return Err(conv_err("native_signature_required"));
        }
    }
    Ok(())
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn validate_message(msg: &Value, protocol: &str) -> Result<(), RpcError> {
    let Some(obj) = msg.as_object() else {
        return Err(conv_err("message_object_required"));
    };
    let Some(role) = obj.get("role").and_then(Value::as_str) else {
        return Err(conv_err("unsupported_role"));
    };
    if !matches!(role, "system" | "developer" | "user" | "assistant" | "tool") {
        return Err(conv_err("unsupported_role"));
    }
    if is_truthy(obj.get("tool_calls")) && role != "assistant" {
        return Err(conv_err("tool_call_role_invalid"));
    }
    if is_truthy(obj.get("_anthropic_content_blocks")) && role != "assistant" {
        return Err(conv_err("native_content_role_invalid"));
    }
    if is_truthy(obj.get("_responses_items")) && role != "assistant" {
        return Err(conv_err("native_content_role_invalid"));
    }
    if is_truthy(obj.get("thinking_signature"))
        && obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_none()
    {
        return Err(conv_err("native_content_invalid"));
    }
    if let Some(items_val) = obj.get("_responses_items") {
        let Some(items) = items_val.as_array() else {
            return Err(conv_err("native_content_list_required"));
        };
        if items.iter().any(|item| {
            item.as_object()
                .and_then(|m| m.get("type"))
                .and_then(Value::as_str)
                .is_none()
        }) {
            return Err(conv_err("native_content_object_required"));
        }
    }
    if let Some(native) = obj.get("_anthropic_content_blocks") {
        if !native.is_null() {
            validate_native_blocks(native)?;
            if protocol == "anthropic" && native.as_array().is_some_and(|a| !a.is_empty()) {
                return Ok(());
            }
        }
    }
    if let Some(content) = obj.get("content") {
        if !content.is_null() && !content.is_string() && !content.is_array() {
            return Err(conv_err("unsupported_content"));
        }
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                let Some(bobj) = block.as_object() else {
                    return Err(conv_err("content_object_required"));
                };
                let kind = bobj.get("type").and_then(Value::as_str);
                if kind == Some("text") && bobj.get("text").and_then(Value::as_str).is_some() {
                    continue;
                }
                if kind == Some("image_url")
                    && (role == "user"
                        || (protocol == "responses" && role == "tool")
                        || (protocol == "anthropic" && matches!(role, "assistant" | "tool")))
                {
                    let image = bobj.get("image_url");
                    if let Some(im) = image.and_then(Value::as_object) {
                        if im
                            .get("url")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            continue;
                        }
                    }
                    if protocol == "responses"
                        && image.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                    {
                        continue;
                    }
                }
                return Err(conv_err("unsupported_content"));
            }
        }
    }
    if let Some(calls_val) = obj.get("tool_calls") {
        if !calls_val.is_null() {
            let Some(calls) = calls_val.as_array() else {
                return Err(conv_err("tool_calls_list_required"));
            };
            for call in calls {
                let Some(cobj) = call.as_object() else {
                    return Err(conv_err("unsupported_tool_call"));
                };
                let ctype = cobj
                    .get("type")
                    .map(|v| v.as_str() == Some("function"))
                    .unwrap_or(true);
                if !ctype {
                    return Err(conv_err("unsupported_tool_call"));
                }
                let Some(fn_obj) = cobj.get("function").and_then(Value::as_object) else {
                    return Err(conv_err("function_object_required"));
                };
                if fn_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err(conv_err("tool_name_invalid"));
                }
                let args = fn_obj.get("arguments").unwrap_or(&Value::Null);
                validate_object_arguments_value(args)?;
            }
        }
    }
    Ok(())
}

pub fn validate_request_envelope(body: &Value, protocol: &str) -> Result<(), RpcError> {
    let Some(obj) = body.as_object() else {
        return Err(conv_err("request_object_required"));
    };
    let tools = match obj.get("tools") {
        None | Some(Value::Null) => &[] as &[Value],
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return Err(conv_err("request_list_required")),
    };
    if let Some(msgs) = obj.get("messages") {
        if !msgs.is_array() {
            return Err(conv_err("request_list_required"));
        }
    }
    for tool in tools {
        let Some(tobj) = tool.as_object() else {
            return Err(conv_err("tool_object_required"));
        };
        let Some(kind) = tobj.get("type").and_then(Value::as_str) else {
            return Err(conv_err("unsupported_tool"));
        };
        if kind != "function" {
            if protocol == "responses" && RESPONSES_NATIVE_TOOLS.contains(&kind) {
                continue;
            }
            return Err(conv_err("unsupported_tool"));
        }
        let Some(fn_obj) = tobj.get("function").and_then(Value::as_object) else {
            return Err(conv_err("function_object_required"));
        };
        if fn_obj
            .get("name")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(conv_err("tool_name_invalid"));
        }
        if let Some(strict_v) = fn_obj.get("strict") {
            if !strict_v.is_boolean() {
                return Err(conv_err("tool_strict_boolean_required"));
            }
        }
        if let Some(params_v) = fn_obj.get("parameters") {
            if !params_v.is_object() {
                return Err(conv_err("tool_schema_object_required"));
            }
        }
    }
    if let Some(ptc) = obj.get("parallel_tool_calls") {
        if !ptc.is_boolean() {
            return Err(conv_err("parallel_tool_calls_boolean_required"));
        }
    }
    if let Some(choice) = obj.get("tool_choice") {
        if !choice.is_null() {
            if let Some(s) = choice.as_str() {
                if !matches!(s, "auto" | "none" | "required" | "any") {
                    return Err(conv_err("unsupported_tool_choice"));
                }
            } else if let Some(cobj) = choice.as_object() {
                let Some(ct) = cobj.get("type").and_then(Value::as_str) else {
                    return Err(conv_err("unsupported_tool_choice"));
                };
                if ct == "function" {
                    let ok = cobj
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .is_some_and(|n| !n.is_empty());
                    if !ok {
                        return Err(conv_err("tool_name_invalid"));
                    }
                } else if ct == "allowed_tools" && protocol == "responses" {
                    let ok = cobj
                        .get("tools")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| !arr.is_empty());
                    if !ok {
                        return Err(conv_err("unsupported_tool_choice"));
                    }
                } else if protocol != "anthropic" || !matches!(ct, "auto" | "any" | "none" | "tool")
                {
                    return Err(conv_err("unsupported_tool_choice"));
                } else if ct == "tool"
                    && cobj
                        .get("name")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    return Err(conv_err("tool_name_invalid"));
                }
            } else {
                return Err(conv_err("unsupported_tool_choice"));
            }
        }
    }
    if let Some(oc) = obj.get("output_config") {
        if !oc.is_object() {
            return Err(conv_err("output_config_object_required"));
        }
    }
    Ok(())
}

pub fn stop_sequences(body: &Map<String, Value>) -> Result<Option<Vec<String>>, RpcError> {
    let mut result: Option<Vec<String>> = None;
    for key in ["stop", "stop_sequences"] {
        let Some(val) = body.get(key) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let seq: Vec<String> = if key == "stop" && val.is_string() {
            let s = val.as_str().unwrap();
            if s.is_empty() || s.chars().count() > 8192 {
                return Err(conv_err("stop_sequences_invalid"));
            }
            vec![s.to_owned()]
        } else if let Some(arr) = val.as_array() {
            if arr.len() > 64 {
                return Err(conv_err("stop_sequences_invalid"));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(conv_err("stop_sequences_invalid"));
                };
                if s.is_empty() || s.chars().count() > 8192 {
                    return Err(conv_err("stop_sequences_invalid"));
                }
                out.push(s.to_owned());
            }
            out
        } else {
            return Err(conv_err("stop_sequences_invalid"));
        };
        if let Some(ref prev) = result {
            if prev != &seq {
                return Err(conv_err("stop_sequences_conflict"));
            }
        }
        result = Some(seq);
    }
    Ok(result)
}

pub fn reasoning_omitted(
    msg: &Map<String, Value>,
    protocol: &str,
    replay_reasoning: bool,
    replay_unsigned_reasoning: bool,
) -> bool {
    if msg.get("role").and_then(Value::as_str) != Some("assistant")
        || !is_truthy(msg.get("reasoning_content"))
    {
        return false;
    }
    if protocol == "openai" {
        return false;
    }
    if protocol == "anthropic"
        && (replay_unsigned_reasoning
            || is_truthy(msg.get("thinking_signature"))
            || is_truthy(msg.get("_anthropic_content_blocks")))
    {
        return false;
    }
    if protocol == "responses"
        && replay_reasoning
        && msg
            .get("_responses_items")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(Value::as_str)
                        == Some("reasoning")
                })
            })
    {
        return false;
    }
    true
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            x == y || (x.as_f64().is_some() && x.as_f64() == y.as_f64())
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(i, j)| values_equal(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, vx)| y.get(k).is_some_and(|vy| values_equal(vx, vy)))
        }
        _ => false,
    }
}

pub fn message_losses(
    msg: &Map<String, Value>,
    protocol: &str,
    replay_reasoning: bool,
    replay_types: &HashSet<String>,
) -> Result<Vec<String>, RpcError> {
    let mut losses: Vec<String> = Vec::new();
    let items: &[Value] = match msg.get("_responses_items") {
        None | Some(Value::Null) => &[],
        Some(Value::Array(a)) => a.as_slice(),
        _ => return Err(conv_err("native_content_list_required")),
    };
    for item in items {
        let Some(iobj) = item.as_object() else {
            return Err(conv_err("native_content_object_required"));
        };
        let Some(kind) = iobj.get("type").and_then(Value::as_str) else {
            return Err(conv_err("native_content_object_required"));
        };
        if kind == REPLAY_ORDER_TYPE || kind == STATE_ORIGIN_TYPE || kind == CUSTOM_CALLS_TYPE {
            continue;
        }
        let corr = if iobj.contains_key("call_id") {
            iobj.get("call_id")
        } else {
            iobj.get("id")
        };
        let corr_empty = match corr {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.trim().is_empty(),
            Some(other) => other.to_string().trim().is_empty(),
        };
        if matches!(kind, "program" | "program_output") && corr_empty {
            losses.push("orphan_opaque_item_omitted".to_owned());
            continue;
        }
        if protocol == "responses" && replay_reasoning && replay_types.contains(kind) {
            continue;
        }
        if matches!(protocol, "anthropic" | "openai") && kind == "reasoning" {
            if let Some(enc) = iobj.get("encrypted_content") {
                if !enc.is_null() && !enc.is_string() {
                    return Err(conv_err("native_content_invalid"));
                }
                if enc.as_str().is_some_and(|s| !s.is_empty()) {
                    losses.push("cross_protocol_reasoning_omitted".to_owned());
                    continue;
                }
            }
        }
        if kind == "compaction"
            || matches!(kind, "program" | "program_output")
            || kind.ends_with("_call")
            || kind.ends_with("_call_output")
            || matches!(kind, "tool_search_output" | "function_call_output")
            || (kind == "reasoning" && is_truthy(iobj.get("encrypted_content")))
        {
            return Err(conv_err("mandatory_continuity_unrepresentable"));
        }
        losses.push("native_metadata_omitted".to_owned());
    }

    if protocol != "anthropic" {
        if protocol != "openai" && is_truthy(msg.get("thinking_signature")) {
            let completed =
                msg.get("_reasoning_continuity").and_then(Value::as_str) == Some("completed_turn");
            if protocol != "responses" && !completed {
                return Err(conv_err("mandatory_continuity_unrepresentable"));
            }
            losses.push(
                if completed {
                    "historical_thinking_signature_omitted"
                } else {
                    "cross_protocol_reasoning_omitted"
                }
                .to_owned(),
            );
        }
        let native_val = match msg.get("_anthropic_content_blocks") {
            None | Some(Value::Null) => Value::Array(Vec::new()),
            Some(v) => v.clone(),
        };
        validate_native_blocks(&native_val)?;
        let native = native_val.as_array().unwrap();
        let thinking_blocks: Vec<Value> = native
            .iter()
            .filter(|b| {
                matches!(
                    b.as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(Value::as_str),
                    Some("thinking" | "redacted_thinking")
                )
            })
            .cloned()
            .collect();
        let flat_single = json!([{
            "type": "thinking",
            "thinking": msg.get("reasoning_content").cloned().unwrap_or(Value::Null),
            "signature": msg.get("thinking_signature").cloned().unwrap_or(Value::Null),
        }]);
        let chat_replays_thinking = protocol == "openai"
            && !thinking_blocks.is_empty()
            && (msg
                .get("reasoning_details")
                .is_some_and(|rd| values_equal(rd, &Value::Array(thinking_blocks.clone())))
                || values_equal(&Value::Array(thinking_blocks.clone()), &flat_single));

        let canonical_call_ids: HashSet<String> = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|c| c.as_object()?.get("id")?.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        for block in native {
            let bobj = block.as_object().unwrap();
            let kind = bobj.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(kind, "thinking" | "redacted_thinking") && chat_replays_thinking {
                continue;
            }
            if protocol == "openai"
                && matches!(kind, "thinking" | "redacted_thinking")
                && (is_truthy(msg.get("thinking_signature"))
                    || is_truthy(msg.get("reasoning_details")))
            {
                return Err(conv_err("mandatory_continuity_unrepresentable"));
            }
            let completed =
                msg.get("_reasoning_continuity").and_then(Value::as_str) == Some("completed_turn");
            if matches!(kind, "thinking" | "redacted_thinking")
                && (protocol == "responses" || completed)
            {
                validate_native_blocks(&Value::Array(vec![block.clone()]))?;
                losses.push(
                    if completed {
                        "historical_thinking_block_omitted"
                    } else {
                        "cross_protocol_reasoning_omitted"
                    }
                    .to_owned(),
                );
                continue;
            }
            if matches!(kind, "thinking" | "redacted_thinking") {
                return Err(conv_err("mandatory_continuity_unrepresentable"));
            }
            if !matches!(kind, "text" | "tool_use") {
                return Err(conv_err("mandatory_continuity_unrepresentable"));
            }
            if kind == "tool_use" {
                let bid = bobj.get("id").and_then(Value::as_str);
                if bid.is_none_or(|id| !canonical_call_ids.contains(id)) {
                    return Err(conv_err("mandatory_continuity_unrepresentable"));
                }
            }
        }
    }
    Ok(losses)
}

pub fn conversion_report(
    messages: &[Value],
    protocol: &str,
    replay_reasoning: bool,
    replay_types: &HashSet<String>,
    replay_unsigned_reasoning: bool,
) -> Result<Map<String, Value>, RpcError> {
    let mut omitted: i64 = 0;
    for msg in messages {
        if let Some(obj) = msg.as_object() {
            if reasoning_omitted(obj, protocol, replay_reasoning, replay_unsigned_reasoning) {
                omitted = (omitted + 1).min(REPORT_COUNT_LIMIT);
            }
        }
    }
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    if omitted > 0 {
        counts.insert("optional_reasoning_omitted".to_owned(), omitted);
        order.push("optional_reasoning_omitted".to_owned());
    }
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        for code in message_losses(obj, protocol, replay_reasoning, replay_types)? {
            let entry = counts.entry(code.clone()).or_insert_with(|| {
                order.push(code);
                0
            });
            *entry = (*entry + 1).min(REPORT_COUNT_LIMIT);
        }
    }
    let mut out = Map::new();
    for key in order {
        if let Some(&v) = counts.get(&key) {
            out.insert(key, json!(v));
        }
    }
    Ok(out)
}
