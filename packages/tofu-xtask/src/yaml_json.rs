//! Shared YAML/JSON formatting helpers for contract renderers: duplicate-key
//! rejecting YAML loading and deterministic JSON rendering matching the
//! historical contract byte-formatting conventions.
//!
//! Python literal/pprint emitters were retired with the Python tree; only
//! YAML/JSON helpers used by Rust, TypeScript, Kotlin, Swift, C, and JSON
//! contract renderers remain.

use serde_json::{Map, Number, Value};

/// Load a YAML document into `serde_json::Value`, rejecting duplicate mapping
/// keys and preserving key insertion order (matching Python's `_UniqueKeyLoader`).
pub fn load_yaml_unique(text: &str, what: &str) -> Result<Value, String> {
    let yaml_value: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|error| format!("{what}: {error}"))?;
    yaml_to_json(yaml_value, what)
}

fn yaml_to_json(value: serde_yaml::Value, what: &str) -> Result<Value, String> {
    match value {
        serde_yaml::Value::Null => Ok(Value::Null),
        serde_yaml::Value::Bool(flag) => Ok(Value::Bool(flag)),
        serde_yaml::Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                Ok(Value::Number(Number::from(i)))
            } else if let Some(u) = number.as_u64() {
                Ok(Value::Number(Number::from(u)))
            } else if let Some(f) = number.as_f64() {
                Number::from_f64(f)
                    .map(Value::Number)
                    .ok_or_else(|| format!("{what}: non-finite number in YAML"))
            } else {
                Err(format!("{what}: unsupported YAML number"))
            }
        }
        serde_yaml::Value::String(text) => Ok(Value::String(text)),
        serde_yaml::Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(yaml_to_json(item, what)?);
            }
            Ok(Value::Array(out))
        }
        serde_yaml::Value::Mapping(mapping) => {
            let mut out = Map::with_capacity(mapping.len());
            for (key, val) in mapping {
                let key_str = match key {
                    serde_yaml::Value::String(text) => text,
                    other => {
                        return Err(format!(
                            "{what}: expected string mapping key, got {other:?}"
                        ));
                    }
                };
                if out.contains_key(&key_str) {
                    return Err(format!("{what}: duplicate contract key {key_str:?}"));
                }
                out.insert(key_str, yaml_to_json(val, what)?);
            }
            Ok(Value::Object(out))
        }
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(tagged.value, what),
    }
}

/// Recursively sort all JSON object keys alphabetically.
fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(sort_json_keys).collect()),
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut sorted = Map::with_capacity(entries.len());
            for (key, val) in entries {
                sorted.insert(key.clone(), sort_json_keys(val));
            }
            Value::Object(sorted)
        }
        other => other.clone(),
    }
}

/// Exact mirror of `json.dumps(value, ensure_ascii=False)` (default separators).
pub fn python_json_compact(value: &Value) -> Result<String, String> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_string(value).map_err(|error| format!("json encode: {error}"))
        }
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(python_json_compact(item)?);
            }
            Ok(format!("[{}]", parts.join(", ")))
        }
        Value::Object(map) => {
            let mut parts = Vec::with_capacity(map.len());
            for (key, val) in map {
                let key_json =
                    serde_json::to_string(key).map_err(|error| format!("json key: {error}"))?;
                parts.push(format!("{key_json}: {}", python_json_compact(val)?));
            }
            Ok(format!("{{{}}}", parts.join(", ")))
        }
    }
}

/// Exact mirror of `json.dumps(value, ensure_ascii=False, sort_keys=True, indent=2)`.
pub fn python_json_pretty_sorted(value: &Value) -> Result<String, String> {
    let sorted = sort_json_keys(value);
    serde_json::to_string_pretty(&sorted).map_err(|error| format!("json encode: {error}"))
}

/// Exact mirror of `json.dumps` string escaping with `ensure_ascii=True`.
pub fn python_json_ascii_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x7f => out.push(c),
            c if (c as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// Exact mirror of `json.dumps(value)` (`ensure_ascii=True`, `separators=(', ', ': ')`).
pub fn python_json_ascii(value: &Value) -> Result<String, String> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            serde_json::to_string(value).map_err(|error| format!("json encode: {error}"))
        }
        Value::String(text) => Ok(python_json_ascii_string(text)),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(python_json_ascii(item)?);
            }
            Ok(format!("[{}]", parts.join(", ")))
        }
        Value::Object(map) => {
            let mut parts = Vec::with_capacity(map.len());
            for (key, val) in map {
                parts.push(format!(
                    "{}: {}",
                    python_json_ascii_string(key),
                    python_json_ascii(val)?
                ));
            }
            Ok(format!("{{{}}}", parts.join(", ")))
        }
    }
}

/// Exact mirror of `json.dumps(value, ensure_ascii=False, indent=2)` (preserving key order).
pub fn python_json_pretty(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|error| format!("json encode: {error}"))
}

/// Exact mirror of `json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(',', ':'))`.
pub fn python_json_compact_sorted(value: &Value) -> Result<String, String> {
    let sorted = sort_json_keys(value);
    serde_json::to_string(&sorted).map_err(|error| format!("json encode: {error}"))
}

/// Exact mirror of Python
/// `json.dumps(value, ensure_ascii=True, indent=2, sort_keys=sort_keys)`.
pub fn python_json_ascii_pretty(value: &Value, sort_keys: bool) -> Result<String, String> {
    fn write_val(
        val: &Value,
        sort_keys: bool,
        indent: usize,
        out: &mut String,
    ) -> Result<(), String> {
        match val {
            Value::Null | Value::Bool(_) | Value::Number(_) => {
                let text =
                    serde_json::to_string(val).map_err(|error| format!("json encode: {error}"))?;
                out.push_str(&text);
            }
            Value::String(text) => out.push_str(&python_json_ascii_string(text)),
            Value::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return Ok(());
                }
                out.push_str("[\n");
                let child_indent = indent + 2;
                let pad = " ".repeat(child_indent);
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&pad);
                    write_val(item, sort_keys, child_indent, out)?;
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent));
                out.push(']');
            }
            Value::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return Ok(());
                }
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                if sort_keys {
                    entries.sort_by_key(|(key, _)| *key);
                }
                out.push_str("{\n");
                let child_indent = indent + 2;
                let pad = " ".repeat(child_indent);
                for (index, (key, item)) in entries.into_iter().enumerate() {
                    if index > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&pad);
                    out.push_str(&python_json_ascii_string(key));
                    out.push_str(": ");
                    write_val(item, sort_keys, child_indent, out)?;
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent));
                out.push('}');
            }
        }
        Ok(())
    }

    let mut out = String::new();
    write_val(value, sort_keys, 0, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{load_yaml_unique, python_json_ascii_pretty};
    use serde_json::json;

    #[test]
    fn yaml_loader_rejects_duplicate_keys() {
        let error = load_yaml_unique("a: 1\na: 2\n", "test.yaml").unwrap_err();
        assert!(
            error.contains("duplicate"),
            "expected duplicate key error, got: {error}"
        );
    }

    #[test]
    fn json_pretty_is_ascii_and_sorted_like_python() {
        let doc = json!({"b": ["é", 1.5], "a": true});
        let rendered = python_json_ascii_pretty(&doc, true).unwrap();
        assert!(
            rendered
                .starts_with("{\n  \"a\": true,\n  \"b\": [\n    \"\\u00e9\",\n    1.5\n  ]\n}"),
            "unexpected rendering: {rendered}"
        );
    }
}
