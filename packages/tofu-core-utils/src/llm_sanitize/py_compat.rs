//! Python 3.12 compatibility helpers for `llm_sanitize`.
//!
//! Covers exact CPython `str.isspace()`, Unicode scalar slicing, Python
//! truthiness, `json.dumps(..., ensure_ascii=False)` formatting, SHA-256,
//! and pure-Rust FIPS 180-4 SHA-1.

use std::fmt::Write as _;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Exact Python 3.12 (Unicode 15.0.0) `str.isspace()` predicate (29 code points).
#[inline]
pub fn py_space(ch: char) -> bool {
    matches!(
        ch as u32,
        9..=13
            | 28..=32
            | 133
            | 160
            | 5760
            | 8192..=8202
            | 8232
            | 8233
            | 8239
            | 8287
            | 12288
    )
}

/// Exact Python `text.strip()`.
#[inline]
pub fn py_strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

/// Exact Python `not text.strip()`.
#[inline]
pub fn py_blank(text: &str) -> bool {
    text.chars().all(py_space)
}

/// Exact Python `text[:n]` by Unicode scalar value count.
pub fn py_prefix(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

/// Exact Python `text[start:end]` when `0 <= start <= end <= len(text)` (in chars).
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

/// Exact Python `text[start:end]` with clamping semantics (never panics).
pub fn py_char_slice_clamped(text: &str, start: usize, end: usize) -> &str {
    if start >= end {
        return "";
    }
    let mut start_byte = text.len();
    let mut end_byte = text.len();
    for (count, (byte_idx, _)) in text.char_indices().enumerate() {
        if count == start {
            start_byte = byte_idx;
        }
        if count == end {
            end_byte = byte_idx;
            break;
        }
    }
    if start_byte >= end_byte {
        ""
    } else {
        &text[start_byte..end_byte]
    }
}

/// Exact Python truthiness for JSON values.
pub fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(num)) => {
            if let Some(i) = num.as_i64() {
                i != 0
            } else if let Some(u) = num.as_u64() {
                u != 0
            } else {
                num.as_f64().is_some_and(|f| f != 0.0)
            }
        }
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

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

/// Copy `map` without `key`, preserving insertion order.
pub fn without_key(map: &Map<String, Value>, key: &str) -> Map<String, Value> {
    map.iter()
        .filter(|(k, _)| k.as_str() != key)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn write_json_string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json_value(out: &mut String, value: &Value, sorted: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_json_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_json_value(out, item, sorted);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            if sorted {
                keys.sort();
            }
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_json_string(out, key);
                out.push_str(": ");
                write_json_value(out, &map[key], sorted);
            }
            out.push('}');
        }
    }
}

/// Exact `json.dumps(value, ensure_ascii=False)` (default separators `", "` / `": "`).
pub fn dumps_spaced(value: &Value) -> String {
    let mut out = String::new();
    write_json_value(&mut out, value, false);
    out
}

/// Exact `json.dumps(value, sort_keys=True, ensure_ascii=False)`.
pub fn dumps_spaced_sorted(value: &Value) -> String {
    let mut out = String::new();
    write_json_value(&mut out, value, true);
    out
}

/// Lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Pure-Rust FIPS 180-4 SHA-1 lowercase hex digest of `data`.
pub fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut buf = Vec::with_capacity(data.len() + 72);
    buf.extend_from_slice(data);
    buf.push(0x80);
    while buf.len() % 64 != 56 {
        buf.push(0x00);
    }
    buf.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in buf.chunks_exact(64) {
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let base = i * 4;
            *word = u32::from_be_bytes([
                chunk[base],
                chunk[base + 1],
                chunk[base + 2],
                chunk[base + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    digest[0..4].copy_from_slice(&h0.to_be_bytes());
    digest[4..8].copy_from_slice(&h1.to_be_bytes());
    digest[8..12].copy_from_slice(&h2.to_be_bytes());
    digest[12..16].copy_from_slice(&h3.to_be_bytes());
    digest[16..20].copy_from_slice(&h4.to_be_bytes());
    hex::encode(digest)
}
