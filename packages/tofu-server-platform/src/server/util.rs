#![forbid(unsafe_code)]
//! Shared pure helpers for `tofu_server_platform::server`.

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

pub fn req_str<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error(format!("missing or invalid string field '{key}'")))
}

pub fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub fn opt_str_or<'a>(payload: &'a Value, key: &str, default: &'a str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or(default)
}

pub fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

pub fn opt_f64(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(Value::as_f64)
}

/// Python-exact `tofu_dotenv.parse_env_boolean`.
pub fn parse_env_boolean(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "enabled" => Some(true),
        "0" | "false" | "no" | "off" | "disabled" => Some(false),
        _ => None,
    }
}

/// Python-exact banker's rounding (`round(x)`) for finite floats.
pub fn py_round_i64(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// Format a float similarly to Python's `f"{v:g}"` (used for short budget seconds).
pub fn py_format_g(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string();
    }
    let rounded = v.round();
    if (v - rounded).abs() < 1e-9 && v.abs() < 1e6 {
        return format!("{}", rounded as i64);
    }
    let s = format!("{v:.6}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

/// Character-safe truncation matching Python's `s[:max_chars]`.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// UTF-8 byte-budget prefix matching `s.encode('utf-8')[:max_bytes].decode('utf-8', 'ignore')`.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Encode a JSON string with Python's default `ensure_ascii=True` escaping.
pub fn py_json_string_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if c.is_ascii() => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// Serialize a `serde_json::Value` matching Python's `json.dumps(val, ensure_ascii=True)`.
pub fn py_json_dumps_ascii(val: &Value, compact: bool) -> String {
    let sep_item = if compact { "," } else { ", " };
    let sep_kv = if compact { ":" } else { ": " };
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_json_string_ascii(s),
        Value::Array(items) => {
            let mut out = String::from("[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep_item);
                }
                out.push_str(&py_json_dumps_ascii(item, compact));
            }
            out.push(']');
            out
        }
        Value::Object(map) => {
            let mut out = String::from("{");
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep_item);
                }
                out.push_str(&py_json_string_ascii(k));
                out.push_str(sep_kv);
                out.push_str(&py_json_dumps_ascii(v, compact));
            }
            out.push('}');
            out
        }
    }
}

/// Python-like `repr(str)` formatter for ASCII/UTF-8 paths and tokens.
pub fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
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
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Process-role normalization matching `bootstrap_pkg.process_roles.normalize_process_role`.
pub const VALID_PROCESS_ROLES: &[&str] = &[
    "all",
    "api",
    "execution",
    "execution_shard",
    "scheduler",
    "worker",
];

pub const ALL_CAPABILITIES: &[&str] = &[
    "frontend",
    "request_services",
    "network_configuration",
    "task_recovery",
    "task_workers",
    "attempt_execution",
    "scheduled_jobs",
    "event_maintenance",
];

pub fn normalize_process_role(role: &str) -> RpcResult<&'static str> {
    let normalized = role.trim().to_ascii_lowercase();
    for &valid in VALID_PROCESS_ROLES {
        if normalized == valid {
            return Ok(valid);
        }
    }
    Err(RpcError::value_error(format!(
        "process role must be one of: {}",
        VALID_PROCESS_ROLES.join(", ")
    )))
}

pub fn process_role_has(role: &str, capability: &str) -> RpcResult<bool> {
    if !ALL_CAPABILITIES.contains(&capability) {
        return Err(RpcError::value_error(format!(
            "unknown process-role capability: {capability}"
        )));
    }
    let canonical = normalize_process_role(role)?;
    let has = match canonical {
        "all" => true,
        "api" => matches!(
            capability,
            "frontend" | "request_services" | "network_configuration"
        ),
        "worker" => matches!(
            capability,
            "network_configuration" | "task_recovery" | "task_workers" | "attempt_execution"
        ),
        "execution_shard" => matches!(capability, "network_configuration" | "attempt_execution"),
        "scheduler" => matches!(capability, "scheduled_jobs" | "event_maintenance"),
        "execution" => matches!(
            capability,
            "network_configuration"
                | "task_recovery"
                | "task_workers"
                | "attempt_execution"
                | "scheduled_jobs"
                | "event_maintenance"
        ),
        _ => false,
    };
    Ok(has)
}

/// Parse an integer string like Python `int(s)` (stripping surrounding ASCII whitespace, optional `+`/`-`).
pub fn parse_py_int(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid literal for int() with base 10: ''".to_string());
    }
    trimmed.parse::<i64>().map_err(|_| {
        format!(
            "invalid literal for int() with base 10: {}",
            py_repr_str(raw)
        )
    })
}

/// Parse a float string like Python `float(s)` (rejecting NaN/Inf only if needed, matching float()).
pub fn parse_py_float(raw: &str) -> Result<f64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("could not convert string to float: ''".to_string());
    }
    trimmed
        .parse::<f64>()
        .map_err(|_| format!("could not convert string to float: {}", py_repr_str(raw)))
}

/// Check JSON truthiness matching Python `bool(val)`.
pub fn py_truthy(val: &Value) -> bool {
    match val {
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

/// Format a JSON value the way Python `str(val)` does for simple primitives.
pub fn py_str_val(val: &Value) -> String {
    match val {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}
