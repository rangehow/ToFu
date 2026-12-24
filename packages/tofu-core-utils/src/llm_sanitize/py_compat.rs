//! Python 3.12 compatibility helpers for `llm_sanitize`.
//!
//! Covers exact CPython `str.isspace()`, Unicode scalar slicing, Python
//! truthiness, `json.dumps(..., ensure_ascii=False)` formatting, SHA-256,
//! and pure-Rust FIPS 180-4 SHA-1.

use crate::pycompat::py_strip;
#[cfg(test)]
pub use crate::pyjson::py_prefix;
pub use crate::pyjson::{dumps_spaced, dumps_spaced_sorted, py_blank, without as without_key};
use serde_json::Value;

/// Exact Python `text[start:end]` when `0 <= start <= end <= len(text)` (in chars).
#[cfg(test)]
pub fn py_char_slice(text: &str, start: usize, end: usize) -> Option<&str> {
    if start > end {
        return None;
    }
    let mut start_byte = None;
    let mut end_byte = None;
    let mut count = 0usize;
    for (byte_idx, _) in text.char_indices() {
        if count == start {
            start_byte = Some(byte_idx);
        }
        if count == end {
            end_byte = Some(byte_idx);
            break;
        }
        count += 1;
    }
    if count == start && start_byte.is_none() {
        start_byte = Some(text.len());
    }
    if count == end && end_byte.is_none() {
        end_byte = Some(text.len());
    }
    match (start_byte, end_byte) {
        (Some(s), Some(e)) if s <= e => Some(&text[s..e]),
        _ => None,
    }
}

/// Exact Python truthiness for JSON values.
pub use tofu_contracts::py_compat::py_truthy_opt as py_truthy;

/// Python `str(value)` conversion for JSON scalar/container values.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        Value::Number(n) => n.to_string(),
        other => dumps_spaced(other),
    }
}

/// Python `str(value or '').strip()` matching `_toolcalls._repair_adjacent_tool_runs`.
pub fn py_str_or_empty_stripped(value: Option<&Value>) -> String {
    match value {
        Some(v) if py_truthy(Some(v)) => py_strip(&py_str(v)).to_owned(),
        _ => String::new(),
    }
}

/// Pure-Rust FIPS 180-4 SHA-1 lowercase hex digest of `data`.
pub fn sha1_hex(data: &[u8]) -> String {
    use sha1::Digest;
    format!("{:x}", sha1::Sha1::digest(data))
}
