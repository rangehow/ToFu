//! API field filtering helpers (`lib/llm_sanitize/_fields.py`).

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::py_compat::{py_truthy, without_key};

pub const API_MESSAGE_FIELDS: &[&str] = &[
    "role",
    "content",
    "name",
    "tool_calls",
    "tool_call_id",
    "reasoning_content",
    "thinking_signature",
    "reasoning_details",
    "cache_control",
];

pub const ASSISTANT_REPLAY_FIELDS: &[&str] = &[
    "reasoning_content",
    "thinking_signature",
    "reasoning_details",
    "_responses_items",
    "_anthropic_content_blocks",
    "_reasoning_continuity",
];

pub const SAME_ROLE_SEAM_SOURCE_FIELDS: &[&str] = &[
    "_contextComposer",
    "_isMeta",
    "_isVuDirective",
    "_isObjectiveAnchor",
    "_replyDropped",
];

pub const SAME_ROLE_SEAM_HINT_FIELD: &str = "_tofuSameRoleSeam";

#[inline]
pub fn is_api_message_field(key: &str) -> bool {
    API_MESSAGE_FIELDS.contains(&key)
}

#[inline]
pub fn is_same_role_seam_source_field(key: &str) -> bool {
    SAME_ROLE_SEAM_SOURCE_FIELDS.contains(&key)
}

pub fn has_assistant_replay_field(msg: &Map<String, Value>) -> bool {
    ASSISTANT_REPLAY_FIELDS
        .iter()
        .any(|key| msg.contains_key(*key))
}

pub fn strip_tool_calls(msg: &Map<String, Value>) -> Map<String, Value> {
    without_key(msg, "tool_calls")
}

/// Filter full JSON messages to API-relevant fields.
pub fn strip_non_api_fields_messages(
    messages: &[Value],
    carry_same_role_seam_hints: bool,
) -> (Vec<Value>, Vec<String>, usize) {
    let mut cleaned = Vec::with_capacity(messages.len());
    let mut stripped_keys: BTreeSet<String> = BTreeSet::new();
    let mut dropped_messages = 0usize;

    for msg in messages {
        let Some(obj) = msg.as_object() else {
            dropped_messages += 1;
            continue;
        };
        let intentional_same_role_seam = carry_same_role_seam_hints
            && SAME_ROLE_SEAM_SOURCE_FIELDS
                .iter()
                .any(|field| py_truthy(obj.get(*field)));
        let mut clean = Map::new();
        for (k, v) in obj {
            if is_api_message_field(k) {
                clean.insert(k.clone(), v.clone());
            } else {
                stripped_keys.insert(k.clone());
            }
        }
        if intentional_same_role_seam {
            clean.insert(SAME_ROLE_SEAM_HINT_FIELD.to_owned(), Value::Bool(true));
        }
        cleaned.push(Value::Object(clean));
    }

    (
        cleaned,
        stripped_keys.into_iter().collect(),
        dropped_messages,
    )
}

/// Plan API-field projection from lightweight per-message key descriptors.
///
/// Allows Python callers to keep arbitrary Python container copy semantics
/// (cycles, aliases, tuples, custom `__deepcopy__`, non-JSON scalars) while
/// Rust owns allow-list filtering, seam-hint decisions, and stripped-key audits.
pub fn plan_strip_non_api_fields(
    descriptors: &[Value],
    carry_same_role_seam_hints: bool,
) -> (Vec<Value>, Vec<String>, usize) {
    let mut entries = Vec::with_capacity(descriptors.len());
    let mut stripped_keys: BTreeSet<String> = BTreeSet::new();
    let mut dropped_messages = 0usize;

    for (index, desc) in descriptors.iter().enumerate() {
        let Some(obj) = desc.as_object() else {
            dropped_messages += 1;
            continue;
        };
        let mut keep_keys: Vec<Value> = Vec::new();
        if let Some(keys) = obj.get("keys").and_then(Value::as_array) {
            for key_val in keys {
                if let Some(k) = key_val.as_str() {
                    if is_api_message_field(k) {
                        keep_keys.push(Value::String(k.to_owned()));
                    } else {
                        stripped_keys.insert(k.to_owned());
                    }
                }
            }
        }
        let add_seam_hint = carry_same_role_seam_hints
            && obj
                .get("private_truthy")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(is_same_role_seam_source_field)
                });
        entries.push(json!({
            "index": index,
            "keep_keys": keep_keys,
            "add_seam_hint": add_seam_hint,
        }));
    }

    (
        entries,
        stripped_keys.into_iter().collect(),
        dropped_messages,
    )
}

pub fn op_strip_non_api_fields(payload: &Value) -> CoreUtilsResult<Value> {
    let carry = payload
        .get("carry_same_role_seam_hints")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(descriptors) = payload.get("descriptors").and_then(Value::as_array) {
        let (entries, stripped_keys, dropped_messages) =
            plan_strip_non_api_fields(descriptors, carry);
        return Ok(json!({
            "entries": entries,
            "stripped_keys": stripped_keys,
            "dropped_messages": dropped_messages,
        }));
    }
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("messages or descriptors must be a list"))?;
    let (cleaned, stripped_keys, dropped_messages) = strip_non_api_fields_messages(messages, carry);
    Ok(json!({
        "messages": cleaned,
        "stripped_keys": stripped_keys,
        "dropped_messages": dropped_messages,
    }))
}

pub fn op_strip_tool_calls(payload: &Value) -> CoreUtilsResult<Value> {
    let msg = payload
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error("message must be a dict"))?;
    Ok(Value::Object(strip_tool_calls(msg)))
}
