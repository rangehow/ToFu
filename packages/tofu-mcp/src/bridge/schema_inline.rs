//! Cycle-safe `$defs`/`definitions`/`$ref` inlining for MCP JSON Schemas.

use serde_json::{Map, Value};

const STRIPPED_SCHEMA_META_KEYS: [&str; 10] = [
    "$defs",
    "definitions",
    "$ref",
    "$schema",
    "$id",
    "$comment",
    "$vocabulary",
    "$anchor",
    "$dynamicAnchor",
    "$dynamicRef",
];
const MAP_OF_SCHEMAS_KEYS: [&str; 3] = ["dependentSchemas", "patternProperties", "properties"];
const LIST_OF_SCHEMAS_KEYS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];
const SINGLE_SCHEMA_KEYS: [&str; 12] = [
    "additionalItems",
    "additionalProperties",
    "contains",
    "contentSchema",
    "else",
    "if",
    "items",
    "not",
    "propertyNames",
    "then",
    "unevaluatedItems",
    "unevaluatedProperties",
];

fn pointer_unescape(seg: &str) -> String {
    seg.replace("~1", "/").replace("~0", "~")
}

fn follow_pointer<'a>(mut cur: &'a Value, segments: &[String]) -> Option<&'a Value> {
    for seg in segments {
        match cur {
            Value::Object(map) => cur = map.get(seg)?,
            Value::Array(arr) => cur = arr.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        }
    }
    Some(cur)
}

fn schema_needs_inline(value: &Value) -> bool {
    let Value::Object(map) = value else {
        return false;
    };
    if map
        .keys()
        .any(|k| STRIPPED_SCHEMA_META_KEYS.contains(&k.as_str()))
    {
        return true;
    }
    for key in MAP_OF_SCHEMAS_KEYS {
        if let Some(Value::Object(children)) = map.get(key) {
            if children.values().any(schema_needs_inline) {
                return true;
            }
        }
    }
    if let Some(Value::Object(deps)) = map.get("dependencies") {
        if deps.values().any(schema_needs_inline) {
            return true;
        }
    }
    for key in LIST_OF_SCHEMAS_KEYS {
        if let Some(Value::Array(items)) = map.get(key) {
            if items.iter().any(schema_needs_inline) {
                return true;
            }
        }
    }
    for key in SINGLE_SCHEMA_KEYS {
        match map.get(key) {
            Some(child @ Value::Object(_)) if schema_needs_inline(child) => return true,
            Some(Value::Array(items)) if items.iter().any(schema_needs_inline) => return true,
            _ => {}
        }
    }
    false
}

struct InlineScope<'a> {
    root: &'a Value,
    defs_layers: Vec<&'a Map<String, Value>>,
    legacy_layers: Vec<&'a Map<String, Value>>,
}

impl<'a> InlineScope<'a> {
    fn resolve(&self, reference: &str) -> Option<&'a Value> {
        if reference == "#" {
            return Some(self.root);
        }
        let pointer = reference.strip_prefix("#/")?;
        let segments: Vec<String> = pointer.split('/').map(pointer_unescape).collect();
        if segments.is_empty() {
            return Some(self.root);
        }
        if segments[0] == "$defs" && segments.len() >= 2 {
            for layer in self.defs_layers.iter().rev() {
                if let Some(base) = layer.get(&segments[1]) {
                    return follow_pointer(base, &segments[2..]);
                }
            }
        } else if segments[0] == "definitions" && segments.len() >= 2 {
            for layer in self.legacy_layers.iter().rev() {
                if let Some(base) = layer.get(&segments[1]) {
                    return follow_pointer(base, &segments[2..]);
                }
            }
        }
        follow_pointer(self.root, &segments)
    }
}

fn cyclic_fallback(target: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Value::Object(map) = target else {
        return out;
    };
    if let Some(desc) = map.get("description").filter(|v| v.is_string()) {
        out.insert("description".into(), desc.clone());
    }
    if let Some(ty) = map.get("type") {
        let ok = ty.is_string()
            || ty
                .as_array()
                .is_some_and(|arr| !arr.is_empty() && arr.iter().all(Value::is_string));
        if ok {
            out.insert("type".into(), ty.clone());
            return out;
        }
    }
    if map.contains_key("properties") || map.contains_key("additionalProperties") {
        out.insert("type".into(), Value::String("object".into()));
    } else if map.contains_key("items") || map.contains_key("prefixItems") {
        out.insert("type".into(), Value::String("array".into()));
    }
    out
}

fn expand_mcp_schema_node<'a>(
    node: &'a Value,
    scope: &mut InlineScope<'a>,
    resolving: &mut Vec<String>,
) -> Value {
    let Value::Object(map) = node else {
        return node.clone();
    };
    let pushed_defs = if let Some(Value::Object(d)) = map.get("$defs") {
        scope.defs_layers.push(d);
        true
    } else {
        false
    };
    let pushed_legacy = if let Some(Value::Object(d)) = map.get("definitions") {
        scope.legacy_layers.push(d);
        true
    } else {
        false
    };

    let expanded = if let Some(ref_val) = map.get("$ref") {
        let mut base = match ref_val.as_str() {
            Some(ref_str) if ref_str.starts_with('#') => {
                if let Some(target) = scope.resolve(ref_str) {
                    if resolving.iter().any(|active| active == ref_str) {
                        Value::Object(cyclic_fallback(target))
                    } else {
                        resolving.push(ref_str.to_owned());
                        let inlined = expand_mcp_schema_node(target, scope, resolving);
                        resolving.pop();
                        inlined
                    }
                } else {
                    Value::Object(Map::new())
                }
            }
            _ => Value::Object(Map::new()),
        };
        let siblings = expand_mcp_schema_fields(map, scope, resolving);
        if !siblings.is_empty() {
            let mut merged = match base {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            for (k, v) in siblings {
                merged.insert(k, v);
            }
            base = Value::Object(merged);
        } else if !base.is_object() {
            base = Value::Object(Map::new());
        }
        base
    } else {
        Value::Object(expand_mcp_schema_fields(map, scope, resolving))
    };

    if pushed_legacy {
        scope.legacy_layers.pop();
    }
    if pushed_defs {
        scope.defs_layers.pop();
    }
    expanded
}

fn expand_mcp_schema_fields<'a>(
    map: &'a Map<String, Value>,
    scope: &mut InlineScope<'a>,
    resolving: &mut Vec<String>,
) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in map {
        if STRIPPED_SCHEMA_META_KEYS.contains(&key.as_str()) {
            continue;
        }
        if MAP_OF_SCHEMAS_KEYS.contains(&key.as_str()) {
            if let Value::Object(children) = value {
                let mut child_out = Map::new();
                for (name, child) in children {
                    child_out.insert(
                        name.clone(),
                        expand_mcp_schema_node(child, scope, resolving),
                    );
                }
                out.insert(key.clone(), Value::Object(child_out));
                continue;
            }
        }
        if key == "dependencies" {
            if let Value::Object(children) = value {
                let mut child_out = Map::new();
                for (name, child) in children {
                    let expanded = if child.is_object() {
                        expand_mcp_schema_node(child, scope, resolving)
                    } else {
                        child.clone()
                    };
                    child_out.insert(name.clone(), expanded);
                }
                out.insert(key.clone(), Value::Object(child_out));
                continue;
            }
        }
        if LIST_OF_SCHEMAS_KEYS.contains(&key.as_str()) {
            if let Value::Array(items) = value {
                let expanded: Vec<Value> = items
                    .iter()
                    .map(|item| expand_mcp_schema_node(item, scope, resolving))
                    .collect();
                out.insert(key.clone(), Value::Array(expanded));
                continue;
            }
        }
        if SINGLE_SCHEMA_KEYS.contains(&key.as_str()) {
            match value {
                Value::Object(_) => {
                    out.insert(key.clone(), expand_mcp_schema_node(value, scope, resolving));
                    continue;
                }
                Value::Array(items) => {
                    let expanded: Vec<Value> = items
                        .iter()
                        .map(|item| expand_mcp_schema_node(item, scope, resolving))
                        .collect();
                    out.insert(key.clone(), Value::Array(expanded));
                    continue;
                }
                _ => {}
            }
        }
        out.insert(key.clone(), value.clone());
    }
    out
}

/// Cycle-safely inline `$defs`/`definitions`/`$ref` and strip unsupported
/// grammar meta-fields from an MCP JSON Schema (fast no-op when clean).
pub fn inline_mcp_schema_defs(schema: &Value) -> Value {
    if !schema_needs_inline(schema) {
        return schema.clone();
    }
    let mut scope = InlineScope {
        root: schema,
        defs_layers: Vec::new(),
        legacy_layers: Vec::new(),
    };
    let mut resolving = vec!["#".to_owned()];
    expand_mcp_schema_node(schema, &mut scope, &mut resolving)
}
