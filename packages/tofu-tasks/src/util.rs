//! Shared pure JSON/string normalization helpers used across task modules.

use serde_json::Value;

pub(crate) fn is_truthy(val: Option<&Value>) -> bool {
    tofu_contracts::py_compat::py_truthy_opt(val)
}

pub(crate) fn value_to_py_str(val: &Value) -> String {
    tofu_contracts::py_compat::py_str_scalar(val)
}

/// Stringify an optional JSON value, treating `None` and `Value::Null` as `""`.
pub(crate) fn opt_val_to_py_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(other) => value_to_py_str(other),
    }
}

/// Python `str(val or "")`: falsy values (None, false, 0, "", [], {}) become `""`.
pub(crate) fn truthy_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) if is_truthy(Some(other)) => value_to_py_str(other),
        _ => String::new(),
    }
}

pub(crate) fn as_strict_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

pub(crate) fn as_int_like(val: Option<&Value>) -> Option<i64> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub(crate) use tofu_bytes_util::{format_commas_usize, truncate_chars};
