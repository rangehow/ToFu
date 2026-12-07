//! Pure-Rust automation contracts, management schema resolution,
//! iterative JSON bounds, RFC 6901 JSON Pointer sources, and data-only conditions.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::{json_schema_equal, validate_def, validate_schema};

pub const SAFE_INTEGER_MAX: i64 = 9_007_199_254_740_991;
pub const DEFAULT_JSON_DEPTH: usize = 24;
pub const DEFAULT_JSON_NODES: usize = 16_384;
pub const RECORD_DEPTH: usize = 40;
pub const RECORD_NODES: usize = 65_536;
pub const RECORD_BYTES: usize = 524_288;
pub const DEFINITION_BYTES: usize = 131_072;
pub const TRIGGER_CHAIN_LIMIT: usize = 16;

const STORAGE_INPUT_KINDS: &[&str] = &[
    "admit",
    "advance",
    "cancel",
    "approve",
    "definitionUpdate",
    "clockJob",
    "taskStartedContext",
    "taskStartedJob",
    "eventDeliveryCursor",
    "eventSettle",
    "projectUpdate",
];

pub fn definition_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../contracts/automation_v1.schema.json"
        ))
        .expect("embedded automation_v1.schema.json must be valid JSON")
    })
}

pub fn storage_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../contracts/automation_storage_v1.schema.json"
        ))
        .expect("embedded automation_storage_v1.schema.json must be valid JSON")
    })
}

pub fn actions_catalog_doc() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../contracts/automation_actions_v1.json"
        ))
        .expect("embedded automation_actions_v1.json must be valid JSON")
    })
}

fn rebase_def_refs(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "$ref" {
                    if let Some(s) = v.as_str().and_then(|s| s.strip_prefix("#/$defs/")) {
                        out.insert(k.clone(), Value::String(format!("#/$defs/Definition_{s}")));
                        continue;
                    }
                }
                out.insert(k.clone(), rebase_def_refs(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(rebase_def_refs).collect()),
        other => other.clone(),
    }
}

fn resolve_mgmt_refs(value: &Value, show_time_output: &Value) -> Value {
    match value {
        Value::Object(map) => {
            if let Some(r) = map.get("$ref").and_then(Value::as_str) {
                if r == "tofu.automation-action-output/task.show_time" {
                    return show_time_output.clone();
                }
                if r == "tofu.automation/v1" {
                    return json!({"$ref": "#/$defs/AutomationDefinition"});
                }
            }
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), resolve_mgmt_refs(v, show_time_output));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| resolve_mgmt_refs(v, show_time_output))
                .collect(),
        ),
        other => other.clone(),
    }
}

pub fn management_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        let mut source: Value = serde_json::from_str(include_str!(
            "../../../../contracts/automation_management_v1.schema.json"
        ))
        .expect("embedded automation_management_v1.schema.json must be valid JSON");
        let mut def = definition_schema().clone();
        let def_defs = if let Some(def_obj) = def.as_object_mut() {
            let defs = def_obj.remove("$defs").unwrap_or_else(|| json!({}));
            def_obj.remove("$id");
            def_obj.remove("$schema");
            defs
        } else {
            json!({})
        };

        if let Some(src_defs) = source.get_mut("$defs").and_then(Value::as_object_mut) {
            if let Some(dd) = def_defs.as_object() {
                for (k, v) in dd {
                    src_defs.insert(format!("Definition_{k}"), rebase_def_refs(v));
                }
            }
            src_defs.insert("AutomationDefinition".to_owned(), rebase_def_refs(&def));
        }

        let show_time_out = actions_catalog_doc()
            .get("actions")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|a| a.get("id").and_then(Value::as_str) == Some("task.show_time"))
            })
            .and_then(|a| a.get("output"))
            .cloned()
            .unwrap_or_else(|| json!({}));

        resolve_mgmt_refs(&source, &show_time_out)
    })
}

fn step_source_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^steps/[A-Za-z0-9][A-Za-z0-9_.-]{0,159}$")
            .expect("valid static step source regex")
    })
}

fn array_idx_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:0|[1-9][0-9]*)$").expect("valid static array index regex")
    })
}

pub fn definition_schema_op(_payload: &Value) -> RpcResult<Value> {
    Ok(definition_schema().clone())
}

pub fn storage_schema_op(_payload: &Value) -> RpcResult<Value> {
    Ok(storage_schema().clone())
}

pub fn management_schema_op(_payload: &Value) -> RpcResult<Value> {
    Ok(management_schema().clone())
}

pub fn validate_storage_input(kind: &str, value: &Value) -> RpcResult<Option<(String, String)>> {
    if !STORAGE_INPUT_KINDS.contains(&kind) {
        return Err(RpcError::value_error("Unknown automation storage input"));
    }
    let root = storage_schema();
    match validate_def(root, kind, value) {
        Ok(()) => Ok(None),
        Err(v) => Ok(Some((v.message.clone(), v.slash_path()))),
    }
}

pub fn validate_storage_input_op(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let value = payload.get("value").unwrap_or(&Value::Null);
    match validate_storage_input(kind, value)? {
        None => Ok(json!({"valid": true})),
        Some((msg, path)) => Ok(json!({"valid": false, "message": msg, "path": path})),
    }
}

pub fn supports_small_context_schema(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    let kind = match obj.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        _ => return false,
    };
    let allowed: &[&str] = match kind {
        None => &["enum", "type"],
        Some("object") => &[
            "properties",
            "required",
            "additionalProperties",
            "enum",
            "type",
        ],
        Some("array") => &["items", "maxItems", "enum", "type"],
        Some("string") => &["minLength", "maxLength", "enum", "type"],
        _ => return false,
    };
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return false;
    }
    if let Some(en) = obj.get("enum") {
        if !en
            .as_array()
            .is_some_and(|a| a.iter().all(Value::is_string))
        {
            return false;
        }
    }
    if let Some(ap) = obj.get("additionalProperties") {
        if !ap.is_boolean() {
            return false;
        }
    }
    if let Some(props) = obj.get("properties") {
        let Some(pm) = props.as_object() else {
            return false;
        };
        if !pm.values().all(supports_small_context_schema) {
            return false;
        }
    }
    if let Some(items) = obj.get("items") {
        if !supports_small_context_schema(items) {
            return false;
        }
    }
    true
}

pub fn matches_small_context_schema(value: &Value, schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    if let Some(en) = obj.get("enum").and_then(Value::as_array) {
        if !value
            .as_str()
            .is_some_and(|s| en.iter().any(|v| v.as_str() == Some(s)))
        {
            return false;
        }
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("object") => {
            let Some(vm) = value.as_object() else {
                return false;
            };
            if let Some(req) = obj.get("required").and_then(Value::as_array) {
                for rk in req.iter().filter_map(Value::as_str) {
                    if !vm.contains_key(rk) {
                        return false;
                    }
                }
            }
            let empty = Map::new();
            let props = obj
                .get("properties")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            if obj.get("additionalProperties") == Some(&Value::Bool(false))
                && vm.keys().any(|k| !props.contains_key(k))
            {
                return false;
            }
            for (k, child_schema) in props {
                if let Some(cv) = vm.get(k) {
                    if !matches_small_context_schema(cv, child_schema) {
                        return false;
                    }
                }
            }
            true
        }
        Some("array") => {
            let Some(arr) = value.as_array() else {
                return false;
            };
            if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64) {
                if (arr.len() as u64) > max_items {
                    return false;
                }
            }
            if let Some(items_schema) = obj.get("items") {
                return arr
                    .iter()
                    .all(|item| matches_small_context_schema(item, items_schema));
            }
            true
        }
        Some("string") => {
            let Some(s) = value.as_str() else {
                return false;
            };
            let len = s.chars().count() as u64;
            let min_l = obj.get("minLength").and_then(Value::as_u64).unwrap_or(0);
            let max_l = obj.get("maxLength").and_then(Value::as_u64).unwrap_or(len);
            len >= min_l && len <= max_l
        }
        _ => true,
    }
}

pub fn supports_small_context_schema_op(payload: &Value) -> RpcResult<Value> {
    let schema = payload.get("schema").unwrap_or(&Value::Null);
    Ok(Value::Bool(supports_small_context_schema(schema)))
}

pub fn matches_small_context_schema_op(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let schema = payload.get("schema").unwrap_or(&Value::Null);
    Ok(Value::Bool(matches_small_context_schema(value, schema)))
}

pub fn task_started_context_is_valid_op(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let root = storage_schema();
    Ok(Value::Bool(
        validate_def(root, "taskStartedContext", value).is_ok(),
    ))
}

pub fn validate_management_op(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let value = payload.get("value").unwrap_or(&Value::Null);
    if name.ends_with("Request") {
        check_json_bounds(value, DEFAULT_JSON_DEPTH + 1, DEFAULT_JSON_NODES + 16)?;
    }
    let root = management_schema();
    if let Err(v) = validate_def(root, name, value) {
        return Err(RpcError::automation_error(
            "invalid_management_request",
            format!("Invalid automation {name}"),
            Some(if v.path.is_empty() {
                "/".to_owned()
            } else {
                v.slash_path()
            }),
        ));
    }
    Ok(json!({"ok": true}))
}

// ── Iterative JSON Bounds (`conditions.py`) ──────────────────────────────────

pub fn check_json_bounds(value: &Value, max_depth: usize, max_nodes: usize) -> RpcResult<()> {
    let mut stack: Vec<(&Value, usize)> = vec![(value, 0)];
    let mut nodes: usize = 0;
    while let Some((item, depth)) = stack.pop() {
        nodes += 1;
        if depth > max_depth || nodes > max_nodes {
            return Err(RpcError::automation_error(
                "automation_document_too_complex",
                "JSON exceeds depth or node budget",
                None,
            ));
        }
        match item {
            Value::Object(map) => {
                for child in map.values() {
                    stack.push((child, depth + 1));
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    stack.push((child, depth + 1));
                }
            }
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    if i.unsigned_abs() > (SAFE_INTEGER_MAX as u64) {
                        return Err(RpcError::automation_error(
                            "invalid_json",
                            "JSON integers must round-trip exactly through browser clients",
                            None,
                        ));
                    }
                } else if let Some(u) = n.as_u64() {
                    if u > (SAFE_INTEGER_MAX as u64) {
                        return Err(RpcError::automation_error(
                            "invalid_json",
                            "JSON integers must round-trip exactly through browser clients",
                            None,
                        ));
                    }
                } else if let Some(f) = n.as_f64() {
                    if !f.is_finite() {
                        return Err(RpcError::automation_error(
                            "invalid_json",
                            "JSON numbers must be finite",
                            None,
                        ));
                    }
                }
            }
            Value::Null | Value::Bool(_) | Value::String(_) => {}
        }
    }
    Ok(())
}

pub fn check_json_bounds_op(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let max_depth = payload
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_JSON_DEPTH as u64) as usize;
    let max_nodes = payload
        .get("max_nodes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_JSON_NODES as u64) as usize;
    check_json_bounds(value, max_depth, max_nodes)?;
    Ok(json!({"ok": true}))
}

// ── RFC 6901 JSON Pointer Sources & Argument Substitution ────────────────────

fn pointer_lookup<'a>(value: &'a Value, pointer: &str) -> RpcResult<Option<&'a Value>> {
    if pointer.chars().count() > 512 || (!pointer.is_empty() && !pointer.starts_with('/')) {
        return Err(RpcError::automation_error(
            "invalid_source",
            "Invalid JSON Pointer",
            None,
        ));
    }
    if pointer.is_empty() {
        return Ok(Some(value));
    }
    let mut cur = value;
    for part in pointer[1..].split('/') {
        let bytes = part.as_bytes();
        for idx in 0..bytes.len() {
            if bytes[idx] == b'~' {
                match bytes.get(idx + 1) {
                    Some(b'0') | Some(b'1') => {}
                    _ => {
                        return Err(RpcError::automation_error(
                            "invalid_source",
                            "Invalid JSON Pointer escape",
                            None,
                        ));
                    }
                }
            }
        }
        let token = part.replace("~1", "/").replace("~0", "~");
        match cur {
            Value::Object(map) => match map.get(&token) {
                Some(v) => cur = v,
                None => return Ok(None),
            },
            Value::Array(arr) if array_idx_re().is_match(&token) => {
                let Ok(idx) = token.parse::<usize>() else {
                    return Ok(None);
                };
                match arr.get(idx) {
                    Some(v) => cur = v,
                    None => return Ok(None),
                }
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(cur))
}

pub fn resolve_source<'a>(
    source: &Value,
    evidence: &'a Value,
    missing_ok: bool,
) -> RpcResult<Option<&'a Value>> {
    let Some(so) = source.as_object() else {
        return Err(RpcError::automation_error(
            "invalid_source",
            "Sources require from and pointer",
            None,
        ));
    };
    if so.len() != 2 || !so.contains_key("from") || !so.contains_key("pointer") {
        return Err(RpcError::automation_error(
            "invalid_source",
            "Sources require from and pointer",
            None,
        ));
    }
    let origin = so.get("from").and_then(Value::as_str);
    let Some(pointer) = so.get("pointer").and_then(Value::as_str) else {
        return Err(RpcError::automation_error(
            "invalid_source",
            "Invalid JSON Pointer",
            None,
        ));
    };
    let root_val: Option<&Value> = match origin {
        Some("event") => evidence.get("event"),
        Some(s) if step_source_re().is_match(s) => s
            .strip_prefix("steps/")
            .and_then(|step_id| evidence.get("steps").and_then(|st| st.get(step_id))),
        _ => {
            return Err(RpcError::automation_error(
                "invalid_source",
                "Invalid evidence source",
                None,
            ));
        }
    };
    let found = match root_val {
        None => {
            // Still validate the pointer syntax even if root is missing!
            let _ = pointer_lookup(&Value::Null, pointer)?;
            None
        }
        Some(rv) => pointer_lookup(rv, pointer)?,
    };
    if found.is_none() && !missing_ok {
        return Err(RpcError::automation_error(
            "evidence_missing",
            format!("No evidence for {}{pointer}", origin.unwrap_or("")),
            None,
        ));
    }
    Ok(found)
}

pub fn resolve_source_op(payload: &Value) -> RpcResult<Value> {
    let source = payload.get("source").unwrap_or(&Value::Null);
    let evidence = payload.get("evidence").unwrap_or(&Value::Null);
    let missing_ok = payload
        .get("missing_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match resolve_source(source, evidence, missing_ok)? {
        Some(v) => Ok(json!({"found": true, "value": v})),
        None => Ok(json!({"found": false})),
    }
}

pub fn resolve_arguments(arguments: &Value, evidence: &Value) -> RpcResult<Value> {
    check_json_bounds(arguments, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    resolve_arguments_inner(arguments, evidence)
}

fn resolve_arguments_inner(value: &Value, evidence: &Value) -> RpcResult<Value> {
    match value {
        Value::Object(map) => {
            if let Some(src) = map.get("$source") {
                if map.len() != 1 {
                    return Err(RpcError::automation_error(
                        "invalid_source",
                        "A reference cannot also contain literal fields",
                        None,
                    ));
                }
                let resolved = resolve_source(src, evidence, false)?.ok_or_else(|| {
                    RpcError::automation_error(
                        "evidence_missing",
                        "No evidence for source",
                        None,
                    )
                })?;
                return Ok(resolved.clone());
            }
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), resolve_arguments_inner(v, evidence)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for child in arr {
                out.push(resolve_arguments_inner(child, evidence)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

pub fn resolve_arguments_op(payload: &Value) -> RpcResult<Value> {
    let arguments = payload.get("arguments").unwrap_or(&Value::Null);
    let evidence = payload.get("evidence").unwrap_or(&Value::Null);
    resolve_arguments(arguments, evidence)
}

// ── Data-Only Condition Evaluation (`conditions.py`) ─────────────────────────

pub fn evaluate_condition(condition: &Value, evidence: &Value) -> RpcResult<bool> {
    check_json_bounds(condition, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    let root = definition_schema();
    if let Err(v) = validate_def(root, "condition", condition) {
        return Err(RpcError::automation_error(
            "invalid_condition",
            v.message,
            None,
        ));
    }
    eval_cond_node(condition, evidence)
}

fn eval_cond_node(node: &Value, evidence: &Value) -> RpcResult<bool> {
    if let Some(b) = node.as_bool() {
        return Ok(b);
    }
    let Some(obj) = node.as_object() else {
        return Err(RpcError::automation_error(
            "invalid_condition",
            "A condition must be data, not an expression",
            None,
        ));
    };
    if obj.len() == 1 {
        if let Some(Value::Array(children)) = obj.get("all") {
            for c in children {
                if !eval_cond_node(c, evidence)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if let Some(Value::Array(children)) = obj.get("any") {
            for c in children {
                if eval_cond_node(c, evidence)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        if let Some(child) = obj.get("not") {
            return Ok(!eval_cond_node(child, evidence)?);
        }
    }
    let op = obj.get("operator").and_then(Value::as_str).unwrap_or("");
    let src = obj.get("source").unwrap_or(&Value::Null);
    if op == "exists" {
        return Ok(resolve_source(src, evidence, true)?.is_some());
    }
    let left = resolve_source(src, evidence, false)?.ok_or_else(|| {
        RpcError::automation_error("evidence_missing", "No evidence for source", None)
    })?;
    let Some(right) = obj.get("value") else {
        return Err(RpcError::automation_error(
            "invalid_condition",
            "Comparison requires a value",
            None,
        ));
    };
    match op {
        "eq" => Ok(json_schema_equal(left, right)),
        "ne" => Ok(!json_schema_equal(left, right)),
        "contains" => match (left, right) {
            (Value::Array(arr), _) => Ok(arr.iter().any(|item| json_schema_equal(item, right))),
            (Value::String(ls), Value::String(rs)) => Ok(ls.contains(rs.as_str())),
            _ => Err(RpcError::automation_error(
                "condition_type_mismatch",
                "Contains requires an array or two strings",
                None,
            )),
        },
        "gt" | "gte" | "lt" | "lte" => {
            let (Some(lf), Some(rf)) = (left.as_f64(), right.as_f64()) else {
                return Err(RpcError::automation_error(
                    "condition_type_mismatch",
                    "Ordered comparisons require numbers",
                    None,
                ));
            };
            Ok(match op {
                "gt" => lf > rf,
                "gte" => lf >= rf,
                "lt" => lf < rf,
                _ => lf <= rf,
            })
        }
        _ => Err(RpcError::automation_error(
            "invalid_condition",
            "Unknown condition operator",
            None,
        )),
    }
}

pub fn evaluate_condition_op(payload: &Value) -> RpcResult<Value> {
    let condition = payload.get("condition").unwrap_or(&Value::Null);
    let evidence = payload.get("evidence").unwrap_or(&Value::Null);
    Ok(Value::Bool(evaluate_condition(condition, evidence)?))
}

/// Helper used by `definitions_and_events.rs` & `transitions_and_approval.rs` to validate a value against a standalone schema.
pub fn validate_against_schema(schema: &Value, value: &Value) -> Result<(), (String, String)> {
    validate_schema(schema, schema, value).map_err(|v| {
        let p = if v.path.is_empty() {
            "/".to_owned()
        } else {
            v.slash_path()
        };
        (v.message, p)
    })
}

/// Collect unique string elements helper (used to suppress unused HashSet warnings if any).
pub fn unique_strings(items: &[String]) -> bool {
    let set: HashSet<&str> = items.iter().map(String::as_str).collect();
    set.len() == items.len()
}
