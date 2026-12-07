//! Renderer for `contracts/automation_v1.schema.json`,
//! `contracts/automation_actions_v1.json`, and
//! `contracts/automation_management_v1.schema.json`.
//! Mirrors `scripts/gen_automation_contract.py`.

use serde_json::{Map, Value};

use crate::json;
use crate::python::{python_json_ascii, python_json_ascii_string};

pub const CONTRACT: &str = "contracts/automation_v1.schema.json";
pub const ACTIONS_CONTRACT: &str = "contracts/automation_actions_v1.json";
pub const MANAGEMENT_CONTRACT: &str = "contracts/automation_management_v1.schema.json";
pub const TYPESCRIPT_OUTPUT: &str = "frontend/src/api/automation.generated.ts";

fn type_name(name: &str) -> String {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return "Automation".into();
    };
    let mut out = String::from("Automation");
    out.extend(first.to_uppercase());
    out.push_str(chars.as_str());
    out
}

fn ts_type(schema: &Value) -> Result<String, String> {
    let map = json::object(schema, "automation schema")?;
    if map.is_empty() {
        return Ok("AutomationJsonValue".into());
    }
    if let Some(ref_val) = map.get("$ref") {
        let reference = json::string(ref_val, "$ref")?;
        if !reference.starts_with("#/$defs/") {
            return Err(format!(
                "Unsupported nonlocal automation reference: {reference}"
            ));
        }
        let target = reference.rsplit('/').next().unwrap_or(reference);
        return Ok(type_name(target));
    }
    if let Some(constant) = map.get("const") {
        return python_json_ascii(constant);
    }
    if let Some(enum_val) = map.get("enum") {
        let items = json::array(enum_val, "enum")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(python_json_ascii(item)?);
        }
        return Ok(parts.join(" | "));
    }
    let variants = map
        .get("oneOf")
        .filter(|v| json::truthy(v))
        .or_else(|| map.get("anyOf").filter(|v| json::truthy(v)));
    if let Some(variants) = variants {
        let items = json::array(variants, "oneOf/anyOf")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(format!("({})", ts_type(item)?));
        }
        return Ok(parts.join(" | "));
    }
    let kind = map.get("type").and_then(Value::as_str);
    match kind {
        Some("array") => {
            let empty = Value::Object(Map::new());
            let items = map.get("items").unwrap_or(&empty);
            Ok(format!("ReadonlyArray<{}>", ts_type(items)?))
        }
        Some("object") => {
            let empty_props = Map::new();
            let properties = match map.get("properties") {
                Some(v) => json::object(v, "properties")?,
                None => &empty_props,
            };
            let required: Vec<&str> = match map.get("required") {
                Some(v) => {
                    let arr = json::array(v, "required")?;
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        out.push(json::string(item, "required item")?);
                    }
                    out
                }
                None => Vec::new(),
            };
            let mut members = Vec::new();
            for (name, child) in properties {
                let opt = if required.contains(&name.as_str()) {
                    ""
                } else {
                    "?"
                };
                members.push(format!(
                    "  readonly {}{opt}: {};",
                    python_json_ascii_string(name),
                    ts_type(child)?
                ));
            }
            let additional = map.get("additionalProperties");
            if additional != Some(&Value::Bool(false)) {
                let value_type = match additional {
                    Some(v) if v.is_object() => ts_type(v)?,
                    _ => "AutomationJsonValue".into(),
                };
                members.push(format!("  readonly [key: string]: {value_type};"));
            }
            Ok(format!("{{\n{}\n}}", members.join("\n")))
        }
        Some("number" | "integer") => Ok("number".into()),
        Some("boolean" | "string" | "null") => Ok(kind.unwrap().into()),
        _ => Err(format!("Unsupported automation schema: {schema}")),
    }
}

fn management_refs(value: &Value, actions: &[Value]) -> Result<Value, String> {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(ref_str)) = map.get("$ref") {
                if ref_str == "tofu.automation-action-output/task.show_time" {
                    let found = actions
                        .iter()
                        .find(|a| a.get("id").and_then(Value::as_str) == Some("task.show_time"))
                        .ok_or_else(|| "missing task.show_time action".to_string())?;
                    return Ok(
                        json::field(json::object(found, "action")?, "output", "action")?.clone(),
                    );
                }
                if ref_str == "tofu.automation/v1" {
                    let mut out = Map::new();
                    out.insert("$ref".into(), Value::String("#/$defs/definition".into()));
                    return Ok(Value::Object(out));
                }
            }
            let mut out = Map::with_capacity(map.len());
            for (key, child) in map {
                if key == "$ref" {
                    if let Some(s) = child.as_str() {
                        if let Some(rest) = s.strip_prefix("#/$defs/") {
                            out.insert(
                                key.clone(),
                                Value::String(format!("#/$defs/Management{rest}")),
                            );
                            continue;
                        }
                    }
                }
                out.insert(key.clone(), management_refs(child, actions)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(management_refs(item, actions)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

pub fn render_typescript(
    schema_text: &str,
    actions_text: &str,
    management_text: &str,
) -> Result<String, String> {
    let schema: Value =
        serde_json::from_str(schema_text).map_err(|error| format!("{CONTRACT}: {error}"))?;
    let actions_doc: Value = serde_json::from_str(actions_text)
        .map_err(|error| format!("{ACTIONS_CONTRACT}: {error}"))?;
    let management: Value = serde_json::from_str(management_text)
        .map_err(|error| format!("{MANAGEMENT_CONTRACT}: {error}"))?;

    let schema_obj = json::object(&schema, CONTRACT)?;
    let actions = json::array(
        json::field(
            json::object(&actions_doc, ACTIONS_CONTRACT)?,
            "actions",
            ACTIONS_CONTRACT,
        )?,
        "actions",
    )?;
    let management_obj = json::object(&management, MANAGEMENT_CONTRACT)?;

    let mut result = String::from(concat!(
        "// Generated by scripts/gen_automation_contract.py; do not edit.\n",
        "export type AutomationJsonValue = null | boolean | number | string\n",
        "  | ReadonlyArray<AutomationJsonValue> | { readonly [key: string]: AutomationJsonValue };\n\n",
    ));
    let defs = json::object(json::field(schema_obj, "$defs", CONTRACT)?, "$defs")?;
    for (name, rule) in defs {
        result.push_str(&format!(
            "export type {} = {};\n\n",
            type_name(name),
            ts_type(rule)?
        ));
    }
    result.push_str(&format!(
        "export type AutomationDefinition = {};\n\n",
        ts_type(&schema)?
    ));
    let x_limits = json::field(schema_obj, "x-limits", CONTRACT)?;
    result.push_str(&format!(
        "export const AUTOMATION_LIMITS = {} as const;\n",
        python_json_ascii(x_limits)?
    ));
    let x_runtime = json::object(json::field(schema_obj, "x-runtime", CONTRACT)?, "x-runtime")?;
    for (key, upper, title) in [("runStates", "RUN", "Run"), ("stepStates", "STEP", "Step")] {
        let states = json::field(x_runtime, key, "x-runtime")?;
        result.push_str(&format!(
            "export const AUTOMATION_{upper}_STATES = {} as const;\n",
            python_json_ascii(states)?
        ));
        result.push_str(&format!(
            "export type Automation{title}Status = typeof AUTOMATION_{upper}_STATES[number];\n"
        ));
    }
    result.push_str("\nexport interface AutomationActionInputs {\n");
    for action in actions {
        let amap = json::object(action, "action")?;
        let id = json::string(json::field(amap, "id", "action")?, "id")?;
        let input = json::field(amap, "input", "action")?;
        result.push_str(&format!(
            "  readonly {}: {};\n",
            python_json_ascii_string(id),
            ts_type(input)?
        ));
    }
    result.push_str("}\n\nexport interface AutomationActionOutputs {\n");
    for action in actions {
        let amap = json::object(action, "action")?;
        let id = json::string(json::field(amap, "id", "action")?, "id")?;
        let output = json::field(amap, "output", "action")?;
        result.push_str(&format!(
            "  readonly {}: {};\n",
            python_json_ascii_string(id),
            ts_type(output)?
        ));
    }
    result.push_str("}\nexport type AutomationActionId = keyof AutomationActionInputs;\n");

    let mgmt_defs = json::object(
        json::field(management_obj, "$defs", MANAGEMENT_CONTRACT)?,
        "management $defs",
    )?;
    for (name, rule) in mgmt_defs {
        let rewritten = management_refs(rule, actions)?;
        result.push_str(&format!(
            "\nexport type AutomationManagement{name} = {};\n",
            ts_type(&rewritten)?
        ));
    }
    let mgmt_limits = json::field(management_obj, "x-limits", MANAGEMENT_CONTRACT)?;
    result.push_str(&format!(
        "\nexport const AUTOMATION_MANAGEMENT_LIMITS = {} as const;\n",
        python_json_ascii(mgmt_limits)?
    ));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    #[test]
    fn renders_committed_automation_ts_byte_for_byte() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();
        let rendered = render_typescript(
            &fs::read_to_string(root.join(CONTRACT)).unwrap(),
            &fs::read_to_string(root.join(ACTIONS_CONTRACT)).unwrap(),
            &fs::read_to_string(root.join(MANAGEMENT_CONTRACT)).unwrap(),
        )
        .unwrap();
        let committed = fs::read_to_string(root.join(TYPESCRIPT_OUTPUT)).unwrap();
        assert_eq!(rendered, committed);
    }
}
