//! Typed-I/O contracts, authored-value helpers, port validation,
//! artifact change-manifest builder, and runtime dataflow projection.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::specs::{json_pointer_path, py_repr, py_str_list_repr, py_str_repr, Diagnostic};

pub const IO_TYPE_ORDER: &[&str] = &["text", "json", "artifact", "file", "number", "bool", "any"];
pub const MAX_IO_PORTS: usize = 12;
pub const DEFAULT_OUTPUT_NAME: &str = "text";
pub const IO_START_REF: &str = "start";

pub const IO_SIDE_MAX_PORTS: &str = "io.side.max_ports";
pub const IO_PORT_MISSING: &str = "io.port.missing";
pub const IO_PORT_NAME_REQUIRED: &str = "io.port.name.required";
pub const IO_PORT_NAME_DUPLICATE: &str = "io.port.name.duplicate";
pub const IO_PRESET_MISSING: &str = "io.preset.missing";

pub fn io_client_failure_codes() -> Value {
    json!({
        "maxPorts": IO_SIDE_MAX_PORTS,
        "missingPort": IO_PORT_MISSING,
        "missingPortName": IO_PORT_NAME_REQUIRED,
        "duplicatePortName": IO_PORT_NAME_DUPLICATE,
        "missingPreset": IO_PRESET_MISSING,
    })
}

pub fn io_contract_schema() -> Value {
    json!({
        "types": IO_TYPE_ORDER,
        "maxPorts": MAX_IO_PORTS,
        "portName": {
            "required": true,
            "uniqueWithinSide": true,
        },
        "failureCodes": io_client_failure_codes(),
        "defaultOutput": {"name": DEFAULT_OUTPUT_NAME, "type": "text"},
        "startRef": IO_START_REF,
        "presets": {
            "toolHeavyWorker": {
                "appliesTo": ["role"],
                "outputs": [
                    {"name": "summary", "type": "text"},
                    {"name": "changes", "type": "artifact"},
                ],
            },
        },
    })
}

pub fn coerce_list(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match value {
        Value::String(s) => {
            for line in s.split('\n') {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                let s = match item {
                    Value::String(st) => st.clone(),
                    Value::Null => "None".to_string(),
                    Value::Bool(true) => "True".to_string(),
                    Value::Bool(false) => "False".to_string(),
                    Value::Number(n) => n.to_string(),
                    other => other.to_string(),
                };
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
        _ => {}
    }
    out
}

pub fn node_output_names(node: &Value) -> Vec<String> {
    if let Some(outputs) = node
        .as_object()
        .and_then(|o| o.get("params"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("io"))
        .and_then(Value::as_object)
        .and_then(|io| io.get("outputs"))
        .and_then(Value::as_array)
    {
        let names: Vec<String> = outputs
            .iter()
            .filter_map(|port| port.as_object())
            .filter_map(|port| port.get("name").and_then(Value::as_str))
            .filter(|name| !name.trim().is_empty())
            .map(ToString::to_string)
            .collect();
        if !names.is_empty() {
            return names;
        }
    }
    vec![DEFAULT_OUTPUT_NAME.to_string()]
}

pub fn parse_io_ref(raw: &Value) -> (String, Option<String>) {
    let Some(s) = raw.as_str() else {
        return (String::new(), None);
    };
    let trimmed = s.trim();
    if let Some((node_id, output)) = trimmed.split_once('.') {
        let out = if output.is_empty() {
            None
        } else {
            Some(output.to_string())
        };
        (node_id.to_string(), out)
    } else {
        (trimmed.to_string(), None)
    }
}

pub fn validate_node_io(
    where_label: &str,
    params: &Map<String, Value>,
    ids: &BTreeSet<String>,
    id_to_node: &BTreeMap<String, Value>,
    path: &str,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) {
    let Some(io) = params.get("io") else {
        return;
    };
    if io.is_null() {
        return;
    }
    let io_path = if path.is_empty() {
        "/params/io".to_string()
    } else {
        format!("{path}/params/io")
    };
    let Some(io_obj) = io.as_object() else {
        errors.push(Diagnostic::error(
            "io.type.object",
            io_path,
            format!("{where_label} io must be an object"),
        ));
        return;
    };

    let mut sorted_valid_types: Vec<&str> = IO_TYPE_ORDER.to_vec();
    sorted_valid_types.sort_unstable();

    for side in ["inputs", "outputs"] {
        let Some(ports_val) = io_obj.get(side) else {
            continue;
        };
        if ports_val.is_null() {
            continue;
        }
        let side_path = json_pointer_path(&io_path, &[side]);
        let Some(ports) = ports_val.as_array() else {
            errors.push(Diagnostic::error(
                "io.side.type.array",
                side_path,
                format!("{where_label} io.{side} must be an array"),
            ));
            continue;
        };
        if ports.len() > MAX_IO_PORTS {
            errors.push(Diagnostic::error(
                IO_SIDE_MAX_PORTS,
                side_path.clone(),
                format!("{where_label} io.{side} exceeds {MAX_IO_PORTS} ports"),
            ));
        }
        let mut seen_names: BTreeSet<String> = BTreeSet::new();
        for (index, port) in ports.iter().enumerate() {
            let port_where = format!("{where_label} io.{side}[{index}]");
            let idx_str = index.to_string();
            let port_path = json_pointer_path(&side_path, &[idx_str.as_str()]);
            let Some(port_obj) = port.as_object() else {
                errors.push(Diagnostic::error(
                    "io.port.type.object",
                    port_path,
                    format!("{port_where} must be an object"),
                ));
                continue;
            };
            let port_name = port_obj.get("name").and_then(Value::as_str);
            match port_name {
                Some(name) if !name.trim().is_empty() => {
                    if seen_names.contains(name) {
                        errors.push(Diagnostic::error(
                            IO_PORT_NAME_DUPLICATE,
                            json_pointer_path(&port_path, &["name"]),
                            format!("{port_where} duplicate port name {}", py_str_repr(name)),
                        ));
                    } else {
                        seen_names.insert(name.to_string());
                    }
                }
                _ => {
                    errors.push(Diagnostic::error(
                        IO_PORT_NAME_REQUIRED,
                        json_pointer_path(&port_path, &["name"]),
                        format!("{port_where} missing string name"),
                    ));
                }
            }
            if let Some(port_type) = port_obj.get("type") {
                if !port_type.is_null() {
                    let valid = port_type
                        .as_str()
                        .is_some_and(|t| IO_TYPE_ORDER.contains(&t));
                    if !valid {
                        errors.push(Diagnostic::error(
                            "io.port.type.invalid",
                            json_pointer_path(&port_path, &["type"]),
                            format!(
                                "{port_where} invalid type {} (expected one of {})",
                                py_repr(port_type),
                                py_str_list_repr(&sorted_valid_types)
                            ),
                        ));
                    }
                }
            }
            if side != "inputs" {
                continue;
            }
            let Some(source) = port_obj.get("from") else {
                continue;
            };
            if source.is_null() || source.as_str() == Some("") {
                continue;
            }
            let Some(source_str) = source.as_str() else {
                errors.push(Diagnostic::error(
                    "io.input.from.type.string",
                    json_pointer_path(&port_path, &["from"]),
                    format!("{port_where} from must be a string"),
                ));
                continue;
            };
            let (source_id, source_output) = parse_io_ref(source);
            if source_id == IO_START_REF {
                continue;
            }
            if !ids.contains(&source_id) {
                errors.push(Diagnostic::error(
                    "io.input.from.unknown_node",
                    json_pointer_path(&port_path, &["from"]),
                    format!(
                        "{port_where} from {} references unknown node",
                        py_str_repr(source_str)
                    ),
                ));
                continue;
            }
            let Some(out_name) = source_output else {
                continue;
            };
            let empty_node = json!({});
            let target_node = id_to_node.get(&source_id).unwrap_or(&empty_node);
            let available = node_output_names(target_node);
            if !available.contains(&out_name) {
                warnings.push(Diagnostic::warning(
                    "io.input.from.unknown_output",
                    json_pointer_path(&port_path, &["from"]),
                    format!(
                        "{port_where} from {}: node {} does not declare an output named {} (has {})",
                        py_str_repr(source_str),
                        py_str_repr(&source_id),
                        py_str_repr(&out_name),
                        py_str_list_repr(&available),
                    ),
                ));
            }
        }
    }
}

pub fn build_change_manifest(state_changing_names: &[String], exploratory_count: i64) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in state_changing_names {
        *counts.entry(name.as_str()).or_insert(0) += 1;
    }
    if counts.is_empty() {
        return format!(
            "## Change manifest\n(no state-changing actions; {exploratory_count} exploratory calls)"
        );
    }
    let lines: Vec<String> = counts
        .iter()
        .map(|(tool, count)| {
            if *count > 1 {
                format!("- {tool} ×{count}")
            } else {
                format!("- {tool}")
            }
        })
        .collect();
    let total: usize = counts.values().sum();
    format!(
        "## Change manifest\n{total} state-changing action(s), {exploratory_count} exploratory:\n{}",
        lines.join("\n")
    )
}

pub fn publish_outputs_map(
    node: &Value,
    output: &str,
    state_changing_names: &[String],
    exploratory_count: i64,
) -> Option<(String, Map<String, Value>)> {
    let node_id = node
        .as_object()
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let output_names = node_output_names(node);
    let mut type_by_name: BTreeMap<String, String> = BTreeMap::new();
    if let Some(outputs) = node
        .as_object()
        .and_then(|o| o.get("params"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("io"))
        .and_then(Value::as_object)
        .and_then(|io| io.get("outputs"))
        .and_then(Value::as_array)
    {
        for port in outputs {
            if let Some(port_obj) = port.as_object() {
                if let Some(name) = port_obj.get("name").and_then(Value::as_str) {
                    if let Some(t) = port_obj.get("type").and_then(Value::as_str) {
                        type_by_name.insert(name.to_string(), t.to_string());
                    }
                }
            }
        }
    }
    let mut manifest: Option<String> = None;
    let mut values = Map::new();
    for name in output_names {
        let port_type = type_by_name.get(&name).map(String::as_str);
        if matches!(port_type, Some("artifact" | "file")) {
            let m = manifest.get_or_insert_with(|| {
                build_change_manifest(state_changing_names, exploratory_count)
            });
            values.insert(name, json!(m.clone()));
        } else {
            values.insert(name, json!(output));
        }
    }
    Some((node_id, values))
}

pub fn compose_inputs(
    node: &Value,
    output_store: &Map<String, Value>,
    seed: &str,
) -> Option<String> {
    let inputs = node
        .as_object()
        .and_then(|o| o.get("params"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("io"))
        .and_then(Value::as_object)
        .and_then(|io| io.get("inputs"))
        .and_then(Value::as_array)?;
    if inputs.is_empty() {
        return None;
    }

    let mut parts: Vec<String> = Vec::new();
    for port in inputs {
        let Some(port_obj) = port.as_object() else {
            continue;
        };
        let Some(source_ref) = port_obj.get("from").and_then(Value::as_str) else {
            continue;
        };
        if source_ref.trim().is_empty() {
            continue;
        }
        let label = port_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("input");
        let (source_id, source_output) = parse_io_ref(&json!(source_ref));
        let value: Option<String> = if source_id == IO_START_REF {
            Some(seed.to_string())
        } else if let Some(produced) = output_store.get(&source_id).and_then(Value::as_object) {
            let raw_val = match source_output {
                Some(ref out_name) => produced.get(out_name),
                None => produced.values().next(),
            };
            raw_val.and_then(|v| {
                if v.is_null() {
                    None
                } else if let Some(s) = v.as_str() {
                    Some(s.to_string())
                } else {
                    Some(v.to_string())
                }
            })
        } else {
            None
        };
        if let Some(v) = value {
            if !v.is_empty() {
                parts.push(format!("## {label}\n{v}"));
            }
        }
    }
    Some(parts.join("\n\n"))
}
