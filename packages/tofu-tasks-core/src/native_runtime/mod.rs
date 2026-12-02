//! Pure-Rust engine domain `native_runtime.*` covering the 13 `native_*.py`
//! modules in `lib/tasks_pkg/`.
//!
//! All operations are stateless and deterministic so daemon restarts are
//! transparent. Error types (`NativeConfigurationError`, `NativePricingError`,
//! `TimeoutError`, `ValueError`, `TypeError`, `RuntimeError`) and messages
//! preserve 100% parity with the Python originals.

pub mod account_app_context_pricing;
pub mod checkpoint_recovery_handoff;
pub mod cost_projection;
pub mod gateway_execution;
pub mod invocation_terminal;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Shared route override fields prohibited in frozen application/prepared profiles.
pub const ROUTE_OVERRIDE_FIELDS: &[&str] = &[
    "endpoint",
    "headers",
    "template",
    "provider_protocol",
    "responses_reasoning_replay",
    "responses_profile",
    "oauth",
    "secret_reference",
    "_credential_resolver",
    "chat_preserve_text_parts",
    "codex_account_fingerprints",
];

pub const OUTPUT_LIMIT_FINISH_REASONS: &[&str] = &["length", "max_tokens"];
pub const CHECKPOINT_DOCUMENT_MAX_BYTES: u64 = 8_388_608;
pub const RESPONSE_HEADROOM_BYTES: u64 = 4_096;
pub const GOAL_HANDOFF_ROW_HEADROOM_BYTES: u64 = 64;

/// Strict Python `type(x) is int` check returning `Option<i64>`.
pub fn strict_i64(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Strict Python `type(x) is int` check returning `Option<u64>`.
pub fn strict_u64(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    match v {
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// Strict Python `type(x) is bool` check.
pub fn strict_bool(val: Option<&Value>) -> Option<bool> {
    val.and_then(Value::as_bool)
}

/// Strict Python `isinstance(x, str) and bool(x)`.
pub fn nonempty_str(val: Option<&Value>) -> Option<&str> {
    let s = val.and_then(Value::as_str)?;
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Strict Python `type(x) in (int, float) and math.isfinite(x)` (rejects bool).
pub fn strict_finite_f64(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    match v {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f.is_finite() {
                Some(f)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Python-style truthiness for JSON values.
pub fn py_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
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
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Normalize optional string (`x or ''`).
pub fn opt_str(val: Option<&Value>) -> &str {
    val.and_then(Value::as_str).unwrap_or("")
}

/// Escape a JSON string matching Python `json.dumps(..., ensure_ascii=...)`.
pub fn write_py_json_string(s: &str, ensure_ascii: bool, out: &mut String) {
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
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && (c as u32) >= 0x7F => {
                use std::fmt::Write as _;
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{:04x}", *unit);
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Serialize a JSON value matching Python `json.dumps(val, ensure_ascii=..., sort_keys=..., separators=...)`.
pub fn write_py_json(
    val: &Value,
    ensure_ascii: bool,
    sort_keys: bool,
    compact: bool,
    out: &mut String,
) -> RpcResult<()> {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(RpcError::value_error(
                        "Out of range float values are not JSON compliant",
                    ));
                }
            }
            out.push_str(&n.to_string());
        }
        Value::String(s) => write_py_json_string(s, ensure_ascii, out),
        Value::Array(arr) => {
            let sep = if compact { "," } else { ", " };
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                write_py_json(item, ensure_ascii, sort_keys, compact, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let item_sep = if compact { "," } else { ", " };
            let kv_sep = if compact { ":" } else { ": " };
            out.push('{');
            if sort_keys {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (idx, key) in keys.into_iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write_py_json_string(key, ensure_ascii, out);
                    out.push_str(kv_sep);
                    write_py_json(&map[key], ensure_ascii, sort_keys, compact, out)?;
                }
            } else {
                for (idx, (key, value)) in map.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write_py_json_string(key, ensure_ascii, out);
                    out.push_str(kv_sep);
                    write_py_json(value, ensure_ascii, sort_keys, compact, out)?;
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

pub fn py_json_dumps(
    val: &Value,
    ensure_ascii: bool,
    sort_keys: bool,
    compact: bool,
) -> RpcResult<String> {
    let mut out = String::new();
    write_py_json(val, ensure_ascii, sort_keys, compact, &mut out)?;
    Ok(out)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Top-level dispatcher for all `native_runtime.*` operations.
pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    if op.starts_with("native_runtime.cost_") {
        return cost_projection::dispatch(op, payload);
    }
    if op.starts_with("native_runtime.gateway_") || op.starts_with("native_runtime.execution_") {
        return gateway_execution::dispatch(op, payload);
    }
    if op.starts_with("native_runtime.invocation_") || op.starts_with("native_runtime.terminal_") {
        return invocation_terminal::dispatch(op, payload);
    }
    if op.starts_with("native_runtime.checkpoint_")
        || op.starts_with("native_runtime.file_recovery_")
        || op.starts_with("native_runtime.goal_handoff_")
    {
        return checkpoint_recovery_handoff::dispatch(op, payload);
    }
    if op.starts_with("native_runtime.model_account_")
        || op.starts_with("native_runtime.application_")
        || op.starts_with("native_runtime.context_")
        || op.starts_with("native_runtime.prepared_")
        || op.starts_with("native_runtime.pricing_")
    {
        return account_app_context_pricing::dispatch(op, payload);
    }
    Err(RpcError::value_error(format!(
        "unknown native_runtime op: {op}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn py_json_dumps_ascii_escapes_unicode_and_surrogates() {
        let val = json!({"b": "你好", "a": "😀"});
        let ascii = py_json_dumps(&val, true, true, true).unwrap();
        assert_eq!(ascii, r#"{"a":"\ud83d\ude00","b":"\u4f60\u597d"}"#);
        let utf8 = py_json_dumps(&val, false, true, true).unwrap();
        assert_eq!(utf8, r#"{"a":"😀","b":"你好"}"#);
    }

    #[test]
    fn strict_int_rejects_bool_and_float() {
        assert_eq!(strict_i64(Some(&json!(42))), Some(42));
        assert_eq!(strict_i64(Some(&json!(true))), None);
        assert_eq!(strict_i64(Some(&json!(1.0))), None);
        assert_eq!(strict_u64(Some(&json!(-1))), None);
    }
}
