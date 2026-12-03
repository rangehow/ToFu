//! Core constants, schema constructors, and Python-compatible JSON helpers for `key_stats`.

use serde_json::{json, Map, Value};

pub const MIN_ATTEMPTS: i64 = 5;
pub const MIN_SUCCESS_RATE: f64 = 0.5;

pub const TELEMETRY_COUNTERS: &[&str] = &[
    "success",
    "failure",
    "credential_failures",
    "rate_limited",
    "gateway_errors",
];

pub const TELEMETRY_COUNTER_FIELDS: &[&str] = &[
    "success",
    "failure",
    "credential_failures",
    "rate_limited",
    "consecutive_429",
    "gateway_errors",
];

pub const TELEMETRY_TEXT: &[&str] = &["last_error", "last_credential_error"];

pub fn is_telemetry_counter_field(field: &str) -> bool {
    TELEMETRY_COUNTER_FIELDS.contains(&field)
}

pub fn is_telemetry_text_field(field: &str) -> bool {
    TELEMETRY_TEXT.contains(&field)
}

pub fn is_telemetry_field(field: &str) -> bool {
    is_telemetry_counter_field(field) || is_telemetry_text_field(field)
}

pub fn new_entry() -> Map<String, Value> {
    let mut entry = Map::new();
    entry.insert("success".into(), json!(0));
    entry.insert("failure".into(), json!(0));
    entry.insert("credential_failures".into(), json!(0));
    entry.insert("last_credential_error".into(), json!(""));
    entry.insert("rate_limited".into(), json!(0));
    entry.insert("consecutive_429".into(), json!(0));
    entry.insert("gateway_errors".into(), json!(0));
    entry.insert("last_error".into(), json!(""));
    entry.insert("exhausted".into(), json!(false));
    entry.insert("exhausted_at".into(), Value::Null);
    entry.insert("probe_due".into(), json!(false));
    entry.insert("exhausted_models".into(), Value::Object(Map::new()));
    entry
}

pub fn pair_key(provider_id: &str, key_name: &str) -> String {
    let prov = if provider_id.is_empty() {
        "default"
    } else {
        provider_id
    };
    format!("{prov}::{key_name}")
}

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

/// Match Python `float(value or 0)` on numeric/optional fields.
pub fn as_f64_or_zero(value: Option<&Value>) -> f64 {
    match value {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(0.0),
        Some(Value::Array(_)) | Some(Value::Object(_)) => 0.0,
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

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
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

/// Match Python `value not in (None, False, {}, '')` (noting `0 == False` in Python).
pub fn is_nonempty_decision_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(false) => false,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                !f64_eq(f, 0.0)
            } else {
                true
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Bool(true) | Value::Array(_) => true,
    }
}

/// Semantic JSON equality that treats `1` and `1.0` as equal (matching Python `==`).
pub fn json_semantic_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            if let (Some(xi), Some(yi)) = (x.as_i64(), y.as_i64()) {
                xi == yi
            } else if let (Some(xu), Some(yu)) = (x.as_u64(), y.as_u64()) {
                xu == yu
            } else if let (Some(xf), Some(yf)) = (x.as_f64(), y.as_f64()) {
                f64_eq(xf, yf)
            } else {
                x == y
            }
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| json_semantic_eq(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .all(|(k, xv)| ym.get(k).is_some_and(|yv| json_semantic_eq(xv, yv)))
        }
        _ => false,
    }
}

pub fn entry_for_update<'a>(
    stats: &'a mut Map<String, Value>,
    pk: &str,
) -> &'a mut Map<String, Value> {
    let needs_init = !stats.get(pk).is_some_and(Value::is_object);
    if needs_init {
        stats.insert(pk.to_string(), Value::Object(new_entry()));
    }
    stats
        .get_mut(pk)
        .and_then(Value::as_object_mut)
        .expect("entry was just initialized as an object")
}

pub fn clone_map_or_empty(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}
