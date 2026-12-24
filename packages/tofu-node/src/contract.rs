//! The wire contracts this node speaks, embedded from `contracts/` at build time.
//!
//! Single source of truth: the command-tier map, permission tiers, pairing
//! constants, resource limits and journal retention are read from the schemas
//! themselves (`desktop_node_v1`, `desktop_bridge_v3`, `device_routing_v1`),
//! exactly as `lib/desktop_wire` reads them for the Python Home. Nothing here
//! restates a value the schemas own.

use serde_json::{Map, Value};
use std::sync::OnceLock;

pub const NODE_SCHEMA: &str = include_str!("../../../contracts/desktop_node_v1.schema.json");
pub const BRIDGE_SCHEMA: &str = include_str!("../../../contracts/desktop_bridge_v3.schema.json");
pub const ROUTING_SCHEMA: &str = include_str!("../../../contracts/device_routing_v1.schema.json");

fn parsed(cell: &'static OnceLock<Value>, text: &str) -> &'static Value {
    cell.get_or_init(|| serde_json::from_str(text).expect("embedded contract is valid JSON"))
}

pub fn node() -> &'static Value {
    static CELL: OnceLock<Value> = OnceLock::new();
    parsed(&CELL, NODE_SCHEMA)
}

pub fn bridge() -> &'static Value {
    static CELL: OnceLock<Value> = OnceLock::new();
    parsed(&CELL, BRIDGE_SCHEMA)
}

pub fn routing() -> &'static Value {
    static CELL: OnceLock<Value> = OnceLock::new();
    parsed(&CELL, ROUTING_SCHEMA)
}

pub fn protocol_version() -> i64 {
    bridge()["x-protocol-version"]
        .as_i64()
        .expect("x-protocol-version")
}

/// `x-resource-limits` of the bridge schema.
pub fn limit(name: &str) -> usize {
    bridge()["x-resource-limits"][name]
        .as_u64()
        .expect("embedded desktop_bridge_v3 x-resource-limits entry") as usize
}

pub fn journal_retention_seconds() -> f64 {
    routing()["x-idempotency-journal-retention-seconds"]
        .as_f64()
        .expect("x-idempotency-journal-retention-seconds")
}

pub fn pairing(key: &str) -> &'static Value {
    &node()["x-pairing"][key]
}

pub fn pairing_str(key: &str) -> &'static str {
    pairing(key)
        .as_str()
        .expect("embedded desktop_node_v1 x-pairing string entry")
}

pub fn transport_path(key: &str) -> &'static str {
    node()["x-transport"][key]
        .as_str()
        .expect("embedded desktop_node_v1 x-transport string entry")
}

pub fn tier_order() -> Vec<&'static str> {
    node()["x-permission-tiers"]["order"]
        .as_array()
        .expect("tier order")
        .iter()
        .map(|v| v.as_str().expect("tier name"))
        .collect()
}

/// `x-permission-tiers.permission_keys`: tier → node-local `allow_*` key.
pub fn permission_keys() -> &'static Map<String, Value> {
    node()["x-permission-tiers"]["permission_keys"]
        .as_object()
        .expect("permission_keys")
}

pub fn default_tiers() -> Map<String, Value> {
    node()["x-permission-tiers"]["default"]
        .as_object()
        .expect("default tiers")
        .clone()
}

/// The tier a command needs, `"control"` for cancellations, `None` if unknown.
pub fn required_tier(cmd_type: &str, params: &Value) -> Option<&'static str> {
    let contract = node();
    if let Some(rule) = contract["x-command-param-tiers"].get(cmd_type) {
        if let Some(param) = rule["param"].as_str() {
            let value = match params.get(param) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => python_str(other),
            };
            if let Some(tier) = rule["values"].get(value.as_str()).and_then(Value::as_str) {
                return Some(tier);
            }
        }
    }
    contract["x-command-tiers"]
        .get(cmd_type)
        .and_then(Value::as_str)
}

/// The commands the contract maps to one tier.
pub fn commands_of(tier: &str) -> Vec<&'static str> {
    node()["x-command-tiers"]
        .as_object()
        .expect("x-command-tiers")
        .iter()
        .filter(|(_, owner)| owner.as_str() == Some(tier))
        .map(|(cmd, _)| cmd.as_str())
        .collect()
}

/// Python `str()` of a JSON scalar, for the param-tier lookup parity.
fn python_str(value: &Value) -> String {
    match value {
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => String::new(), // falsy → '' (`params.get(..) or ''`)
        Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
        Value::Number(n) => n.to_string(),
        Value::Array(a) if a.is_empty() => String::new(),
        Value::Object(o) if o.is_empty() => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
pub(crate) fn validate_definition(root: &Value, definition: &str, value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let target = &root["$defs"][definition];
    validate_node(root, target, value, &mut Vec::new(), &mut errors);
    errors
}

#[cfg(test)]
fn validate_node(
    root: &Value,
    schema: &Value,
    value: &Value,
    path: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    let Some(rules) = schema.as_object() else {
        return;
    };
    let loc = |p: &[String]| {
        if p.is_empty() {
            "$".to_string()
        } else {
            p.join(".")
        }
    };
    for (keyword, rule) in rules {
        match keyword.as_str() {
            "$ref" => {
                if let Some(name) = rule.as_str().and_then(|s| s.strip_prefix("#/$defs/")) {
                    validate_node(root, &root["$defs"][name], value, path, errors);
                }
            }
            "type" => {
                let matches = |ty: &str| match ty {
                    "object" => value.is_object(),
                    "array" => value.is_array(),
                    "string" => value.is_string(),
                    "boolean" => value.is_boolean(),
                    "null" => value.is_null(),
                    "number" => value.is_number(),
                    "integer" => {
                        value.is_i64()
                            || value.is_u64()
                            || value.as_f64().is_some_and(|f| f.fract() == 0.0)
                    }
                    _ => false,
                };
                let ok = match rule {
                    Value::String(name) => matches(name),
                    Value::Array(names) => names.iter().filter_map(Value::as_str).any(matches),
                    _ => true,
                };
                if !ok {
                    errors.push(format!("{}: expected type {rule}, got {value}", loc(path)));
                }
            }
            "const" if value != rule => {
                errors.push(format!("{}: expected const {rule}, got {value}", loc(path)));
            }
            "enum" => {
                if !rule.as_array().is_some_and(|opts| opts.contains(value)) {
                    errors.push(format!("{}: {value} not in enum {rule}", loc(path)));
                }
            }
            "required" => {
                if let Some(obj) = value.as_object() {
                    for key in rule
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        if !obj.contains_key(key) {
                            errors.push(format!("{}: missing required property {key}", loc(path)));
                        }
                    }
                }
            }
            "additionalProperties" if rule == &Value::Bool(false) => {
                let declared = rules.get("properties").and_then(Value::as_object);
                if let Some(obj) = value.as_object() {
                    for key in obj.keys() {
                        if !declared.is_some_and(|d| d.contains_key(key)) {
                            errors.push(format!("{}: unexpected property {key}", loc(path)));
                        }
                    }
                }
            }
            "properties" => {
                if let (Some(obj), Some(props)) = (value.as_object(), rule.as_object()) {
                    for (name, prop_rule) in props {
                        if let Some(item) = obj.get(name) {
                            path.push(name.clone());
                            validate_node(root, prop_rule, item, path, errors);
                            path.pop();
                        }
                    }
                }
            }
            "minLength" => {
                if let Some(s) = value.as_str() {
                    let min = rule.as_u64().unwrap_or(0) as usize;
                    if s.chars().count() < min {
                        errors.push(format!("{}: length < {min}", loc(path)));
                    }
                }
            }
            "maxLength" => {
                if let Some(s) = value.as_str() {
                    let max = rule.as_u64().unwrap_or(u64::MAX) as usize;
                    if s.chars().count() > max {
                        errors.push(format!("{}: length > {max}", loc(path)));
                    }
                }
            }
            "pattern" => {
                if let (Some(s), Some(pat)) = (value.as_str(), rule.as_str()) {
                    match regex::Regex::new(pat) {
                        Ok(re) if re.is_match(s) => {}
                        _ => errors.push(format!("{}: {s:?} does not match /{pat}/", loc(path))),
                    }
                }
            }
            "minimum" => {
                if !value.is_boolean() {
                    if let (Some(n), Some(m)) = (value.as_f64(), rule.as_f64()) {
                        if n < m {
                            errors.push(format!("{}: {n} < minimum {m}", loc(path)));
                        }
                    }
                }
            }
            "exclusiveMinimum" => {
                if !value.is_boolean() {
                    if let (Some(n), Some(m)) = (value.as_f64(), rule.as_f64()) {
                        if n <= m {
                            errors.push(format!("{}: {n} <= exclusiveMinimum {m}", loc(path)));
                        }
                    }
                }
            }
            "minItems" => {
                if let Some(items) = value.as_array() {
                    let min = rule.as_u64().unwrap_or(0) as usize;
                    if items.len() < min {
                        errors.push(format!("{}: item count < {min}", loc(path)));
                    }
                }
            }
            "maxItems" => {
                if let Some(items) = value.as_array() {
                    let max = rule.as_u64().unwrap_or(u64::MAX) as usize;
                    if items.len() > max {
                        errors.push(format!("{}: item count > {max}", loc(path)));
                    }
                }
            }
            "uniqueItems" if rule == &Value::Bool(true) => {
                if let Some(items) = value.as_array() {
                    for i in 0..items.len() {
                        if items[i + 1..].contains(&items[i]) {
                            errors.push(format!(
                                "{}: duplicate array item {}",
                                loc(path),
                                items[i]
                            ));
                            break;
                        }
                    }
                }
            }
            "items" => {
                if let Some(items) = value.as_array() {
                    for (idx, item) in items.iter().enumerate() {
                        path.push(idx.to_string());
                        validate_node(root, rule, item, path, errors);
                        path.pop();
                    }
                }
            }
            "anyOf" => {
                if let Some(options) = rule.as_array() {
                    let matched = options.iter().any(|opt| {
                        let mut probe = Vec::new();
                        validate_node(root, opt, value, &mut Vec::new(), &mut probe);
                        probe.is_empty()
                    });
                    if !matched {
                        errors.push(format!("{}: matched none of anyOf", loc(path)));
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tiers_come_from_the_contract() {
        assert_eq!(required_tier("desktop_read_file", &json!({})), Some("read"));
        assert_eq!(
            required_tier("desktop_write_file", &json!({})),
            Some("write")
        );
        assert_eq!(
            required_tier("desktop_run_command", &json!({})),
            Some("exec")
        );
        assert_eq!(required_tier("desktop_clipboard", &json!({})), Some("gui"));
        assert_eq!(required_tier("egress_cancel", &json!({})), Some("control"));
        assert_eq!(required_tier("nope", &json!({})), None);
        assert_eq!(
            required_tier("desktop_system_info", &json!({"type": "kill"})),
            Some("exec")
        );
        assert_eq!(
            required_tier("desktop_system_info", &json!({"type": "overview"})),
            Some("read")
        );
        assert_eq!(protocol_version(), 3);
        assert_eq!(limit("command_batch"), 256);
        assert_eq!(tier_order()[0], "read");
        assert_eq!(default_tiers()["read"], json!(true));
        assert!(default_tiers()
            .iter()
            .filter(|(k, _)| *k != "read")
            .all(|(_, v)| v == &json!(false)));
    }
}
