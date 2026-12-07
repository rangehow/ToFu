//! Derived Responses replay-order witnesses, encrypted state provenance markers,
//! and bounded assistant phase replay (`lib/llm/responses_replay.py`,
//! `lib/llm/responses_state_origin.py`, `lib/llm/responses_outbound/_message_phase.py`).

#![allow(dead_code)]

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::support::WireError as RpcError;

pub const REPLAY_ORDER_TYPE: &str = "tofu_replay_order";
pub const CUSTOM_CALLS_TYPE: &str = "tofu_custom_call_projection";
pub const STATE_ORIGIN_TYPE: &str = "tofu_state_origin";

pub const MAX_REPLAY_ORDER_ENTRIES: usize = 4096;
pub const MAX_REPLAY_MESSAGE_TEXT_BYTES: usize = 256 * 1024;
pub const MAX_PHASE_MESSAGES: usize = 64;
pub const MAX_PHASE_TEXT_BYTES: usize = 256 * 1024;

fn replay_err(code: &str) -> RpcError {
    RpcError::coded("ReplayOrderError", code, code)
}

fn sort_value_keys(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::with_capacity(map.len());
            for k in keys {
                out.insert(k.clone(), sort_value_keys(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_value_keys).collect()),
        other => other.clone(),
    }
}

fn check_finite(val: &Value) -> Result<(), RpcError> {
    match val {
        Value::Number(n) => {
            if n.as_i64().is_none()
                && n.as_u64().is_none()
                && !n.as_f64().is_some_and(f64::is_finite)
            {
                return Err(replay_err("native_replay_projection_mismatch"));
            }
            Ok(())
        }
        Value::Array(arr) => {
            for v in arr {
                check_finite(v)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for v in map.values() {
                check_finite(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn canonical_digest(val: &Value) -> Result<String, RpcError> {
    check_finite(val)?;
    let sorted = sort_value_keys(val);
    let encoded = serde_json::to_string(&sorted)
        .map_err(|_| replay_err("native_replay_projection_mismatch"))?;
    Ok(hex::encode(Sha256::digest(encoded.as_bytes())))
}

pub fn custom_arguments(raw: &str) -> String {
    serde_json::to_string(&json!({"input": raw})).unwrap_or_else(|_| r#"{"input":""}"#.to_owned())
}

// ── State origin markers ─────────────────────────────────────────────────

pub fn is_state_origin_marker(item: &Value) -> bool {
    item.as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        == Some(STATE_ORIGIN_TYPE)
}

pub fn carries_encrypted_state(items: &[Value]) -> bool {
    items.iter().any(|item| {
        !is_state_origin_marker(item)
            && item
                .as_object()
                .and_then(|o| o.get("encrypted_content"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
    })
}

pub fn stamp_state_origin(message: &Value, deployment_id: &str, lineage: &str) -> (bool, Value) {
    let Some(msg_obj) = message.as_object() else {
        return (false, message.clone());
    };
    if deployment_id.is_empty() {
        return (false, message.clone());
    }
    let Some(items) = msg_obj.get("_responses_items").and_then(Value::as_array) else {
        return (false, message.clone());
    };
    if !carries_encrypted_state(items) {
        return (false, message.clone());
    }
    let mut marker = Map::new();
    marker.insert("type".into(), Value::String(STATE_ORIGIN_TYPE.to_owned()));
    marker.insert("version".into(), json!(1));
    marker.insert(
        "deployment_id".into(),
        Value::String(deployment_id.to_owned()),
    );
    if !lineage.is_empty() {
        marker.insert("lineage".into(), Value::String(lineage.to_owned()));
    }
    let mut next_items: Vec<Value> = items
        .iter()
        .filter(|i| !is_state_origin_marker(i))
        .cloned()
        .collect();
    next_items.push(Value::Object(marker));
    let mut out = msg_obj.clone();
    out.insert("_responses_items".into(), Value::Array(next_items));
    (true, Value::Object(out))
}

pub fn responses_state_origins(body_or_messages: &Value) -> Vec<String> {
    let messages: &[Value] = match body_or_messages {
        Value::Object(m) => m
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        Value::Array(a) => a.as_slice(),
        _ => &[],
    };
    let mut origins: BTreeSet<String> = BTreeSet::new();
    for msg in messages {
        let Some(items) = msg
            .as_object()
            .and_then(|o| o.get("_responses_items"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        if !carries_encrypted_state(items) {
            continue;
        }
        for item in items {
            if is_state_origin_marker(item) {
                if let Some(o) = item.as_object() {
                    if o.get("version").and_then(Value::as_i64) == Some(1) {
                        if let Some(did) = o.get("deployment_id").and_then(Value::as_str) {
                            if !did.is_empty() {
                                origins.insert(did.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    origins.into_iter().collect()
}

// ── Assistant message phase replay ───────────────────────────────────────

pub fn capture_phase_messages(items: &[Value]) -> Vec<Value> {
    let mut messages: Vec<Value> = Vec::new();
    let mut text_bytes: usize = 0;
    let mut has_phase = false;
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        if obj.get("agent").is_some_and(|v| !v.is_null())
            || obj.get("role").and_then(Value::as_str) != Some("assistant")
        {
            return Vec::new();
        }
        let phase_val = obj.get("phase");
        let phase_str: Option<&str> = match phase_val {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if matches!(s.as_str(), "commentary" | "final_answer") => {
                Some(s.as_str())
            }
            _ => return Vec::new(),
        };
        let Some(parts) = obj.get("content").and_then(Value::as_array) else {
            return Vec::new();
        };
        if parts.len() > MAX_PHASE_MESSAGES {
            return Vec::new();
        }
        let mut saved_parts: Vec<Value> = Vec::with_capacity(parts.len());
        for part in parts {
            let Some(pobj) = part.as_object() else {
                return Vec::new();
            };
            let Some(kind) = pobj.get("type").and_then(Value::as_str) else {
                return Vec::new();
            };
            let field = match kind {
                "output_text" => "text",
                "refusal" => "refusal",
                _ => return Vec::new(),
            };
            let Some(text) = pobj.get(field).and_then(Value::as_str) else {
                return Vec::new();
            };
            if text.chars().count() > MAX_PHASE_TEXT_BYTES {
                return Vec::new();
            }
            text_bytes += text.len();
            if text_bytes > MAX_PHASE_TEXT_BYTES {
                return Vec::new();
            }
            let mut sp = Map::new();
            sp.insert("type".into(), Value::String(kind.to_owned()));
            sp.insert(field.to_owned(), Value::String(text.to_owned()));
            saved_parts.push(Value::Object(sp));
        }
        let mut saved = Map::new();
        saved.insert("type".into(), Value::String("message".to_owned()));
        saved.insert("role".into(), Value::String("assistant".to_owned()));
        saved.insert("content".into(), Value::Array(saved_parts));
        if obj.contains_key("phase") {
            saved.insert(
                "phase".into(),
                phase_str
                    .map(|s| Value::String(s.to_owned()))
                    .unwrap_or(Value::Null),
            );
        }
        if phase_str.is_some() {
            has_phase = true;
        }
        messages.push(Value::Object(saved));
        if messages.len() > MAX_PHASE_MESSAGES {
            return Vec::new();
        }
    }
    if has_phase {
        messages
    } else {
        Vec::new()
    }
}

pub fn replay_phase_messages(message: &Value) -> Vec<Value> {
    let Some(obj) = message.as_object() else {
        return Vec::new();
    };
    if obj.get("role").and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    let items_slice = obj
        .get("_responses_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let items = capture_phase_messages(items_slice);
    if items.is_empty() {
        return Vec::new();
    }
    let effective_content = match obj.get("_anthropic_content_blocks") {
        Some(Value::Array(a)) if !a.is_empty() => return Vec::new(),
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => obj.get("content").and_then(Value::as_str),
    };
    let Some(content) = effective_content else {
        return Vec::new();
    };
    let mut parts: Vec<&str> = Vec::new();
    for item in &items {
        if let Some(arr) = item
            .as_object()
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        {
            for part in arr {
                if let Some(pobj) = part.as_object() {
                    let t = pobj
                        .get("text")
                        .or_else(|| pobj.get("refusal"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
        }
    }
    let content_trimmed = content.trim();
    let joined_empty = parts.concat();
    let joined_nl = parts.join("\n");
    if content_trimmed == joined_empty.trim() || content_trimmed == joined_nl.trim() {
        items
    } else {
        Vec::new()
    }
}

pub fn is_commentary_only(message: &Value) -> bool {
    let items = replay_phase_messages(message);
    !items.is_empty()
        && items.iter().all(|item| {
            item.as_object()
                .and_then(|m| m.get("phase"))
                .and_then(Value::as_str)
                == Some("commentary")
        })
}

// ── Replay-order witnesses ───────────────────────────────────────────────

fn call_projection(call: &Value) -> Value {
    let empty = Map::new();
    let obj = call.as_object().unwrap_or(&empty);
    let func = obj
        .get("function")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut projected = Map::new();
    projected.insert(
        "id".into(),
        obj.get("id")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    projected.insert(
        "type".into(),
        obj.get("type")
            .cloned()
            .unwrap_or_else(|| Value::String("function".to_owned())),
    );
    projected.insert(
        "name".into(),
        func.get("name")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    projected.insert(
        "arguments".into(),
        func.get("arguments")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    if let Some(caller) = obj.get("caller") {
        if !caller.is_null() {
            projected.insert("caller".into(), caller.clone());
        }
    }
    Value::Object(projected)
}

fn message_projection(message: &Map<String, Value>) -> Value {
    let has_native = match message.get("_anthropic_content_blocks") {
        None | Some(Value::Null) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
    };
    let mut content = if has_native {
        message
            .get("_anthropic_content_blocks")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()))
    } else {
        match message.get("content") {
            None | Some(Value::Null) => Value::String(String::new()),
            Some(Value::String(s)) if s.is_empty() => Value::String(String::new()),
            Some(Value::Array(a)) if a.is_empty() => Value::String(String::new()),
            Some(other) => other.clone(),
        }
    };
    if let Value::String(s) = content {
        content = Value::String(s.trim().to_owned());
    }
    let calls: Vec<Value> = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(call_projection).collect())
        .unwrap_or_default();
    json!({
        "content": content,
        "calls": calls,
    })
}

fn native_call_projection(item: &Map<String, Value>, reverse: &HashMap<String, String>) -> Value {
    let raw_name = item.get("name").and_then(Value::as_str).unwrap_or("");
    let name = reverse
        .get(raw_name)
        .map(String::as_str)
        .unwrap_or(raw_name);
    let arguments = if item.get("type").and_then(Value::as_str) == Some("custom_tool_call") {
        let inp = item.get("input").and_then(Value::as_str).unwrap_or("");
        Value::String(custom_arguments(inp))
    } else {
        match item.get("arguments") {
            Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
            _ => Value::String(String::new()),
        }
    };
    let mut projected = Map::new();
    projected.insert(
        "id".into(),
        item.get("call_id")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    projected.insert("type".into(), Value::String("function".to_owned()));
    projected.insert("name".into(), Value::String(name.to_owned()));
    projected.insert("arguments".into(), arguments);

    let mut caller = item.get("caller").cloned().filter(|v| !v.is_null());
    if let Some(agent_name) = item
        .get("agent")
        .and_then(Value::as_object)
        .and_then(|a| a.get("agent_name"))
        .filter(|v| match v {
            Value::Null => false,
            Value::String(s) => !s.is_empty(),
            _ => true,
        })
    {
        if caller.is_none() {
            caller = Some(json!({"type": "multi_agent"}));
        }
        if let Some(Value::Object(ref mut cm)) = caller {
            cm.insert("agent_name".into(), agent_name.clone());
        }
    }
    if let Some(c) = caller {
        projected.insert("caller".into(), c);
    }
    Value::Object(projected)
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

pub fn capture_custom_calls(
    output: &[Value],
    message: &Map<String, Value>,
    reverse: &HashMap<String, String>,
) -> Option<Value> {
    let native: Vec<&Map<String, Value>> = output
        .iter()
        .filter_map(Value::as_object)
        .filter(|o| {
            matches!(
                o.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
        })
        .collect();
    let indices: Vec<usize> = native
        .iter()
        .enumerate()
        .filter(|(_, item)| item.get("type").and_then(Value::as_str) == Some("custom_tool_call"))
        .map(|(i, _)| i)
        .collect();
    if indices.is_empty() {
        return None;
    }
    let calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ok = native.len() == calls.len()
        && native.iter().zip(calls.iter()).all(|(item, call)| {
            values_equal(
                &native_call_projection(item, reverse),
                &call_projection(call),
            )
        });
    if !ok {
        return Some(json!({"type": CUSTOM_CALLS_TYPE, "version": 1, "error": true}));
    }
    let idx_val = json!(indices);
    let calls_proj = Value::Array(calls.iter().map(call_projection).collect());
    match (canonical_digest(&idx_val), canonical_digest(&calls_proj)) {
        (Ok(id_dig), Ok(p_dig)) => Some(json!({
            "type": CUSTOM_CALLS_TYPE,
            "version": 1,
            "indices": indices,
            "indices_digest": id_dig,
            "projection_digest": p_dig,
        })),
        _ => Some(json!({"type": CUSTOM_CALLS_TYPE, "version": 1, "error": true})),
    }
}

pub fn custom_call_indices(message: &Map<String, Value>) -> Result<Vec<usize>, RpcError> {
    let items = message
        .get("_responses_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let markers: Vec<&Map<String, Value>> = items
        .iter()
        .filter_map(Value::as_object)
        .filter(|o| o.get("type").and_then(Value::as_str) == Some(CUSTOM_CALLS_TYPE))
        .collect();
    if markers.is_empty() {
        return Ok(Vec::new());
    }
    if markers.len() != 1 {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    let marker = markers[0];
    if marker.get("version").and_then(Value::as_i64) != Some(1)
        || marker.get("error").is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            _ => true,
        })
    {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    let Some(idx_arr) = marker.get("indices").and_then(Value::as_array) else {
        return Err(replay_err("native_replay_projection_mismatch"));
    };
    if idx_arr.is_empty() {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    let calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut indices = Vec::with_capacity(idx_arr.len());
    let mut seen = HashSet::new();
    for v in idx_arr {
        if v.is_boolean() {
            return Err(replay_err("native_replay_projection_mismatch"));
        }
        let Some(n) = v.as_i64() else {
            return Err(replay_err("native_replay_projection_mismatch"));
        };
        if n < 0 || (n as usize) >= calls.len() || !seen.insert(n as usize) {
            return Err(replay_err("native_replay_projection_mismatch"));
        }
        indices.push(n as usize);
    }
    let idx_dig = canonical_digest(&Value::Array(idx_arr.clone()))?;
    let proj_dig = canonical_digest(&Value::Array(calls.iter().map(call_projection).collect()))?;
    if marker.get("indices_digest").and_then(Value::as_str) != Some(idx_dig.as_str())
        || marker.get("projection_digest").and_then(Value::as_str) != Some(proj_dig.as_str())
    {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    Ok(indices)
}

fn message_item(item: &Map<String, Value>) -> Result<Value, RpcError> {
    if item
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("assistant")
        != "assistant"
        || item.get("agent").is_some_and(|v| !v.is_null())
    {
        return Err(replay_err("native_replay_unrepresentable"));
    }
    let parts = match item.get("content") {
        None | Some(Value::Null) => &[] as &[Value],
        Some(Value::Array(a)) => a.as_slice(),
        _ => return Err(replay_err("native_replay_unrepresentable")),
    };
    let mut saved_parts = Vec::with_capacity(parts.len());
    for part in parts {
        let Some(pobj) = part.as_object() else {
            return Err(replay_err("native_replay_unrepresentable"));
        };
        let kind = pobj.get("type").and_then(Value::as_str);
        let field = match kind {
            Some("output_text") => "text",
            Some("refusal") => "refusal",
            _ => return Err(replay_err("native_replay_unrepresentable")),
        };
        let Some(text) = pobj.get(field).and_then(Value::as_str) else {
            return Err(replay_err("native_replay_unrepresentable"));
        };
        let mut sp = Map::new();
        sp.insert("type".into(), Value::String(kind.unwrap().to_owned()));
        sp.insert(field.to_owned(), Value::String(text.to_owned()));
        saved_parts.push(Value::Object(sp));
    }
    let mut saved = Map::new();
    saved.insert("type".into(), Value::String("message".to_owned()));
    saved.insert("role".into(), Value::String("assistant".to_owned()));
    saved.insert("content".into(), Value::Array(saved_parts));
    if let Some(phase_val) = item.get("phase") {
        match phase_val {
            Value::Null => {
                saved.insert("phase".into(), Value::Null);
            }
            Value::String(s) if matches!(s.as_str(), "commentary" | "final_answer") => {
                saved.insert("phase".into(), Value::String(s.clone()));
            }
            _ => return Err(replay_err("native_replay_unrepresentable")),
        }
    }
    Ok(Value::Object(saved))
}

pub fn capture_replay_order(
    output: &[Value],
    message: &Map<String, Value>,
    native_items: &[Value],
    reverse: &HashMap<String, String>,
) -> Vec<Value> {
    capture_replay_order_with_limits(
        output,
        message,
        native_items,
        reverse,
        MAX_REPLAY_ORDER_ENTRIES,
        MAX_REPLAY_MESSAGE_TEXT_BYTES,
    )
}

pub fn capture_replay_order_with_limits(
    output: &[Value],
    message: &Map<String, Value>,
    native_items: &[Value],
    reverse: &HashMap<String, String>,
    max_entries: usize,
    max_text_bytes: usize,
) -> Vec<Value> {
    let mut saved: Vec<Value> = native_items.to_vec();
    let opaque_indices: Vec<usize> = saved
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            item.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                != Some("message")
        })
        .map(|(i, _)| i)
        .collect();
    let has_custom = output.iter().any(|item| {
        item.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("custom_tool_call")
    });
    if opaque_indices.is_empty() && !has_custom {
        return saved;
    }
    let ranks: Vec<u8> = output
        .iter()
        .map(|item| {
            match item
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
            {
                Some("function_call" | "custom_tool_call") => 2,
                Some("message") => 1,
                _ => 0,
            }
        })
        .collect();
    let is_sorted = ranks.windows(2).all(|w| w[0] <= w[1]);
    if is_sorted {
        return saved;
    }

    let build = (|| -> Result<Value, RpcError> {
        if output.len() > max_entries {
            return Err(replay_err("native_replay_unrepresentable"));
        }
        let mut call_positions: HashMap<String, VecDeque<usize>> = HashMap::new();
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            for (index, call) in calls.iter().enumerate() {
                let d = canonical_digest(&call_projection(call))?;
                call_positions.entry(d).or_default().push_back(index);
            }
        }
        let mut opaque_queue: VecDeque<usize> = opaque_indices.into_iter().collect();
        let mut phase_positions: HashMap<String, VecDeque<usize>> = HashMap::new();
        for (index, item) in saved.iter().enumerate() {
            if item
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("message")
            {
                let d = canonical_digest(item)?;
                phase_positions.entry(d).or_default().push_back(index);
            }
        }
        let mut sequence: Vec<Value> = Vec::new();
        let mut text_parts: Vec<String> = Vec::new();
        let mut text_bytes: usize = 0;

        for item in output {
            let Some(iobj) = item.as_object() else {
                return Err(replay_err("native_replay_unrepresentable"));
            };
            let kind = iobj.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(kind, "function_call" | "custom_tool_call") {
                let d = canonical_digest(&native_call_projection(iobj, reverse))?;
                let pos = call_positions
                    .get_mut(&d)
                    .and_then(VecDeque::pop_front)
                    .ok_or_else(|| replay_err("native_replay_projection_mismatch"))?;
                sequence.push(json!(["call", pos]));
            } else if kind == "message" {
                let projected = message_item(iobj)?;
                if let Some(parts) = projected
                    .as_object()
                    .and_then(|o| o.get("content"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        let text = part
                            .as_object()
                            .and_then(|p| p.get("text").or_else(|| p.get("refusal")))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        text_bytes += text.len();
                        if text_bytes > max_text_bytes {
                            return Err(replay_err("native_replay_unrepresentable"));
                        }
                        text_parts.push(text.to_owned());
                    }
                }
                let d = canonical_digest(&projected)?;
                let idx = if let Some(p) = phase_positions.get_mut(&d).and_then(VecDeque::pop_front)
                {
                    p
                } else {
                    let i = saved.len();
                    saved.push(projected);
                    i
                };
                sequence.push(json!(["item", idx]));
            } else if let Some(&front) = opaque_queue.front() {
                if values_equal(&saved[front], item) {
                    opaque_queue.pop_front();
                    sequence.push(json!(["item", front]));
                }
            }
        }

        if !opaque_queue.is_empty() || call_positions.values().any(|q| !q.is_empty()) {
            return Err(replay_err("native_replay_projection_mismatch"));
        }
        let content = match message.get("content") {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) => s.as_str(),
            _ => return Err(replay_err("native_replay_projection_mismatch")),
        };
        let non_empty: Vec<&str> = text_parts
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        let trimmed = content.trim();
        let matches_concat = trimmed == non_empty.concat().trim();
        let matches_nl = trimmed == non_empty.join("\n").trim();
        if !matches_concat && !matches_nl {
            return Err(replay_err("native_replay_projection_mismatch"));
        }
        let seq_val = Value::Array(sequence);
        let seq_dig = canonical_digest(&seq_val)?;
        let proj_dig = canonical_digest(&message_projection(message))?;
        let nat_dig = canonical_digest(&Value::Array(saved.clone()))?;
        Ok(json!({
            "type": REPLAY_ORDER_TYPE,
            "version": 1,
            "sequence": seq_val,
            "sequence_digest": seq_dig,
            "projection_digest": proj_dig,
            "native_digest": nat_dig,
        }))
    })();

    match build {
        Ok(marker) => {
            saved.push(marker);
            saved
        }
        Err(_) => {
            let mut fallback = native_items.to_vec();
            fallback.push(json!({
                "type": REPLAY_ORDER_TYPE,
                "version": 1,
                "error": "native_replay_unrepresentable",
            }));
            fallback
        }
    }
}

pub fn ordered_replay(
    message: &Map<String, Value>,
    function_calls: &[Value],
    allowed_types: &HashSet<String>,
    omit_unencrypted_reasoning: bool,
) -> Result<Option<Vec<Value>>, RpcError> {
    ordered_replay_with_limits(
        message,
        function_calls,
        allowed_types,
        omit_unencrypted_reasoning,
        MAX_REPLAY_ORDER_ENTRIES,
    )
}

pub fn ordered_replay_with_limits(
    message: &Map<String, Value>,
    function_calls: &[Value],
    allowed_types: &HashSet<String>,
    omit_unencrypted_reasoning: bool,
    max_entries: usize,
) -> Result<Option<Vec<Value>>, RpcError> {
    let stored = message
        .get("_responses_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let markers: Vec<&Map<String, Value>> = stored
        .iter()
        .filter_map(Value::as_object)
        .filter(|o| o.get("type").and_then(Value::as_str) == Some(REPLAY_ORDER_TYPE))
        .collect();
    if markers.is_empty() {
        return Ok(None);
    }
    if markers.len() != 1 {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    let marker = markers[0];
    let native: Vec<Value> = stored
        .iter()
        .filter(|item| {
            !matches!(
                item.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str),
                Some(REPLAY_ORDER_TYPE | STATE_ORIGIN_TYPE | CUSTOM_CALLS_TYPE)
            )
        })
        .cloned()
        .collect();
    if native.len() > max_entries {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    if marker.get("error").is_some_and(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        _ => true,
    }) {
        return Err(replay_err("native_replay_unrepresentable"));
    }
    let Some(sequence) = marker.get("sequence").and_then(Value::as_array) else {
        return Err(replay_err("native_replay_projection_mismatch"));
    };
    if marker.get("version").and_then(Value::as_i64) != Some(1) || sequence.len() > max_entries {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    let seq_dig = canonical_digest(&Value::Array(sequence.clone()))?;
    let proj_dig = canonical_digest(&message_projection(message))?;
    let nat_dig = canonical_digest(&Value::Array(native.clone()))?;
    if marker.get("sequence_digest").and_then(Value::as_str) != Some(seq_dig.as_str())
        || marker.get("projection_digest").and_then(Value::as_str) != Some(proj_dig.as_str())
        || marker.get("native_digest").and_then(Value::as_str) != Some(nat_dig.as_str())
    {
        return Err(replay_err("native_replay_projection_mismatch"));
    }

    let mut seen_items: HashSet<usize> = HashSet::new();
    let mut seen_calls: HashSet<usize> = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for reference in sequence {
        let Some(pair) = reference.as_array() else {
            return Err(replay_err("native_replay_projection_mismatch"));
        };
        if pair.len() != 2 || pair[1].is_boolean() {
            return Err(replay_err("native_replay_projection_mismatch"));
        }
        let Some(lane) = pair[0].as_str() else {
            return Err(replay_err("native_replay_projection_mismatch"));
        };
        let Some(idx_i) = pair[1].as_i64() else {
            return Err(replay_err("native_replay_projection_mismatch"));
        };
        if idx_i < 0 {
            return Err(replay_err("native_replay_projection_mismatch"));
        }
        let index = idx_i as usize;
        if lane == "call" {
            if index >= function_calls.len() || !seen_calls.insert(index) {
                return Err(replay_err("native_replay_projection_mismatch"));
            }
            out.push(function_calls[index].clone());
        } else if lane == "item" {
            if index >= native.len() || !seen_items.insert(index) {
                return Err(replay_err("native_replay_projection_mismatch"));
            }
            let item = &native[index];
            let Some(iobj) = item.as_object() else {
                return Err(replay_err("native_replay_projection_mismatch"));
            };
            let kind = iobj.get("type").and_then(Value::as_str).unwrap_or("");
            if omit_unencrypted_reasoning
                && kind == "reasoning"
                && iobj
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                continue;
            }
            if kind != "message" && !allowed_types.contains(kind) {
                return Err(replay_err("mandatory_continuity_unrepresentable"));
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
                continue;
            }
            out.push(item.clone());
        } else {
            return Err(replay_err("native_replay_projection_mismatch"));
        }
    }
    if seen_items.len() != native.len() || seen_calls.len() != function_calls.len() {
        return Err(replay_err("native_replay_projection_mismatch"));
    }
    Ok(Some(out))
}

fn retired_custom_order(
    message: &Map<String, Value>,
    kept_orig_indices: &HashSet<usize>,
) -> Vec<Value> {
    let stored = message
        .get("_responses_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let markers: Vec<Value> = stored
        .iter()
        .filter(|i| {
            i.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some(REPLAY_ORDER_TYPE)
        })
        .cloned()
        .collect();
    let has_custom = stored.iter().any(|i| {
        i.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some(CUSTOM_CALLS_TYPE)
    });
    if markers.is_empty() || !has_custom {
        return Vec::new();
    }
    if markers.len() != 1 {
        return markers;
    }
    let marker = &markers[0];
    let native_with_orig: Vec<(usize, Value)> = stored
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            !matches!(
                item.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str),
                Some(REPLAY_ORDER_TYPE | STATE_ORIGIN_TYPE | CUSTOM_CALLS_TYPE)
            )
        })
        .map(|(i, v)| (i, v.clone()))
        .collect();
    let allowed: HashSet<String> = native_with_orig
        .iter()
        .filter_map(|(_, item)| {
            item.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect();
    let call_count = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let dummy_calls = vec![json!({}); call_count];
    if custom_call_indices(message).is_err()
        || ordered_replay(message, &dummy_calls, &allowed, false).is_err()
    {
        return markers;
    }
    let mut indices: HashMap<usize, usize> = HashMap::new();
    for (native_idx, (orig_idx, _)) in native_with_orig.iter().enumerate() {
        if kept_orig_indices.contains(orig_idx) {
            let next_i = indices.len();
            indices.insert(native_idx, next_i);
        }
    }
    let Some(seq_arr) = marker
        .as_object()
        .and_then(|m| m.get("sequence"))
        .and_then(Value::as_array)
    else {
        return markers;
    };
    let mut new_seq: Vec<Value> = Vec::new();
    for entry in seq_arr {
        let Some(pair) = entry.as_array() else {
            return markers;
        };
        let Some(lane) = pair.first().and_then(Value::as_str) else {
            return markers;
        };
        let Some(idx) = pair.get(1).and_then(Value::as_u64).map(|x| x as usize) else {
            return markers;
        };
        if lane == "call" {
            new_seq.push(json!([lane, idx]));
        } else if let Some(&remapped) = indices.get(&idx) {
            new_seq.push(json!([lane, remapped]));
        }
    }
    let remaining: Vec<Value> = native_with_orig
        .into_iter()
        .enumerate()
        .filter(|(n_idx, _)| indices.contains_key(n_idx))
        .map(|(_, (_, item))| item)
        .collect();
    let seq_val = Value::Array(new_seq);
    let Ok(seq_dig) = canonical_digest(&seq_val) else {
        return markers;
    };
    let Ok(nat_dig) = canonical_digest(&Value::Array(remaining)) else {
        return markers;
    };
    let mut replacement = marker.as_object().cloned().unwrap_or_default();
    replacement.insert("sequence".into(), seq_val);
    replacement.insert("sequence_digest".into(), Value::String(seq_dig));
    replacement.insert("native_digest".into(), Value::String(nat_dig));
    vec![Value::Object(replacement)]
}

fn is_encrypted_reasoning(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    obj.get("type").and_then(Value::as_str) == Some("reasoning")
        && match obj.get("encrypted_content") {
            None | Some(Value::Null) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Bool(b)) => *b,
            _ => true,
        }
}

pub fn retire_foreign_lineage_state(messages: &[Value], lineage: &str) -> (usize, Vec<Value>) {
    if lineage.is_empty() {
        return (0, messages.to_vec());
    }
    let mut retired = 0usize;
    let mut out = messages.to_vec();
    for msg in &mut out {
        let Some(mobj) = msg.as_object_mut() else {
            continue;
        };
        let Some(items) = mobj
            .get("_responses_items")
            .and_then(Value::as_array)
            .cloned()
        else {
            continue;
        };
        let minted_lineage = items
            .iter()
            .rfind(|i| {
                is_state_origin_marker(i)
                    && i.as_object()
                        .and_then(|o| o.get("version"))
                        .and_then(Value::as_i64)
                        == Some(1)
            })
            .and_then(|m| m.as_object()?.get("lineage")?.as_str());
        let Some(ml) = minted_lineage else {
            continue;
        };
        if ml.is_empty() || ml == lineage {
            continue;
        }
        let mut kept_indices = HashSet::new();
        let mut kept_items = Vec::new();
        for (i, item) in items.iter().enumerate() {
            if !is_encrypted_reasoning(item) {
                kept_indices.insert(i);
                kept_items.push(item.clone());
            }
        }
        if kept_items.len() == items.len() {
            continue;
        }
        retired += items.len() - kept_items.len();
        let retained_order = retired_custom_order(mobj, &kept_indices);
        kept_items.retain(|item| {
            item.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                != Some(REPLAY_ORDER_TYPE)
        });
        kept_items.extend(retained_order);
        if !carries_encrypted_state(&kept_items) {
            kept_items.retain(|i| !is_state_origin_marker(i));
        }
        if kept_items.is_empty() {
            mobj.remove("_responses_items");
        } else {
            mobj.insert("_responses_items".into(), Value::Array(kept_items));
        }
    }
    (retired, out)
}

pub fn retire_rejected_reasoning_state(messages: &[Value]) -> (usize, Vec<Value>) {
    let mut retired = 0usize;
    let mut out = messages.to_vec();
    for msg in &mut out {
        let Some(mobj) = msg.as_object_mut() else {
            continue;
        };
        let Some(items) = mobj
            .get("_responses_items")
            .and_then(Value::as_array)
            .cloned()
        else {
            continue;
        };
        let mut kept_indices = HashSet::new();
        let mut kept_items = Vec::new();
        for (i, item) in items.iter().enumerate() {
            if !is_encrypted_reasoning(item) {
                kept_indices.insert(i);
                kept_items.push(item.clone());
            }
        }
        if kept_items.len() == items.len() {
            continue;
        }
        retired += items.len() - kept_items.len();
        let retained_order = retired_custom_order(mobj, &kept_indices);
        kept_items.retain(|item| {
            item.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                != Some(REPLAY_ORDER_TYPE)
        });
        kept_items.extend(retained_order);
        let any_encrypted = kept_items.iter().any(|item| {
            item.as_object()
                .and_then(|o| o.get("encrypted_content"))
                .is_some_and(|v| match v {
                    Value::Null => false,
                    Value::String(s) => !s.is_empty(),
                    Value::Bool(b) => *b,
                    _ => true,
                })
        });
        if !any_encrypted {
            kept_items.retain(|i| !is_state_origin_marker(i));
        }
        if kept_items.is_empty() {
            mobj.remove("_responses_items");
        } else {
            mobj.insert("_responses_items".into(), Value::Array(kept_items));
        }
    }
    (retired, out)
}
