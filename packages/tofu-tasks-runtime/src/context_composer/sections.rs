//! Wrapper-independent context section scanning, hashing, and withdrawal.

use serde_json::{Map, Value};

use crate::crypto::sha256_hex;

pub const SYSTEM_PLACEMENT_IDS: [&str; 4] = [
    "platform_static",
    "ui_nav_directory",
    "parallel_execution",
    "delegate_mode",
];

#[derive(Debug, Clone)]
pub struct ScannedSection {
    pub raw_id: String,
    pub id: String,
    pub content_hash: String,
    /// Character (Unicode scalar) start offset matching Python `re.Match.start()`.
    pub start_char: usize,
    /// Character (Unicode scalar) end offset matching Python `re.Match.end()`.
    pub end_char: usize,
    /// UTF-8 byte start offset in the scanned `&str`.
    pub start_byte: usize,
    /// UTF-8 byte end offset in the scanned `&str`.
    pub end_byte: usize,
}

pub fn canonical_section(block_id: &str, body: &str) -> String {
    format!("<!-- tofu-context:{block_id}:start -->\n{body}\n<!-- tofu-context:{block_id}:end -->")
}

pub fn block_content_hash(block_id: &str, text: &str) -> String {
    let full = sha256_hex(canonical_section(block_id, text).as_bytes());
    full[..16].to_string()
}

/// Mirror `lib.llm_sanitize.context_sections._strip_to_body`.
pub fn strip_to_body(span: &str) -> String {
    let trimmed = span.trim();
    let Some(rest) = trimmed.strip_prefix("<!-- tofu-context:") else {
        return span.to_string();
    };
    let Some(start_marker_end) = rest.find(":start -->\n") else {
        return span.to_string();
    };
    let id_part = &rest[..start_marker_end];
    if id_part.is_empty() || id_part.contains(':') || id_part.contains('\n') {
        return span.to_string();
    }
    let after_start = &rest[start_marker_end + ":start -->\n".len()..];
    // Find first `\n<!-- tofu-context:<non-colon-non-nl>:end -->` matching non-greedy `.*?`.
    let mut search_from = 0;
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
        return span.to_string();
    };
    if let Some(after_rem) = inner.strip_prefix("<system-reminder>\n[Context authority: ") {
        if let Some(close_bracket) = after_rem.find("]\n") {
            let auth_part = &after_rem[..close_bracket];
            if !auth_part.contains(']') {
                let body_and_end = &after_rem[close_bracket + 2..];
                if let Some(end_rem) = body_and_end.rfind("\n</system-reminder>") {
                    return body_and_end[..end_rem].to_string();
                }
            }
        }
    }
    if let Some(after_src) = inner.strip_prefix("[source: ") {
        if let Some(close_bracket) = after_src.find("]\n") {
            let src_part = &after_src[..close_bracket];
            if !src_part.contains(']') {
                return after_src[close_bracket + 2..].to_string();
            }
        }
    }
    inner.to_string()
}

/// Exact non-backtracking scanner matching `<!-- tofu-context:([^:\n]+):start -->.*?<!-- tofu-context:\1:end -->`.
pub fn scan_text_sections(text: &str) -> Vec<ScannedSection> {
    let mut out = Vec::new();
    let mut byte_pos = 0;
    let mut char_pos = 0;
    const PREFIX: &str = "<!-- tofu-context:";
    const START_SUFFIX: &str = ":start -->";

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
        let span_chars = span_str.chars().count();
        let end_char = start_char + span_chars;
        let id = raw_id.trim().to_string();
        let digest = block_content_hash(&id, &strip_to_body(span_str));
        out.push(ScannedSection {
            raw_id: raw_id.to_string(),
            id,
            content_hash: digest,
            start_char,
            end_char,
            start_byte,
            end_byte,
        });
        char_pos = end_char;
        byte_pos = end_byte;
    }
    out
}

pub fn content_sections(content: Option<&Value>) -> Vec<(usize, ScannedSection)> {
    let mut out = Vec::new();
    let Some(c) = content else {
        return out;
    };
    match c {
        Value::String(s) => {
            for sec in scan_text_sections(s) {
                out.push((0, sec));
            }
        }
        Value::Array(parts) => {
            for (idx, part) in parts.iter().enumerate() {
                let text = match part {
                    Value::Object(obj) => obj.get("text").and_then(Value::as_str),
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                };
                if let Some(t) = text {
                    for sec in scan_text_sections(t) {
                        out.push((idx, sec));
                    }
                }
            }
        }
        _ => {}
    }
    out
}

pub fn managed_block_hashes(messages: &[Value]) -> Map<String, Value> {
    let mut latest = Map::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let owned = obj
            .get("_contextComposer")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !owned {
            continue;
        }
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        for (_part, sec) in content_sections(obj.get("content")) {
            if SYSTEM_PLACEMENT_IDS.contains(&sec.id.as_str()) && role != "system" {
                continue;
            }
            latest.insert(sec.id, Value::String(sec.content_hash));
        }
    }
    latest
}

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
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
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
        _ => String::new(),
    };

    let mut spans: Vec<(usize, String)> = Vec::new();
    for row in &siblings {
        let sid = row.get("id").and_then(Value::as_str).unwrap_or("");
        let start_tag = format!("<!-- tofu-context:{sid}:start -->");
        let end_tag = format!("<!-- tofu-context:{sid}:end -->");
        let Some(start) = text.find(&start_tag) else {
            return Some(message.clone());
        };
        let search_from = start + start_tag.len();
        let Some(rel_end) = text[search_from..].find(&end_tag) else {
            return Some(message.clone());
        };
        let end = search_from + rel_end + end_tag.len();
        spans.push((start, text[start..end].to_string()));
    }
    spans.sort_by_key(|(start, _)| *start);
    let kept_text: String = spans
        .into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join("\n");

    let kept_content = match content {
        Some(Value::String(_)) => Value::String(kept_text),
        Some(Value::Array(parts)) => {
            let mut new_parts = vec![serde_json::json!({ "type": "text", "text": kept_text })];
            for part in parts {
                let is_text = part
                    .as_object()
                    .and_then(|p| p.get("text"))
                    .is_some_and(Value::is_string);
                if !is_text {
                    new_parts.push(part.clone());
                }
            }
            Value::Array(new_parts)
        }
        _ => Value::String(kept_text),
    };
    let mut updated = obj.clone();
    updated.insert("content".into(), kept_content);
    updated.insert("_contextBlocks".into(), Value::Array(siblings));
    Some(Value::Object(updated))
}
