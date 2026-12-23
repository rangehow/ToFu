//! Shared Python-compatible JSON value truthiness and string conversion helpers.
//!
//! Single canonical source of truth for `py_truthy` / `py_str` semantics across
//! workspace crates, avoiding per-crate reimplementations while keeping
//! `tofu-contracts` a zero-internal-dependency leaf crate.

use serde_json::Value;

use crate::legacy_json::python_float_repr;

/// Python `bool(value)` truthiness on JSON values.
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                i != 0
            } else if let Some(u) = num.as_u64() {
                u != 0
            } else {
                num.as_f64().is_some_and(|f| f != 0.0)
            }
        }
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `bool(value)` truthiness on optional JSON values (`None` -> `false`).
pub fn py_truthy_opt(value: Option<&Value>) -> bool {
    value.is_some_and(py_truthy)
}

/// Python `repr(s)` for a string (single-quoted unless containing `'` without `"`).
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

/// Python `repr(value)` for JSON values.
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => py_str_repr(s),
        _ => py_str(value),
    }
}

/// Full Python `str(value)` for JSON values (Python repr formatting for nested containers).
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
                python_float_repr(n.as_f64().unwrap_or(0.0))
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

/// Python scalar `str(value)` (`None`/`True`/`False`/number/string) with compact
/// JSON fallback for container values (`Array` / `Object`).
pub fn py_str_scalar(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Python `str(value or "")` using scalar formatting for falsy/missing values.
pub fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(v) if py_truthy(v) => py_str_scalar(v),
        _ => String::new(),
    }
}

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

/// Strict Python integer (`isinstance(v, int) and not isinstance(v, bool)`).
pub fn strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// True when `value` is a strict JSON integer (excluding booleans and floats).
pub fn is_strict_int(value: &Value) -> bool {
    strict_int(value).is_some()
}

/// Recursively clone `value` with every JSON object's keys sorted lexicographically.
pub fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = serde_json::Map::with_capacity(map.len());
            for key in keys {
                if let Some(child) = map.get(key) {
                    sorted.insert(key.clone(), sort_json_value(child));
                }
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// Compact deterministic JSON string with recursively sorted object keys.
pub fn to_canonical_json_string(value: &Value) -> String {
    serde_json::to_string(&sort_json_value(value)).unwrap_or_else(|_| "null".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn py_truthy_and_opt_cover_all_json_types() {
        assert!(!py_truthy(&Value::Null));
        assert!(!py_truthy(&json!(false)));
        assert!(py_truthy(&json!(true)));
        assert!(!py_truthy(&json!(0)));
        assert!(!py_truthy(&json!(0.0)));
        assert!(py_truthy(&json!(1)));
        assert!(py_truthy(&json!(-0.5)));
        assert!(!py_truthy(&json!("")));
        assert!(py_truthy(&json!("x")));
        assert!(!py_truthy(&json!([])));
        assert!(py_truthy(&json!([0])));
        assert!(!py_truthy(&json!({})));
        assert!(py_truthy(&json!({"a": null})));
        assert!(!py_truthy_opt(None));
        assert!(py_truthy_opt(Some(&json!(1))));
    }

    #[test]
    fn py_str_and_scalar_match_python_conventions() {
        assert_eq!(py_str(&Value::Null), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(false)), "False");
        assert_eq!(py_str(&json!(42)), "42");
        assert_eq!(py_str(&json!(1.0)), "1.0");
        assert_eq!(py_str(&json!("hello")), "hello");
        assert_eq!(py_str(&json!(["a", 1, true])), "['a', 1, True]");
        assert_eq!(py_str(&json!({"k": "v"})), "{'k': 'v'}");

        assert_eq!(py_str_scalar(&Value::Null), "None");
        assert_eq!(py_str_scalar(&json!(true)), "True");
        assert_eq!(py_str_scalar(&json!(false)), "False");
        assert_eq!(py_str_scalar(&json!(7)), "7");
        assert_eq!(py_str_scalar(&json!("hi")), "hi");
        assert_eq!(py_str_scalar(&json!([1, 2])), "[1,2]");
        assert_eq!(py_str_or_empty(None), "");
        assert_eq!(py_str_or_empty(Some(&json!(0))), "");
        assert_eq!(py_str_or_empty(Some(&json!(5))), "5");
        assert_eq!(
            to_canonical_json_string(&json!({"b": 1, "a": {"d": 2, "c": 3}})),
            r#"{"a":{"c":3,"d":2},"b":1}"#
        );
    }
}
