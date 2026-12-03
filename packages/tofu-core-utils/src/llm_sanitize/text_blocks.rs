//! Provider-neutral text-block normalization (`lib/llm_sanitize/text_blocks.py`).

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::py_compat::{py_blank, py_truthy};

/// Identify provider-invalid blank text without accepting malformed text.
pub fn is_blank_text_block(block: &Value) -> bool {
    let Some(map) = block.as_object() else {
        return false;
    };
    if map.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    match map.get("text") {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => py_blank(text),
        Some(other) => !py_truthy(Some(other)),
    }
}

/// True for a plain `{"type": "text", "text": <str>}` block with no extra keys.
pub fn is_plain_text_block(block: &Value) -> bool {
    match block.as_object() {
        Some(map) => {
            map.len() == 2
                && map.get("type").and_then(Value::as_str) == Some("text")
                && map.get("text").is_some_and(Value::is_string)
        }
        None => false,
    }
}

/// Return valid blocks, preserving exact whitespace beside compatible text.
///
/// When `track_positions` is true, also returns `(old_index, new_index, char_offset)`
/// for every retained block so callers can update lineage spans.
pub fn normalize_text_blocks(
    blocks: &[Value],
    track_positions: bool,
) -> (Vec<Value>, Vec<(usize, usize, usize)>) {
    let mut out: Vec<Value> = Vec::with_capacity(blocks.len());
    let mut pending: Vec<String> = Vec::new();
    let mut previous_plain_text = false;
    let mut positions: Vec<(usize, usize, usize)> = if track_positions {
        Vec::with_capacity(blocks.len())
    } else {
        Vec::new()
    };

    let fold_left = |out: &mut Vec<Value>, pending: &mut Vec<String>, previous_plain: bool| {
        if !pending.is_empty() && previous_plain {
            if let Some(Value::Object(last)) = out.last_mut() {
                let existing = last.get("text").and_then(Value::as_str).unwrap_or("");
                let mut combined = String::with_capacity(
                    existing.len() + pending.iter().map(String::len).sum::<usize>(),
                );
                combined.push_str(existing);
                for sep in pending.iter() {
                    combined.push_str(sep);
                }
                last.insert("text".to_owned(), Value::String(combined));
            }
        }
        pending.clear();
    };

    for (index, block) in blocks.iter().enumerate() {
        if !is_plain_text_block(block) {
            fold_left(&mut out, &mut pending, previous_plain_text);
            previous_plain_text = false;
            if !is_blank_text_block(block) {
                if track_positions {
                    positions.push((index, out.len(), 0));
                }
                out.push(block.clone());
            }
            continue;
        }

        let text = block["text"].as_str().unwrap_or("");
        if py_blank(text) {
            if !text.is_empty() {
                pending.push(text.to_owned());
            }
            continue;
        }

        let mut offset = 0usize;
        let mut emitted = block.clone();
        if previous_plain_text {
            fold_left(&mut out, &mut pending, previous_plain_text);
        } else if !pending.is_empty() {
            let prefix = pending.concat();
            offset = prefix.chars().count();
            if let Some(map) = emitted.as_object_mut() {
                map.insert("text".to_owned(), Value::String(format!("{prefix}{text}")));
            }
            pending.clear();
        }
        if track_positions {
            positions.push((index, out.len(), offset));
        }
        out.push(emitted);
        previous_plain_text = true;
    }

    fold_left(&mut out, &mut pending, previous_plain_text);
    (out, positions)
}

pub fn op_is_blank_text_block(payload: &Value) -> CoreUtilsResult<Value> {
    let block = payload.get("block").unwrap_or(&Value::Null);
    Ok(Value::Bool(is_blank_text_block(block)))
}

pub fn op_normalize_text_blocks(payload: &Value) -> CoreUtilsResult<Value> {
    let blocks = payload
        .get("blocks")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("blocks must be a list"))?;
    let track_positions = payload
        .get("track_positions")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (normalized, positions) = normalize_text_blocks(blocks, track_positions);
    let pos_json: Vec<Value> = positions
        .into_iter()
        .map(|(old_idx, new_idx, offset)| json!([old_idx, new_idx, offset]))
        .collect();
    Ok(json!({
        "blocks": normalized,
        "positions": pos_json,
    }))
}
