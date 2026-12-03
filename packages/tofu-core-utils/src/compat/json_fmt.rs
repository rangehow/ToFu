//! Python-compatible JSON formatting, coercion, repr, and error helpers for `compat`.

use std::fmt::Write as _;

use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};

/// Formatter matching Python's `json.dumps(val, ensure_ascii=False)` default
/// separators (`", "` and `": "`).
struct PyCompactFormatter;

impl Formatter for PyCompactFormatter {
    fn begin_array_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        writer.write_all(b": ")
    }
}

/// Serialize a JSON value with Python's default `json.dumps(..., ensure_ascii=False)`
/// spacing (`", "` and `": "`) and preserved key insertion order.
pub fn py_json_dumps(value: &Value) -> CoreUtilsResult<String> {
    let mut buf = Vec::new();
    let mut ser = Serializer::with_formatter(&mut buf, PyCompactFormatter);
    value
        .serialize(&mut ser)
        .map_err(|e| CoreUtilsError::value_error(format!("JSON serialization failed: {e}")))?;
    String::from_utf8(buf)
        .map_err(|e| CoreUtilsError::value_error(format!("UTF-8 serialization failed: {e}")))
}

/// Format a string matching Python's `repr(s)` for error messages.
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
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python-equivalent truthiness check for a JSON value.
pub fn py_truthy(value: &Value) -> bool {
    match value {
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

/// Python-equivalent `str(val)` for scalar JSON values.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python-equivalent `int(val)` coercion for token counters.
pub fn py_to_int(value: Option<&Value>) -> CoreUtilsResult<i64> {
    let Some(v) = value else {
        return Ok(0);
    };
    match v {
        Value::Null => Ok(0),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u)
                    .map_err(|_| CoreUtilsError::value_error("integer overflow in token count"))
            } else if let Some(f) = n.as_f64() {
                Ok(f.trunc() as i64)
            } else {
                Err(CoreUtilsError::value_error("invalid numeric token count"))
            }
        }
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| CoreUtilsError::value_error(format!("invalid literal for int(): {s:?}"))),
        _ => Err(CoreUtilsError::type_error(
            "int() argument must be a string or number",
        )),
    }
}

/// Evaluate Python's `int(a or b or 0)` chain for usage fields.
pub fn py_int_or_chain(candidates: &[Option<&Value>], default: i64) -> CoreUtilsResult<i64> {
    for v in candidates.iter().flatten() {
        if py_truthy(v) {
            return py_to_int(Some(v));
        }
    }
    Ok(default)
}

/// Python-equivalent `float(val)` coercion for numeric options like `timeout_s`.
pub fn py_to_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Construct a typed `BadRequest` RPC error carrying its offending `field`.
pub fn bad_request(msg: impl Into<String>, field: &str) -> CoreUtilsError {
    CoreUtilsError::new("BadRequest", msg).with_extra("field", Value::String(field.to_string()))
}

/// Generate a random short id matching `lib.ids.short_id(prefix, n)`.
pub fn short_id(prefix: &str, n: usize) -> String {
    let hex = Uuid::new_v4().simple().to_string();
    let take = n.min(hex.len());
    format!("{prefix}{}", &hex[..take])
}

/// Extract a required JSON object field from a payload.
pub fn payload_object<'a>(
    payload: &'a Value,
    key: &str,
) -> CoreUtilsResult<&'a Map<String, Value>> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error(format!("{key} must be an object")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn py_json_dumps_matches_python_default_separators() {
        assert_eq!(
            py_json_dumps(&json!({"city": "SF", "nums": [1, 2]})).unwrap(),
            r#"{"city": "SF", "nums": [1, 2]}"#
        );
        assert_eq!(py_json_dumps(&json!({})).unwrap(), "{}");
        assert_eq!(py_json_dumps(&json!([])).unwrap(), "[]");
        assert_eq!(
            py_json_dumps(&json!({"msg": "你好"})).unwrap(),
            "{\"msg\": \"你好\"}"
        );
    }

    #[test]
    fn py_repr_str_matches_python() {
        assert_eq!(py_repr_str("weird"), "'weird'");
        assert_eq!(py_repr_str("it's"), "\"it's\"");
        assert_eq!(py_repr_str("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr_str(""), "''");
    }

    #[test]
    fn truthiness_and_coercion() {
        assert!(!py_truthy(&json!(null)));
        assert!(!py_truthy(&json!(false)));
        assert!(!py_truthy(&json!(0)));
        assert!(!py_truthy(&json!(0.0)));
        assert!(!py_truthy(&json!("")));
        assert!(!py_truthy(&json!([])));
        assert!(!py_truthy(&json!({})));
        assert!(py_truthy(&json!(1)));
        assert!(py_truthy(&json!("x")));
        assert!(py_truthy(&json!([0])));
        assert_eq!(py_to_int(Some(&json!(" 42 "))).unwrap(), 42);
        assert_eq!(py_to_float(&json!("12.5")), Some(12.5));
        assert_eq!(py_to_float(&json!("abc")), None);
    }

    #[test]
    fn short_id_has_expected_length_and_hex() {
        let id = short_id("toolu_", 16);
        assert!(id.starts_with("toolu_"));
        assert_eq!(id.len(), "toolu_".len() + 16);
        assert!(id["toolu_".len()..].chars().all(|c| c.is_ascii_hexdigit()));
    }
}
