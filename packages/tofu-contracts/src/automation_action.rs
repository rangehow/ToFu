//! Pure-Rust automation action contract validation shared by domain services,
//! SQL storage authority (`tofu-sql-authority`), and TofuDB (`tofu-db`).
//!
//! Single contract authority for `validate_action_contract_doc` so storage
//! authorities enforce identical action-contract safety without depending on
//! `tofu-business-domains`.

use std::collections::HashSet;

use serde_json::{json, Value};

pub const SAFE_INTEGER_MAX: i64 = 9_007_199_254_740_991;
pub const DEFAULT_JSON_DEPTH: usize = 24;
pub const DEFAULT_JSON_NODES: usize = 16_384;

/// Typed validation failure emitted by [`validate_action_contract_doc`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionContractError {
    pub code: &'static str,
    pub message: String,
}

impl ActionContractError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn is_valid_entity_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 160
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn as_strict_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) if n.is_i64() => n.as_i64(),
        _ => None,
    }
}

fn check_json_bounds(
    value: &Value,
    max_depth: usize,
    max_nodes: usize,
) -> Result<(), ActionContractError> {
    let mut stack: Vec<(&Value, usize)> = vec![(value, 0)];
    let mut nodes: usize = 0;
    while let Some((item, depth)) = stack.pop() {
        nodes += 1;
        if depth > max_depth || nodes > max_nodes {
            return Err(ActionContractError::new(
                "automation_document_too_complex",
                "JSON exceeds depth or node budget",
            ));
        }
        match item {
            Value::Object(map) => {
                for child in map.values() {
                    stack.push((child, depth + 1));
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    stack.push((child, depth + 1));
                }
            }
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    if i.unsigned_abs() > (SAFE_INTEGER_MAX as u64) {
                        return Err(ActionContractError::new(
                            "invalid_json",
                            "JSON integers must round-trip exactly through browser clients",
                        ));
                    }
                } else if let Some(u) = n.as_u64() {
                    if u > (SAFE_INTEGER_MAX as u64) {
                        return Err(ActionContractError::new(
                            "invalid_json",
                            "JSON integers must round-trip exactly through browser clients",
                        ));
                    }
                } else if let Some(f) = n.as_f64() {
                    if !f.is_finite() {
                        return Err(ActionContractError::new(
                            "invalid_json",
                            "JSON numbers must be finite",
                        ));
                    }
                }
            }
            Value::Null | Value::Bool(_) | Value::String(_) => {}
        }
    }
    Ok(())
}

fn check_schema_meta_safety(schema: &Value) -> Result<(), ActionContractError> {
    if !schema.is_object() {
        return Err(ActionContractError::new(
            "invalid_action_contract",
            "Action schema must be an object",
        ));
    }
    let mut stack: Vec<&Value> = vec![schema];
    while let Some(node) = stack.pop() {
        match node {
            Value::Object(map) => {
                for forbidden in ["$id", "$anchor", "$dynamicAnchor"] {
                    if map.contains_key(forbidden) {
                        return Err(ActionContractError::new(
                            "invalid_action_contract",
                            "Action schemas cannot redefine resource scope",
                        ));
                    }
                }
                for ref_key in ["$ref", "$dynamicRef"] {
                    if let Some(rv) = map.get(ref_key) {
                        if !rv.as_str().is_some_and(|s| s.starts_with("#/")) {
                            return Err(ActionContractError::new(
                                "invalid_action_contract",
                                "Action schemas cannot fetch remote resources",
                            ));
                        }
                    }
                }
                if let Some(ty) = map.get("type") {
                    let valid_type_name = |s: &str| {
                        matches!(
                            s,
                            "null"
                                | "boolean"
                                | "object"
                                | "array"
                                | "number"
                                | "string"
                                | "integer"
                        )
                    };
                    let ok = match ty {
                        Value::String(s) => valid_type_name(s),
                        Value::Array(arr) => {
                            !arr.is_empty()
                                && arr.iter().all(|v| v.as_str().is_some_and(valid_type_name))
                        }
                        _ => false,
                    };
                    if !ok {
                        return Err(ActionContractError::new(
                            "invalid_action_contract",
                            "Malformed action schema",
                        ));
                    }
                }
                if let Some(req) = map.get("required") {
                    if !req
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_string))
                    {
                        return Err(ActionContractError::new(
                            "invalid_action_contract",
                            "Malformed action schema",
                        ));
                    }
                }
                if let Some(props) = map.get("properties") {
                    if !props.is_object() {
                        return Err(ActionContractError::new(
                            "invalid_action_contract",
                            "Malformed action schema",
                        ));
                    }
                }
                if let Some(ap) = map.get("additionalProperties") {
                    if !ap.is_boolean() && !ap.is_object() {
                        return Err(ActionContractError::new(
                            "invalid_action_contract",
                            "Malformed action schema",
                        ));
                    }
                }
                for k in [
                    "minLength",
                    "maxLength",
                    "minItems",
                    "maxItems",
                    "minProperties",
                    "maxProperties",
                ] {
                    if let Some(v) = map.get(k) {
                        if as_strict_i64(v).is_none_or(|n| n < 0) {
                            return Err(ActionContractError::new(
                                "invalid_action_contract",
                                "Malformed action schema",
                            ));
                        }
                    }
                }
                for child in map.values() {
                    stack.push(child);
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn write_json_str_utf8(s: &str, out: &mut String) {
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
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_py_float(f: f64, raw: &serde_json::Number) -> Result<String, String> {
    if !f.is_finite() {
        return Err("Out of range float values are not JSON compliant".to_owned());
    }
    let s = serde_json::to_string(raw).map_err(|e| e.to_string())?;
    if let Some(pos) = s.find(['e', 'E']) {
        let mut mantissa = &s[..pos];
        if let Some(stripped) = mantissa.strip_suffix(".0") {
            mantissa = stripped;
        }
        let exp = &s[pos + 1..];
        let (sign, digits) = if let Some(rest) = exp.strip_prefix('-') {
            ('-', rest)
        } else if let Some(rest) = exp.strip_prefix('+') {
            ('+', rest)
        } else {
            ('+', exp)
        };
        if digits.len() == 1 {
            return Ok(format!("{mantissa}e{sign}0{digits}"));
        }
        return Ok(format!("{mantissa}e{sign}{digits}"));
    }
    let abs = f.abs();
    if abs > 0.0 && abs < 1e-4 {
        let neg = if f.is_sign_negative() { "-" } else { "" };
        let stripped = s.strip_prefix('-').unwrap_or(&s);
        if let Some(after_dot) = stripped.strip_prefix("0.") {
            let zeros = after_dot.bytes().take_while(|&b| b == b'0').count();
            let sig = &after_dot[zeros..];
            let exp_val = zeros + 1;
            let mant = if sig.len() == 1 {
                sig.to_owned()
            } else {
                format!("{}.{}", &sig[..1], &sig[1..])
            };
            return Ok(format!("{neg}{mant}e-{exp_val:02}"));
        }
    }
    Ok(s)
}

fn write_canonical_json_utf8(value: &Value, out: &mut String) -> Result<(), String> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_py_float(f, n)?);
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_json_str_utf8(s, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json_utf8(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_str_utf8(k, out);
                out.push(':');
                write_canonical_json_utf8(&map[k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Validate an automation action contract descriptor and return its canonical
/// normalized representation.
pub fn validate_action_contract_doc(value: &Value) -> Result<Value, ActionContractError> {
    check_json_bounds(value, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    let Some(obj) = value.as_object() else {
        return Err(ActionContractError::new(
            "invalid_action_contract",
            "Invalid action descriptor",
        ));
    };
    let req_keys = [
        "id",
        "version",
        "input",
        "output",
        "effect",
        "recovery",
        "requiredScopes",
    ];
    if obj.len() != req_keys.len() || !req_keys.iter().all(|k| obj.contains_key(*k)) {
        return Err(ActionContractError::new(
            "invalid_action_contract",
            "Invalid action descriptor",
        ));
    }
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    let version = obj.get("version").and_then(as_strict_i64);
    let effect = obj.get("effect").and_then(Value::as_str).unwrap_or("");
    let recovery = obj.get("recovery").and_then(Value::as_str).unwrap_or("");
    let Some(version) = version.filter(|&v| v >= 1) else {
        return Err(ActionContractError::new(
            "invalid_action_contract",
            "Invalid action identity or effect policy",
        ));
    };
    if !is_valid_entity_id(id)
        || !matches!(effect, "read" | "presentation" | "write" | "agent")
        || !matches!(recovery, "replay" | "reconcile")
    {
        return Err(ActionContractError::new(
            "invalid_action_contract",
            "Invalid action identity or effect policy",
        ));
    }
    let Some(scopes_arr) = obj
        .get("requiredScopes")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return Err(ActionContractError::new(
            "invalid_action_contract",
            "Action requires explicit unique scopes",
        ));
    };
    let mut seen_scopes: HashSet<&str> = HashSet::new();
    let mut scopes: Vec<String> = Vec::with_capacity(scopes_arr.len());
    for sv in scopes_arr {
        let Some(s) = sv.as_str() else {
            return Err(ActionContractError::new(
                "invalid_action_contract",
                "Action requires explicit unique scopes",
            ));
        };
        let char_len = s.chars().count();
        if !(1..=128).contains(&char_len) || !seen_scopes.insert(s) {
            return Err(ActionContractError::new(
                "invalid_action_contract",
                "Action requires explicit unique scopes",
            ));
        }
        scopes.push(s.to_owned());
    }
    if (effect == "write" || effect == "agent") && recovery != "reconcile" {
        return Err(ActionContractError::new(
            "unsafe_action_recovery",
            "External effects must declare reconciliation",
        ));
    }
    let input_val = obj.get("input").unwrap_or(&Value::Null);
    let output_val = obj.get("output").unwrap_or(&Value::Null);
    check_schema_meta_safety(input_val)?;
    check_schema_meta_safety(output_val)?;
    let mut input_json = String::new();
    write_canonical_json_utf8(input_val, &mut input_json)
        .map_err(|msg| ActionContractError::new("value_error", msg))?;
    let mut output_json = String::new();
    write_canonical_json_utf8(output_val, &mut output_json)
        .map_err(|msg| ActionContractError::new("value_error", msg))?;
    Ok(json!({
        "id": id,
        "version": version,
        "input_schema_json": input_json,
        "output_schema_json": output_json,
        "effect": effect,
        "recovery": recovery,
        "required_scopes": scopes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_safe_action_and_rejects_unsafe_recovery_or_remote_ref() {
        let good = json!({
            "id": "task.write_note",
            "version": 1,
            "input": {"type": "object", "properties": {"text": {"type": "string"}}},
            "output": {"type": "object"},
            "effect": "write",
            "recovery": "reconcile",
            "requiredScopes": ["tasks:write"]
        });
        let normalized = validate_action_contract_doc(&good).expect("valid action");
        assert_eq!(normalized["id"], "task.write_note");
        assert_eq!(normalized["effect"], "write");

        let unsafe_write = json!({
            "id": "task.write_note",
            "version": 1,
            "input": {"type": "object"},
            "output": {"type": "object"},
            "effect": "write",
            "recovery": "replay",
            "requiredScopes": ["tasks:write"]
        });
        assert_eq!(
            validate_action_contract_doc(&unsafe_write)
                .unwrap_err()
                .code,
            "unsafe_action_recovery"
        );

        let remote_ref = json!({
            "id": "task.read",
            "version": 1,
            "input": {"$ref": "https://evil.example/schema.json"},
            "output": {"type": "object"},
            "effect": "read",
            "recovery": "replay",
            "requiredScopes": ["tasks:read"]
        });
        assert_eq!(
            validate_action_contract_doc(&remote_ref).unwrap_err().code,
            "invalid_action_contract"
        );
    }
}
