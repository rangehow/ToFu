//! Dependency-free context section scanning, canonical hashing, and withdrawal
//! (`lib/llm_sanitize/context_sections.py`).

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::py_compat::{py_strip, sha256_hex};

/// Wrapper-independent canonical form of one managed context section.
pub fn canonical_section(block_id: &str, body: &str) -> String {
    format!("<!-- tofu-context:{block_id}:start -->\n{body}\n<!-- tofu-context:{block_id}:end -->")
}

/// 16-hex-char SHA-256 identity of one block's canonical section form.
pub fn block_content_hash(block_id: &str, text: &str) -> String {
    let full = sha256_hex(canonical_section(block_id, text).as_bytes());
    full[..16].to_owned()
}

/// Reduce one on-wire `tofu-context` span to its body text.
pub fn strip_to_body(span: &str) -> String {
    let trimmed = py_strip(span);
    let Some(rest) = trimmed.strip_prefix("<!-- tofu-context:") else {
        return span.to_owned();
    };
    let Some(start_marker_end) = rest.find(":start -->\n") else {
        return span.to_owned();
    };
    let id_part = &rest[..start_marker_end];
    if id_part.is_empty() || id_part.contains(':') || id_part.contains('\n') {
        return span.to_owned();
    }
    let after_start = &rest[start_marker_end + ":start -->\n".len()..];

    let mut search_from = 0usize;
    let mut found_inner: Option<&str> = None;
    while let Some(rel) = after_start[search_from..].find("\n<!-- tofu-context:") {
        let marker_pos = search_from + rel;
        let tail = &after_start[marker_pos + "\n<!-- tofu-context:".len()..];
        if let Some(end_idx) = tail.find(":end -->") {
            let end_id = &tail[..end_idx];
            if !end_id.is_empty() && !end_id.contains(':') && !end_id.contains('\n') {
                found_inner = Some(&after_start[..marker_pos]);
                break;
            }
        }
        search_from = marker_pos + 1;
    }
    let Some(inner) = found_inner else {
        return span.to_owned();
    };

    if let Some((after_rem, close_bracket)) = inner
        .strip_prefix("<system-reminder>\n[Context authority: ")
        .and_then(|s| s.find("]\n").map(|pos| (s, pos)))
    {
        let auth_part = &after_rem[..close_bracket];
        if !auth_part.is_empty() && !auth_part.contains(']') {
            let body_and_end = &after_rem[close_bracket + 2..];
            if let Some(end_rem) = body_and_end.rfind("\n</system-reminder>") {
                return body_and_end[..end_rem].to_owned();
            }
        }
    }
    if let Some((after_src, close_bracket)) = inner
        .strip_prefix("[source: ")
        .and_then(|s| s.find("]\n").map(|pos| (s, pos)))
    {
        let src_part = &after_src[..close_bracket];
        if !src_part.is_empty() && !src_part.contains(']') {
            return after_src[close_bracket + 2..].to_owned();
        }
    }
    inner.to_owned()
}

/// Scan every `<!-- tofu-context:<id>:start -->...<!-- tofu-context:<id>:end -->` span.
///
/// Offsets are returned in Python Unicode scalar indices (`char` counts).
pub fn scan_sections(text: &str) -> Vec<(String, String, String, usize, usize)> {
    const PREFIX: &str = "<!-- tofu-context:";
    const START_SUFFIX: &str = ":start -->";

    let mut rows = Vec::new();
    let mut byte_pos = 0usize;
    let mut char_pos = 0usize;

    while let Some(rel_start) = text[byte_pos..].find(PREFIX) {
        let start_byte = byte_pos + rel_start;
        let after_prefix = start_byte + PREFIX.len();
        let Some(rel_end_hdr) = text[after_prefix..].find(START_SUFFIX) else {
            break;
        };
        let raw_id = &text[after_prefix..after_prefix + rel_end_hdr];
        if raw_id.is_empty() || raw_id.contains(':') || raw_id.contains('\n') {
            char_pos += text[byte_pos..after_prefix].chars().count();
            byte_pos = after_prefix;
            continue;
        }
        let body_start = after_prefix + rel_end_hdr + START_SUFFIX.len();
        let end_tag = format!("<!-- tofu-context:{raw_id}:end -->");
        let Some(rel_close) = text[body_start..].find(&end_tag) else {
            char_pos += text[byte_pos..after_prefix].chars().count();
            byte_pos = after_prefix;
            continue;
        };
        let end_byte = body_start + rel_close + end_tag.len();
        char_pos += text[byte_pos..start_byte].chars().count();
        let start_char = char_pos;
        let span_str = &text[start_byte..end_byte];
        let end_char = start_char + span_str.chars().count();
        let block_id = py_strip(raw_id).to_owned();
        let digest = block_content_hash(&block_id, &strip_to_body(span_str));
        rows.push((raw_id.to_owned(), block_id, digest, start_char, end_char));
        char_pos = end_char;
        byte_pos = end_byte;
    }

    rows
}

/// Withdraw an owned section from a message carrier without mutating the input.
pub fn remove_managed_section(message: &Value, block_id: &str) -> Option<Value> {
    let obj = message.as_object()?;
    let metadata = obj
        .get("_contextBlocks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let siblings: Vec<Value> = metadata
        .iter()
        .filter(|row| row.get("id").and_then(Value::as_str) != Some(block_id))
        .cloned()
        .collect();
    if siblings.is_empty() {
        return None;
    }

    let content = obj.get("content");
    let parts: &[Value] = content
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        _ => {
            let mut buf = String::new();
            for part in parts {
                if let Some(t) = part
                    .as_object()
                    .and_then(|p| p.get("text"))
                    .and_then(Value::as_str)
                {
                    buf.push_str(t);
                }
            }
            buf
        }
    };

    let mut spans: Vec<(usize, String)> = Vec::with_capacity(siblings.len());
    for row in &siblings {
        let Some(sid) = row.get("id").and_then(Value::as_str) else {
            return Some(message.clone());
        };
        let start_tag = format!("<!-- tofu-context:{sid}:start -->");
        let end_tag = format!("<!-- tofu-context:{sid}:end -->");
        let Some(start_byte) = text.find(&start_tag) else {
            return Some(message.clone());
        };
        let search_from = start_byte + start_tag.len();
        let Some(rel_end) = text[search_from..].find(&end_tag) else {
            return Some(message.clone());
        };
        let end_byte = search_from + rel_end + end_tag.len();
        let start_char = text[..start_byte].chars().count();
        spans.push((start_char, text[start_byte..end_byte].to_owned()));
    }
    spans.sort();
    let kept_text = spans
        .into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join("\n");

    let kept_content = if matches!(content, Some(Value::String(_))) {
        Value::String(kept_text)
    } else {
        let mut new_parts = vec![json!({"type": "text", "text": kept_text})];
        for part in parts {
            let is_text_dict = part
                .as_object()
                .and_then(|p| p.get("text"))
                .is_some_and(Value::is_string);
            if !is_text_dict {
                new_parts.push(part.clone());
            }
        }
        Value::Array(new_parts)
    };

    let mut updated = obj.clone();
    updated.insert("content".to_owned(), kept_content);
    updated.insert("_contextBlocks".to_owned(), Value::Array(siblings));
    Some(Value::Object(updated))
}

pub fn op_canonical_section(payload: &Value) -> CoreUtilsResult<Value> {
    let block_id = payload
        .get("block_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("block_id must be a str"))?;
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("body must be a str"))?;
    Ok(Value::String(canonical_section(block_id, body)))
}

pub fn op_block_content_hash(payload: &Value) -> CoreUtilsResult<Value> {
    let block_id = payload
        .get("block_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("block_id must be a str"))?;
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("text must be a str"))?;
    Ok(Value::String(block_content_hash(block_id, text)))
}

pub fn op_strip_to_body(payload: &Value) -> CoreUtilsResult<Value> {
    let span = payload
        .get("span")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("span must be a str"))?;
    Ok(Value::String(strip_to_body(span)))
}

pub fn op_scan_sections(payload: &Value) -> CoreUtilsResult<Value> {
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("text must be a str"))?;
    let rows: Vec<Value> = scan_sections(text)
        .into_iter()
        .map(|(raw_id, block_id, digest, start, end)| json!([raw_id, block_id, digest, start, end]))
        .collect();
    Ok(Value::Array(rows))
}

pub fn op_remove_managed_section(payload: &Value) -> CoreUtilsResult<Value> {
    let message = payload
        .get("message")
        .ok_or_else(|| CoreUtilsError::type_error("message is required"))?;
    let block_id = payload
        .get("block_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("block_id must be a str"))?;
    Ok(remove_managed_section(message, block_id).unwrap_or(Value::Null))
}
