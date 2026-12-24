//! Text, path, canonical JSON, and digest helpers shared across Turn lifecycle
//! and conversation domain modules.

use serde_json::Value;
use sha1::{Digest as Sha1Digest, Sha1};

/// Python `str.splitlines` boundaries, including the Unicode separators.
pub fn is_line_boundary(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Split lines using Python `str.splitlines()` boundaries.
pub fn split_lines(value: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = value.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !is_line_boundary(c) {
            continue;
        }
        lines.push(&value[start..index]);
        if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            start = index + 2;
        } else {
            start = index + c.len_utf8();
        }
    }
    if start < value.len() {
        lines.push(&value[start..]);
    }
    lines
}

/// First non-empty stripped line of a Turn content, bounded to 160 characters.
pub fn later_turn_preview(content: &str) -> String {
    for line in split_lines(content) {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(160).collect();
        }
    }
    String::new()
}

/// Collapse Python whitespace (`' '.join(text.split())`).
pub fn collapse_ws(text: &str) -> String {
    let mut out = String::new();
    for (idx, part) in text.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// Collapse whitespace and truncate to `limit` characters with `…` if longer.
pub fn clip_text(text: &str, limit: usize) -> String {
    let normalized = collapse_ws(text);
    let count = normalized.chars().count();
    if count <= limit {
        normalized
    } else if limit == 0 {
        String::new()
    } else {
        let mut s: String = normalized.chars().take(limit - 1).collect();
        s.push('\u{2026}');
        s
    }
}

/// Truncate raw text to `limit` characters with `…` if longer.
pub fn clip_body(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        text.to_owned()
    } else if limit == 0 {
        String::new()
    } else {
        let mut s: String = text.chars().take(limit - 1).collect();
        s.push('\u{2026}');
        s
    }
}

/// First line of stripped text, truncated to `limit` characters (mirrors `project_brain._first_line`).
pub fn first_line(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let first = split_lines(trimmed).into_iter().next().unwrap_or("").trim();
    first.chars().take(limit).collect()
}

/// Trim text to at most `max_bytes` UTF-8 bytes on a char boundary, right-stripped.
pub fn bounded_utf8(text: &str, max_bytes: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_owned()
}

/// Strip trailing `/` and `\` separators exactly as the browser project key does.
pub use tofu_bytes_util::normalize_project_path;

/// Return the path-free 16-character SHA-1 routing key for project push.
pub fn project_channel_key(project_path: &str) -> String {
    let normalized = normalize_project_path(project_path);
    if normalized.is_empty() {
        return String::new();
    }
    let mut hasher = Sha1::new();
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let hex = hex_lower(&digest);
    hex[..16].to_owned()
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub use tofu_bytes_util::sha256_hex;

/// Format JSON identically to Python's `json.dumps` so SHA-256 digests match byte-for-byte.
pub fn py_json_dumps(value: &Value, sort_keys: bool, compact: bool, ensure_ascii: bool) -> String {
    tofu_contracts::py_compat::py_json_dumps(value, sort_keys, ensure_ascii, compact)
}

/// Format Python-like `repr` for a string (`'...'` or `"..."` when containing single quotes only).
pub fn py_repr_str(s: &str) -> String {
    tofu_contracts::py_compat::py_str_repr(s)
}

/// Python-style truthiness of a JSON value.
pub fn is_truthy(v: &Value) -> bool {
    tofu_contracts::py_compat::py_truthy(v)
}

/// Exact integer extraction (rejects booleans and floats, matching Python `type(v) is int`).
pub fn strict_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preview_skips_blank_lines_and_truncates() {
        assert_eq!(later_turn_preview("  \n  hello  \nworld"), "hello");
        assert_eq!(later_turn_preview("one\rtwo"), "one");
        assert_eq!(later_turn_preview("one\r\ntwo"), "one");
        assert_eq!(later_turn_preview("one\u{2028}two"), "one");
        assert_eq!(later_turn_preview(""), "");
        assert_eq!(
            later_turn_preview("x".repeat(200).as_str()).chars().count(),
            160
        );
    }

    #[test]
    fn project_identity_matches_python() {
        assert_eq!(normalize_project_path("/a/b///"), "/a/b");
        assert_eq!(normalize_project_path(r"C:\repo\\"), r"C:\repo");
        assert_eq!(normalize_project_path(""), "");
        assert_eq!(project_channel_key(""), "");
        assert_eq!(project_channel_key("/a/b/"), project_channel_key("/a/b"));
        assert_eq!(project_channel_key("/a/b").len(), 16);
    }

    #[test]
    fn py_json_dumps_matches_python_separators_and_escaping() {
        let v = json!({"b": "中文", "a": [1, 2]});
        assert_eq!(
            py_json_dumps(&v, true, false, false),
            "{\"a\": [1, 2], \"b\": \"中文\"}"
        );
        assert_eq!(
            py_json_dumps(&v, true, true, false),
            "{\"a\":[1,2],\"b\":\"中文\"}"
        );
        assert_eq!(
            py_json_dumps(&v, true, false, true),
            "{\"a\": [1, 2], \"b\": \"\\u4e2d\\u6587\"}"
        );
    }
}
