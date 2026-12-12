//! Canonical key order for provider-visible tool definitions.
//!
//! Mirrors `packages/tofu-core-rs/src/tools_catalog` byte-for-byte. Only reorders keys at the
//! tool object, `function` object, and root `parameters` / `input_schema`
//! object levels; nested property schemas keep their producer order.

use serde_json::{Map, Value};

const TOOL_KEY_ORDER: &[&str] = &[
    "type",
    "function",
    "name",
    "description",
    "input_schema",
    "parameters",
    "strict",
    "cache_control",
];

const FUNCTION_KEY_ORDER: &[&str] = &["name", "description", "parameters", "strict"];

const SCHEMA_ROOT_KEY_ORDER: &[&str] = &[
    "type",
    "description",
    "title",
    "properties",
    "required",
    "additionalProperties",
    "patternProperties",
    "items",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "$defs",
    "$ref",
];

fn ordered_keys(node: &Map<String, Value>, order: &[&str]) -> Vec<String> {
    let mut result = Vec::with_capacity(node.len());
    for &key in order {
        if node.contains_key(key) {
            result.push(key.to_string());
        }
    }
    let mut extras: Vec<String> = node
        .keys()
        .filter(|k| !order.contains(&k.as_str()))
        .cloned()
        .collect();
    extras.sort();
    result.extend(extras);
    result
}

fn is_already_ordered(node: &Map<String, Value>, ordered: &[String]) -> bool {
    node.len() == ordered.len() && node.keys().zip(ordered.iter()).all(|(a, b)| a == b)
}

fn canonical_dict(node: &Map<String, Value>, order: &[&str]) -> Option<Map<String, Value>> {
    let ordered = ordered_keys(node, order);
    if is_already_ordered(node, &ordered) {
        return None;
    }
    let mut out = Map::with_capacity(node.len());
    for key in ordered {
        if let Some(val) = node.get(&key) {
            out.insert(key, val.clone());
        }
    }
    Some(out)
}

fn canonical_schema(node: &Map<String, Value>) -> Option<Map<String, Value>> {
    canonical_dict(node, SCHEMA_ROOT_KEY_ORDER)
}

fn canonical_function(node: &Map<String, Value>) -> Option<Map<String, Value>> {
    let ordered = ordered_keys(node, FUNCTION_KEY_ORDER);
    if is_already_ordered(node, &ordered) {
        if let Some(Value::Object(params)) = node.get("parameters") {
            if let Some(projected) = canonical_schema(params) {
                let mut out = node.clone();
                out.insert("parameters".into(), Value::Object(projected));
                return Some(out);
            }
        }
        return None;
    }
    let mut out = Map::with_capacity(node.len());
    for key in ordered {
        let Some(val) = node.get(&key) else {
            continue;
        };
        if key == "parameters" {
            if let Value::Object(params) = val {
                let projected = canonical_schema(params).unwrap_or_else(|| params.clone());
                out.insert(key, Value::Object(projected));
                continue;
            }
        }
        out.insert(key, val.clone());
    }
    Some(out)
}

fn canonical_tool_map(node: &Map<String, Value>) -> Option<Map<String, Value>> {
    let ordered = ordered_keys(node, TOOL_KEY_ORDER);
    if is_already_ordered(node, &ordered) {
        if let Some(Value::Object(func)) = node.get("function") {
            if let Some(projected) = canonical_function(func) {
                let mut out = node.clone();
                out.insert("function".into(), Value::Object(projected));
                return Some(out);
            }
            return None;
        }
        if let Some(Value::Object(params)) = node.get("parameters") {
            if let Some(projected) = canonical_schema(params) {
                let mut out = node.clone();
                out.insert("parameters".into(), Value::Object(projected));
                return Some(out);
            }
            return None;
        }
        if let Some(Value::Object(schema)) = node.get("input_schema") {
            if let Some(projected) = canonical_schema(schema) {
                let mut out = node.clone();
                out.insert("input_schema".into(), Value::Object(projected));
                return Some(out);
            }
            return None;
        }
        return None;
    }
    let mut out = Map::with_capacity(node.len());
    for key in ordered {
        let Some(val) = node.get(&key) else {
            continue;
        };
        if key == "function" {
            if let Value::Object(func) = val {
                let projected = canonical_function(func).unwrap_or_else(|| func.clone());
                out.insert(key, Value::Object(projected));
                continue;
            }
        } else if key == "parameters" || key == "input_schema" {
            if let Value::Object(schema) = val {
                let projected = canonical_schema(schema).unwrap_or_else(|| schema.clone());
                out.insert(key, Value::Object(projected));
                continue;
            }
        }
        out.insert(key, val.clone());
    }
    Some(out)
}

/// Canonicalize a tool definition. Returns `(value, changed)`.
pub fn canonicalize_tool_definition(tool: &Value) -> (Value, bool) {
    let Some(map) = tool.as_object() else {
        return (tool.clone(), false);
    };
    match canonical_tool_map(map) {
        Some(projected) => (Value::Object(projected), true),
        None => (tool.clone(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reorders_tool_function_and_root_schema() {
        let input = json!({
            "function": {
                "parameters": {
                    "required": ["a"],
                    "properties": {"z": {"type": "string"}, "a": {"type": "integer"}},
                    "type": "object"
                },
                "description": "desc",
                "name": "my_tool"
            },
            "type": "function"
        });
        let (out, changed) = canonicalize_tool_definition(&input);
        assert!(changed);
        let keys: Vec<&str> = out
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["type", "function"]);
        let fn_keys: Vec<&str> = out["function"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(fn_keys, vec!["name", "description", "parameters"]);
        let p_keys: Vec<&str> = out["function"]["parameters"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(p_keys, vec!["type", "properties", "required"]);
        // Property member order stays untouched
        let prop_keys: Vec<&str> = out["function"]["parameters"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(prop_keys, vec!["z", "a"]);

        // Re-running is a no-op
        let (_out2, changed2) = canonicalize_tool_definition(&out);
        assert!(!changed2);
    }
}
