//! Shared helpers for the retained wire-fixture generator: duplicate-key
//! rejecting YAML loading and Python-compatible `json.dumps(ensure_ascii=True,
//! indent=2, sort_keys=True)` rendering.
//!
//! The Python literal/pprint emitters were retired with the Python tree; only
//! the formatting the golden fixtures actually compare against remains.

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

/// Exact mirror of Python `json.dumps` string escaping with `ensure_ascii=True`.
fn python_json_ascii_string(text: &str) -> String {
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
