//! Python-compatible JSON semantics, equality, text bounding, and payload extraction helpers.

#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};

use crate::error::{TailError, TailResult};

pub const JS_MAX_SAFE_INT: i64 = 9_007_199_254_740_991;
pub const COUNT_MAX: i64 = 2_147_483_647;
pub const MAX_EXECUTION_ID_CHARS: usize = 256;
pub const MAX_LLM_ROUND_TEXT_CHARS: usize = 64;

/// Python `==` between two JSON-decoded values (`1 == 1.0 == True`, `0 == 0.0 == False`).
pub fn py_eq(left: &Value, right: &Value) -> bool {
    fn numeric(value: &Value) -> Option<f64> {
        match value {
            Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            Value::Number(number) => number.as_f64(),
            _ => None,
        }
    }
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| py_eq(v, other)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| py_eq(x, y))
        }
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => match (numeric(left), numeric(right)) {
            (Some(a), Some(b)) => match (left.as_i64(), right.as_i64()) {
                (Some(x), Some(y)) => x == y,
                _ => a == b,
            },
            _ => false,
        },
    }
}

/// Python `bool(value)` truthiness on JSON values.
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else {
                n.as_f64().is_some_and(|f| f != 0.0)
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python `str.isspace()` for one Unicode scalar.
pub fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.strip()`.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// Take up to `limit` Unicode scalar values.
pub fn chars_prefix(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

/// Exact Python `float.__repr__`-style formatting for finite JSON floats.
pub fn py_float_repr(f: f64) -> String {
    if !f.is_finite() {
        return if f.is_nan() {
            "nan".to_owned()
        } else if f.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }
    let s = format!("{f}");
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        format!("{s}.0")
    } else {
        s
    }
}

/// Python `str(value)` for JSON values.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                py_float_repr(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Python `repr(s)` for a string.
pub fn py_str_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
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
                out.push(c);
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

pub fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => py_str_repr(s),
        _ => py_str(value),
    }
}

fn write_json_string(out: &mut String, s: &str, ensure_ascii: bool) {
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
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Exact Python `json.dumps` with configurable `sort_keys`, `ensure_ascii`, `compact` separators.
pub fn py_json_dumps(value: &Value, sort_keys: bool, ensure_ascii: bool, compact: bool) -> String {
    fn write(out: &mut String, value: &Value, sort_keys: bool, ensure_ascii: bool, compact: bool) {
        let item_sep = if compact { "," } else { ", " };
        let key_sep = if compact { ":" } else { ": " };
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    out.push_str(&i.to_string());
                } else if let Some(u) = n.as_u64() {
                    out.push_str(&u.to_string());
                } else {
                    out.push_str(&py_float_repr(n.as_f64().unwrap_or(0.0)));
                }
            }
            Value::String(s) => write_json_string(out, s, ensure_ascii),
            Value::Array(items) => {
                out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write(out, item, sort_keys, ensure_ascii, compact);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                if sort_keys {
                    entries.sort_by(|a, b| a.0.cmp(b.0));
                }
                for (idx, (k, v)) in entries.into_iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write_json_string(out, k, ensure_ascii);
                    out.push_str(key_sep);
                    write(out, v, sort_keys, ensure_ascii, compact);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write(&mut out, value, sort_keys, ensure_ascii, compact);
    out
}

/// Strict Python integer (`isinstance(v, int) and not isinstance(v, bool)`).
pub fn strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Non-negative integer coercion matching Python `int(value)` (rejecting bools/negatives).
pub fn nonnegative_int(value: &Value, maximum: i64) -> Option<i64> {
    let parsed = match value {
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => return None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                if u > i64::MAX as u64 {
                    return Some(maximum);
                }
                u as i64
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                let t = f.trunc();
                if t > i64::MAX as f64 {
                    return Some(maximum);
                }
                if t < i64::MIN as f64 {
                    return None;
                }
                t as i64
            }
        }
        Value::String(s) => py_strip(s).parse::<i64>().ok()?,
    };
    if parsed >= 0 {
        Some(parsed.min(maximum))
    } else {
        None
    }
}

/// Python `round(x)` (banker's rounding: round half to even) as `i64`.
pub fn py_round_i64(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// Python `round(x, ndigits)` using round-half-to-even.
pub fn py_round(x: f64, ndigits: i32) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let factor = 10f64.powi(ndigits);
    let rounded = (x * factor).round_ties_even() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Coerce any JSON number/numeric string to finite `f64`.
pub fn as_f64_loose(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => py_strip(s).parse::<f64>().ok().filter(|f| f.is_finite()),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// Coerce JSON number/numeric string to `i64`.
pub fn as_i64_loose(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Value::String(s) => py_strip(s).parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

/// Payload helper: get optional `&str`.
pub fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

/// Payload helper: get string or default `""`.
pub fn get_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    opt_str(payload, key).unwrap_or("")
}

/// Payload helper: require string key.
pub fn req_str<'a>(payload: &'a Value, key: &str) -> TailResult<&'a str> {
    opt_str(payload, key).ok_or_else(|| TailError::value(format!("missing string field '{key}'")))
}

/// Payload helper: get optional bool.
pub fn opt_bool(payload: &Value, key: &str) -> Option<bool> {
    payload.get(key).and_then(Value::as_bool)
}

/// Payload helper: get bool with default.
pub fn get_bool(payload: &Value, key: &str, default: bool) -> bool {
    opt_bool(payload, key).unwrap_or(default)
}

/// Payload helper: get optional i64.
pub fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(as_i64_loose)
}

/// Payload helper: get optional f64.
pub fn opt_f64(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(as_f64_loose)
}

/// Payload helper: get optional object map.
pub fn opt_obj<'a>(payload: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    payload.get(key).and_then(Value::as_object)
}

/// Payload helper: get optional array slice.
pub fn opt_arr<'a>(payload: &'a Value, key: &str) -> Option<&'a [Value]> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

/// Build an empty JSON object value.
pub fn empty_obj() -> Value {
    json!({})
}
