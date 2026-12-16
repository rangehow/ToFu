//! OpenAPI / JSON Schema projections, authoring contract registries & sections,
//! definition wire projections & CAS precondition parsing, durable-run wire
//! schemas, runtime start & inspection wire contracts, compose/human-gate/limit
//! request contracts, and HTTP/browser endpoint registry validation.

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::events::{runtime_event_contract, runtime_event_contract_schema};
use crate::io_plane::io_contract_schema;
use crate::lifecycle::{
    mutation_contract, mutation_contract_schema, mutation_endpoint_contracts_map,
    mutation_response_schema, outcome_contract, outcome_contract_schema, outcome_payload_schema,
    RUN_STATUS_ORDER, TERMINAL_RUN_STATUSES,
};
use crate::specs::{
    all_control_node_params, control_authoring_params, control_kinds_map, control_param_schema_map,
    execution_option_order, field_spec_list_schema, field_spec_registry_schema,
    field_value_contract, node_runtime_defaults, py_str_repr, resolve_emits, role_authoring_params,
    role_param_schema, subflow_authoring_params, ControlKind, CONTROL_KIND_ORDER,
    DEFAULT_ROLE_TIER, KNOWN_ROLES, MAX_COMPOSE_HISTORY_CONTENT_LENGTH, MAX_COMPOSE_HISTORY_ITEMS,
    MAX_COMPOSE_REQUIREMENT_LENGTH, MAX_HUMAN_GATE_REQUEST_ID_LENGTH,
    MAX_HUMAN_GATE_RESPONSE_LENGTH, MAX_NAME_LEN, MAX_NODES, MAX_RUN_INPUT_LENGTH,
    MAX_SUBFLOW_DEPTH, NODE_TYPE_ORDER, SCHEMA_ID, VALID_EMITS, VALID_PARAM_KINDS,
};
use crate::validation::INSPECTION_FORMAT;

pub const AUTHORING_CONTRACT_FORMAT: &str = "tofu.orchestration.authoring-contract/v1";
pub const DEFINITION_WRITE_FORMAT: &str = "tofu.orchestration.definition-write/v1";
pub const DEFINITION_LIST_FORMAT: &str = "tofu.orchestration.definition-list/v1";
pub const DEFINITION_ENTRY_FORMAT: &str = "tofu.orchestration.definition-entry/v1";
pub const RUN_STATUS_FORMAT: &str = "tofu.orchestration.run-status/v1";
pub const RUNTIME_START_FORMAT: &str = "tofu.orchestration.runtime-start/v1";
pub const DURABLE_RUN_FORMAT: &str = "tofu.orchestration.durable-run/v1";

pub const MAX_DEFINITION_VERSION: i64 = 9_007_199_254_740_991;

pub const RUNTIME_START_KINDS: &[&str] = &["ephemeral", "durable"];

pub const DURABLE_RUN_HEADER_FIELDS: &[&str] = &[
    "id",
    "orch_id",
    "name",
    "status",
    "terminal",
    "final",
    "error",
    "created_by",
    "created_at",
    "updated_at",
    "finished_at",
];
pub const DURABLE_RUN_DETAIL_FIELDS: &[&str] = &[
    "id",
    "orch_id",
    "name",
    "status",
    "terminal",
    "final",
    "error",
    "created_by",
    "created_at",
    "updated_at",
    "finished_at",
    "definition",
    "input",
];
pub const DURABLE_RUN_OPTIONAL_FIELDS: &[&str] = &["outcome"];
pub const DURABLE_RUN_LIST_PAGE_FIELDS: &[&str] = &["limit", "has_more", "next_limit"];

pub const AUTHORING_OBJECT_SECTION_NAMES: &[&str] = &[
    "roles",
    "controlSchemas",
    "personas",
    "defaultEmits",
    "executionOptions",
    "nodeDefaults",
    "nodeRuntimeDefaults",
    "eventContract",
    "runContract",
    "outcomeContract",
    "traceContract",
    "mutationContract",
    "replayContract",
    "inspectionContract",
    "definitionListContract",
    "definitionEntryContract",
    "runtimeStartContract",
    "fieldValueContract",
    "durableRunContract",
    "definitionWriteContract",
    "requestLimits",
    "ioContract",
];

pub const RUNTIME_CONTRACT_SECTION_NAMES: &[&str] = &[
    "requestLimits",
    "nodeRuntimeDefaults",
    "eventContract",
    "runContract",
    "outcomeContract",
    "traceContract",
    "mutationContract",
    "replayContract",
    "runtimeStartContract",
    "durableRunContract",
];

// ── contract_snapshot_schema (mirroring contract_schema) ─────────────

pub fn contract_snapshot_schema(value: &Value, open_object_paths: &[&[&str]]) -> Value {
    fn project(current: &Value, path: &[String], open_paths: &[&[&str]]) -> Value {
        let is_open = open_paths.iter().any(|op| {
            op.len() == path.len() && op.iter().zip(path.iter()).all(|(a, b)| *a == b.as_str())
        });
        match current {
            Value::Object(obj) => {
                let mut properties = Map::new();
                let mut required: Vec<String> = Vec::new();
                for (name, item) in obj {
                    let mut child_path = path.to_vec();
                    child_path.push(name.clone());
                    properties.insert(name.clone(), project(item, &child_path, open_paths));
                    required.push(name.clone());
                }
                let mut schema = Map::new();
                schema.insert("type".into(), json!("object"));
                schema.insert("additionalProperties".into(), json!(is_open));
                schema.insert("properties".into(), Value::Object(properties));
                if !required.is_empty() {
                    schema.insert("required".into(), json!(required));
                }
                Value::Object(schema)
            }
            Value::Array(items) => {
                let mut schema = Map::new();
                schema.insert("type".into(), json!("array"));
                schema.insert("minItems".into(), json!(items.len()));
                schema.insert("maxItems".into(), json!(items.len()));
                if items.is_empty() {
                    schema.insert("items".into(), json!({}));
                    return Value::Object(schema);
                }
                if items.iter().all(Value::is_string) {
                    let unique: HashSet<&str> = items.iter().filter_map(Value::as_str).collect();
                    schema.insert("items".into(), json!({"type": "string", "enum": items}));
                    schema.insert("uniqueItems".into(), json!(unique.len() == items.len()));
                    return Value::Object(schema);
                }
                if items.iter().all(|v| v.as_i64().is_some()) {
                    let unique: HashSet<i64> = items.iter().filter_map(Value::as_i64).collect();
                    schema.insert("items".into(), json!({"type": "integer", "enum": items}));
                    schema.insert("uniqueItems".into(), json!(unique.len() == items.len()));
                    return Value::Object(schema);
                }
                let mut child_path = path.to_vec();
                child_path.push("*".to_string());
                schema.insert("items".into(), project(&items[0], &child_path, open_paths));
                Value::Object(schema)
            }
            Value::Bool(b) => json!({"type": "boolean", "const": b}),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    json!({
                        "type": "integer",
                        "const": i,
                        "minimum": if i > 0 { 1 } else { 0 },
                    })
                } else {
                    json!({"type": "number", "const": n})
                }
            }
            Value::Null => json!({"type": "null"}),
            Value::String(s) => json!({"type": "string", "enum": [s]}),
        }
    }
    project(value, &[], open_object_paths)
}

// ── Run status & definition registry contracts (pure values) ────────────

pub fn run_status_contract() -> Value {
    let mut cats = Map::new();
    cats.insert("pending".into(), json!("queued"));
    cats.insert("running".into(), json!("active"));
    cats.insert("paused".into(), json!("blocked"));
    cats.insert("done".into(), json!("success"));
    cats.insert("error".into(), json!("failure"));
    cats.insert("aborted".into(), json!("cancelled"));
    json!({
        "schema": RUN_STATUS_FORMAT,
        "initial": "pending",
        "statuses": RUN_STATUS_ORDER,
        "terminal": TERMINAL_RUN_STATUSES,
        "categories": Value::Object(cats),
    })
}

pub fn definition_write_conflict_fields() -> Value {
    json!({
        "format": {"name": "format", "type": "string"},
        "reason": {"name": "reason", "type": "string"},
        "operation": {"name": "operation", "type": "string"},
        "expectedUpdatedAt": {"name": "expectedUpdatedAt", "type": "non_negative_integer"},
        "currentUpdatedAt": {"name": "currentUpdatedAt", "type": "non_negative_integer"},
    })
}

pub fn definition_list_contract() -> Value {
    json!({
        "format": DEFINITION_LIST_FORMAT,
        "itemFields": ["id", "name", "nodeCount", "createdAt", "updatedAt"],
        "definitionIncluded": false,
        "orderBy": [
            {"field": "updatedAt", "direction": "desc"},
            {"field": "createdAt", "direction": "desc"},
            {"field": "id", "direction": "asc"},
        ],
    })
}

pub fn definition_entry_contract() -> Value {
    json!({
        "format": DEFINITION_ENTRY_FORMAT,
        "fields": ["id", "name", "definition", "createdAt", "updatedAt"],
        "versionField": "updatedAt",
        "versionRequiredOnWrite": true,
        "inspectionIncludedOnWrite": true,
    })
}

pub fn definition_write_contract() -> Value {
    json!({
        "format": DEFINITION_WRITE_FORMAT,
        "versionField": "updatedAt",
        "versionResponseHeader": "ETag",
        "preconditionHeader": "If-Match",
        "tokenSyntax": "quoted-decimal",
        "conflictStatus": 409,
        "conflictReason": "stale_definition",
        "operations": ["replace", "delete"],
        "conflictFields": definition_write_conflict_fields(),
    })
}

// ── Definition version (definition_version) ──────────────────────────

pub fn is_definition_version(val: &Value) -> bool {
    val.as_i64()
        .is_some_and(|n| (0..=MAX_DEFINITION_VERSION).contains(&n))
}

pub fn require_definition_version(
    val: &Value,
    field: &str,
    nullable: bool,
) -> Result<Option<i64>, String> {
    if val.is_null() && nullable {
        return Ok(None);
    }
    if let Some(n) = val.as_i64() {
        if (0..=MAX_DEFINITION_VERSION).contains(&n) {
            return Ok(Some(n));
        }
    }
    Err(format!("{field} must be a safe non-negative int"))
}

pub fn definition_version_schema(nullable: bool) -> Value {
    if nullable {
        json!({
            "type": ["integer", "null"],
            "minimum": 0,
            "maximum": MAX_DEFINITION_VERSION,
        })
    } else {
        json!({
            "type": "integer",
            "minimum": 0,
            "maximum": MAX_DEFINITION_VERSION,
        })
    }
}

// ── Inspection wire contract (inspection_wire_contract) ──────────────

pub fn inspection_contract() -> Value {
    json!({
        "format": INSPECTION_FORMAT,
        "responseFields": ["format", "ok", "errors", "warnings", "diagnostics", "contract"],
        "responseStringArrayFields": ["errors", "warnings"],
        "diagnosticSeverities": ["error", "warning"],
        "diagnosticFields": ["severity", "code", "path", "message"],
        "diagnosticStringFields": ["code", "path", "message"],
        "diagnosticPathFormat": "json-pointer",
        "contractFields": ["schema", "projection", "initialPhase", "nodes", "edges"],
        "contractStringFields": ["schema", "projection", "initialPhase"],
        "contractNonNegativeIntegerFields": ["nodes", "edges"],
    })
}

pub fn inspection_response_schema() -> Value {
    let contract = inspection_contract();
    json!({
        "type": "object",
        "required": contract["responseFields"],
        "properties": {
            "request_id": {"type": "string"},
            "format": {"type": "string", "enum": [contract["format"]]},
            "ok": {"type": "boolean"},
            "errors": {"type": "array", "items": {"type": "string"}},
            "warnings": {"type": "array", "items": {"type": "string"}},
            "diagnostics": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": contract["diagnosticFields"],
                    "properties": {
                        "severity": {"type": "string", "enum": contract["diagnosticSeverities"]},
                        "code": {"type": "string"},
                        "path": {"type": "string", "description": contract["diagnosticPathFormat"]},
                        "message": {"type": "string"},
                    },
                },
            },
            "contract": {
                "type": "object",
                "required": contract["contractFields"],
                "properties": {
                    "schema": {"type": "string"},
                    "projection": {"type": "string"},
                    "initialPhase": {"type": "string"},
                    "nodes": {"type": "integer", "minimum": 0},
                    "edges": {"type": "integer", "minimum": 0},
                },
            },
        },
    })
}

pub fn inspection_contract_schema() -> Value {
    contract_snapshot_schema(&inspection_contract(), &[])
}

pub fn inspection_response_fields(inspection: &Value, include_errors: bool) -> Value {
    let canonical = if inspection.is_object() {
        inspection.clone()
    } else {
        json!({})
    };
    let warnings = canonical
        .get("warnings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let contract = canonical.get("contract").cloned().unwrap_or(Value::Null);
    let mut fields = Map::new();
    fields.insert("inspection".into(), canonical.clone());
    fields.insert("warnings".into(), Value::Array(warnings));
    fields.insert("contract".into(), contract);
    if include_errors {
        let errors = canonical
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        fields.insert("errors".into(), Value::Array(errors));
    }
    Value::Object(fields)
}

// ── Definition contract schemas (definition_contract_schema) ─────────

pub fn definition_request_schema() -> Value {
    let ctrl_kinds: Vec<&str> = CONTROL_KIND_ORDER.iter().map(|(k, _)| *k).collect();
    json!({
        "type": "object",
        "properties": {
            "schema": {"type": "string", "default": SCHEMA_ID},
            "name": {"type": "string", "minLength": 1, "maxLength": MAX_NAME_LEN},
            "nodes": {
                "type": "array",
                "maxItems": MAX_NODES,
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "minLength": 1},
                        "type": {"type": "string", "enum": NODE_TYPE_ORDER},
                        "role": {"type": "string"},
                        "kind": {"type": "string", "enum": ctrl_kinds},
                        "name": {"type": "string"},
                        "pos": {
                            "type": "object",
                            "properties": {
                                "x": {"type": "number"},
                                "y": {"type": "number"},
                            },
                        },
                        "params": {"type": "object"},
                    },
                    "required": ["id", "type"],
                },
            },
            "edges": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "from": {"type": "string", "minLength": 1},
                        "to": {"type": "string", "minLength": 1},
                        "label": {"type": "string"},
                        "condition": {"type": "string"},
                    },
                    "required": ["from", "to"],
                },
            },
        },
        "required": ["name", "nodes", "edges"],
    })
}

pub fn definition_layout_schema() -> Value {
    let mut schema = definition_request_schema();
    if let Some(node) = schema
        .get_mut("properties")
        .and_then(|p| p.get_mut("nodes"))
        .and_then(|n| n.get_mut("items"))
        .and_then(Value::as_object_mut)
    {
        if let Some(req) = node.get_mut("required").and_then(Value::as_array_mut) {
            req.push(json!("pos"));
        }
        if let Some(pos) = node
            .get_mut("properties")
            .and_then(|p| p.get_mut("pos"))
            .and_then(Value::as_object_mut)
        {
            pos.insert("required".into(), json!(["x", "y"]));
        }
    }
    schema
}

pub fn definition_candidate_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": true,
        "description": "Possibly incomplete orchestration draft to inspect.",
    })
}

pub fn definition_list_contract_schema() -> Value {
    contract_snapshot_schema(&definition_list_contract(), &[])
}

pub fn definition_entry_contract_schema() -> Value {
    contract_snapshot_schema(&definition_entry_contract(), &[])
}

pub fn definition_write_contract_schema() -> Value {
    contract_snapshot_schema(&definition_write_contract(), &[])
}

pub fn definition_list_response_schema() -> Value {
    let contract = definition_list_contract();
    json!({
        "type": "object",
        "required": ["ok", "format", "items"],
        "properties": {
            "ok": {"type": "boolean", "const": true},
            "request_id": {"type": "string"},
            "format": {"type": "string", "enum": [contract["format"]]},
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": contract["itemFields"],
                    "properties": {
                        "id": {"type": "string", "minLength": 1},
                        "name": {"type": "string"},
                        "nodeCount": {"type": "integer", "minimum": 0},
                        "createdAt": definition_version_schema(true),
                        "updatedAt": definition_version_schema(true),
                    },
                },
            },
        },
    })
}

pub fn definition_entry_response_schema(written: bool) -> Value {
    let contract = definition_entry_contract();
    let mut props = Map::new();
    props.insert("ok".into(), json!({"type": "boolean", "const": true}));
    props.insert("request_id".into(), json!({"type": "string"}));
    props.insert(
        "format".into(),
        json!({"type": "string", "enum": [contract["format"]]}),
    );
    props.insert("id".into(), json!({"type": "string", "minLength": 1}));
    props.insert("name".into(), json!({"type": "string", "minLength": 1}));
    props.insert("definition".into(), definition_request_schema());
    props.insert("createdAt".into(), definition_version_schema(false));
    props.insert("updatedAt".into(), definition_version_schema(false));
    let mut required = vec![
        "ok",
        "format",
        "id",
        "name",
        "definition",
        "createdAt",
        "updatedAt",
    ];
    if written {
        props.insert("inspection".into(), inspection_response_schema());
        props.insert(
            "warnings".into(),
            json!({"type": "array", "items": {"type": "string"}}),
        );
        props.insert("contract".into(), json!({"type": ["object", "null"]}));
        required.extend(["inspection", "warnings", "contract"]);
    }
    json!({
        "type": "object",
        "required": required,
        "properties": Value::Object(props),
    })
}

pub fn definition_delete_response_schema() -> Value {
    json!({
        "type": "object",
        "required": ["ok"],
        "properties": {
            "ok": {"type": "boolean", "const": true},
            "request_id": {"type": "string"},
        },
    })
}

pub fn definition_conflict_response_schema() -> Value {
    let contract = definition_write_contract();
    let mut write_props = Map::new();
    write_props.insert(
        "format".into(),
        json!({"type": "string", "enum": [contract["format"]]}),
    );
    write_props.insert(
        "reason".into(),
        json!({"type": "string", "enum": [contract["conflictReason"]]}),
    );
    write_props.insert(
        "operation".into(),
        json!({"type": "string", "enum": contract["operations"]}),
    );
    write_props.insert("expectedUpdatedAt".into(), definition_version_schema(false));
    write_props.insert("currentUpdatedAt".into(), definition_version_schema(false));
    json!({
        "type": "object",
        "required": ["ok", "error", "conflict", "write", "currentUpdatedAt"],
        "properties": {
            "ok": {"type": "boolean", "const": false},
            "error": {"type": "string"},
            "request_id": {"type": "string"},
            "conflict": {"type": "string", "enum": [contract["conflictReason"]]},
            "currentUpdatedAt": definition_version_schema(false),
            "write": {
                "type": "object",
                "additionalProperties": false,
                "required": ["format", "reason", "operation", "expectedUpdatedAt", "currentUpdatedAt"],
                "properties": Value::Object(write_props),
            },
        },
    })
}

// ── Definition wire projection & CAS precondition parsing ───────────────

pub fn definition_entry_summary(entry: &Value) -> Value {
    let Some(obj) = entry.as_object() else {
        return Value::Null;
    };
    let Some(orch_id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Value::Null;
    };
    let defn = obj.get("definition").and_then(Value::as_object);
    let node_count = defn
        .and_then(|d| d.get("nodes"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| defn.and_then(|d| d.get("name")).and_then(Value::as_str))
        .unwrap_or("");
    let created_at = obj
        .get("createdAt")
        .filter(|v| is_definition_version(v))
        .cloned()
        .unwrap_or(Value::Null);
    let updated_at = obj
        .get("updatedAt")
        .filter(|v| is_definition_version(v))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "id": orch_id,
        "name": name,
        "nodeCount": node_count,
        "createdAt": created_at,
        "updatedAt": updated_at,
    })
}

pub fn project_definition_list(items: &Value) -> Value {
    json!({
        "format": DEFINITION_LIST_FORMAT,
        "items": items,
    })
}

pub fn project_definition_entry(entry: &Value, inspection: Option<&Value>) -> Value {
    let mut resp = entry.as_object().cloned().unwrap_or_default();
    resp.insert("format".into(), json!(DEFINITION_ENTRY_FORMAT));
    if let Some(insp) = inspection.filter(|v| !v.is_null()) {
        if let Some(fields) = inspection_response_fields(insp, false).as_object() {
            for (k, v) in fields {
                resp.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(resp)
}

pub fn parse_definition_write_precondition(
    raw_value: Option<&Value>,
) -> Result<i64, (String, String)> {
    let header = "If-Match";
    let version_field = "updatedAt";
    let Some(val) = raw_value.filter(|v| !v.is_null()) else {
        return Err((format!("{header} is required"), header.to_string()));
    };
    let raw_str = match val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    };
    let mut token = raw_str.trim();
    if let Some(rest) = token.strip_prefix("W/") {
        token = rest.trim();
    }
    if token.len() >= 2 && token.starts_with('"') && token.ends_with('"') {
        token = &token[1..token.len() - 1];
    }
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err((
            format!("{header} must be a quoted {version_field} integer"),
            header.to_string(),
        ));
    }
    let version = match token.parse::<i64>() {
        Ok(v) if (0..=MAX_DEFINITION_VERSION).contains(&v) => v,
        _ => {
            return Err((
                format!("{header} version exceeds the safe integer range"),
                header.to_string(),
            ));
        }
    };
    Ok(version)
}

pub fn definition_write_version_token(version: &Value) -> Result<String, String> {
    let v = require_definition_version(version, "definition version", false)?
        .ok_or_else(|| "definition version must be a safe non-negative int".to_string())?;
    Ok(format!("\"{v}\""))
}

pub fn definition_write_conflict(
    expected_updated_at: &Value,
    current_updated_at: &Value,
    operation: &str,
) -> Result<Value, String> {
    if operation != "replace" && operation != "delete" {
        return Err(format!(
            "unsupported definition write operation {}",
            py_str_repr(operation)
        ));
    }
    let expected = require_definition_version(expected_updated_at, "expectedUpdatedAt", false)?
        .ok_or_else(|| "expectedUpdatedAt must be a safe non-negative int".to_string())?;
    let current = require_definition_version(current_updated_at, "currentUpdatedAt", false)?
        .ok_or_else(|| "currentUpdatedAt must be a safe non-negative int".to_string())?;
    Ok(json!({
        "conflict": "stale_definition",
        "write": {
            "format": DEFINITION_WRITE_FORMAT,
            "reason": "stale_definition",
            "operation": operation,
            "expectedUpdatedAt": expected,
            "currentUpdatedAt": current,
        },
        "currentUpdatedAt": current,
    }))
}

// ── Durable run field registry & wire schemas ───────────────────────────

pub fn durable_run_list_envelope_contract() -> Value {
    json!({
        "itemsField": "runs",
        "pageField": "page",
        "pageFields": DURABLE_RUN_LIST_PAGE_FIELDS,
        "limitField": "limit",
        "hasMoreField": "has_more",
        "nextLimitField": "next_limit",
        "defaultLimit": 50,
        "pageStep": 50,
        "maxLimit": 150,
    })
}

pub fn project_durable_run_snapshot(values: &Value, detail: bool) -> Result<Value, String> {
    let Some(obj) = values.as_object() else {
        return Err("values must be a dict".to_string());
    };
    let fields = if detail {
        DURABLE_RUN_DETAIL_FIELDS
    } else {
        DURABLE_RUN_HEADER_FIELDS
    };
    let mut out = Map::new();
    for &field in fields {
        let Some(val) = obj.get(field) else {
            return Err(format!("missing durable run field: {field}"));
        };
        out.insert(field.into(), val.clone());
    }
    Ok(Value::Object(out))
}

pub fn durable_run_contract() -> Value {
    json!({
        "format": DURABLE_RUN_FORMAT,
        "idField": "id",
        "statusField": "status",
        "terminalField": "terminal",
        "outcomeField": "outcome",
        "listFields": DURABLE_RUN_HEADER_FIELDS,
        "readFields": DURABLE_RUN_DETAIL_FIELDS,
        "optionalFields": DURABLE_RUN_OPTIONAL_FIELDS,
        "listEnvelope": durable_run_list_envelope_contract(),
    })
}

pub fn durable_run_contract_schema() -> Value {
    contract_snapshot_schema(&durable_run_contract(), &[])
}

pub fn durable_run_schema(detail: bool) -> Value {
    let fields = if detail {
        DURABLE_RUN_DETAIL_FIELDS
    } else {
        DURABLE_RUN_HEADER_FIELDS
    };
    let all_props = json!({
        "id": {"type": "string", "minLength": 1},
        "orch_id": {"type": "string"},
        "name": {"type": "string"},
        "status": {"type": "string", "enum": RUN_STATUS_ORDER},
        "terminal": {"type": "boolean"},
        "final": {"type": "string"},
        "error": {"type": ["string", "object", "null"]},
        "created_by": {"type": "string"},
        "created_at": {"type": "integer", "minimum": 0},
        "updated_at": {"type": "integer", "minimum": 0},
        "finished_at": {"type": "integer", "minimum": 0},
        "definition": {"type": "object"},
        "input": {"type": "string"},
        "outcome": outcome_payload_schema(),
    });
    let mut properties = Map::new();
    for &field in fields.iter().chain(DURABLE_RUN_OPTIONAL_FIELDS.iter()) {
        if let Some(schema) = all_props.get(field) {
            properties.insert(field.into(), schema.clone());
        }
    }
    json!({
        "type": "object",
        "required": fields,
        "properties": Value::Object(properties),
    })
}

pub fn durable_run_list_response_schema() -> Value {
    let env = durable_run_list_envelope_contract();
    json!({
        "type": "object",
        "required": ["ok", "runs", "page"],
        "properties": {
            "ok": {"type": "boolean", "const": true},
            "request_id": {"type": "string"},
            "runs": {"type": "array", "items": durable_run_schema(false)},
            "page": {
                "type": "object",
                "additionalProperties": false,
                "required": env["pageFields"],
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 150},
                    "has_more": {"type": "boolean"},
                    "next_limit": {"type": ["integer", "null"], "minimum": 1, "maximum": 150},
                },
            },
        },
    })
}

pub fn durable_run_read_response_schema() -> Value {
    json!({
        "type": "object",
        "required": ["ok", "run"],
        "properties": {
            "ok": {"type": "boolean", "const": true},
            "request_id": {"type": "string"},
            "run": durable_run_schema(true),
        },
    })
}

// ── Runtime start wire contracts (runtime_wire_contracts) ────────────

pub fn runtime_start_contract() -> Value {
    json!({
        "format": RUNTIME_START_FORMAT,
        "kinds": RUNTIME_START_KINDS,
        "idField": "id",
        "kindField": "kind",
        "successStatuses": {
            "ephemeral": 200,
            "durable": 201,
        },
    })
}

pub fn runtime_start_contract_schema() -> Value {
    contract_snapshot_schema(&runtime_start_contract(), &[])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeStartKind {
    Ephemeral,
    Durable,
}

impl RuntimeStartKind {
    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "ephemeral" => Some(Self::Ephemeral),
            "durable" => Some(Self::Durable),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ephemeral => "ephemeral",
            Self::Durable => "durable",
        }
    }
}

fn runtime_start_identity_schema_for(kind: RuntimeStartKind) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "kind", "format"],
        "properties": {
            "format": {"type": "string", "enum": [RUNTIME_START_FORMAT]},
            "kind": {"type": "string", "enum": [kind.as_str()]},
            "id": {"type": "string", "minLength": 1},
        },
    })
}

fn run_start_response_schema_for(kind: RuntimeStartKind) -> Value {
    json!({
        "type": "object",
        "required": [
            "ok", "start", "definitionSource", "inspection", "warnings", "contract",
        ],
        "properties": {
            "ok": {"type": "boolean", "const": true},
            "request_id": {"type": "string"},
            "start": runtime_start_identity_schema_for(kind),
            "definitionSource": {"type": "string"},
            "inspection": inspection_response_schema(),
            "warnings": {"type": "array", "items": {"type": "string"}},
            "contract": {"type": ["object", "null"]},
        },
    })
}

pub fn runtime_start_identity_schema(kind: &str) -> Result<Value, String> {
    let Some(start_kind) = RuntimeStartKind::parse(kind) else {
        return Err(format!("unknown runtime start kind {}", py_str_repr(kind)));
    };
    Ok(runtime_start_identity_schema_for(start_kind))
}

pub fn run_start_response_schema(kind: &str) -> Result<Value, String> {
    let Some(start_kind) = RuntimeStartKind::parse(kind) else {
        return Err(format!("unknown runtime start kind {}", py_str_repr(kind)));
    };
    Ok(run_start_response_schema_for(start_kind))
}

pub fn project_runtime_start(runtime_id: &str, kind: &str) -> Result<Value, String> {
    if runtime_id.is_empty() {
        return Err("runtime start id is required".to_string());
    }
    if !RUNTIME_START_KINDS.contains(&kind) {
        return Err(format!("unknown runtime start kind {}", py_str_repr(kind)));
    }
    Ok(json!({
        "format": RUNTIME_START_FORMAT,
        "kind": kind,
        "id": runtime_id,
    }))
}

// ── Authoring action wire schemas (authoring_action_wire_contracts) ──

pub fn definition_action_response_schema(
    inspection: bool,
    definition_source: bool,
    layout: bool,
) -> Value {
    let mut required = vec!["ok", "definition"];
    let mut properties = Map::new();
    properties.insert("request_id".into(), json!({"type": "string"}));
    properties.insert("ok".into(), json!({"type": "boolean", "const": true}));
    properties.insert(
        "definition".into(),
        if layout {
            definition_layout_schema()
        } else {
            definition_request_schema()
        },
    );
    if inspection {
        required.push("inspection");
        properties.insert("inspection".into(), inspection_response_schema());
    }
    if definition_source {
        required.push("definitionSource");
        properties.insert("definitionSource".into(), json!({"type": "string"}));
    }
    json!({
        "type": "object",
        "required": required,
        "properties": Value::Object(properties),
    })
}

pub fn compose_response_schema() -> Value {
    let def_schema = definition_request_schema();
    json!({
        "type": "object",
        "required": ["ok", "reply", "definition", "validation", "error"],
        "properties": {
            "request_id": {"type": "string"},
            "ok": {"type": "boolean"},
            "reply": {"type": "string"},
            "definition": {"oneOf": [def_schema.clone(), {"type": "null"}]},
            "inspection": {"oneOf": [inspection_response_schema(), {"type": "null"}]},
            "validation": {"type": ["object", "null"]},
            "error": {"type": ["string", "null"]},
        },
        "allOf": [{
            "if": {
                "properties": {"ok": {"const": true}},
                "required": ["ok"],
            },
            "then": {"properties": {
                "definition": def_schema,
            }},
        }],
    })
}

pub fn plan_response_schema() -> Value {
    json!({
        "type": "object",
        "required": [
            "ok", "steps", "error", "inspection", "warnings", "contract", "definitionSource",
        ],
        "properties": {
            "request_id": {"type": "string"},
            "ok": {"type": "boolean"},
            "steps": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["node_id", "action"],
                    "properties": {
                        "node_id": {"type": "string"},
                        "action": {"type": "string"},
                        "role": {"type": ["string", "null"]},
                        "kind": {"type": ["string", "null"]},
                        "scope": {"type": "string"},
                        "path": {"type": "string"},
                    },
                },
            },
            "error": {"type": ["string", "null"]},
            "inspection": inspection_response_schema(),
            "warnings": {"type": "array", "items": {"type": "string"}},
            "contract": {"type": ["object", "null"]},
            "definitionSource": {"type": "string"},
        },
    })
}

// ── Request limit / compose / human gate / definition selection contracts ─

pub fn request_limits_contract() -> Value {
    json!({
        "definitionName": {"maxLength": MAX_NAME_LEN},
        "definitionNodes": {"maxItems": MAX_NODES},
        "subflowDepth": {"maxDepth": MAX_SUBFLOW_DEPTH},
        "composeRequirement": {"maxLength": MAX_COMPOSE_REQUIREMENT_LENGTH},
        "composeHistory": {
            "retainedItems": MAX_COMPOSE_HISTORY_ITEMS,
            "messageMaxLength": MAX_COMPOSE_HISTORY_CONTENT_LENGTH,
        },
        "runInput": {"maxLength": MAX_RUN_INPUT_LENGTH},
        "humanInput": {"maxLength": MAX_HUMAN_GATE_RESPONSE_LENGTH},
    })
}

pub fn request_limits_contract_schema() -> Value {
    contract_snapshot_schema(&request_limits_contract(), &[])
}

pub fn compose_request_contract() -> Value {
    json!({
        "requirementField": "requirement",
        "currentField": "current",
        "historyField": "history",
        "requirementMaxLength": MAX_COMPOSE_REQUIREMENT_LENGTH,
        "historyRetainedItems": MAX_COMPOSE_HISTORY_ITEMS,
        "historyContentMaxLength": MAX_COMPOSE_HISTORY_CONTENT_LENGTH,
    })
}

pub fn compose_request_schema() -> Value {
    json!({
        "type": "object",
        "required": ["requirement"],
        "properties": {
            "requirement": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_COMPOSE_REQUIREMENT_LENGTH,
            },
            "current": {"type": "object"},
            "history": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["role", "content"],
                    "properties": {
                        "role": {"type": "string", "enum": ["user", "assistant"]},
                        "content": {"type": "string", "maxLength": MAX_COMPOSE_HISTORY_CONTENT_LENGTH},
                    },
                },
                "x-retainedItems": MAX_COMPOSE_HISTORY_ITEMS,
                "description": "Older clients may send more entries; only the newest retained window is consumed.",
            },
        },
    })
}

pub fn human_gate_request_contract() -> Value {
    json!({
        "requestIdField": "requestId",
        "requestIdMaxLength": MAX_HUMAN_GATE_REQUEST_ID_LENGTH,
        "approvalField": "approved",
        "approvalDefault": false,
        "inputField": "response",
        "inputMaxLength": MAX_HUMAN_GATE_RESPONSE_LENGTH,
    })
}

pub fn human_approval_request_schema() -> Value {
    json!({
        "type": "object",
        "required": ["requestId"],
        "properties": {
            "requestId": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_HUMAN_GATE_REQUEST_ID_LENGTH,
            },
            "approved": {
                "type": "boolean",
                "default": false,
            },
        },
    })
}

pub fn human_input_request_schema() -> Value {
    json!({
        "type": "object",
        "required": ["requestId", "response"],
        "properties": {
            "requestId": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_HUMAN_GATE_REQUEST_ID_LENGTH,
            },
            "response": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_HUMAN_GATE_RESPONSE_LENGTH,
            },
        },
    })
}

pub fn definition_selection_contract() -> Value {
    json!({
        "inlineField": "definition",
        "storedIdField": "id",
        "originField": "originId",
        "inputField": "input",
        "inputMaxLength": MAX_RUN_INPUT_LENGTH,
    })
}

pub fn definition_selection_request_schema(include_input: bool) -> Value {
    let mut properties = Map::new();
    properties.insert("definition".into(), definition_request_schema());
    properties.insert("id".into(), json!({"type": "string", "minLength": 1}));
    properties.insert("originId".into(), json!({"type": "string", "minLength": 1}));
    if include_input {
        properties.insert(
            "input".into(),
            json!({"type": "string", "maxLength": MAX_RUN_INPUT_LENGTH}),
        );
    }
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "anyOf": [
            {"required": ["definition"]},
            {"required": ["id"]},
        ],
    })
}

// ── Authoring contract registry, sections, and OpenAPI schema ───────────

pub fn rolling_optional_section_fields() -> Value {
    json!({
        "runContract": ["categories"],
        "outcomeContract": ["incompleteStopReasons"],
        "mutationContract": ["transportFailureReason", "clientRetryableReasons", "payloadFields"],
        "replayContract": ["caughtUpField"],
        "durableRunContract": ["listEnvelope"],
        "fieldValueContract": ["failureCodes"],
        "ioContract": ["failureCodes"],
        "definitionWriteContract": ["conflictFields"],
    })
}

pub fn contract_section_registry() -> Value {
    json!({
        "authoring": AUTHORING_OBJECT_SECTION_NAMES,
        "runtime": RUNTIME_CONTRACT_SECTION_NAMES,
        "rollingOptionalFields": rolling_optional_section_fields(),
    })
}

fn section_name_list_schema(names: &[&str]) -> Value {
    json!({
        "type": "array",
        "items": {"type": "string", "enum": names},
        "minItems": names.len(),
        "maxItems": names.len(),
        "uniqueItems": true,
    })
}

pub fn contract_section_registry_schema() -> Value {
    let reg = contract_section_registry();
    json!({
        "type": "object",
        "required": ["authoring", "runtime", "rollingOptionalFields"],
        "properties": {
            "authoring": section_name_list_schema(AUTHORING_OBJECT_SECTION_NAMES),
            "runtime": section_name_list_schema(RUNTIME_CONTRACT_SECTION_NAMES),
            "rollingOptionalFields": contract_snapshot_schema(&reg["rollingOptionalFields"], &[]),
        },
    })
}

pub fn default_emits_contract() -> Value {
    let mut map = Map::new();
    for &role in KNOWN_ROLES {
        map.insert(role.into(), json!(resolve_emits(&json!({"role": role}))));
    }
    Value::Object(map)
}

pub fn role_schema_registry() -> Value {
    let mut map = Map::new();
    for &role in KNOWN_ROLES {
        map.insert(role.into(), Value::Array(role_param_schema(role)));
    }
    Value::Object(map)
}

pub fn node_authoring_defaults(personas: &Map<String, Value>) -> Value {
    let role_defaults = |role_name: &str| -> Value {
        let tier = personas
            .get(role_name)
            .and_then(|p| p.get("tier"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ROLE_TIER);
        let mut ov = Map::new();
        ov.insert("tier".into(), json!(tier));
        role_authoring_params(&ov)
    };
    let generic_role = role_defaults("general");
    let empty = Map::new();
    let blank_subflow = json!({
        "schema": SCHEMA_ID,
        "name": "Group",
        "nodes": [
            {
                "id": "gstart", "type": "control", "kind": "start",
                "params": control_authoring_params(ControlKind::Start, &empty),
            },
            {
                "id": "gagent", "type": "role", "role": "general",
                "params": generic_role.clone(),
            },
            {
                "id": "gstop", "type": "control", "kind": "stop",
                "params": control_authoring_params(ControlKind::Stop, &empty),
            },
        ],
        "edges": [
            {"from": "gstart", "to": "gagent"},
            {"from": "gagent", "to": "gstop"},
        ],
    });
    let mut roles_map = Map::new();
    for &role in KNOWN_ROLES {
        roles_map.insert(role.into(), role_defaults(role));
    }
    json!({
        "roles": Value::Object(roles_map),
        "genericRole": generic_role,
        "controls": all_control_node_params(),
        "subflow": subflow_authoring_params(&empty),
        "blankSubflow": blank_subflow,
    })
}

pub fn node_authoring_defaults_schema(personas: &Map<String, Value>) -> Value {
    let defaults = node_authoring_defaults(personas);
    let mut schema = contract_snapshot_schema(&defaults, &[]);
    if let Some(blank_props) = schema
        .get_mut("properties")
        .and_then(|p| p.get_mut("blankSubflow"))
        .and_then(|b| b.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        for name in ["nodes", "edges"] {
            if let Some(values) = defaults["blankSubflow"][name].as_array() {
                let one_of: Vec<Value> = values
                    .iter()
                    .map(|v| contract_snapshot_schema(v, &[]))
                    .collect();
                if let Some(field_schema) = blank_props.get_mut(name).and_then(Value::as_object_mut)
                {
                    field_schema.insert("items".into(), json!({"oneOf": one_of}));
                }
            }
        }
    }
    schema
}

pub fn authoring_object_sections(personas: &Map<String, Value>, replay_contract: &Value) -> Value {
    let mut sections = Map::new();
    sections.insert("roles".into(), role_schema_registry());
    sections.insert(
        "controlSchemas".into(),
        Value::Object(control_param_schema_map()),
    );
    let mut ordered_personas = Map::new();
    for &role in KNOWN_ROLES {
        if let Some(p) = personas.get(role) {
            ordered_personas.insert(role.into(), p.clone());
        }
    }
    sections.insert("personas".into(), Value::Object(ordered_personas));
    sections.insert("defaultEmits".into(), default_emits_contract());
    sections.insert("executionOptions".into(), execution_option_order());
    sections.insert("nodeDefaults".into(), node_authoring_defaults(personas));
    sections.insert("nodeRuntimeDefaults".into(), node_runtime_defaults());
    sections.insert("eventContract".into(), runtime_event_contract());
    sections.insert("runContract".into(), run_status_contract());
    sections.insert("outcomeContract".into(), outcome_contract());
    sections.insert("traceContract".into(), crate::events::trace_contract());
    sections.insert("mutationContract".into(), mutation_contract());
    sections.insert("replayContract".into(), replay_contract.clone());
    sections.insert("inspectionContract".into(), inspection_contract());
    sections.insert("definitionListContract".into(), definition_list_contract());
    sections.insert(
        "definitionEntryContract".into(),
        definition_entry_contract(),
    );
    sections.insert("runtimeStartContract".into(), runtime_start_contract());
    sections.insert("fieldValueContract".into(), field_value_contract());
    sections.insert("durableRunContract".into(), durable_run_contract());
    sections.insert(
        "definitionWriteContract".into(),
        definition_write_contract(),
    );
    sections.insert("requestLimits".into(), request_limits_contract());
    sections.insert("ioContract".into(), io_contract_schema());
    Value::Object(sections)
}

pub fn authoring_object_section_schemas(
    personas: &Map<String, Value>,
    replay_contract_schema: &Value,
) -> Value {
    let role_names: Vec<String> = KNOWN_ROLES.iter().map(|s| (*s).to_string()).collect();
    let ctrl_names: Vec<String> = CONTROL_KIND_ORDER
        .iter()
        .map(|(k, _)| (*k).to_string())
        .collect();

    let persona_schema = json!({
        "type": "object",
        "required": ["prompt", "whenToUse", "tier"],
        "additionalProperties": false,
        "properties": {
            "prompt": {"type": "string"},
            "whenToUse": {"type": "string"},
            "tier": {"type": "string"},
        },
    });
    let mut persona_props = Map::new();
    for &role in KNOWN_ROLES {
        persona_props.insert(role.into(), persona_schema.clone());
    }
    let personas_reg_schema = json!({
        "type": "object",
        "required": KNOWN_ROLES,
        "additionalProperties": false,
        "properties": Value::Object(persona_props),
    });

    let mut emits_props = Map::new();
    for &role in KNOWN_ROLES {
        emits_props.insert(role.into(), json!({"type": "string", "enum": VALID_EMITS}));
    }
    let default_emits_schema = json!({
        "type": "object",
        "required": KNOWN_ROLES,
        "additionalProperties": false,
        "properties": Value::Object(emits_props),
    });

    let mut out = Map::new();
    out.insert("roles".into(), field_spec_registry_schema(&role_names));
    out.insert(
        "controlSchemas".into(),
        field_spec_registry_schema(&ctrl_names),
    );
    out.insert("personas".into(), personas_reg_schema);
    out.insert("defaultEmits".into(), default_emits_schema);
    out.insert(
        "executionOptions".into(),
        contract_snapshot_schema(&execution_option_order(), &[]),
    );
    out.insert(
        "nodeDefaults".into(),
        node_authoring_defaults_schema(personas),
    );
    out.insert(
        "nodeRuntimeDefaults".into(),
        contract_snapshot_schema(&node_runtime_defaults(), &[]),
    );
    out.insert("eventContract".into(), runtime_event_contract_schema());
    out.insert(
        "runContract".into(),
        contract_snapshot_schema(&run_status_contract(), &[]),
    );
    out.insert("outcomeContract".into(), outcome_contract_schema());
    out.insert(
        "traceContract".into(),
        crate::events::trace_contract_schema(),
    );
    out.insert("mutationContract".into(), mutation_contract_schema());
    out.insert("replayContract".into(), replay_contract_schema.clone());
    out.insert("inspectionContract".into(), inspection_contract_schema());
    out.insert(
        "definitionListContract".into(),
        definition_list_contract_schema(),
    );
    out.insert(
        "definitionEntryContract".into(),
        definition_entry_contract_schema(),
    );
    out.insert(
        "runtimeStartContract".into(),
        runtime_start_contract_schema(),
    );
    out.insert(
        "fieldValueContract".into(),
        contract_snapshot_schema(&field_value_contract(), &[]),
    );
    out.insert("durableRunContract".into(), durable_run_contract_schema());
    out.insert(
        "definitionWriteContract".into(),
        definition_write_contract_schema(),
    );
    out.insert("requestLimits".into(), request_limits_contract_schema());
    out.insert(
        "ioContract".into(),
        contract_snapshot_schema(&io_contract_schema(), &[]),
    );
    Value::Object(out)
}

pub fn authoring_contract_response_schema(
    personas: &Map<String, Value>,
    replay_contract_schema: &Value,
    builtins: &[String],
) -> Value {
    let mut properties = authoring_object_section_schemas(personas, replay_contract_schema)
        .as_object()
        .cloned()
        .unwrap_or_default();
    properties.insert("ok".into(), json!({"type": "boolean", "const": true}));
    properties.insert("request_id".into(), json!({"type": "string"}));
    properties.insert(
        "format".into(),
        json!({"type": "string", "enum": [AUTHORING_CONTRACT_FORMAT]}),
    );
    properties.insert(
        "schema".into(),
        json!({"type": "string", "enum": [SCHEMA_ID]}),
    );
    properties.insert(
        "roleNames".into(),
        contract_snapshot_schema(&json!(KNOWN_ROLES), &[]),
    );
    properties.insert("generic".into(), field_spec_list_schema());
    properties.insert(
        "kinds".into(),
        contract_snapshot_schema(&json!(VALID_PARAM_KINDS), &[]),
    );
    properties.insert(
        "controls".into(),
        contract_snapshot_schema(&Value::Object(control_kinds_map()), &[]),
    );
    properties.insert(
        "builtins".into(),
        contract_snapshot_schema(&json!(builtins), &[]),
    );
    properties.insert(
        "contractSections".into(),
        contract_section_registry_schema(),
    );

    let mut required: Vec<&str> = vec![
        "ok",
        "format",
        "schema",
        "roleNames",
        "generic",
        "controls",
        "kinds",
        "builtins",
        "contractSections",
    ];
    required.extend(AUTHORING_OBJECT_SECTION_NAMES);

    json!({
        "type": "object",
        "required": required,
        "properties": Value::Object(properties),
    })
}

pub fn authoring_contract_full(
    personas: &Map<String, Value>,
    replay_contract: &Value,
    builtins: &[String],
) -> Value {
    let sections = authoring_object_sections(personas, replay_contract);
    let mut out = Map::new();
    out.insert("format".into(), json!(AUTHORING_CONTRACT_FORMAT));
    out.insert("roleNames".into(), json!(KNOWN_ROLES));
    out.insert(
        "generic".into(),
        Value::Array(role_param_schema("__generic__")),
    );
    out.insert("kinds".into(), json!(VALID_PARAM_KINDS));
    out.insert("schema".into(), json!(SCHEMA_ID));
    out.insert("controls".into(), Value::Object(control_kinds_map()));
    out.insert("builtins".into(), json!(builtins));
    out.insert("contractSections".into(), contract_section_registry());
    if let Some(sec_obj) = sections.as_object() {
        for (k, v) in sec_obj {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

// ── HTTP endpoint & browser endpoint validation ─────────────────────────

fn response_contract_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[a-z][a-z0-9-]*$").expect("valid static regex: response_contract_re")
    })
}

fn route_placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"<(?:[^:<>]+:)?([^<>]+)>").expect("valid static regex: route_placeholder_re")
    })
}

pub fn validate_http_endpoints(endpoints: &Map<String, Value>) -> Result<(), String> {
    let resp_re = response_contract_re();
    let placeholder_re = route_placeholder_re();
    let mut identities: HashSet<(String, String)> = HashSet::new();

    for (name, contract_val) in endpoints {
        if name.is_empty() || name.trim() != name {
            return Err(format!(
                "Invalid orchestration endpoint name: {}",
                py_str_repr(name)
            ));
        }
        let Some(c) = contract_val.as_object() else {
            return Err(format!(
                "Invalid orchestration endpoint name: {}",
                py_str_repr(name)
            ));
        };
        let route = c.get("route").and_then(Value::as_str).unwrap_or("");
        if !route.starts_with("/api/v1/orchestrations") {
            return Err(format!(
                "Orchestration endpoint escapes API namespace: {}",
                py_str_repr(name)
            ));
        }
        let method = c.get("method").and_then(Value::as_str).unwrap_or("");
        if !matches!(method, "GET" | "POST" | "PUT" | "DELETE") {
            return Err(format!(
                "Unsupported orchestration HTTP method: {}",
                py_str_repr(method)
            ));
        }
        let resp_contract = c
            .get("response_contract")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !resp_re.is_match(resp_contract) {
            return Err(format!(
                "Invalid orchestration response contract: {}",
                py_str_repr(name)
            ));
        }

        let mut payload_indices: HashSet<i64> = HashSet::new();
        let mut path_fields: Vec<String> = Vec::new();
        for (kind, field_key) in [
            ("path", "path_args"),
            ("query", "query_args"),
            ("body", "body_args"),
        ] {
            let pairs = c
                .get(field_key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut fields_seen: HashSet<String> = HashSet::new();
            let mut indices_seen: HashSet<i64> = HashSet::new();
            for pair in &pairs {
                let Some(arr) = pair.as_array() else {
                    return Err(format!(
                        "Invalid orchestration {kind} mapping: {}",
                        py_str_repr(name)
                    ));
                };
                if arr.len() != 2 {
                    return Err(format!(
                        "Invalid orchestration {kind} mapping: {}",
                        py_str_repr(name)
                    ));
                }
                let Some(f) = arr[0].as_str() else {
                    return Err(format!(
                        "Invalid orchestration {kind} mapping: {}",
                        py_str_repr(name)
                    ));
                };
                let Some(idx) = arr[1].as_i64() else {
                    return Err(format!(
                        "Invalid orchestration {kind} mapping: {}",
                        py_str_repr(name)
                    ));
                };
                if f.is_empty()
                    || f.trim() != f
                    || idx < 0
                    || !fields_seen.insert(f.to_string())
                    || !indices_seen.insert(idx)
                {
                    return Err(format!(
                        "Invalid orchestration {kind} mapping: {}",
                        py_str_repr(name)
                    ));
                }
                if kind == "path" {
                    path_fields.push(f.to_string());
                }
                payload_indices.insert(idx);
            }
        }

        let placeholders: Vec<String> = placeholder_re
            .captures_iter(route)
            .filter_map(|cap| cap.get(1).map(|m| m.as_str().to_string()))
            .collect();
        if placeholders != path_fields {
            return Err(format!(
                "Orchestration path mapping drift: {}",
                py_str_repr(name)
            ));
        }

        let parse_opt_idx = |key: &str| -> Result<Option<i64>, String> {
            match c.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => match v.as_i64() {
                    Some(i) if i >= 0 => Ok(Some(i)),
                    _ => Err(format!(
                        "Invalid orchestration positional argument: {}",
                        py_str_repr(name)
                    )),
                },
            }
        };
        let body_arg = parse_opt_idx("body_arg")?;
        let req_opt_arg = parse_opt_idx("request_options_arg")?;
        let write_ver_arg = parse_opt_idx("write_version_arg")?;
        let write_con_arg = parse_opt_idx("write_contract_arg")?;

        let has_body_args = c
            .get("body_args")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if has_body_args && body_arg.is_some() {
            return Err(format!(
                "Ambiguous orchestration body mapping: {}",
                py_str_repr(name)
            ));
        }
        if let Some(ba) = body_arg {
            payload_indices.insert(ba);
        }
        if let Some(roa) = req_opt_arg {
            if payload_indices.contains(&roa) {
                return Err(format!(
                    "Orchestration request options overlap payload: {}",
                    py_str_repr(name)
                ));
            }
        }
        let write_op = c
            .get("write_operation")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !write_op.is_empty() && !matches!(write_op, "create" | "replace" | "delete") {
            return Err(format!(
                "Invalid definition write operation: {}",
                py_str_repr(name)
            ));
        }
        let guarded = matches!(write_op, "replace" | "delete");
        let any_none = write_ver_arg.is_none() || write_con_arg.is_none();
        let any_some = write_ver_arg.is_some() || write_con_arg.is_some();
        if (guarded && any_none) || (!guarded && any_some) {
            return Err(format!(
                "Incomplete definition write mapping: {}",
                py_str_repr(name)
            ));
        }
        let identity = (route.to_string(), method.to_string());
        if !identities.insert(identity.clone()) {
            return Err(format!(
                "Duplicate orchestration endpoint identity: ({}, {})",
                py_str_repr(&identity.0),
                py_str_repr(&identity.1),
            ));
        }
    }
    Ok(())
}

pub fn validate_browser_endpoint_policy(
    endpoints: &Map<String, Value>,
    response_options: &Map<String, Value>,
    client_methods: &Map<String, Value>,
    response_required_fields: Option<&Map<String, Value>>,
) -> Result<(), String> {
    let ep_keys: BTreeSet<&String> = endpoints.keys().collect();
    let cm_keys: BTreeSet<&String> = client_methods.keys().collect();
    if ep_keys != cm_keys {
        return Err("Orchestration HTTP/client method contract coverage mismatch".to_string());
    }
    let resp_names: BTreeSet<String> = endpoints
        .values()
        .filter_map(|e| e.get("response_contract").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect();
    let ro_keys: BTreeSet<String> = response_options.keys().cloned().collect();
    if ro_keys != resp_names {
        return Err("Orchestration HTTP/response policy coverage mismatch".to_string());
    }
    for pair in client_methods.values() {
        let ok = pair.as_array().is_some_and(|arr| {
            arr.len() == 2
                && arr[0].as_str().is_some_and(|s| !s.is_empty())
                && arr[1].as_str().is_some_and(|s| !s.is_empty())
        });
        if !ok {
            return Err("Empty orchestration browser client method".to_string());
        }
    }
    for opt in response_options.values() {
        if !opt.as_str().is_some_and(|s| !s.is_empty()) {
            return Err("Empty orchestration browser response option".to_string());
        }
    }
    if let Some(req) = response_required_fields {
        for (k, fields_val) in req {
            if !response_options.contains_key(k) {
                return Err("Unknown orchestration browser response field policy".to_string());
            }
            let Some(arr) = fields_val.as_array() else {
                return Err("Invalid orchestration browser response fields".to_string());
            };
            if arr.is_empty() {
                return Err("Invalid orchestration browser response fields".to_string());
            }
            let mut seen: HashSet<&str> = HashSet::new();
            for f in arr {
                let Some(s) = f.as_str().filter(|s| !s.is_empty()) else {
                    return Err("Invalid orchestration browser response fields".to_string());
                };
                if !seen.insert(s) {
                    return Err("Invalid orchestration browser response fields".to_string());
                }
            }
        }
    }
    Ok(())
}

pub fn mutation_required_fields() -> Vec<String> {
    let endpoints = mutation_endpoint_contracts_map();
    let mut schemas: Vec<Vec<String>> = Vec::new();
    for cfg in endpoints.values() {
        let action = cfg.get("action").and_then(Value::as_str).unwrap_or("");
        if let Some(outcomes) = cfg.get("outcomes").and_then(Value::as_array) {
            for reasons_val in outcomes {
                let reasons: Vec<String> = reasons_val
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let schema = mutation_response_schema(action, &reasons);
                let req: Vec<String> = schema
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                schemas.push(req);
            }
        }
    }
    let Some(first) = schemas.first() else {
        return Vec::new();
    };
    first
        .iter()
        .filter(|field| schemas[1..].iter().all(|s| s.contains(field)))
        .cloned()
        .collect()
}

pub fn response_required_fields_map(
    run_poll_required: &[String],
    task_events_required: &[String],
    authoring_contract_required: &[String],
) -> Value {
    let req_of = |v: Value| -> Vec<String> {
        v.get("required")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    json!({
        "definition-list": req_of(definition_list_response_schema()),
        "definition-read": req_of(definition_entry_response_schema(false)),
        "definition-save": req_of(definition_entry_response_schema(true)),
        "definition-delete": req_of(definition_delete_response_schema()),
        "validation": req_of(inspection_response_schema()),
        "compose": req_of(compose_response_schema()),
        "builtin": req_of(definition_action_response_schema(true, false, false)),
        "layout": req_of(definition_action_response_schema(false, true, true)),
        "authoring-contract": authoring_contract_required,
        "plan": req_of(plan_response_schema()),
        "run-start": req_of(run_start_response_schema_for(RuntimeStartKind::Ephemeral)),
        "run-poll": run_poll_required,
        "mutation": mutation_required_fields(),
        "task-list": req_of(durable_run_list_response_schema()),
        "task-read": req_of(durable_run_read_response_schema()),
        "task-create": req_of(run_start_response_schema_for(RuntimeStartKind::Durable)),
        "task-events": task_events_required,
    })
}

// ── HTTP endpoint registry & browser policy (http_endpoint_registry,
//    browser_endpoint_policy) ─────────────────────────────────────────

pub fn http_endpoint_registry(replay_query_field: &str) -> Value {
    let compose = compose_request_contract();
    let selection = definition_selection_contract();
    let human_gate = human_gate_request_contract();

    let cf = |k: &str| compose.get(k).and_then(Value::as_str).unwrap_or("");
    let sf = |k: &str| selection.get(k).and_then(Value::as_str).unwrap_or("");
    let hf = |k: &str| human_gate.get(k).and_then(Value::as_str).unwrap_or("");

    let mut map = Map::new();
    map.insert(
        "definition-list".into(),
        json!({"route": "/api/v1/orchestrations", "method": "GET", "response_contract": "definition-list"}),
    );
    map.insert(
        "definition-read".into(),
        json!({"route": "/api/v1/orchestrations/<orch_id>", "method": "GET", "response_contract": "definition-read", "path_args": [["orch_id", 0]]}),
    );
    map.insert(
        "definition-create".into(),
        json!({"route": "/api/v1/orchestrations", "method": "POST", "response_contract": "definition-save", "body_arg": 0, "write_operation": "create"}),
    );
    map.insert(
        "definition-update".into(),
        json!({"route": "/api/v1/orchestrations/<orch_id>", "method": "PUT", "response_contract": "definition-save", "path_args": [["orch_id", 0]], "body_arg": 1, "write_operation": "replace", "write_version_arg": 2, "write_contract_arg": 3}),
    );
    map.insert(
        "definition-delete".into(),
        json!({"route": "/api/v1/orchestrations/<orch_id>", "method": "DELETE", "response_contract": "definition-delete", "path_args": [["orch_id", 0]], "write_operation": "delete", "write_version_arg": 1, "write_contract_arg": 2}),
    );
    map.insert(
        "validation".into(),
        json!({"route": "/api/v1/orchestrations/validate", "method": "POST", "response_contract": "validation", "body_arg": 0, "request_options_arg": 1}),
    );
    map.insert(
        "compose".into(),
        json!({"route": "/api/v1/orchestrations/compose", "method": "POST", "response_contract": "compose", "body_args": [[cf("requirementField"), 0], [cf("currentField"), 1], [cf("historyField"), 2]]}),
    );
    map.insert(
        "builtin".into(),
        json!({"route": "/api/v1/orchestrations/builtin/<name>", "method": "GET", "response_contract": "builtin", "path_args": [["name", 0]]}),
    );
    map.insert(
        "layout".into(),
        json!({"route": "/api/v1/orchestrations/layout", "method": "POST", "response_contract": "layout", "body_args": [[sf("inlineField"), 0], [sf("storedIdField"), 1]]}),
    );
    map.insert(
        "authoring-contract".into(),
        json!({"route": "/api/v1/orchestrations/authoring-contract", "method": "GET", "response_contract": "authoring-contract"}),
    );
    map.insert(
        "plan".into(),
        json!({"route": "/api/v1/orchestrations/plan", "method": "POST", "response_contract": "plan", "body_args": [[sf("inlineField"), 0], [sf("storedIdField"), 1]]}),
    );
    map.insert(
        "run-start".into(),
        json!({"route": "/api/v1/orchestrations/run", "method": "POST", "response_contract": "run-start", "body_args": [[sf("inlineField"), 0], [sf("inputField"), 1], [sf("storedIdField"), 2], [sf("originField"), 3]]}),
    );
    map.insert(
        "run-poll".into(),
        json!({"route": "/api/v1/orchestrations/run/poll/<task_id>", "method": "GET", "response_contract": "run-poll", "path_args": [["task_id", 0]], "query_args": [[replay_query_field, 1]]}),
    );
    map.insert(
        "run-abort".into(),
        json!({"route": "/api/v1/orchestrations/run/abort/<task_id>", "method": "POST", "response_contract": "mutation", "path_args": [["task_id", 0]]}),
    );
    map.insert(
        "human-approve".into(),
        json!({"route": "/api/v1/orchestrations/run/human-approve", "method": "POST", "response_contract": "mutation", "body_args": [[hf("requestIdField"), 0], [hf("approvalField"), 1]]}),
    );
    map.insert(
        "human-input".into(),
        json!({"route": "/api/v1/orchestrations/run/human-input", "method": "POST", "response_contract": "mutation", "body_args": [[hf("requestIdField"), 0], [hf("inputField"), 1]]}),
    );
    map.insert(
        "task-list".into(),
        json!({"route": "/api/v1/orchestrations/tasks", "method": "GET", "response_contract": "task-list", "query_args": [["status", 0], ["orch_id", 1], ["limit", 2]]}),
    );
    map.insert(
        "task-read".into(),
        json!({"route": "/api/v1/orchestrations/tasks/<run_id>", "method": "GET", "response_contract": "task-read", "path_args": [["run_id", 0]]}),
    );
    map.insert(
        "task-create".into(),
        json!({"route": "/api/v1/orchestrations/tasks", "method": "POST", "response_contract": "task-create", "body_args": [[sf("inlineField"), 0], [sf("inputField"), 1], [sf("storedIdField"), 2], [sf("originField"), 3]]}),
    );
    map.insert(
        "task-resume".into(),
        json!({"route": "/api/v1/orchestrations/tasks/<run_id>/resume", "method": "POST", "response_contract": "task-read", "path_args": [["run_id", 0]]}),
    );
    map.insert(
        "task-events".into(),
        json!({"route": "/api/v1/orchestrations/tasks/<run_id>/events", "method": "GET", "response_contract": "task-events", "path_args": [["run_id", 0]], "query_args": [[replay_query_field, 1]]}),
    );
    map.insert(
        "task-abort".into(),
        json!({"route": "/api/v1/orchestrations/tasks/<run_id>/abort", "method": "POST", "response_contract": "mutation", "path_args": [["run_id", 0]]}),
    );
    map.insert(
        "task-remove".into(),
        json!({"route": "/api/v1/orchestrations/tasks/<run_id>", "method": "DELETE", "response_contract": "mutation", "path_args": [["run_id", 0]]}),
    );
    Value::Object(map)
}

pub fn browser_endpoint_policy() -> Value {
    json!({
        "response_options": {
            "definition-list": "normalizeList",
            "definition-read": "normalizeRead",
            "definition-save": "normalizeSave",
            "definition-delete": "normalizeDelete",
            "validation": "normalizeRead",
            "compose": "normalizeComposeResult",
            "builtin": "normalizeBuiltin",
            "layout": "normalizeLayout",
            "authoring-contract": "normalizeRead",
            "plan": "normalizePlan",
            "run-start": "normalizeStart",
            "run-poll": "normalizePoll",
            "mutation": "normalizeMutation",
            "task-list": "normalizeList",
            "task-read": "normalizeRead",
            "task-create": "normalizeCreate",
            "task-events": "normalizeEvents",
        },
        "client_methods": {
            "definition-list": ["listResult", "list"],
            "definition-read": ["getResult", "get"],
            "definition-create": ["save", "create"],
            "definition-update": ["save", "update"],
            "definition-delete": ["remove", "remove"],
            "validation": ["validateResult", "validate"],
            "compose": ["composeResult", "compose"],
            "builtin": ["builtinResult", "builtin"],
            "layout": ["layoutResult", "layout"],
            "authoring-contract": ["authoringContractResult", "authoringContract"],
            "plan": ["planResult", "plan"],
            "run-start": ["runResult", "run"],
            "run-poll": ["runPollResult", "runPoll"],
            "run-abort": ["runAbort", "runAbort"],
            "human-approve": ["humanApprove", "humanApprove"],
            "human-input": ["humanInput", "humanInput"],
            "task-list": ["taskListResult", "taskList"],
            "task-read": ["taskGet", "taskGet"],
            "task-create": ["taskCreate", "taskCreate"],
            "task-resume": ["taskResume", "taskResume"],
            "task-events": ["taskEventsResult", "taskEvents"],
            "task-abort": ["taskAbort", "taskAbort"],
            "task-remove": ["taskRemove", "taskRemove"],
        },
    })
}
