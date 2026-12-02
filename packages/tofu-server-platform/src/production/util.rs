#![forbid(unsafe_code)]
//! Shared Python-parity value coercion, JSON canonicalization, hashing, and
//! atomic file helpers for `production`.

use crate::error::{RpcError, RpcResult};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

/// Python truthiness semantics for JSON values.
pub fn py_truthy(v: &Value) -> bool {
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
        Value::Object(m) => !m.is_empty(),
    }
}

/// Approximate Python `str(v)` for JSON values.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(v).unwrap_or_default(),
    }
}

/// Python `str(v or '')`.
pub fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if py_truthy(val) => py_str(val),
        _ => String::new(),
    }
}

/// Python `int(v)` with fallback `default` on TypeError/ValueError.
pub fn py_int(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(default)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    default
                }
            } else {
                default
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

/// Python `float(v)` returning `None` on TypeError/ValueError/non-finite.
pub fn py_float(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Slice up to `limit` Unicode scalar values (matching Python `s[:limit]`).
pub fn slice_chars(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

/// Collapse Unicode whitespace runs to single spaces, trim, and cap to `limit` chars.
pub fn compact_ws(s: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut chars_written = 0usize;
    for (idx, word) in s.split_whitespace().enumerate() {
        if chars_written >= limit {
            break;
        }
        if idx > 0 {
            out.push(' ');
            chars_written += 1;
            if chars_written >= limit {
                break;
            }
        }
        for ch in word.chars() {
            if chars_written >= limit {
                break;
            }
            out.push(ch);
            chars_written += 1;
        }
    }
    out
}

/// Python `round(x, digits)` banker's rounding (round half to even).
pub fn round_ties_even(x: f64, digits: u32) -> f64 {
    let factor = 10_f64.powi(digits as i32);
    let rounded = (x * factor).round_ties_even() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Recursively sort all JSON object keys in Unicode code-point order.
pub fn sort_json_keys(v: &Value) -> Value {
    match v {
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_keys).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<&str, Value> = map
                .iter()
                .map(|(k, val)| (k.as_str(), sort_json_keys(val)))
                .collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, val) in sorted {
                out.insert(k.to_string(), val);
            }
            Value::Object(out)
        }
        _ => v.clone(),
    }
}

/// Equivalent to Python `json.dumps(v, sort_keys=True, ensure_ascii=False, separators=(',', ':'), allow_nan=False)`.
pub fn canonical_json_compact(v: &Value) -> RpcResult<String> {
    let sorted = sort_json_keys(v);
    serde_json::to_string(&sorted).map_err(|e| RpcError::value_error(e.to_string()))
}

fn push_ascii_escaped_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) <= 0x7f => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
}

fn format_py_default_json(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => push_ascii_escaped_json_str(out, s),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_py_default_json(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, val)| (k.as_str(), val)).collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (i, (k, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                push_ascii_escaped_json_str(out, k);
                out.push_str(": ");
                format_py_default_json(out, val);
            }
            out.push('}');
        }
    }
}

/// Equivalent to Python `json.dumps(v, sort_keys=True)` (default `ensure_ascii=True`, `separators=(', ', ': ')`).
pub fn canonical_json_py_default(v: &Value) -> String {
    let mut out = String::new();
    format_py_default_json(&mut out, v);
    out
}

/// Lowercase hex SHA-256 of raw UTF-8 bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Atomically write pretty-printed UTF-8 JSON to `dest` via sibling temp file + fsync + rename.
pub fn atomic_write_json(dest: &Path, value: &Value) -> std::io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut content = serde_json::to_string_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    content.push('\n');

    let mut rand_bytes = [0u8; 8];
    let _ = getrandom::getrandom(&mut rand_bytes);
    let suffix = hex::encode(rand_bytes);
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let tmp_path = parent.join(format!(".{file_name}.{}.{suffix}.tmp", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Require a JSON object payload.
pub fn payload_obj(payload: &Value) -> RpcResult<&Map<String, Value>> {
    payload
        .as_object()
        .ok_or_else(|| RpcError::type_error("payload must be a JSON object"))
}

/// Python repr for a simple string using single quotes (matches Python `f'{s!r}'` for ASCII strings).
pub fn py_single_quote_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_ties_even_matches_python() {
        assert_eq!(round_ties_even(4.236, 2), 4.24);
        assert_eq!(round_ties_even(2.225, 2), 2.22);
        assert_eq!(round_ties_even(2.235, 2), 2.24);
        assert_eq!(round_ties_even(-0.001, 2), 0.0);
    }

    #[test]
    fn canonical_json_default_escapes_unicode() {
        let v = json!({"b": "中文", "a": 1});
        assert_eq!(
            canonical_json_py_default(&v),
            "{\"a\": 1, \"b\": \"\\u4e2d\\u6587\"}"
        );
    }

    #[test]
    fn compact_ws_truncates_by_chars() {
        assert_eq!(compact_ws("  你好   世界  ", 3), "你好 ");
        assert_eq!(compact_ws("  prove   it  ", 280), "prove it");
    }
}
