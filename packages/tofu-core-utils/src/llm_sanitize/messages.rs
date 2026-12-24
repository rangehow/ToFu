//! Structural message-list fixes (`packages/tofu-core-utils/src/llm_sanitize`).

use std::collections::HashMap;

use serde_json::{json, Map, Value};

#[cfg(test)]
use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::fields::{has_assistant_replay_field, SAME_ROLE_SEAM_HINT_FIELD};
use super::lineage::{merge_spans_into_map, SPAN_FIELD};
#[cfg(test)]
use super::py_compat::py_prefix;
use super::py_compat::{py_blank, py_str, py_truthy, without_key};
use super::text_blocks::{is_blank_text_block, normalize_text_blocks};

#[cfg(test)]
const SYNTHETIC_PAIR_PREFIXES: &[&str] = &[
    "<system-reminder>",
    "<swarm-update>",
    "<background-command",
    "<retained_user_messages",
    "<!-- tofu-context:",
];

#[cfg(test)]
const SYNTHETIC_PAIR_MARKERS: &[&str] = &[
    "[SYSTEM: TODO CONTINUATION REQUIRED]",
    "[Project Brain — autonomous dispatch]",
    "[PROJECT CO-PILOT MODE]",
    "[USER CONTEXT]",
    "[USER PREFERENCE PROFILE]",
    "[Peer message from",
];

#[cfg(test)]
const SYNTHETIC_FLAG_FIELDS: &[&str] = &[
    "_contextComposer",
    "_isMeta",
    "_isVuDirective",
    "_isObjectiveAnchor",
    SAME_ROLE_SEAM_HINT_FIELD,
];

const GHOST_PRESERVED_FIELDS: &[&str] = &[
    "tool_calls",
    "function_call",
    "reasoning_content",
    "reasoning_details",
    "thinking_signature",
    "_responses_items",
    "_anthropic_content_blocks",
];

/// Identify empty user/tool messages that require a non-empty placeholder.
pub fn find_empty_user_message_fixes(messages: &[Value]) -> (Vec<Value>, usize, usize) {
    let mut fixes = Vec::new();
    let mut fixed_user = 0usize;
    let mut fixed_tool = 0usize;

    for (idx, msg_val) in messages.iter().enumerate() {
        let Some(msg) = msg_val.as_object() else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "tool" {
            continue;
        }
        let is_empty = match msg.get("content") {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => py_blank(text),
            Some(Value::Array(blocks)) => {
                if blocks.is_empty() {
                    true
                } else {
                    let mut has_text = false;
                    let mut has_non_text = false;
                    for block in blocks {
                        let Some(bobj) = block.as_object() else {
                            has_non_text = true;
                            continue;
                        };
                        if bobj.get("type").and_then(Value::as_str) == Some("text") {
                            let is_nonblank = match bobj.get("text") {
                                Some(Value::String(t)) => !py_blank(t),
                                _ => false,
                            };
                            if is_nonblank {
                                has_text = true;
                            }
                        } else {
                            has_non_text = true;
                        }
                    }
                    !has_text && !has_non_text
                }
            }
            _ => false,
        };
        if !is_empty {
            continue;
        }
        let placeholder = if role == "tool" {
            "[empty tool result]"
        } else {
            "[empty message]"
        };
        if role == "user" {
            fixed_user += 1;
        } else {
            fixed_tool += 1;
        }
        fixes.push(json!({
            "index": idx,
            "role": role,
            "placeholder": placeholder,
        }));
    }

    (fixes, fixed_user, fixed_tool)
}

/// True when a tool-call assistant's `content` carries no text.
pub fn blank_tool_call_content(content: Option<&Value>) -> bool {
    match content {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => py_blank(text),
        Some(Value::Array(items)) => items.is_empty(),
        _ => false,
    }
}

/// Compute in-place mutations for `_strip_empty_text_blocks`.
pub fn plan_strip_empty_text_blocks(messages: &[Value]) -> (Vec<Value>, usize, Vec<String>) {
    let mut updates = Vec::new();
    let mut stripped = 0usize;
    let mut locations: Vec<String> = Vec::new();

    for (i, msg_val) in messages.iter().enumerate() {
        let Some(msg) = msg_val.as_object() else {
            continue;
        };
        let content = msg.get("content");
        if py_truthy(msg.get("tool_calls"))
            && msg.contains_key("content")
            && blank_tool_call_content(content)
        {
            updates.push(json!({
                "index": i,
                "action": "pop_content",
            }));
            continue;
        }
        let Some(Value::Array(blocks)) = content else {
            continue;
        };
        if blocks.is_empty() {
            continue;
        }

        let spans_slice = msg
            .get(SPAN_FIELD)
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty());
        let (kept, positions) = normalize_text_blocks(blocks, spans_slice.is_some());

        let updated_spans: Option<Vec<Value>> = spans_slice.map(|spans| {
            let pos_map: HashMap<usize, (usize, usize)> = positions
                .iter()
                .map(|&(old_idx, new_idx, offset)| (old_idx, (new_idx, offset)))
                .collect();
            spans
                .iter()
                .map(|span_val| {
                    let Some(span_obj) = span_val.as_object() else {
                        return span_val.clone();
                    };
                    let mut next = span_obj.clone();
                    let part = span_obj
                        .get("part")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    match part.and_then(|p| pos_map.get(&p).copied()) {
                        None => {
                            next.insert("spanHash".to_owned(), Value::String(String::new()));
                        }
                        Some((new_part, offset)) => {
                            let start =
                                span_obj.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let end =
                                span_obj.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
                            next.insert("part".to_owned(), json!(new_part));
                            next.insert("start".to_owned(), json!(start + offset));
                            next.insert("end".to_owned(), json!(end + offset));
                        }
                    }
                    Value::Object(next)
                })
                .collect()
        });

        let role_str = py_str(msg.get("role").unwrap_or(&Value::Null));
        for (j, block) in blocks.iter().enumerate() {
            if is_blank_text_block(block) {
                stripped += 1;
                if locations.len() < 8 {
                    locations.push(format!("#{i}/{role_str}/block{j}"));
                }
            }
        }

        if kept.len() == blocks.len() {
            if let Some(spans_out) = updated_spans {
                updates.push(json!({
                    "index": i,
                    "action": "spans_only",
                    "spans": spans_out,
                }));
            }
            continue;
        }

        let mut upd = Map::new();
        upd.insert("index".to_owned(), json!(i));
        if !kept.is_empty() {
            upd.insert("action".to_owned(), json!("set_content"));
            upd.insert("content".to_owned(), Value::Array(kept));
        } else if py_truthy(msg.get("tool_calls")) {
            upd.insert("action".to_owned(), json!("pop_content"));
        } else {
            upd.insert("action".to_owned(), json!("set_content"));
            upd.insert("content".to_owned(), Value::String(String::new()));
        }
        if let Some(spans_out) = updated_spans {
            upd.insert("spans".to_owned(), Value::Array(spans_out));
        }
        updates.push(Value::Object(upd));
    }

    (updates, stripped, locations)
}

/// True when an assistant message's `content` carries no visible payload.
pub fn is_ghost_content(content: Option<&Value>) -> bool {
    match content {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => py_blank(text),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                let Some(bobj) = block.as_object() else {
                    return false;
                };
                if bobj.get("type").and_then(Value::as_str) == Some("text") {
                    match bobj.get("text") {
                        None | Some(Value::Null) => {}
                        Some(Value::String(t)) => {
                            if !py_blank(t) {
                                return false;
                            }
                        }
                        Some(other) => {
                            if py_truthy(Some(other)) {
                                return false;
                            }
                        }
                    }
                } else {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

/// Full ghost-assistant check (matches `_drop_empty_assistant_messages._is_ghost`).
pub fn is_ghost_message(msg: &Value) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    if obj.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    if GHOST_PRESERVED_FIELDS
        .iter()
        .any(|key| py_truthy(obj.get(*key)))
    {
        return false;
    }
    is_ghost_content(obj.get("content"))
}

pub fn drop_empty_assistant_messages(messages: &[Value]) -> (Vec<Value>, usize) {
    let mut kept = Vec::with_capacity(messages.len());
    let mut dropped = 0usize;
    for msg in messages {
        if is_ghost_message(msg) {
            dropped += 1;
            continue;
        }
        kept.push(msg.clone());
    }
    (kept, dropped)
}

/// True when a message is a designed synthetic-context seam.
#[cfg(test)]
pub fn is_synthetic_context_msg(msg: &Value) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    if SYNTHETIC_FLAG_FIELDS
        .iter()
        .any(|key| py_truthy(obj.get(*key)))
    {
        return true;
    }
    let mut head = "";
    match obj.get("content") {
        Some(Value::String(s)) => {
            head = py_prefix(s, 400);
        }
        Some(Value::Array(blocks)) => {
            for blk in blocks.iter().take(4) {
                let Some(bobj) = blk.as_object() else {
                    continue;
                };
                if bobj.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(Value::String(t)) = bobj.get("text") else {
                    continue;
                };
                let prefix = py_prefix(t, 400);
                if !prefix.is_empty() {
                    head = prefix;
                    break;
                }
            }
        }
        _ => {}
    }
    if head.is_empty() {
        return false;
    }
    if SYNTHETIC_PAIR_PREFIXES
        .iter()
        .any(|prefix| head.starts_with(prefix))
    {
        return true;
    }
    SYNTHETIC_PAIR_MARKERS
        .iter()
        .any(|marker| head.contains(marker))
}

/// Return bounded structural shape evidence without exposing prompt text.
#[cfg(test)]
pub fn pair_content_shape(msg: &Map<String, Value>) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => format!("text_chars={}", s.chars().count()),
        Some(Value::Array(blocks)) => {
            let mut text_chars = 0usize;
            for blk in blocks {
                let Some(bobj) = blk.as_object() else {
                    continue;
                };
                if bobj.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                if let Some(Value::String(t)) = bobj.get("text") {
                    text_chars += t.chars().count();
                }
            }
            format!("blocks={},text_chars={text_chars}", blocks.len())
        }
        None | Some(Value::Null) => "content=none".to_owned(),
        Some(Value::Bool(_)) => "content_type=bool".to_owned(),
        Some(Value::Number(n)) => {
            if n.is_i64() || n.is_u64() {
                "content_type=int".to_owned()
            } else {
                "content_type=float".to_owned()
            }
        }
        Some(Value::Object(_)) => "content_type=dict".to_owned(),
    }
}

fn without_transient_hint(msg: &Value) -> Value {
    match msg.as_object() {
        Some(obj) if obj.contains_key(SAME_ROLE_SEAM_HINT_FIELD) => {
            Value::Object(without_key(obj, SAME_ROLE_SEAM_HINT_FIELD))
        }
        _ => msg.clone(),
    }
}

fn content_or_empty(msg: &Map<String, Value>) -> Value {
    match msg.get("content") {
        Some(v) if py_truthy(Some(v)) => v.clone(),
        _ => Value::String(String::new()),
    }
}

fn to_block_list(content: Value) -> Vec<Value> {
    match content {
        Value::Array(blocks) => blocks,
        Value::String(text) if text.is_empty() => Vec::new(),
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        other => vec![other],
    }
}

#[derive(Debug, Default)]
pub struct MergeResult {
    pub merged: Vec<Value>,
    #[cfg(test)]
    pub merge_count: usize,
    #[cfg(test)]
    pub expected: usize,
    #[cfg(test)]
    pub unexpected: Vec<String>,
    #[cfg(test)]
    pub merge_edges: Vec<Value>,
}

/// Merge consecutive same-role (`user`/`assistant`) messages and classify seams.
pub fn merge_consecutive_same_role(messages: &[Value]) -> MergeResult {
    if messages.is_empty() {
        return MergeResult::default();
    }
    if messages.len() < 2 {
        return MergeResult {
            merged: vec![without_transient_hint(&messages[0])],
            #[cfg(test)]
            merge_count: 0,
            #[cfg(test)]
            expected: 0,
            #[cfg(test)]
            unexpected: Vec::new(),
            #[cfg(test)]
            merge_edges: Vec::new(),
        };
    }

    let mut merged: Vec<Value> = Vec::with_capacity(messages.len());
    merged.push(without_transient_hint(&messages[0]));
    #[cfg(test)]
    let mut previous_original_synthetic = is_synthetic_context_msg(&messages[0]);
    #[cfg(test)]
    let mut merge_count = 0usize;
    #[cfg(test)]
    let mut expected = 0usize;
    #[cfg(test)]
    let mut unexpected: Vec<String> = Vec::new();
    #[cfg(test)]
    let mut merge_edges: Vec<Value> = Vec::new();

    #[allow(clippy::unused_enumerate_index)]
    for (_offset, msg_val) in messages[1..].iter().enumerate() {
        #[cfg(test)]
        let idx = _offset + 1;
        #[cfg(test)]
        let curr_synthetic = is_synthetic_context_msg(msg_val);
        let can_merge = match (
            merged.last().and_then(Value::as_object),
            msg_val.as_object(),
        ) {
            (Some(prev_obj), Some(curr_obj)) => {
                let role = curr_obj.get("role").and_then(Value::as_str).unwrap_or("");
                let prev_role = prev_obj.get("role").and_then(Value::as_str).unwrap_or("");
                role == prev_role
                    && (role == "user" || role == "assistant")
                    && curr_obj.get("name").unwrap_or(&Value::Null)
                        == prev_obj.get("name").unwrap_or(&Value::Null)
                    && !py_truthy(curr_obj.get("tool_calls"))
                    && !py_truthy(prev_obj.get("tool_calls"))
                    && !(role == "assistant"
                        && (has_assistant_replay_field(curr_obj)
                            || has_assistant_replay_field(prev_obj)))
            }
            _ => false,
        };

        if let Some(curr_obj) = msg_val.as_object().filter(|_| can_merge) {
            if let Some(Value::Object(prev_obj)) = merged.last_mut() {
                let lineage_left = content_or_empty(prev_obj);
                let lineage_right = content_or_empty(curr_obj);
                let combined = if lineage_left.is_array() || lineage_right.is_array() {
                    let mut blocks = to_block_list(lineage_left.clone());
                    blocks.extend(to_block_list(lineage_right.clone()));
                    Value::Array(blocks)
                } else {
                    let left_str = lineage_left.as_str().unwrap_or("");
                    let right_str = lineage_right.as_str().unwrap_or("");
                    let sep = if !left_str.is_empty() && !right_str.is_empty() {
                        "\n\n"
                    } else {
                        ""
                    };
                    Value::String(format!("{left_str}{sep}{right_str}"))
                };
                prev_obj.insert("content".to_owned(), combined);
                merge_spans_into_map(prev_obj, curr_obj, &lineage_left, &lineage_right);
            }
            #[cfg(test)]
            {
                let role = curr_obj.get("role").and_then(Value::as_str).unwrap_or("");
                merge_count += 1;
                let shape = pair_content_shape(curr_obj);
                merge_edges.push(json!({
                    "prev_idx": idx - 1,
                    "curr_idx": idx,
                    "role": role,
                    "shape": shape,
                }));
                if previous_original_synthetic || curr_synthetic {
                    expected += 1;
                } else if unexpected.len() < 6 {
                    unexpected.push(format!("#{idx}/{role} {shape}"));
                }
                previous_original_synthetic = curr_synthetic;
            }
        } else {
            merged.push(without_transient_hint(msg_val));
            #[cfg(test)]
            {
                previous_original_synthetic = curr_synthetic;
            }
        }
    }

    MergeResult {
        merged,
        #[cfg(test)]
        merge_count,
        #[cfg(test)]
        expected,
        #[cfg(test)]
        unexpected,
        #[cfg(test)]
        merge_edges,
    }
}

#[cfg(test)]
pub fn op_merge_consecutive_same_role(payload: &Value) -> CoreUtilsResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("messages must be a list"))?;
    let res = merge_consecutive_same_role(messages);
    Ok(json!({
        "messages": res.merged,
        "merge_count": res.merge_count,
        "expected": res.expected,
        "unexpected": res.unexpected,
        "merge_edges": res.merge_edges,
    }))
}
