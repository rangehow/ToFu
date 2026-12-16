//! Moonshot-flavoured JSON Schema (MFJS) wire projection and validation.
//!
//! Mirrors `packages/tofu-core-rs/src/tools_catalog` with full semantic fidelity.

use std::collections::HashSet;

use serde_json::{Map, Value};

const MFJS_TYPES: &[&str] = &[
    "array", "boolean", "integer", "null", "number", "object", "string",
];

const MFJS_KEYS: &[&str] = &[
    "additionalProperties",
    "anyOf",
    "default",
    "description",
    "enum",
    "items",
    "properties",
    "required",
    "type",
];

pub fn pointer_escape(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

pub fn pointer_unescape(value: &str) -> String {
    value.replace("~1", "/").replace("~0", "~")
}

fn enum_kind(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "string",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else if n.as_f64().is_some_and(f64::is_finite) {
                "number"
            } else {
                ""
            }
        }
        _ => "",
    }
}

fn valid_mfjs_enum(value: &Value) -> bool {
    let Some(items) = value.as_array() else {
        return false;
    };
    if items.is_empty() {
        return false;
    }
    let mut kind: Option<&str> = None;
    for item in items {
        let k = enum_kind(item);
        if k.is_empty() {
            return false;
        }
        match kind {
            None => kind = Some(k),
            Some(prev) if prev != k => return false,
            _ => {}
        }
    }
    kind.is_some()
}

fn project_node(schema: &Value, path: &str) -> (Value, Vec<String>, String, bool) {
    if schema.is_boolean() {
        return (
            Value::Object(Map::new()),
            vec![path.to_string()],
            String::new(),
            false,
        );
    }
    let Some(schema_map) = schema.as_object() else {
        return (
            Value::Object(Map::new()),
            Vec::new(),
            format!("{path} must be an object schema"),
            false,
        );
    };

    let mut out = Map::new();
    let mut repairs: Vec<String> = Vec::new();
    let mut saw_pattern_properties = false;
    let mut saw_tuple_items = false;

    for (key, value) in schema_map {
        let key_path = format!("{path}.{key}");
        if matches!(key.as_str(), "definitions" | "$defs" | "$ref") {
            repairs.push(key_path);
            continue;
        }
        if key == "patternProperties" {
            saw_pattern_properties = true;
            repairs.push(key_path);
            continue;
        }
        if key == "prefixItems" || (key == "items" && value.is_array()) {
            saw_tuple_items = true;
            repairs.push(key_path);
            continue;
        }
        if !MFJS_KEYS.contains(&key.as_str()) {
            repairs.push(key_path);
            continue;
        }

        match key.as_str() {
            "description" => {
                if value.is_string() {
                    out.insert(key.clone(), value.clone());
                } else {
                    repairs.push(key_path);
                }
            }
            "default" | "type" | "required" => {
                out.insert(key.clone(), value.clone());
            }
            "enum" => {
                if valid_mfjs_enum(value) {
                    out.insert(key.clone(), value.clone());
                } else {
                    repairs.push(key_path);
                }
            }
            "properties" => {
                let Some(props) = value.as_object() else {
                    return (
                        schema.clone(),
                        repairs,
                        format!("{key_path} must be an object"),
                        false,
                    );
                };
                let mut projected_properties = Map::new();
                for (name, child) in props {
                    let (projected, child_repairs, error, _) =
                        project_node(child, &format!("{key_path}.{name}"));
                    if !error.is_empty() {
                        return (schema.clone(), repairs, error, false);
                    }
                    projected_properties.insert(name.clone(), projected);
                    repairs.extend(child_repairs);
                }
                out.insert(key.clone(), Value::Object(projected_properties));
            }
            "anyOf" => {
                let Some(branches) = value.as_array() else {
                    return (
                        schema.clone(),
                        repairs,
                        format!("{key_path} must be a non-empty array"),
                        false,
                    );
                };
                if branches.is_empty() {
                    return (
                        schema.clone(),
                        repairs,
                        format!("{key_path} must be a non-empty array"),
                        false,
                    );
                }
                let mut projected_branches: Vec<Value> = Vec::new();
                let mut unconstrained = false;
                for (index, child) in branches.iter().enumerate() {
                    if child == &Value::Bool(false) {
                        repairs.push(format!("{key_path}[{index}]"));
                        continue;
                    }
                    if child == &Value::Bool(true) {
                        repairs.push(format!("{key_path}[{index}]"));
                        unconstrained = true;
                        break;
                    }
                    let (projected, child_repairs, error, _) =
                        project_node(child, &format!("{key_path}[{index}]"));
                    if !error.is_empty() {
                        return (schema.clone(), repairs, error, false);
                    }
                    let is_empty_obj = projected.as_object().is_some_and(Map::is_empty);
                    projected_branches.push(projected);
                    repairs.extend(child_repairs);
                    if is_empty_obj {
                        unconstrained = true;
                        break;
                    }
                }
                if unconstrained || projected_branches.is_empty() {
                    repairs.push(key_path);
                } else {
                    out.insert(key.clone(), Value::Array(projected_branches));
                }
            }
            "additionalProperties" => {
                if value.is_boolean() {
                    out.insert(key.clone(), value.clone());
                } else if value.is_object() {
                    let (projected, child_repairs, error, _) = project_node(value, &key_path);
                    if !error.is_empty() {
                        return (schema.clone(), repairs, error, false);
                    }
                    out.insert(key.clone(), projected);
                    repairs.extend(child_repairs);
                } else {
                    out.insert(key.clone(), Value::Bool(true));
                    repairs.push(key_path);
                }
            }
            "items" => {
                if value.is_object() {
                    let (projected, child_repairs, error, _) = project_node(value, &key_path);
                    if !error.is_empty() {
                        return (schema.clone(), repairs, error, false);
                    }
                    out.insert(key.clone(), projected);
                    repairs.extend(child_repairs);
                } else {
                    out.insert(key.clone(), Value::Object(Map::new()));
                    repairs.push(key_path);
                }
            }
            _ => {}
        }
    }

    if saw_pattern_properties && out.get("additionalProperties") != Some(&Value::Bool(true)) {
        out.insert("additionalProperties".into(), Value::Bool(true));
        repairs.push(format!("{path}.additionalProperties"));
    }
    if saw_tuple_items {
        out.insert("items".into(), Value::Object(Map::new()));
    }

    if let Some(req_arr) = out.get("required").and_then(Value::as_array) {
        if req_arr.iter().all(Value::is_string) {
            let req_names: Vec<String> = req_arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            let mut projected_props = out
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut any_missing = false;
            for name in &req_names {
                if !projected_props.contains_key(name) {
                    projected_props.insert(name.clone(), Value::Object(Map::new()));
                    any_missing = true;
                }
            }
            if any_missing {
                out.insert("properties".into(), Value::Object(projected_props));
                repairs.push(format!("{path}.required"));
            }
        }
    }

    let out_val = Value::Object(out);
    if repairs.is_empty() && &out_val == schema {
        return (schema.clone(), repairs, String::new(), true);
    }
    (out_val, repairs, String::new(), false)
}

#[derive(Debug, Clone)]
pub struct MfjsProjection {
    pub schema: Value,
    pub repairs: Vec<String>,
    pub error: String,
    pub unchanged: bool,
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

pub fn project_mfjs_schema(schema: &Value, path: &str) -> MfjsProjection {
    if !schema.is_object() {
        return MfjsProjection {
            schema: schema.clone(),
            repairs: Vec::new(),
            error: format!("{path} must be an object schema"),
            unchanged: true,
        };
    }
    let inlined = crate::schema::inline_schema_defs(schema);
    let defs_inlined = &inlined != schema;
    let (projected, child_repairs, error, node_unchanged) = project_node(&inlined, path);
    let mut repairs = Vec::new();
    if defs_inlined {
        repairs.push(format!("{path}.$defs"));
    }
    repairs.extend(child_repairs);
    let repairs = dedup_preserve_order(repairs);
    let unchanged = error.is_empty() && repairs.is_empty() && node_unchanged && !defs_inlined;
    MfjsProjection {
        schema: projected,
        repairs,
        error,
        unchanged,
    }
}

fn schema_error_inner(schema: &Value, path: &str, root: bool) -> String {
    let Some(map) = schema.as_object() else {
        return format!("{path} must be an object schema");
    };
    for key in map.keys() {
        if !MFJS_KEYS.contains(&key.as_str()) {
            return format!("{path} has unsupported MFJS keyword: {key}");
        }
    }
    if root {
        if map.get("type").and_then(Value::as_str) != Some("object") {
            return format!("{path}.type is required and must be object for Kimi");
        }
        if map.contains_key("anyOf") {
            return format!("{path}.anyOf cannot remain at a tool-parameter root");
        }
    }

    if let Some(raw_type) = map.get("type") {
        if !raw_type.is_null() {
            match raw_type.as_str() {
                Some(t) if MFJS_TYPES.contains(&t) => {}
                _ => return format!("{path}.type must be one MFJS type string"),
            }
        }
    }
    if map.contains_key("type") && map.contains_key("anyOf") {
        return format!("{path}.type must be declared inside anyOf branches");
    }
    if let Some(Value::Array(any_of_val)) = map.get("anyOf") {
        for key in ["properties", "required", "additionalProperties"] {
            if map.contains_key(key)
                && any_of_val
                    .iter()
                    .any(|b| b.as_object().is_some_and(|bm| bm.contains_key(key)))
            {
                return format!(
                    "{path}.{key} conflicts with {key} inside anyOf branches; declare it on one side only"
                );
            }
        }
    }
    if let Some(desc) = map.get("description") {
        if !desc.is_string() {
            return format!("{path}.description must be a string");
        }
    }
    if let Some(en) = map.get("enum") {
        if !valid_mfjs_enum(en) {
            return format!("{path}.enum must contain one supported scalar type");
        }
    }
    if let Some(req) = map.get("required") {
        if !req.is_null() {
            let Some(req_arr) = req.as_array() else {
                return format!("{path}.required must be an array of strings");
            };
            if req_arr.iter().any(|v| !v.is_string()) {
                return format!("{path}.required must be an array of strings");
            }
            let props = map.get("properties").and_then(Value::as_object);
            for item in req_arr {
                let name = item.as_str().unwrap_or("");
                if !props.is_some_and(|p| p.contains_key(name)) {
                    return format!("{path}.required has undeclared property: {name}");
                }
            }
        }
    }
    if let Some(props) = map.get("properties") {
        if !props.is_null() {
            let Some(props_map) = props.as_object() else {
                return format!("{path}.properties must be an object");
            };
            for (name, child) in props_map {
                let err = schema_error_inner(child, &format!("{path}.properties.{name}"), false);
                if !err.is_empty() {
                    return err;
                }
            }
        }
    }
    if let Some(any_of) = map.get("anyOf") {
        if !any_of.is_null() {
            let Some(branches) = any_of.as_array() else {
                return format!("{path}.anyOf must be a non-empty schema array");
            };
            if branches.is_empty() {
                return format!("{path}.anyOf must be a non-empty schema array");
            }
            for (index, child) in branches.iter().enumerate() {
                let err = schema_error_inner(child, &format!("{path}.anyOf[{index}]"), false);
                if !err.is_empty() {
                    return err;
                }
            }
        }
    }
    if let Some(additional) = map.get("additionalProperties") {
        if !additional.is_null() && !additional.is_boolean() {
            let err =
                schema_error_inner(additional, &format!("{path}.additionalProperties"), false);
            if !err.is_empty() {
                return err;
            }
        }
    }
    if let Some(items) = map.get("items") {
        if !items.is_null() {
            let err = schema_error_inner(items, &format!("{path}.items"), false);
            if !err.is_empty() {
                return err;
            }
        }
    }

    String::new()
}

pub fn mfjs_schema_error(schema: &Value, path: &str, root: bool) -> String {
    schema_error_inner(schema, path, root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projects_legacy_definitions_and_drops_unsupported_keywords() {
        let schema = json!({
            "type": "object",
            "definitions": {
                "Item": {"type": "string", "minLength": 1}
            },
            "properties": {
                "x": {"$ref": "#/definitions/Item"}
            },
            "required": ["x", "undeclared"]
        });
        let proj = project_mfjs_schema(&schema, "$");
        assert!(proj.error.is_empty());
        assert!(!proj.unchanged);
        assert!(proj.schema.get("$defs").is_none());
        assert!(proj.schema.get("definitions").is_none());
        assert_eq!(proj.schema["properties"]["x"]["type"], "string");
        assert!(proj.schema["properties"]["x"].get("$ref").is_none());
        assert!(proj.schema["properties"].get("undeclared").is_some());
        assert!(!crate::schema::has_schema_defs_or_refs(&proj.schema));
        assert_eq!(mfjs_schema_error(&proj.schema, "$", true), "");
    }
}
