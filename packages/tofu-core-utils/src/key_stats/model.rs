//! Core constants, schema constructors, and Python-compatible JSON helpers for `key_stats`.

use serde_json::{Map, Value};

pub const MIN_ATTEMPTS: i64 = 5;
pub const MIN_SUCCESS_RATE: f64 = 0.5;

#[cfg(test)]
pub fn pair_key(provider_id: &str, key_name: &str) -> String {
    let prov = if provider_id.is_empty() {
        "default"
    } else {
        provider_id
    };
    format!("{prov}::{key_name}")
}

#[cfg(test)]
pub fn telemetry_path(path: &str) -> String {
    let stem = path.strip_suffix(".json").unwrap_or(path);
    format!("{stem}.telemetry.json")
}

/// IEEE-754 float equality without tripping `clippy::float_cmp`.
pub fn f64_eq(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a == 0.0 && b == 0.0)
}

/// Match Python truthiness on JSON values.
pub fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                !f64_eq(f, 0.0)
            } else {
                false
            }
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Match Python `int(value or 0)` on already-validated entry counter values.
pub fn as_i64_or_zero(value: Option<&Value>) -> i64 {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    0
                }
            } else {
                0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Array(_)) | Some(Value::Object(_)) => 0,
    }
}

/// Match Python `str(value or '')`.
pub fn str_or_empty(value: Option<&Value>) -> String {
    if !is_truthy(value) {
        return String::new();
    }
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

pub fn managed_billing_stop(entry: Option<&Map<String, Value>>, model: &str) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    let Some(holds) = entry.get("quota_recovery").and_then(Value::as_object) else {
        return false;
    };
    let Some(evidence) = holds.get(model).and_then(Value::as_object) else {
        return false;
    };
    is_truthy(evidence.get("retry_at"))
}
