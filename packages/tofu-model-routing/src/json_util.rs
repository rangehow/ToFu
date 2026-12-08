//! JSON value helpers for `serde_json` with provider insertion order preserved.
//!
//! The unified workspace keeps `arbitrary_precision` disabled: it changes
//! `deserialize_any` into a private number marker map, which breaks every
//! internally tagged or untagged enum in the same build. Standard `serde_json`
//! stores integer literals up to `u64` exactly and larger literals as `f64`;
//! routing fields are bounded counters, prices and context windows, so that is
//! the admitted representation.

use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};

use crate::error::RoutingError;

pub const NONFINITE_TAG: &str = "__tofu_nonfinite__";
pub const TUPLE_TAG: &str = "__tofu_tuple__";
pub const NONSTRING_DICT_TAG: &str = "__tofu_nonstring_dict__";
pub const OPAQUE_TAG: &str = "__tofu_opaque__";

/// True when `v` is one of the bridge's non-JSON sentinel wrapper objects.
pub fn is_bridge_sentinel(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    obj.len() == 1
        && (obj.contains_key(NONFINITE_TAG)
            || obj.contains_key(TUPLE_TAG)
            || obj.contains_key(NONSTRING_DICT_TAG)
            || obj.contains_key(OPAQUE_TAG))
}

pub fn is_nonfinite_sentinel(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|obj| obj.len() == 1 && obj.contains_key(NONFINITE_TAG))
}

pub fn contains_nonfinite(v: &Value) -> bool {
    if is_nonfinite_sentinel(v) {
        return true;
    }
    match v {
        Value::Object(map) => map.values().any(contains_nonfinite),
        Value::Array(items) => items.iter().any(contains_nonfinite),
        _ => false,
    }
}

/// True when `v` is an object and NOT a bridge sentinel wrapper.
pub fn as_plain_object(v: &Value) -> Option<&Map<String, Value>> {
    if is_bridge_sentinel(v) {
        return None;
    }
    v.as_object()
}

/// True when `v` is a JSON integer (rejecting bools and floats like `1.0`).
pub fn is_exact_int(v: &Value) -> bool {
    let Some(num) = v.as_number() else {
        return false;
    };
    num.is_i64() || num.is_u64()
}

/// Extract an exact `i64` integer (rejecting floats like `1.0` and bools).
pub fn as_exact_i64(v: &Value) -> Option<i64> {
    if !is_exact_int(v) {
        return None;
    }
    v.as_number()?.as_i64()
}

/// True when `v` is a positive JSON integer (bounded `u64`/`i64`, or an
/// integral finite `f64` for literals beyond `u64`).
pub fn is_positive_exact_int(v: &Value) -> bool {
    let Some(num) = v.as_number() else {
        return false;
    };
    if let Some(value) = num.as_u64() {
        return value > 0;
    }
    if let Some(value) = num.as_i64() {
        return value > 0;
    }
    // Integer literals beyond `u64` are represented as `f64` without
    // `arbitrary_precision`; accept them when the value is a finite positive
    // integer. Precision loss there cannot change an admitted context budget.
    num.as_f64()
        .is_some_and(|value| value.is_finite() && value > 0.0 && value.fract() == 0.0)
}

/// Extract a finite `f64` from a JSON number (int or float; rejects bools and non-finite).
pub fn as_finite_f64(v: &Value) -> Option<f64> {
    let num = v.as_number()?;
    let f = num.as_f64()?;
    f.is_finite().then_some(f)
}

/// Build a JSON number from a finite `f64`, ensuring Python `float(...)` formatting
/// (`1.0` stays float rather than integer where callers expect `float`).
pub fn json_f64(v: f64) -> Value {
    if let Some(num) = Number::from_f64(v) {
        Value::Number(num)
    } else {
        Value::Null
    }
}

/// Python-style truthiness on JSON values.
pub fn py_truthy(v: Option<&Value>) -> bool {
    let Some(v) = v else {
        return false;
    };
    match v {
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
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `str(value or "")` for JSON values.
pub fn py_text_or_empty(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if !py_truthy(Some(v)) {
        return String::new();
    }
    py_str(v)
}

/// Python `str(value)` for JSON scalars.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python `float(value or 0.0)` accepting numbers or numeric strings.
pub fn py_float_or_zero(v: Option<&Value>) -> Result<f64, RoutingError> {
    let Some(v) = v else {
        return Ok(0.0);
    };
    if !py_truthy(Some(v)) {
        return Ok(0.0);
    }
    py_as_float(v)
}

/// Python `float(value)` accepting numbers, bools, or numeric strings.
pub fn py_as_float(v: &Value) -> Result<f64, RoutingError> {
    match v {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| RoutingError::value_error("invalid float number")),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().map_err(|_| {
            RoutingError::value_error(format!("could not convert string to float: {s:?}"))
        }),
        _ => Err(RoutingError::value_error("expected numeric value")),
    }
}

/// Python `int(value)` accepting ints, floats, bools, or numeric strings.
pub fn py_int_or(v: Option<&Value>, default: i64) -> i64 {
    let Some(v) = v else {
        return default;
    };
    match v {
        Value::Null => default,
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|value| i64::try_from(value).ok()))
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

/// Deterministic SHA-256 hex digest of UTF-8 bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Deterministic `f"{prefix}_{sha256('\0'.join(parts))[:24]}"` identifier.
pub fn stable_id(prefix: &str, parts: &[&str]) -> String {
    let joined = parts.join("\0");
    let digest = sha256_hex(joined.as_bytes());
    format!("{prefix}_{}", &digest[..24])
}

/// Recursively sort all JSON object keys (for canonical JSON digests matching Python's `sort_keys=True`).
pub fn sort_json_keys(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut out = Map::with_capacity(entries.len());
            for (k, child) in entries {
                out.insert(k.clone(), sort_json_keys(child));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

/// Compact canonical JSON string (`sort_keys=True, separators=(",", ":")`).
pub fn canonical_json_string(v: &Value) -> String {
    let sorted = sort_json_keys(v);
    serde_json::to_string(&sorted).unwrap_or_default()
}

/// Exact Gregorian ISO-8601 `YYYY-MM-DD` validation matching Python `date.fromisoformat`.
pub fn is_valid_iso_date(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let Ok(year) = s[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = s[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = s[8..10].parse::<u32>() else {
        return false;
    };
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    day <= max_day
}

/// Validate `1..=256` printable non-control characters (trimmed).
pub fn validate_identifier(v: Option<&Value>, field: &str) -> Result<String, RoutingError> {
    let Some(s) = v.and_then(Value::as_str) else {
        return Err(RoutingError::routing(format!("{field} must be a string")).with_field(field));
    };
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 256
        || trimmed.chars().any(|c| (c as u32) < 0x20)
    {
        return Err(
            RoutingError::routing(format!("{field} must be 1..256 printable characters"))
                .with_field(field),
        );
    }
    Ok(trimmed.to_owned())
}

/// Validate a positive integer (`>= 1`, rejecting bools and floats).
pub fn validate_positive_int(v: Option<&Value>, field: &str) -> Result<i64, RoutingError> {
    let Some(val) = v.and_then(as_exact_i64) else {
        return Err(
            RoutingError::routing(format!("{field} must be a positive integer")).with_field(field),
        );
    };
    if val < 1 {
        return Err(
            RoutingError::routing(format!("{field} must be a positive integer")).with_field(field),
        );
    }
    Ok(val)
}

/// Validate a non-negative integer (`>= 0`, rejecting bools and floats).
pub fn validate_non_negative_int(v: Option<&Value>, field: &str) -> Result<i64, RoutingError> {
    let Some(val) = v.and_then(as_exact_i64) else {
        return Err(
            RoutingError::routing(format!("{field} must be a non-negative integer"))
                .with_field(field),
        );
    };
    if val < 0 {
        return Err(
            RoutingError::routing(format!("{field} must be a non-negative integer"))
                .with_field(field),
        );
    }
    Ok(val)
}

/// Validate a deduplicated, sorted string array of identifiers.
pub fn validate_string_set(
    v: Option<&Value>,
    field: &str,
    maximum: Option<usize>,
) -> Result<Vec<String>, RoutingError> {
    let Some(items) = v.and_then(Value::as_array) else {
        let msg = match maximum {
            None => format!("{field} must be an array"),
            Some(max) => format!("{field} must be an array with at most {max} items"),
        };
        return Err(RoutingError::routing(msg).with_field(field));
    };
    if let Some(max) = maximum {
        if items.len() > max {
            return Err(RoutingError::routing(format!(
                "{field} must be an array with at most {max} items"
            ))
            .with_field(field));
        }
    }
    let mut result = Vec::with_capacity(items.len());
    let mut seen = std::collections::BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let normalized = validate_identifier(Some(item), &format!("{field}[{index}]"))?;
        if !seen.insert(normalized.clone()) {
            return Err(RoutingError::routing(format!(
                "{field} contains duplicate '{normalized}'"
            ))
            .with_field(field));
        }
        result.push(normalized);
    }
    result.sort();
    Ok(result)
}

/// Python-like `repr()` for single-quoted strings in error messages.
pub fn py_repr_str(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    } else {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('\'');
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('\'');
        out
    }
}

/// Python-like `str.isprintable()` check (all non-control, non-surrogate, non-format chars).
pub fn py_is_printable(s: &str) -> bool {
    // Match Python's `str.isprintable()` for all ASCII and common Unicode.
    // ASCII printable is 0x20..=0x7e; reject ASCII controls (0x00..0x20, 0x7f) and C1 controls (0x80..=0x9f)
    // and line/paragraph separators (U+2028, U+2029) and non-space whitespace (e.g. U+00A0).
    for c in s.chars() {
        let cp = c as u32;
        if cp < 0x20 || cp == 0x7f || (0x80..=0x9f).contains(&cp) {
            return false;
        }
        if matches!(cp, 0x00a0 | 0x2028 | 0x2029 | 0xfeff) {
            return false;
        }
    }
    true
}
