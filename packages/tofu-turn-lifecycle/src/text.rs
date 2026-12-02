//! Text, path, canonical JSON, and digest helpers shared across Turn lifecycle
//! and conversation domain modules.

use serde_json::Value;
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;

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
pub fn normalize_project_path(project_path: &str) -> String {
    if project_path.is_empty() {
        return String::new();
    }
    project_path.trim_end_matches(['/', '\\']).to_owned()
}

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

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

fn push_py_json_string(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if ensure_ascii && (c as u32) > 0x7f => {
                let code = c as u32;
                if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_py_json(
    value: &Value,
    sort_keys: bool,
    compact: bool,
    ensure_ascii: bool,
    out: &mut String,
) {
    let item_sep = if compact { "," } else { ", " };
    let kv_sep = if compact { ":" } else { ": " };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => push_py_json_string(s, ensure_ascii, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_py_json(item, sort_keys, compact, ensure_ascii, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by_key(|(a, _)| *a);
                for (i, (k, v)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(item_sep);
                    }
                    push_py_json_string(k, ensure_ascii, out);
                    out.push_str(kv_sep);
                    write_py_json(v, sort_keys, compact, ensure_ascii, out);
                }
            } else {
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(item_sep);
                    }
                    push_py_json_string(k, ensure_ascii, out);
                    out.push_str(kv_sep);
                    write_py_json(v, sort_keys, compact, ensure_ascii, out);
                }
            }
            out.push('}');
        }
    }
}

/// Format JSON identically to Python's `json.dumps` so SHA-256 digests match byte-for-byte.
pub fn py_json_dumps(value: &Value, sort_keys: bool, compact: bool, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_py_json(value, sort_keys, compact, ensure_ascii, &mut out);
    out
}

/// Format Python-like `repr` for a string (`'...'` or `"..."` when containing single quotes only).
pub fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(quote);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python-style truthiness of a JSON value.
pub fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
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
