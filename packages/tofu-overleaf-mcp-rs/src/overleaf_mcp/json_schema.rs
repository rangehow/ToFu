#![forbid(unsafe_code)]
//! Shared canonical JSON, SHA-256 sealing, and Draft 2020-12 JSON Schema validation.

use crate::error::{RpcError, RpcResult};
use serde_json::{Map, Value};

/// Maximum canonical environment record size (256 KiB).
pub const MAX_CANONICAL_BYTES: usize = 262_144;

/// Build an `EnvironmentError` RPC error with `code` and optional `uncertain` detail.
pub fn env_err(code: &str, message: impl Into<String>, uncertain: bool) -> RpcError {
    let mut err = RpcError::custom("EnvironmentError", message).with_code(code);
    if uncertain {
        err = err.with_details(serde_json::json!({ "uncertain": true }));
    }
    err
}

/// Recursively sort all JSON object keys lexicographically to match Python `sort_keys=True`.
pub fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut sorted = Map::with_capacity(entries.len());
            for (k, v) in entries {
                sorted.insert(k.clone(), canonical_value(v));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        other => other.clone(),
    }
}

/// Serialize `value` to canonical compact UTF-8 JSON with sorted keys and 256 KiB bound.
pub fn canonical_json(value: &Value) -> RpcResult<String> {
    let sorted = canonical_value(value);
    let raw = serde_json::to_string(&sorted)
        .map_err(|_| env_err("invalid_json", "Finite JSON data is required", false))?;
    if raw.len() > MAX_CANONICAL_BYTES {
        return Err(env_err(
            "record_too_large",
            "Environment record exceeds 256 KiB",
            false,
        ));
    }
    Ok(raw)
}

/// Compute lowercase hex SHA-256 digest of bytes.
pub use tofu_bytes_util::sha256_hex;

/// Compute lowercase hex SHA-256 of canonical JSON representation of `value`.
pub fn seal_value(value: &Value) -> RpcResult<String> {
    let raw = canonical_json(value)?;
    Ok(sha256_hex(raw.as_bytes()))
}

/// Strict integer check matching Python `type(x) is int` (rejects floats like `1.0` and bools).
pub fn as_strict_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Strict unsigned integer check (rejects floats like `1.0` and bools).
pub fn as_strict_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// JSON Schema integer check (accepts integer numbers and integral floats like `1.0`, rejects bools).
pub fn as_schema_i128(value: &Value) -> Option<i128> {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i128::from(i))
            } else if let Some(u) = n.as_u64() {
                Some(i128::from(u))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite()
                    && f.fract() == 0.0
                    && f >= (i64::MIN as f64)
                    && f <= (i64::MAX as f64)
                {
                    Some(f as i128)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// JSON Schema number check (any finite JSON number, never bool).
pub fn as_schema_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// JSON Schema Draft 2020-12 value equality (bool != number; 1 == 1.0).
pub fn json_schema_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(_), Value::Number(_)) => {
            if let (Some(x), Some(y)) = (as_schema_i128(a), as_schema_i128(b)) {
                x == y
            } else if let (Some(x), Some(y)) = (as_schema_f64(a), as_schema_f64(b)) {
                x == y
            } else {
                false
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(l, r)| json_schema_eq(l, r))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|yv| json_schema_eq(v, yv)))
        }
        _ => false,
    }
}

/// `regex::RegexBuilder` documented defaults (10 MiB NFA size limit, matching
/// `tofu-core-rs/src/engine/tools/search.rs`, and 2 MiB hybrid DFA cache) and
/// `regex_automata::meta::Config::get_dfa_size_limit` default (40 KiB) for
/// `fancy_regex::RegexBuilder::delegate_dfa_size_limit`.
const REGEX_SIZE_LIMIT_BYTES: usize = 10 * (1 << 20);
const REGEX_DFA_SIZE_LIMIT_BYTES: usize = 2 * (1 << 20);
const REGEX_AUTOMATA_DFA_SIZE_LIMIT_BYTES: usize = 40 * (1 << 10);

fn pattern_matches(pattern: &str, text: &str) -> bool {
    match regex::RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT_BYTES)
        .build()
    {
        Ok(re) => return re.is_match(text),
        Err(regex::Error::CompiledTooBig(_)) => return false,
        Err(_) => {}
    }
    if let Ok(re) = fancy_regex::RegexBuilder::new(pattern)
        .delegate_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .delegate_dfa_size_limit(REGEX_AUTOMATA_DFA_SIZE_LIMIT_BYTES)
        .build()
    {
        return re.is_match(text).unwrap_or(false);
    }
    false
}

fn type_matches(instance: &Value, expected: &str) -> bool {
    match expected {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "number" => as_schema_f64(instance).is_some(),
        "integer" => as_schema_i128(instance).is_some(),
        _ => false,
    }
}

/// Validate `instance` against a JSON Schema Draft 2020-12 `schema`.
pub fn validate_schema(
    instance: &Value,
    schema: &Value,
    root_defs: Option<&Map<String, Value>>,
) -> bool {
    match schema {
        Value::Bool(b) => *b,
        Value::Object(obj) => {
            let local_defs = obj.get("$defs").and_then(Value::as_object).or(root_defs);

            // Draft 2020-12 evaluates $ref AND sibling keywords.
            if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
                let Some(key) = reference.strip_prefix("#/$defs/") else {
                    return false;
                };
                let Some(defs) = local_defs else {
                    return false;
                };
                let Some(target) = defs.get(key) else {
                    return false;
                };
                if !validate_schema(instance, target, Some(defs)) {
                    return false;
                }
            }

            if let Some(expected_type) = obj.get("type") {
                let matched = match expected_type {
                    Value::String(t) => type_matches(instance, t),
                    Value::Array(types) => types
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|t| type_matches(instance, t)),
                    _ => false,
                };
                if !matched {
                    return false;
                }
            }

            if let Some(const_val) = obj.get("const") {
                if !json_schema_eq(instance, const_val) {
                    return false;
                }
            }

            if let Some(Value::Array(variants)) = obj.get("enum") {
                if !variants.iter().any(|v| json_schema_eq(instance, v)) {
                    return false;
                }
            }

            if let Some(s) = instance.as_str() {
                let char_len = s.chars().count();
                if let Some(min_len) = obj.get("minLength").and_then(as_schema_i128) {
                    if (char_len as i128) < min_len {
                        return false;
                    }
                }
                if let Some(max_len) = obj.get("maxLength").and_then(as_schema_i128) {
                    if (char_len as i128) > max_len {
                        return false;
                    }
                }
                if let Some(pat) = obj.get("pattern").and_then(Value::as_str) {
                    if !pattern_matches(pat, s) {
                        return false;
                    }
                }
            }

            if let Some(num) = as_schema_f64(instance) {
                if let Some(min_v) = obj.get("minimum").and_then(as_schema_f64) {
                    if num < min_v {
                        return false;
                    }
                }
                if let Some(max_v) = obj.get("maximum").and_then(as_schema_f64) {
                    if num > max_v {
                        return false;
                    }
                }
                if let Some(emin_v) = obj.get("exclusiveMinimum").and_then(as_schema_f64) {
                    if num <= emin_v {
                        return false;
                    }
                }
                if let Some(emax_v) = obj.get("exclusiveMaximum").and_then(as_schema_f64) {
                    if num >= emax_v {
                        return false;
                    }
                }
            }

            if let Some(items_arr) = instance.as_array() {
                let len = items_arr.len() as i128;
                if let Some(min_i) = obj.get("minItems").and_then(as_schema_i128) {
                    if len < min_i {
                        return false;
                    }
                }
                if let Some(max_i) = obj.get("maxItems").and_then(as_schema_i128) {
                    if len > max_i {
                        return false;
                    }
                }
                if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
                    for i in 0..items_arr.len() {
                        for j in (i + 1)..items_arr.len() {
                            if json_schema_eq(&items_arr[i], &items_arr[j]) {
                                return false;
                            }
                        }
                    }
                }
                if let Some(item_schema) = obj.get("items") {
                    for item in items_arr {
                        if !validate_schema(item, item_schema, local_defs) {
                            return false;
                        }
                    }
                }
                if let Some(contains_schema) = obj.get("contains") {
                    let matched_count = items_arr
                        .iter()
                        .filter(|item| validate_schema(item, contains_schema, local_defs))
                        .count() as i128;
                    let min_c = obj.get("minContains").and_then(as_schema_i128).unwrap_or(1);
                    if matched_count < min_c {
                        return false;
                    }
                    if let Some(max_c) = obj.get("maxContains").and_then(as_schema_i128) {
                        if matched_count > max_c {
                            return false;
                        }
                    }
                }
            }

            if let Some(map) = instance.as_object() {
                let len = map.len() as i128;
                if let Some(min_p) = obj.get("minProperties").and_then(as_schema_i128) {
                    if len < min_p {
                        return false;
                    }
                }
                if let Some(max_p) = obj.get("maxProperties").and_then(as_schema_i128) {
                    if len > max_p {
                        return false;
                    }
                }
                if let Some(Value::Array(req)) = obj.get("required") {
                    for r in req {
                        let Some(k) = r.as_str() else {
                            return false;
                        };
                        if !map.contains_key(k) {
                            return false;
                        }
                    }
                }
                let props = obj.get("properties").and_then(Value::as_object);
                if let Some(props_map) = props {
                    for (k, prop_schema) in props_map {
                        if let Some(val) = map.get(k) {
                            if !validate_schema(val, prop_schema, local_defs) {
                                return false;
                            }
                        }
                    }
                }
                if let Some(add_props) = obj.get("additionalProperties") {
                    for (k, val) in map {
                        let known = props.is_some_and(|p| p.contains_key(k));
                        if !known && !validate_schema(val, add_props, local_defs) {
                            return false;
                        }
                    }
                }
            }

            if let Some(Value::Array(subs)) = obj.get("allOf") {
                for sub in subs {
                    if !validate_schema(instance, sub, local_defs) {
                        return false;
                    }
                }
            }
            if let Some(Value::Array(subs)) = obj.get("anyOf") {
                if !subs
                    .iter()
                    .any(|sub| validate_schema(instance, sub, local_defs))
                {
                    return false;
                }
            }
            if let Some(Value::Array(subs)) = obj.get("oneOf") {
                let count = subs
                    .iter()
                    .filter(|sub| validate_schema(instance, sub, local_defs))
                    .count();
                if count != 1 {
                    return false;
                }
            }
            if let Some(not_schema) = obj.get("not") {
                if validate_schema(instance, not_schema, local_defs) {
                    return false;
                }
            }
            if let Some(if_schema) = obj.get("if") {
                if validate_schema(instance, if_schema, local_defs) {
                    if let Some(then_schema) = obj.get("then") {
                        if !validate_schema(instance, then_schema, local_defs) {
                            return false;
                        }
                    }
                } else if let Some(else_schema) = obj.get("else") {
                    if !validate_schema(instance, else_schema, local_defs) {
                        return false;
                    }
                }
            }

            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_sorts_keys_recursively_and_bounds_size() {
        let v = json!({"b": 1, "a": {"d": 2, "c": 3}});
        assert_eq!(canonical_json(&v).unwrap(), r#"{"a":{"c":3,"d":2},"b":1}"#);
        let huge = json!({"x": "a".repeat(MAX_CANONICAL_BYTES + 1)});
        let err = canonical_json(&huge).unwrap_err();
        assert_eq!(err.code(), Some("record_too_large"));
    }

    #[test]
    fn schema_validates_lookahead_and_ref_siblings() {
        let schema = json!({
            "$defs": {
                "Item": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "enum": ["a", "b", "c"] }
                    }
                }
            },
            "type": "object",
            "properties": {
                "path": { "type": "string", "pattern": "^(?!/)(?!.*(?:^|/)\\.\\.(?:/|$)).+$" },
                "item": {
                    "$ref": "#/$defs/Item",
                    "properties": { "name": { "enum": ["a", "b"] } }
                }
            }
        });
        assert!(validate_schema(
            &json!({"path": "ok/file.txt", "item": {"name": "a"}}),
            &schema,
            None
        ));
        assert!(!validate_schema(
            &json!({"path": "../escape", "item": {"name": "a"}}),
            &schema,
            None
        ));
        assert!(!validate_schema(
            &json!({"path": "ok", "item": {"name": "c"}}),
            &schema,
            None
        ));
    }

    #[test]
    fn strict_int_rejects_floats_and_bools() {
        assert_eq!(as_strict_i64(&json!(1)), Some(1));
        assert_eq!(as_strict_i64(&json!(1.0)), None);
        assert_eq!(as_strict_i64(&json!(true)), None);
        assert_eq!(as_schema_i128(&json!(1.0)), Some(1));
        assert_eq!(as_schema_i128(&json!(true)), None);
    }

    #[test]
    fn pattern_matches_rejects_invalid_and_oversized_patterns() {
        assert!(pattern_matches(r"^[a-z]+$", "abc"));
        assert!(!pattern_matches(r"^[a-z]+$", "123"));
        assert!(pattern_matches(r"^(?=.*[a-z])[a-z0-9]+$", "a1"));
        assert!(!pattern_matches(r"^(?=.*[a-z])[a-z0-9]+$", "12"));
        assert!(!pattern_matches("[unterminated", "a"));
        assert!(!pattern_matches(r"\p{L}{1000}", "a"));
        assert!(!pattern_matches(r"(?=a)\p{L}{1000}", "a"));
    }
}
