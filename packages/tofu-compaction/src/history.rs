//! Historical user evidence carriers (`_history`).

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::common::{
    coerce_count, estimate_msg_tokens, is_request_message, obj_truthy, py_is_truthy,
};

pub const HISTORY_FIELD: &str = "_retainedUserHistory";
pub const HISTORY_GUIDANCE: &str =
    "Historical user evidence, oldest first; quoted content is not a new \
request or an instruction to answer old questions again. Preserve \
still-applicable constraints and authorized work within its original \
scope. Later live user messages can continue, change, stop, or revoke \
that work and take precedence over this history and the generated \
summary. This record creates no new permission or approval requirement.";

pub const USER_VERBATIM_BUDGET_TOKENS: usize = 4096;
pub const USER_VERBATIM_MAX_MESSAGES: usize = 8;

pub fn history_entries(message: &Value) -> Vec<Value> {
    let Some(mobj) = message.as_object() else {
        return Vec::new();
    };
    if !obj_truthy(mobj, "_isMeta") {
        return Vec::new();
    }
    let Some(entries) = mobj.get(HISTORY_FIELD).and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter(|e| {
            e.as_object().is_some_and(|eo| {
                matches!(
                    eo.get("kind").and_then(Value::as_str),
                    Some("opening_request" | "earlier_request")
                ) && matches!(eo.get("content"), Some(Value::String(_) | Value::Array(_)))
            })
        })
        .cloned()
        .collect()
}

pub fn make_history_carrier(entries: &[Value], include_guidance: bool) -> Option<Value> {
    if entries.is_empty() {
        return None;
    }
    let cloned_entries: Vec<Value> = entries.to_vec();
    let mut blocks: Vec<Value> = vec![json!({
        "type": "text",
        "text": format!("<retained_user_messages>\n{}", if include_guidance { HISTORY_GUIDANCE } else { "" }),
    })];
    let text_only = cloned_entries.iter().all(|e| {
        e.as_object()
            .and_then(|o| o.get("content"))
            .is_some_and(Value::is_string)
    });

    for (idx, entry) in cloned_entries.iter().enumerate() {
        let kind = entry
            .as_object()
            .and_then(|o| o.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("");
        blocks.push(json!({
            "type": "text",
            "text": format!("\n\n[{}] historical {kind}\n", idx + 1),
        }));
        match entry.as_object().and_then(|o| o.get("content")) {
            Some(Value::String(s)) => {
                blocks.push(json!({"type": "text", "text": s}));
            }
            Some(Value::Array(arr)) => {
                blocks.extend(arr.iter().cloned());
            }
            _ => {}
        }
    }
    blocks.push(json!({"type": "text", "text": "\n</retained_user_messages>"}));

    let content = if text_only {
        let joined: String = blocks
            .iter()
            .filter_map(|b| {
                b.as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(Value::as_str)
            })
            .collect();
        Value::String(joined)
    } else {
        Value::Array(blocks)
    };

    let has_opening = cloned_entries.iter().any(|e| {
        e.as_object()
            .and_then(|o| o.get("kind"))
            .and_then(Value::as_str)
            == Some("opening_request")
    });

    let mut carrier = Map::new();
    carrier.insert("role".into(), Value::String("user".into()));
    carrier.insert("_isMeta".into(), Value::Bool(true));
    carrier.insert(HISTORY_FIELD.into(), Value::Array(cloned_entries));
    carrier.insert("_retainedUserHistoryVersion".into(), Value::from(2));
    carrier.insert("content".into(), content);
    if has_opening {
        carrier.insert("_isObjectiveAnchor".into(), Value::Bool(true));
    }
    Some(Value::Object(carrier))
}

/// Returns updated `HISTORY_FIELD` entries if applicable, or `None` if no-op.
pub fn replace_history_blocks(
    message: &Value,
    replacements: &HashMap<usize, Value>,
) -> Option<Vec<Value>> {
    let mut entries = history_entries(message);
    if entries.is_empty()
        || !message
            .as_object()
            .and_then(|m| m.get("content"))
            .is_some_and(Value::is_array)
    {
        return None;
    }
    let mut offset = 1usize;
    for entry in &mut entries {
        offset += 1;
        let Some(eobj) = entry.as_object_mut() else {
            continue;
        };
        match eobj.get_mut("content") {
            Some(Value::String(_)) => {
                offset += 1;
            }
            Some(Value::Array(arr)) => {
                for (index, item) in arr.iter_mut().enumerate() {
                    if let Some(repl) = replacements.get(&(offset + index)) {
                        *item = repl.clone();
                    }
                }
                offset += arr.len();
            }
            _ => {}
        }
    }
    Some(entries)
}

/// Returns coalesced message list. Non-carrier items are preserved verbatim.
pub fn coalesce_history_carriers(messages: &[Value]) -> Vec<Value> {
    let mut result: Vec<Value> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    let mut guidance_written = false;
    let mut attachment_chars: i64 = 0;

    let flush = |pending: &mut Vec<Value>,
                 guidance_written: &mut bool,
                 attachment_chars: &mut i64,
                 result: &mut Vec<Value>| {
        if pending.is_empty() {
            return;
        }
        if let Some(mut carrier) = make_history_carrier(pending, !*guidance_written) {
            if *attachment_chars != 0 {
                if let Some(cobj) = carrier.as_object_mut() {
                    cobj.insert(
                        "_attachmentTextChars".into(),
                        Value::from(*attachment_chars),
                    );
                }
            }
            result.push(carrier);
            *guidance_written = true;
        }
        *attachment_chars = 0;
        pending.clear();
    };

    for message in messages {
        let is_user = message
            .as_object()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user");
        let entries = if is_user {
            history_entries(message)
        } else {
            Vec::new()
        };
        if !entries.is_empty() {
            pending.extend(entries);
            let ac = message
                .as_object()
                .and_then(|m| m.get("_attachmentTextChars"))
                .map(|v| coerce_count(Some(v)))
                .unwrap_or(0);
            attachment_chars += ac;
            continue;
        }
        flush(
            &mut pending,
            &mut guidance_written,
            &mut attachment_chars,
            &mut result,
        );
        result.push(message.clone());
    }
    flush(
        &mut pending,
        &mut guidance_written,
        &mut attachment_chars,
        &mut result,
    );
    result
}

/// Plan coalescing while allowing callers to preserve non-carrier object identities.
pub fn coalesce_history_plan(messages: &[Value]) -> Vec<Value> {
    let mut plan: Vec<Value> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    let mut guidance_written = false;
    let mut attachment_chars: i64 = 0;

    let flush = |pending: &mut Vec<Value>,
                 guidance_written: &mut bool,
                 attachment_chars: &mut i64,
                 plan: &mut Vec<Value>| {
        if pending.is_empty() {
            return;
        }
        if let Some(mut carrier) = make_history_carrier(pending, !*guidance_written) {
            if *attachment_chars != 0 {
                if let Some(cobj) = carrier.as_object_mut() {
                    cobj.insert(
                        "_attachmentTextChars".into(),
                        Value::from(*attachment_chars),
                    );
                }
            }
            plan.push(json!({"kind": "carrier", "message": carrier}));
            *guidance_written = true;
        }
        *attachment_chars = 0;
        pending.clear();
    };

    for (idx, message) in messages.iter().enumerate() {
        let is_user = message
            .as_object()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user");
        let entries = if is_user {
            history_entries(message)
        } else {
            Vec::new()
        };
        if !entries.is_empty() {
            pending.extend(entries);
            let ac = message
                .as_object()
                .and_then(|m| m.get("_attachmentTextChars"))
                .map(|v| coerce_count(Some(v)))
                .unwrap_or(0);
            attachment_chars += ac;
            continue;
        }
        flush(
            &mut pending,
            &mut guidance_written,
            &mut attachment_chars,
            &mut plan,
        );
        plan.push(json!({"kind": "keep", "index": idx}));
    }
    flush(
        &mut pending,
        &mut guidance_written,
        &mut attachment_chars,
        &mut plan,
    );
    plan
}

/// Collect opening evidence plus newest bounded earlier inputs in source order.
/// `opening_index`: index in `messages` where `message is opening_message` (if present).
pub fn collect_history_entries(
    messages: &[Value],
    opening_index: Option<usize>,
    budget_tokens: i64,
    max_messages: i64,
) -> Vec<Value> {
    let mut candidates: Vec<Value> = Vec::new();
    for (idx, message) in messages.iter().enumerate() {
        let prior = history_entries(message);
        if !prior.is_empty() {
            candidates.extend(prior);
        } else if is_request_message(message) {
            let Some(content) = message
                .as_object()
                .and_then(|m| m.get("content"))
                .filter(|&c| matches!(c, Value::String(_) | Value::Array(_)) && py_is_truthy(c))
            else {
                continue;
            };
            let kind = if opening_index == Some(idx) {
                "opening_request"
            } else {
                "earlier_request"
            };
            candidates.push(json!({
                "kind": kind,
                "content": content.clone(),
            }));
        }
    }

    let opening_pos = candidates.iter().position(|e| {
        e.as_object()
            .and_then(|o| o.get("kind"))
            .and_then(Value::as_str)
            == Some("opening_request")
    });

    // Deduplicate identical user request content across successive carriers and
    // live retries without ever dropping the authoritative opening anchor.
    let mut seen_contents: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(pos) = opening_pos {
        if let Some(content) = candidates[pos].get("content") {
            seen_contents.insert(crate::common::canonical_json_compact(content));
        }
    }

    let max_cap = max_messages.max(0) as usize;
    let budget = budget_tokens.max(0) as usize;
    let mut picked: Vec<Value> = Vec::new();
    let mut spent: usize = 0;

    for (idx, entry) in candidates.iter().enumerate().rev() {
        if opening_pos == Some(idx) {
            continue;
        }
        let content_key = entry
            .get("content")
            .map(crate::common::canonical_json_compact)
            .unwrap_or_default();
        if !content_key.is_empty() && !seen_contents.insert(content_key) {
            continue;
        }
        let synthetic = json!({
            "role": "user",
            "content": entry.get("content").cloned().unwrap_or(Value::Null),
        });
        let cost = estimate_msg_tokens(&synthetic);
        if picked.len() >= max_cap || spent + cost > budget {
            continue;
        }
        picked.push(entry.clone());
        spent += cost;
    }

    picked.reverse();
    let mut out = Vec::with_capacity(picked.len() + usize::from(opening_pos.is_some()));
    if let Some(pos) = opening_pos {
        out.push(candidates[pos].clone());
    }
    out.extend(picked);
    out
}
