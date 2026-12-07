//! Pure-Rust action contract validation, definition DAG compilation,
//! publication bindings, task-start event jobs & delivery cursors,
//! IANA DST-accurate task-start presentation, and owned project validation.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::automations::contract_and_conditions::{
    actions_catalog_doc, check_json_bounds, definition_schema, storage_schema,
    validate_against_schema, validate_storage_input, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES,
    DEFINITION_BYTES, RECORD_DEPTH, RECORD_NODES, SAFE_INTEGER_MAX,
};
use crate::error::{RpcError, RpcResult};
use crate::schema::{
    as_strict_i64, canonical_json_utf8, json_schema_equal, sha256_hex, validate_def,
    validate_schema,
};

fn entity_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,159}$").expect("valid static entity id regex")
    })
}

// ── Action Contracts (`registry.py`) ─────────────────────────────────────────

fn check_schema_meta_safety(schema: &Value) -> RpcResult<()> {
    if !schema.is_object() {
        return Err(RpcError::automation_error(
            "invalid_action_contract",
            "Action schema must be an object",
            None,
        ));
    }
    let mut stack: Vec<&Value> = vec![schema];
    while let Some(node) = stack.pop() {
        match node {
            Value::Object(map) => {
                for forbidden in ["$id", "$anchor", "$dynamicAnchor"] {
                    if map.contains_key(forbidden) {
                        return Err(RpcError::automation_error(
                            "invalid_action_contract",
                            "Action schemas cannot redefine resource scope",
                            None,
                        ));
                    }
                }
                for ref_key in ["$ref", "$dynamicRef"] {
                    if let Some(rv) = map.get(ref_key) {
                        if !rv.as_str().is_some_and(|s| s.starts_with("#/")) {
                            return Err(RpcError::automation_error(
                                "invalid_action_contract",
                                "Action schemas cannot fetch remote resources",
                                None,
                            ));
                        }
                    }
                }
                // Basic Draft 2020-12 meta-schema sanity checks for `type`, `required`, `properties`, `minimum`, `minLength`, `items`
                if let Some(ty) = map.get("type") {
                    let valid_type_name = |s: &str| {
                        matches!(
                            s,
                            "null"
                                | "boolean"
                                | "object"
                                | "array"
                                | "number"
                                | "string"
                                | "integer"
                        )
                    };
                    let ok = match ty {
                        Value::String(s) => valid_type_name(s),
                        Value::Array(arr) => {
                            !arr.is_empty()
                                && arr.iter().all(|v| v.as_str().is_some_and(valid_type_name))
                        }
                        _ => false,
                    };
                    if !ok {
                        return Err(RpcError::automation_error(
                            "invalid_action_contract",
                            "Malformed action schema",
                            None,
                        ));
                    }
                }
                if let Some(req) = map.get("required") {
                    if !req
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_string))
                    {
                        return Err(RpcError::automation_error(
                            "invalid_action_contract",
                            "Malformed action schema",
                            None,
                        ));
                    }
                }
                if let Some(props) = map.get("properties") {
                    if !props.is_object() {
                        return Err(RpcError::automation_error(
                            "invalid_action_contract",
                            "Malformed action schema",
                            None,
                        ));
                    }
                }
                if let Some(ap) = map.get("additionalProperties") {
                    if !ap.is_boolean() && !ap.is_object() {
                        return Err(RpcError::automation_error(
                            "invalid_action_contract",
                            "Malformed action schema",
                            None,
                        ));
                    }
                }
                for k in [
                    "minLength",
                    "maxLength",
                    "minItems",
                    "maxItems",
                    "minProperties",
                    "maxProperties",
                ] {
                    if let Some(v) = map.get(k) {
                        if as_strict_i64(v).is_none_or(|n| n < 0) {
                            return Err(RpcError::automation_error(
                                "invalid_action_contract",
                                "Malformed action schema",
                                None,
                            ));
                        }
                    }
                }
                for child in map.values() {
                    stack.push(child);
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn validate_action_contract_doc(value: &Value) -> RpcResult<Value> {
    check_json_bounds(value, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    let Some(obj) = value.as_object() else {
        return Err(RpcError::automation_error(
            "invalid_action_contract",
            "Invalid action descriptor",
            None,
        ));
    };
    let req_keys = [
        "id",
        "version",
        "input",
        "output",
        "effect",
        "recovery",
        "requiredScopes",
    ];
    if obj.len() != req_keys.len() || !req_keys.iter().all(|k| obj.contains_key(*k)) {
        return Err(RpcError::automation_error(
            "invalid_action_contract",
            "Invalid action descriptor",
            None,
        ));
    }
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    let version = obj.get("version").and_then(as_strict_i64);
    let effect = obj.get("effect").and_then(Value::as_str).unwrap_or("");
    let recovery = obj.get("recovery").and_then(Value::as_str).unwrap_or("");
    let Some(version) = version.filter(|&v| v >= 1) else {
        return Err(RpcError::automation_error(
            "invalid_action_contract",
            "Invalid action identity or effect policy",
            None,
        ));
    };
    if !entity_id_re().is_match(id)
        || !matches!(effect, "read" | "presentation" | "write" | "agent")
        || !matches!(recovery, "replay" | "reconcile")
    {
        return Err(RpcError::automation_error(
            "invalid_action_contract",
            "Invalid action identity or effect policy",
            None,
        ));
    }
    let Some(scopes_arr) = obj
        .get("requiredScopes")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return Err(RpcError::automation_error(
            "invalid_action_contract",
            "Action requires explicit unique scopes",
            None,
        ));
    };
    let mut seen_scopes: HashSet<&str> = HashSet::new();
    let mut scopes: Vec<String> = Vec::with_capacity(scopes_arr.len());
    for sv in scopes_arr {
        let Some(s) = sv.as_str() else {
            return Err(RpcError::automation_error(
                "invalid_action_contract",
                "Action requires explicit unique scopes",
                None,
            ));
        };
        let char_len = s.chars().count();
        if !(1..=128).contains(&char_len) || !seen_scopes.insert(s) {
            return Err(RpcError::automation_error(
                "invalid_action_contract",
                "Action requires explicit unique scopes",
                None,
            ));
        }
        scopes.push(s.to_owned());
    }
    if (effect == "write" || effect == "agent") && recovery != "reconcile" {
        return Err(RpcError::automation_error(
            "unsafe_action_recovery",
            "External effects must declare reconciliation",
            None,
        ));
    }
    let input_val = obj.get("input").unwrap_or(&Value::Null);
    let output_val = obj.get("output").unwrap_or(&Value::Null);
    check_schema_meta_safety(input_val)?;
    check_schema_meta_safety(output_val)?;
    let input_json = canonical_json_utf8(input_val).map_err(RpcError::value_error)?;
    let output_json = canonical_json_utf8(output_val).map_err(RpcError::value_error)?;
    Ok(json!({
        "id": id,
        "version": version,
        "input_schema_json": input_json,
        "output_schema_json": output_json,
        "effect": effect,
        "recovery": recovery,
        "required_scopes": scopes,
    }))
}

pub fn action_contract_validate_doc_op(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    validate_action_contract_doc(value)
}

pub fn validate_action_value(schema: &Value, value: &Value, output: bool) -> RpcResult<()> {
    check_json_bounds(value, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    if let Err((msg, path)) = validate_against_schema(schema, value) {
        return Err(RpcError::automation_error(
            if output {
                "invalid_action_output"
            } else {
                "invalid_action_arguments"
            },
            msg,
            Some(path),
        ));
    }
    Ok(())
}

pub fn action_contract_validate_value_op(payload: &Value) -> RpcResult<Value> {
    let schema = payload.get("schema").unwrap_or(&Value::Null);
    let value = payload.get("value").unwrap_or(&Value::Null);
    let output = payload
        .get("output")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    validate_action_value(schema, value, output)?;
    Ok(json!({"ok": true}))
}

pub fn validate_actions_catalog(doc: &Value) -> RpcResult<Vec<Value>> {
    let Some(obj) = doc.as_object() else {
        return Err(RpcError::automation_error(
            "invalid_action_catalogue",
            "Unsupported automation action catalogue",
            None,
        ));
    };
    let Some(actions) = obj.get("actions").and_then(Value::as_array) else {
        return Err(RpcError::automation_error(
            "invalid_action_catalogue",
            "Unsupported automation action catalogue",
            None,
        ));
    };
    if obj.len() != 3
        || obj.get("schemaVersion").and_then(as_strict_i64) != Some(1)
        || obj.get("contract").and_then(Value::as_str) != Some("tofu.automation-actions/v1")
    {
        return Err(RpcError::automation_error(
            "invalid_action_catalogue",
            "Unsupported automation action catalogue",
            None,
        ));
    }
    let mut validated = Vec::with_capacity(actions.len());
    for item in actions {
        validated.push(validate_action_contract_doc(item)?);
    }
    Ok(validated)
}

pub fn builtin_actions_op(_payload: &Value) -> RpcResult<Value> {
    Ok(Value::Array(validate_actions_catalog(actions_catalog_doc())?))
}

// ── Definition Compilation (`definitions.py`) ────────────────────────────────

fn collect_sources<'a>(value: &'a Value, out: &mut Vec<&'a Value>) -> RpcResult<()> {
    match value {
        Value::Object(map) => {
            if let Some(src) = map.get("$source") {
                if map.len() != 1 {
                    return Err(RpcError::automation_error(
                        "invalid_source",
                        "References cannot contain literal fields",
                        None,
                    ));
                }
                out.push(src);
            } else if let (Some(src), Some(_)) = (map.get("source"), map.get("operator")) {
                out.push(src);
            } else {
                for child in map.values() {
                    collect_sources(child, out)?;
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_sources(child, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn reference_schema(schema: &Value, source_def: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return schema.clone();
    };
    let mut literal = obj.clone();
    if let Some(Value::Object(props)) = literal.get("properties").cloned() {
        let mut new_props = Map::new();
        for (k, child) in props {
            new_props.insert(k, reference_schema(&child, source_def));
        }
        literal.insert("properties".to_owned(), Value::Object(new_props));
    }
    if let Some(items @ Value::Object(_)) = literal.get("items").cloned() {
        literal.insert("items".to_owned(), reference_schema(&items, source_def));
    }
    for kw in ["oneOf", "anyOf", "allOf"] {
        if let Some(Value::Array(arr)) = literal.get(kw).cloned() {
            let mapped: Vec<Value> = arr
                .iter()
                .map(|c| reference_schema(c, source_def))
                .collect();
            literal.insert(kw.to_owned(), Value::Array(mapped));
        }
    }
    let mut result = Map::new();
    result.insert(
        "anyOf".to_owned(),
        json!([
            Value::Object(literal),
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["$source"],
                "properties": {"$source": source_def.clone()}
            }
        ]),
    );
    if let Some(Value::Object(defs)) = obj.get("$defs") {
        let mut new_defs = Map::new();
        for (k, child) in defs {
            new_defs.insert(k.clone(), reference_schema(child, source_def));
        }
        result.insert("$defs".to_owned(), Value::Object(new_defs));
    }
    Value::Object(result)
}

pub fn prepare_definition_op(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let registry_docs = payload
        .get("registry_docs")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("registry_docs required"))?;

    check_json_bounds(value, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    let encoded = canonical_json_utf8(value).map_err(RpcError::value_error)?;
    if encoded.len() > DEFINITION_BYTES {
        return Err(RpcError::automation_error(
            "definition_too_large",
            "Automation definition exceeds 128 KiB",
            None,
        ));
    }
    let def_schema = definition_schema();
    if let Err(v) = validate_schema(def_schema, def_schema, value) {
        let path = if v.path.is_empty() {
            "/".to_owned()
        } else {
            v.slash_path()
        };
        return Err(RpcError::automation_error(
            "invalid_definition",
            v.message,
            Some(path),
        ));
    }
    let obj = value.as_object().ok_or_else(|| {
        RpcError::automation_error(
            "invalid_definition",
            "Automation definition must be an object",
            Some("/".to_owned()),
        )
    })?;
    if obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(RpcError::automation_error(
            "invalid_definition",
            "Name cannot be whitespace",
            Some("/name".to_owned()),
        ));
    }
    let trigger = obj
        .get("trigger")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RpcError::automation_error(
                "invalid_definition",
                "Trigger must be an object",
                Some("/trigger".to_owned()),
            )
        })?;
    if trigger.get("kind").and_then(Value::as_str) == Some("schedule") {
        let tz_str = trigger
            .get("timezone")
            .and_then(Value::as_str)
            .unwrap_or("");
        if Tz::from_str(tz_str).is_err() {
            return Err(RpcError::automation_error(
                "invalid_timezone",
                "Unknown IANA timezone",
                Some("/trigger/timezone".to_owned()),
            ));
        }
    }

    let steps_arr = obj
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::automation_error(
                "invalid_definition",
                "Steps must be an array",
                Some("/steps".to_owned()),
            )
        })?;
    let mut step_order_in: Vec<String> = Vec::with_capacity(steps_arr.len());
    let mut steps: HashMap<String, &Map<String, Value>> = HashMap::new();
    for s in steps_arr {
        let so = s.as_object().ok_or_else(|| {
            RpcError::automation_error(
                "invalid_definition",
                "Step must be an object",
                Some("/steps".to_owned()),
            )
        })?;
        let sid = so
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RpcError::automation_error(
                    "invalid_definition",
                    "Step requires a string id",
                    Some("/steps".to_owned()),
                )
            })?
            .to_owned();
        if steps.contains_key(&sid) {
            return Err(RpcError::automation_error(
                "duplicate_step",
                format!("Duplicate step: {sid}"),
                None,
            ));
        }
        step_order_in.push(sid.clone());
        steps.insert(sid, so);
    }
    let mut step_after: HashMap<&str, Vec<&str>> = HashMap::with_capacity(steps.len());
    for sid in &step_order_in {
        let step = steps.get(sid.as_str()).ok_or_else(|| {
            RpcError::automation_error(
                "invalid_definition",
                format!("Missing step definition: {sid}"),
                None,
            )
        })?;
        let after_arr = step
            .get("after")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                RpcError::automation_error(
                    "invalid_definition",
                    format!("Step {sid} requires an after array"),
                    Some(format!("/steps/{sid}/after")),
                )
            })?;
        let mut deps = Vec::with_capacity(after_arr.len());
        for p in after_arr {
            let ps = p.as_str().ok_or_else(|| {
                RpcError::automation_error(
                    "invalid_definition",
                    format!("Step {sid} dependency must be a string"),
                    Some(format!("/steps/{sid}/after")),
                )
            })?;
            if !steps.contains_key(ps) {
                return Err(RpcError::automation_error(
                    "unknown_dependency",
                    format!("Unknown dependency for {sid}"),
                    None,
                ));
            }
            deps.push(ps);
        }
        step_after.insert(sid.as_str(), deps);
    }

    let mut ordered: Vec<String> = Vec::with_capacity(steps.len());
    let mut ancestors: HashMap<String, HashSet<String>> = HashMap::new();
    while ordered.len() < steps.len() {
        let ready: Vec<String> = step_order_in
            .iter()
            .filter(|sid| {
                !ancestors.contains_key(*sid)
                    && step_after
                        .get(sid.as_str())
                        .is_some_and(|deps| deps.iter().all(|p| ancestors.contains_key(*p)))
            })
            .cloned()
            .collect();
        if ready.is_empty() {
            return Err(RpcError::automation_error(
                "dependency_cycle",
                "Automation steps must form an acyclic graph",
                None,
            ));
        }
        for sid in ready {
            let mut anc: HashSet<String> = HashSet::new();
            if let Some(deps) = step_after.get(sid.as_str()) {
                for &ps in deps {
                    anc.insert(ps.to_owned());
                    if let Some(pa) = ancestors.get(ps) {
                        anc.extend(pa.iter().cloned());
                    }
                }
            }
            ancestors.insert(sid.clone(), anc);
            ordered.push(sid);
        }
    }

    let source_def = &def_schema["$defs"]["source"];
    let mut contracts: Map<String, Value> = Map::new();
    let mut has_agent = false;
    for key in &ordered {
        let step = steps.get(key.as_str()).ok_or_else(|| {
            RpcError::automation_error(
                "invalid_definition",
                format!("Missing step definition: {key}"),
                None,
            )
        })?;
        let action_id = step
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RpcError::automation_error(
                    "invalid_definition",
                    format!("Step {key} requires a string action"),
                    Some(format!("/steps/{key}/action")),
                )
            })?;
        let Some(contract_doc) = registry_docs.get(action_id) else {
            return Err(RpcError::automation_error(
                "unknown_action",
                format!("Unregistered action: {action_id}"),
                None,
            ));
        };
        if contract_doc.get("effect").and_then(Value::as_str) == Some("agent") {
            has_agent = true;
        }
        contracts.insert(action_id.to_owned(), contract_doc.clone());

        let step_args = step.get("arguments").unwrap_or(&Value::Null);
        let ref_schema = reference_schema(&contract_doc["input"], source_def);
        if let Err(v) = validate_schema(&ref_schema, &ref_schema, step_args) {
            return Err(RpcError::automation_error(
                "invalid_action_arguments",
                v.message,
                Some(format!("/steps/{key}/arguments")),
            ));
        }
        let mut arg_sources = Vec::new();
        collect_sources(step_args, &mut arg_sources)?;
        for src in arg_sources {
            if let Err(v) = validate_schema(def_schema, source_def, src) {
                return Err(RpcError::automation_error(
                    "invalid_source",
                    v.message,
                    None,
                ));
            }
            let from_s = src.get("from").and_then(Value::as_str).unwrap_or("");
            if from_s != "event" {
                let target_step = from_s.strip_prefix("steps/").ok_or_else(|| {
                    RpcError::automation_error("invalid_source", "Invalid evidence source", None)
                })?;
                if !ancestors
                    .get(key)
                    .is_some_and(|anc| anc.contains(target_step))
                {
                    return Err(RpcError::automation_error(
                        "unbound_source",
                        format!("{key} references a step outside its dependencies"),
                        None,
                    ));
                }
            }
        }
        let when_val = step.get("when").unwrap_or(&Value::Bool(true));
        let mut when_sources = Vec::new();
        collect_sources(when_val, &mut when_sources)?;
        for src in when_sources {
            let from_s = src.get("from").and_then(Value::as_str).unwrap_or("");
            if from_s != "event" {
                let target_step = from_s.strip_prefix("steps/").ok_or_else(|| {
                    RpcError::automation_error("invalid_source", "Invalid evidence source", None)
                })?;
                if !ancestors
                    .get(key)
                    .is_some_and(|anc| anc.contains(target_step))
                {
                    return Err(RpcError::automation_error(
                        "unbound_source",
                        format!("{key} condition references a step outside its dependencies"),
                        None,
                    ));
                }
            }
        }
    }

    if has_agent
        && obj
            .get("policy")
            .and_then(|p| p.get("maxModelTokens"))
            .and_then(Value::as_i64)
            == Some(0)
    {
        return Err(RpcError::automation_error(
            "agent_budget_missing",
            "Agent actions require a positive token budget",
            None,
        ));
    }

    let action_json =
        canonical_json_utf8(&Value::Object(contracts)).map_err(RpcError::value_error)?;
    let digest = sha256_hex(format!("{encoded}\n{action_json}").as_bytes());
    Ok(json!({
        "definition_json": encoded,
        "ordered_step_ids": ordered,
        "action_contracts_json": action_json,
        "digest": digest,
    }))
}

// ── Publication Bindings (`publication.py`) ──────────────────────────────────

pub fn publication_validate_op(payload: &Value) -> RpcResult<Value> {
    let record = payload.get("record").unwrap_or(&Value::Null);
    let definition_json = payload
        .get("definition_json")
        .and_then(Value::as_str)
        .unwrap_or("");
    let actions_json = payload
        .get("actions_json")
        .and_then(Value::as_str)
        .unwrap_or("");
    check_json_bounds(record, RECORD_DEPTH, RECORD_NODES)?;

    let err = || {
        RpcError::automation_error(
            "invalid_publication",
            "Invalid prepared publication binding",
            None,
        )
    };
    let Some(rec_obj) = record.as_object() else {
        return Err(err());
    };
    if rec_obj.len() != 3
        || !rec_obj.contains_key("definition")
        || !rec_obj.contains_key("compiled")
        || !rec_obj.contains_key("grant")
    {
        return Err(err());
    }
    let Some(compiled) = rec_obj.get("compiled").and_then(Value::as_object) else {
        return Err(err());
    };
    let Some(grant) = rec_obj.get("grant").and_then(Value::as_object) else {
        return Err(err());
    };
    let Some(rec_def_val) = rec_obj.get("definition") else {
        return Err(err());
    };
    if compiled.len() != 3
        || !compiled.contains_key("digest")
        || !compiled.contains_key("stepOrder")
        || !compiled.contains_key("actions")
        || grant.len() != 2
        || !grant.contains_key("principal")
        || !grant.contains_key("approvedBy")
        || definition_json.len() > DEFINITION_BYTES
    {
        return Err(err());
    }
    let parsed_def: Value = serde_json::from_str(definition_json).map_err(|_| err())?;
    let parsed_actions: Value = serde_json::from_str(actions_json).map_err(|_| err())?;
    let canon_parsed_def = canonical_json_utf8(&parsed_def).map_err(|_| err())?;
    let canon_rec_def = canonical_json_utf8(rec_def_val).map_err(|_| err())?;
    if canon_parsed_def != canon_rec_def {
        return Err(err());
    }
    let Some(def) = rec_def_val.as_object() else {
        return Err(err());
    };
    let Some(entity_id) = def.get("id").and_then(Value::as_str) else {
        return Err(err());
    };
    let expected_digest = sha256_hex(format!("{definition_json}\n{actions_json}").as_bytes());
    let canon_parsed_act = canonical_json_utf8(&parsed_actions).map_err(|_| err())?;
    let Some(compiled_actions_val) = compiled.get("actions") else {
        return Err(err());
    };
    let canon_rec_act = canonical_json_utf8(compiled_actions_val).map_err(|_| err())?;
    if !entity_id_re().is_match(entity_id)
        || !def.get("enabled").is_some_and(Value::is_boolean)
        || compiled.get("digest").and_then(Value::as_str) != Some(expected_digest.as_str())
        || canon_parsed_act != canon_rec_act
    {
        return Err(err());
    }
    let Some(trigger) = def.get("trigger").and_then(Value::as_object) else {
        return Err(err());
    };
    let tkind = trigger.get("kind").and_then(Value::as_str).unwrap_or("");
    if !matches!(tkind, "event" | "schedule" | "manual") {
        return Err(err());
    }
    if tkind == "event" {
        let ev = trigger.get("event").and_then(Value::as_str).unwrap_or("");
        let sc = trigger.get("scope").and_then(Value::as_str).unwrap_or("");
        if !matches!(ev, "task.started" | "skills.updated")
            || !matches!(sc, "all" | "human" | "automation")
        {
            return Err(err());
        }
    }
    let max_steps = definition_schema()["properties"]["steps"]["maxItems"]
        .as_u64()
        .unwrap_or(64) as usize;
    let Some(steps) = def.get("steps").and_then(Value::as_array) else {
        return Err(err());
    };
    if steps.is_empty() || steps.len() > max_steps {
        return Err(err());
    }
    let Some(order_arr) = compiled.get("stepOrder").and_then(Value::as_array) else {
        return Err(err());
    };
    let mut ids: Vec<&str> = Vec::with_capacity(steps.len());
    let mut id_set: HashSet<&str> = HashSet::new();
    let mut step_actions: HashSet<&str> = HashSet::new();
    for s in steps {
        let Some(so) = s.as_object() else {
            return Err(err());
        };
        let Some(sid) = so.get("id").and_then(Value::as_str) else {
            return Err(err());
        };
        let Some(act) = so.get("action").and_then(Value::as_str) else {
            return Err(err());
        };
        if !id_set.insert(sid) {
            return Err(err());
        }
        ids.push(sid);
        step_actions.insert(act);
    }
    let mut positions: HashMap<&str, usize> = HashMap::new();
    for (idx, ov) in order_arr.iter().enumerate() {
        let Some(os) = ov.as_str() else {
            return Err(err());
        };
        if !id_set.contains(os) || positions.insert(os, idx).is_some() {
            return Err(err());
        }
    }
    if positions.len() != ids.len() {
        return Err(err());
    }
    for s in steps {
        let Some(so) = s.as_object() else {
            return Err(err());
        };
        let Some(sid) = so.get("id").and_then(Value::as_str) else {
            return Err(err());
        };
        let Some(&step_pos) = positions.get(sid) else {
            return Err(err());
        };
        let Some(after) = so.get("after").and_then(Value::as_array) else {
            return Err(err());
        };
        for pv in after {
            let Some(p) = pv.as_str() else {
                return Err(err());
            };
            if positions.get(p).is_none_or(|&pos| pos >= step_pos) {
                return Err(err());
            }
        }
    }
    let Some(catalog_actions) = actions_catalog_doc()
        .get("actions")
        .and_then(Value::as_array)
    else {
        return Err(RpcError::automation_error(
            "invalid_action_catalogue",
            "Unsupported automation action catalogue",
            None,
        ));
    };
    let catalog_map: HashMap<&str, &Value> = catalog_actions
        .iter()
        .filter_map(|a| Some((a.get("id")?.as_str()?, a)))
        .collect();
    let Some(actions_obj) = compiled_actions_val.as_object() else {
        return Err(err());
    };
    let act_keys: HashSet<&str> = actions_obj.keys().map(String::as_str).collect();
    if act_keys != step_actions {
        return Err(err());
    }
    let mut required_scopes: HashSet<String> = [
        "automations:read".to_owned(),
        "automations:execute".to_owned(),
    ]
    .into_iter()
    .collect();
    for (k, v) in actions_obj {
        let Some(cat) = catalog_map.get(k.as_str()) else {
            return Err(err());
        };
        if !json_schema_equal(v, cat) {
            return Err(err());
        }
        if let Some(sc_arr) = v.get("requiredScopes").and_then(Value::as_array) {
            for sv in sc_arr.iter().filter_map(Value::as_str) {
                required_scopes.insert(sv.to_owned());
            }
        }
    }
    let approved_by = grant
        .get("approvedBy")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ab_len = approved_by.chars().count();
    if !(1..=256).contains(&ab_len) {
        return Err(err());
    }
    let mut req_vec: Vec<String> = required_scopes.into_iter().collect();
    req_vec.sort();
    Ok(json!({
        "entity_id": entity_id,
        "required_scopes": req_vec,
    }))
}

pub fn publication_request_digest_op(payload: &Value) -> RpcResult<Value> {
    let p = payload
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("payload object required"))?;
    let mut basis = Map::new();
    basis.insert(
        "definition_key".to_owned(),
        p.get("definition_key").cloned().unwrap_or(Value::Null),
    );
    basis.insert(
        "expected_version".to_owned(),
        p.get("expected_version").cloned().unwrap_or(Value::Null),
    );
    basis.insert(
        "mode".to_owned(),
        p.get("mode").cloned().unwrap_or(Value::Null),
    );
    basis.insert(
        "actorSubjectId".to_owned(),
        p.get("actor_subject_id").cloned().unwrap_or(Value::Null),
    );
    basis.insert(
        "definitionJson".to_owned(),
        p.get("definition_json").cloned().unwrap_or(Value::Null),
    );
    basis.insert(
        "actionsJson".to_owned(),
        p.get("actions_json").cloned().unwrap_or(Value::Null),
    );
    if let Some(rec) = p.get("record").and_then(Value::as_object) {
        if let Some(so) = rec.get("compiled").and_then(|c| c.get("stepOrder")) {
            basis.insert("stepOrder".to_owned(), so.clone());
        }
        if let Some(g) = rec.get("grant") {
            basis.insert("grant".to_owned(), g.clone());
        }
    }
    let encoded = canonical_json_utf8(&Value::Object(basis)).map_err(RpcError::value_error)?;
    Ok(Value::String(sha256_hex(encoded.as_bytes())))
}

pub fn subscription_key_op(payload: &Value) -> RpcResult<Value> {
    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
    let Some(def) = payload.get("definition").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let enabled = def.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let Some(trig) = def
        .get("trigger")
        .and_then(Value::as_object)
        .filter(|t| t.get("kind").and_then(Value::as_str) == Some("event"))
    else {
        return Ok(Value::Null);
    };
    if !enabled {
        return Ok(Value::Null);
    }
    let project_key = match def.get("projectId").and_then(Value::as_str) {
        Some(p) if !p.is_empty() => sha256_hex(p.as_bytes()),
        _ => "*".to_owned(),
    };
    let ev = trig.get("event").and_then(Value::as_str).unwrap_or("");
    let scope = trig.get("scope").and_then(Value::as_str).unwrap_or("");
    let id = def.get("id").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(format!(
        "{prefix}{ev}:{scope}:{project_key}:{id}"
    )))
}

pub fn clock_job_id_op(payload: &Value) -> RpcResult<Value> {
    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
    let rev = payload.get("revision").and_then(Value::as_i64).unwrap_or(0);
    Ok(Value::String(format!(
        "automation-clock:{}",
        sha256_hex(format!("{key}:{rev}").as_bytes())
    )))
}

// ── Events & Delivery Cursors (`events.py`) ──────────────────────────────────

fn build_subscription_prefixes(owner: i64, context: &Value) -> RpcResult<Vec<String>> {
    let root = storage_schema();
    if validate_def(root, "taskStartedContext", context).is_err() {
        return Err(RpcError::automation_error(
            "invalid_task_start_context",
            "Invalid task-start automation context",
            None,
        ));
    }
    let tenant_id = context["tenantId"].as_str().unwrap_or("");
    let origin = context["origin"].as_str().unwrap_or("");
    let tenant_hash = &sha256_hex(tenant_id.as_bytes())[..32];
    let prefix = format!("{owner}:{tenant_hash}:task.started:");
    let mut projects = vec!["*".to_owned()];
    if let Some(pid) = context.get("projectId").and_then(Value::as_str) {
        if !pid.is_empty() {
            projects.push(sha256_hex(pid.as_bytes()));
        }
    }
    let mut out = Vec::with_capacity(2 * projects.len());
    for scope in ["all", origin] {
        for proj in &projects {
            out.push(format!("{prefix}{scope}:{proj}:"));
        }
    }
    Ok(out)
}

pub fn subscription_prefixes_op(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(as_strict_i64)
        .ok_or_else(|| RpcError::value_error("owner integer required"))?;
    let context = payload.get("context").unwrap_or(&Value::Null);
    Ok(json!(build_subscription_prefixes(owner, context)?))
}

pub fn task_started_job_op(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(as_strict_i64)
        .ok_or_else(|| RpcError::value_error("owner integer required"))?;
    let context = payload.get("context").unwrap_or(&Value::Null);
    let root = storage_schema();
    if validate_def(root, "taskStartedContext", context).is_err() {
        return Err(RpcError::automation_error(
            "invalid_task_start_context",
            "Invalid task-start automation context",
            None,
        ));
    }
    let max_ms = (SAFE_INTEGER_MAX / 1000) * 1000;
    let started_at_ms = payload
        .get("started_at_ms")
        .and_then(as_strict_i64)
        .filter(|&ms| ms > 0 && ms <= max_ms)
        .ok_or_else(|| {
            RpcError::automation_error(
                "invalid_task_start_evidence",
                "Invalid actual task-start timestamp",
                None,
            )
        })?;
    let attempt_id = payload
        .get("attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let conversation_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
    let tenant_id = context["tenantId"].as_str().unwrap_or("");
    let event_id = format!(
        "task-start:{}",
        sha256_hex(format!("{attempt_id}:{task_id}").as_bytes())
    );
    let tenant_hash = &sha256_hex(tenant_id.as_bytes())[..32];
    let job_id = format!(
        "automation-event:{}",
        sha256_hex(format!("{owner}:{tenant_hash}:{event_id}").as_bytes())
    );
    let principal = payload
        .get("principal_payload")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "kind": "system",
                "subject_id": job_id,
                "owner_user_id": owner,
                "tenant_id": if tenant_id.is_empty() { Value::Null } else { Value::String(tenant_id.to_owned()) },
                "scopes": ["automations:execute", "automations:read"],
            })
        });
    let occurred_at = (started_at_ms as f64) / 1000.0;
    let mut event = Map::new();
    event.insert("id".to_owned(), Value::String(event_id));
    event.insert("kind".to_owned(), Value::String("task.started".to_owned()));
    event.insert("occurredAt".to_owned(), json!(occurred_at));
    event.insert("origin".to_owned(), context["origin"].clone());
    event.insert(
        "automationChain".to_owned(),
        context["automationChain"].clone(),
    );
    event.insert(
        "evidence".to_owned(),
        json!({
            "startedAt": occurred_at,
            "taskId": task_id,
            "attemptId": attempt_id,
            "turnId": turn_id,
            "conversationId": conversation_id,
        }),
    );
    if let Some(pid) = context.get("projectId").and_then(Value::as_str) {
        if !pid.is_empty() {
            event.insert("projectId".to_owned(), Value::String(pid.to_owned()));
        }
    }
    let contract_const = root["$defs"]["taskStartedJob"]["properties"]["contract"]["const"]
        .as_str()
        .unwrap_or("tofu.automation-event/v1");
    let document = json!({
        "contract": contract_const,
        "schemaVersion": 1,
        "principal": principal,
        "event": Value::Object(event),
        "delivery": {"index": 0, "afterKey": "", "processed": 0},
    });
    if validate_storage_input("taskStartedJob", &document)?.is_some() {
        return Err(RpcError::automation_error(
            "invalid_task_start_evidence",
            "Invalid task-start event evidence",
            None,
        ));
    }
    Ok(json!({
        "job_id": job_id,
        "document": document,
    }))
}

pub fn validate_event_job_op(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(as_strict_i64)
        .ok_or_else(|| RpcError::value_error("owner integer required"))?;
    let tenant = payload.get("tenant").and_then(Value::as_str).unwrap_or("");
    let job_id = payload.get("job_id").and_then(Value::as_str).unwrap_or("");
    let job_payload = payload.get("payload").unwrap_or(&Value::Null);
    if validate_storage_input("taskStartedJob", job_payload)?.is_some() {
        return Err(RpcError::automation_error(
            "invalid_event_job",
            "Invalid event-delivery payload",
            None,
        ));
    }
    let Some(jp_obj) = job_payload.as_object() else {
        return Err(RpcError::automation_error(
            "invalid_event_job",
            "Invalid event-delivery payload",
            None,
        ));
    };
    let Some(event) = jp_obj.get("event").and_then(Value::as_object) else {
        return Err(RpcError::automation_error(
            "invalid_event_job",
            "Invalid event-delivery payload",
            None,
        ));
    };
    let Some(evidence) = event.get("evidence").and_then(Value::as_object) else {
        return Err(RpcError::automation_error(
            "invalid_event_job",
            "Invalid event-delivery payload",
            None,
        ));
    };
    let mut ctx = Map::new();
    ctx.insert("tenantId".to_owned(), Value::String(tenant.to_owned()));
    ctx.insert(
        "origin".to_owned(),
        event.get("origin").cloned().unwrap_or(Value::Null),
    );
    ctx.insert(
        "automationChain".to_owned(),
        event.get("automationChain").cloned().unwrap_or(Value::Null),
    );
    if let Some(pid) = event.get("projectId") {
        ctx.insert("projectId".to_owned(), pid.clone());
    }
    let ctx_val = Value::Object(ctx);
    let started_ms = (evidence
        .get("startedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        * 1000.0)
        .round_ties_even() as i64;
    let built = task_started_job_op(&json!({
        "owner": owner,
        "context": ctx_val,
        "attempt_id": evidence.get("attemptId").cloned().unwrap_or(Value::Null),
        "task_id": evidence.get("taskId").cloned().unwrap_or(Value::Null),
        "conversation_id": evidence.get("conversationId").cloned().unwrap_or(Value::Null),
        "turn_id": evidence.get("turnId").cloned().unwrap_or(Value::Null),
        "started_at_ms": started_ms,
        "principal_payload": payload.get("expected_principal"),
    }))?;
    let expected_id = built.get("job_id").and_then(Value::as_str).unwrap_or("");
    let mut expected_doc = built
        .get("document")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| {
            RpcError::automation_error("invalid_event_job", "Invalid event-delivery payload", None)
        })?;
    expected_doc.remove("delivery");
    let mut frozen = jp_obj.clone();
    frozen.remove("delivery");
    let canon_frozen =
        canonical_json_utf8(&Value::Object(frozen)).map_err(RpcError::value_error)?;
    let canon_expected =
        canonical_json_utf8(&Value::Object(expected_doc)).map_err(RpcError::value_error)?;
    if job_id != expected_id || canon_frozen != canon_expected {
        return Err(RpcError::automation_error(
            "invalid_event_job",
            "Event delivery escaped its immutable producer identity",
            None,
        ));
    }
    let prefixes = build_subscription_prefixes(owner, &ctx_val)?;
    let default_cursor = Map::from_iter([
        ("index".to_owned(), json!(0)),
        ("afterKey".to_owned(), Value::String(String::new())),
        ("processed".to_owned(), json!(0)),
    ]);
    let cursor = match jp_obj.get("delivery") {
        Some(v) => v.as_object().ok_or_else(|| {
            RpcError::automation_error("invalid_event_cursor", "Invalid event cursor", None)
        })?,
        None => &default_cursor,
    };
    let c_idx = cursor.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let c_after = cursor.get("afterKey").and_then(Value::as_str).unwrap_or("");
    if c_idx > prefixes.len()
        || (c_idx == prefixes.len() && !c_after.is_empty())
        || (!c_after.is_empty()
            && prefixes
                .get(c_idx)
                .is_none_or(|p| !c_after.starts_with(p.as_str())))
    {
        return Err(RpcError::automation_error(
            "invalid_event_cursor",
            "Event cursor escaped its indexed scope",
            None,
        ));
    }
    Ok(json!(prefixes))
}

pub fn validate_delivery_advance_op(payload: &Value) -> RpcResult<Value> {
    let prefixes: Vec<String> = payload
        .get("prefixes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let current = payload
        .get("current")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RpcError::automation_error("invalid_event_cursor", "Invalid event cursor", None)
        })?;
    let next_cursor_val = payload.get("next_cursor").unwrap_or(&Value::Null);
    if validate_storage_input("eventDeliveryCursor", next_cursor_val)?.is_some() {
        return Err(RpcError::automation_error(
            "invalid_event_cursor",
            "Invalid event cursor",
            None,
        ));
    }
    let Some(next_cursor) = next_cursor_val.as_object() else {
        return Err(RpcError::automation_error(
            "invalid_event_cursor",
            "Invalid event cursor",
            None,
        ));
    };
    let cursor_err = || {
        RpcError::automation_error("invalid_event_cursor", "Invalid event cursor", None)
    };
    let cur_idx = current
        .get("index")
        .and_then(Value::as_u64)
        .ok_or_else(cursor_err)? as usize;
    let next_idx = next_cursor
        .get("index")
        .and_then(Value::as_u64)
        .ok_or_else(cursor_err)? as usize;
    let cur_after = current
        .get("afterKey")
        .and_then(Value::as_str)
        .ok_or_else(cursor_err)?;
    let next_after = next_cursor
        .get("afterKey")
        .and_then(Value::as_str)
        .ok_or_else(cursor_err)?;
    let cur_proc = current
        .get("processed")
        .and_then(Value::as_i64)
        .ok_or_else(cursor_err)?;
    let next_proc = next_cursor
        .get("processed")
        .and_then(Value::as_i64)
        .ok_or_else(cursor_err)?;
    let Some(delta) = next_proc.checked_sub(cur_proc) else {
        return Err(RpcError::automation_error(
            "invalid_event_cursor",
            "Event cursor must advance one bounded indexed batch",
            None,
        ));
    };
    let batch_rows = storage_schema()["x-event"]["batchRows"]
        .as_i64()
        .unwrap_or(16);
    let same = next_idx == cur_idx
        && prefixes
            .get(cur_idx)
            .is_some_and(|p| next_after.starts_with(p.as_str()))
        && next_after > cur_after
        && delta > 0;
    let following =
        cur_idx.checked_add(1) == Some(next_idx) && next_idx <= prefixes.len() && next_after.is_empty();
    if !(0 <= delta && delta <= batch_rows && (same || following)) {
        return Err(RpcError::automation_error(
            "invalid_event_cursor",
            "Event cursor must advance one bounded indexed batch",
            None,
        ));
    }
    Ok(json!({"ok": true}))
}

// ── Task-Start Presentation (`presentation.py`, `presentation_index.py`) ─────

fn show_time_action_doc() -> RpcResult<&'static Value> {
    static S: OnceLock<Option<Value>> = OnceLock::new();
    S.get_or_init(|| {
        actions_catalog_doc()
            .get("actions")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|a| a.get("id").and_then(Value::as_str) == Some("task.show_time"))
                    .cloned()
            })
    })
    .as_ref()
    .ok_or_else(|| {
        RpcError::automation_error(
            "invalid_action_catalogue",
            "task.show_time action is missing from automation action catalogue",
            None,
        )
    })
}

pub fn show_task_start_time_op(payload: &Value) -> RpcResult<Value> {
    let arguments = payload.get("arguments").unwrap_or(&Value::Null);
    let event = payload.get("event").unwrap_or(&Value::Null);
    let contract = show_time_action_doc()?;
    validate_action_value(&contract["input"], arguments, false)?;
    let Some(ev_obj) = event.as_object() else {
        return Err(RpcError::automation_error(
            "task_start_evidence_required",
            "Time presentation requires an actual task-start event",
            None,
        ));
    };
    if ev_obj.get("kind").and_then(Value::as_str) != Some("task.started") {
        return Err(RpcError::automation_error(
            "task_start_evidence_required",
            "Time presentation requires an actual task-start event",
            None,
        ));
    }
    let started_val = ev_obj
        .get("evidence")
        .and_then(Value::as_object)
        .and_then(|e| e.get("startedAt"));
    let occurred_val = ev_obj.get("occurredAt");
    let max_sec = (SAFE_INTEGER_MAX / 1000) as f64;
    let (Some(started_v), Some(occurred_v)) = (started_val, occurred_val) else {
        return Err(RpcError::automation_error(
            "invalid_task_start_evidence",
            "Task start time differs from frozen producer evidence",
            None,
        ));
    };
    let (Some(started), Some(occurred)) = (
        started_v
            .as_f64()
            .filter(|&f| !started_v.is_boolean() && f.is_finite() && f > 0.0 && f <= max_sec),
        occurred_v
            .as_f64()
            .filter(|&f| !occurred_v.is_boolean() && f.is_finite()),
    ) else {
        return Err(RpcError::automation_error(
            "invalid_task_start_evidence",
            "Task start time differs from frozen producer evidence",
            None,
        ));
    };
    if started != occurred {
        return Err(RpcError::automation_error(
            "invalid_task_start_evidence",
            "Task start time differs from frozen producer evidence",
            None,
        ));
    }
    let zone_name = arguments
        .as_object()
        .and_then(|a| a.get("timezone"))
        .and_then(Value::as_str)
        .unwrap_or("UTC");
    let tz = Tz::from_str(zone_name).map_err(|_| {
        RpcError::automation_error(
            "invalid_action_timezone",
            "Choose an available IANA timezone",
            None,
        )
    })?;
    // Match Python datetime.fromtimestamp(started, timezone.utc).astimezone(zone).isoformat(timespec="milliseconds")
    // Python datetime supports years 1..=9999 (~ -62135596800..=253402300799.999999).
    if started > 253_402_300_799.999_999 {
        return Err(RpcError::automation_error(
            "invalid_task_start_evidence",
            "Task start time cannot be displayed",
            None,
        ));
    }
    let total_us = (started * 1_000_000.0).round_ties_even() as i128;
    let secs = total_us.div_euclid(1_000_000) as i64;
    let micros = total_us.rem_euclid(1_000_000) as u32;
    let Some(utc_dt): Option<DateTime<Utc>> = DateTime::from_timestamp(secs, micros * 1000) else {
        return Err(RpcError::automation_error(
            "invalid_task_start_evidence",
            "Task start time cannot be displayed",
            None,
        ));
    };
    let local_dt = utc_dt.with_timezone(&tz);
    let iso_ms = local_dt.format("%Y-%m-%dT%H:%M:%S.%3f%:z").to_string();
    let result = json!({
        "startedAt": started_v,
        "timezone": zone_name,
        "text": format!("任务开始时间：{iso_ms} [{zone_name}]"),
    });
    validate_action_value(&contract["output"], &result, true)?;
    Ok(result)
}

pub fn presentation_prefix_op(payload: &Value) -> RpcResult<Value> {
    let owner_prefix = payload
        .get("owner_prefix")
        .and_then(Value::as_str)
        .unwrap_or("");
    let conv_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempt_id = payload
        .get("attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let base = format!("{owner_prefix}{}:", sha256_hex(conv_id.as_bytes()));
    if attempt_id.is_empty() {
        Ok(Value::String(base))
    } else {
        Ok(Value::String(format!(
            "{base}{}:",
            sha256_hex(attempt_id.as_bytes())
        )))
    }
}

pub fn presentation_validate_target_op(payload: &Value) -> RpcResult<Value> {
    let event = payload.get("event").and_then(Value::as_object);
    let attempt = payload.get("attempt").and_then(Value::as_object);
    let (Some(ev), Some(att)) = (event, attempt) else {
        return Err(RpcError::automation_error(
            "automation_storage_integrity",
            "Presentation has no matching owned physical start",
            None,
        ));
    };
    let Some(evidence) = ev.get("evidence").and_then(Value::as_object) else {
        return Err(RpcError::automation_error(
            "automation_storage_integrity",
            "Presentation has no matching owned physical start",
            None,
        ));
    };
    let keys_match = ["attemptId", "taskId", "turnId", "conversationId"]
        .iter()
        .all(|k| att.get(*k) == evidence.get(*k));
    let att_started = att.get("startedAt").and_then(as_strict_i64);
    let ev_started = evidence.get("startedAt").and_then(Value::as_f64);
    let ev_occ = ev.get("occurredAt").and_then(Value::as_f64);
    let times_ok = match (att_started, ev_started, ev_occ) {
        (Some(ms), Some(es), Some(eo)) => ((ms as f64) / 1000.0) == es && eo == es,
        _ => false,
    };
    if !keys_match || !times_ok {
        return Err(RpcError::automation_error(
            "automation_storage_integrity",
            "Presentation has no matching owned physical start",
            None,
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn completed_presentations_op(payload: &Value) -> RpcResult<Value> {
    let previous = payload
        .get("previous")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("previous run required"))?;
    let run = payload
        .get("run")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run required"))?;
    let event = run
        .get("trigger")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run.trigger object required"))?;
    let event_id = event.get("id").and_then(Value::as_str).unwrap_or("");
    if !event_id.starts_with("task-start:") {
        return Ok(json!([]));
    }
    if event.get("kind").and_then(Value::as_str) != Some("task.started") {
        return Err(RpcError::value_error("Presentation producer kind differs"));
    }
    let contract = show_time_action_doc()?;
    let snapshot_steps = run
        .get("snapshot")
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("run.snapshot.steps array required"))?;
    let run_steps = run
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?;
    let prev_steps = previous
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("previous.steps object required"))?;
    let mut out = Vec::new();
    for step in snapshot_steps {
        if step.get("action").and_then(Value::as_str) != Some("task.show_time") {
            continue;
        }
        let step_id = step
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("step.id string required"))?;
        let current = run_steps.get(step_id).unwrap_or(&Value::Null);
        let old = prev_steps.get(step_id).unwrap_or(&Value::Null);
        if old["status"].as_str() == Some("succeeded") {
            if !json_schema_equal(current, old) {
                return Err(RpcError::value_error("Published time output is immutable"));
            }
            continue;
        }
        if current["status"].as_str() != Some("succeeded") {
            continue;
        }
        let evidence = event
            .get("evidence")
            .and_then(Value::as_object)
            .ok_or_else(|| RpcError::value_error("Presentation source identity is missing"))?;
        for (k, max_len) in [
            ("attemptId", 128usize),
            ("taskId", 200),
            ("turnId", 256),
            ("conversationId", 256),
        ] {
            let valid = evidence
                .get(k)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= max_len);
            if !valid {
                return Err(RpcError::value_error(
                    "Presentation source identity is missing",
                ));
            }
        }
        let attempt_id = evidence
            .get("attemptId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("Presentation source identity is missing"))?;
        let task_id = evidence
            .get("taskId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("Presentation source identity is missing"))?;
        let turn_id = evidence
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("Presentation source identity is missing"))?;
        let conversation_id = evidence
            .get("conversationId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("Presentation source identity is missing"))?;
        let src_id = format!(
            "task-start:{}",
            sha256_hex(format!("{attempt_id}:{task_id}").as_bytes())
        );
        if event_id != src_id {
            return Err(RpcError::value_error(
                "Presentation source identity differs",
            ));
        }
        let eff_key = current
            .get("effectKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        if old["status"].as_str() != Some("dispatching")
            || eff_key.is_empty()
            || old.get("effectKey").and_then(Value::as_str) != Some(eff_key)
        {
            return Err(RpcError::value_error(
                "Presentation requires its committed effect intent",
            ));
        }
        let output = current.get("output").unwrap_or(&Value::Null);
        validate_action_value(&contract["output"], output, true)?;
        let expected_tz = current["arguments"]
            .as_object()
            .and_then(|a| a.get("timezone"))
            .and_then(Value::as_str)
            .unwrap_or("UTC");
        if output.get("startedAt") != evidence.get("startedAt")
            || output.get("timezone").and_then(Value::as_str) != Some(expected_tz)
        {
            return Err(RpcError::value_error(
                "Presentation output differs from frozen start evidence",
            ));
        }
        out.push(json!({
            "id": sha256_hex(eff_key.as_bytes()),
            "runId": run.get("id").cloned().unwrap_or(Value::Null),
            "stepId": step_id,
            "ownerId": run.get("ownerId").cloned().unwrap_or(Value::Null),
            "tenantId": run.get("tenantId").cloned().unwrap_or(Value::Null),
            "conversationId": conversation_id,
            "attemptId": attempt_id,
            "turnId": turn_id,
        }));
    }
    Ok(Value::Array(out))
}

// ── Owned Projects (`projects.py`) ───────────────────────────────────────────

pub fn project_id_for_root(root: &str) -> String {
    format!("project_{}", sha256_hex(root.as_bytes()))
}

pub fn project_id_op(payload: &Value) -> RpcResult<Value> {
    let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(project_id_for_root(root)))
}

fn validate_project_payload(payload: &Value) -> RpcResult<String> {
    let sroot = storage_schema();
    let Some(obj) = payload.as_object() else {
        return Err(RpcError::value_error("Invalid project registration fields"));
    };
    let props = sroot
        .get("$defs")
        .and_then(|d| d.get("projectUpdate"))
        .and_then(|p| p.get("properties"))
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("Invalid project registration schema"))?;
    if obj.len() != props.len() || !props.keys().all(|k| obj.contains_key(k)) {
        return Err(RpcError::value_error("Invalid project registration fields"));
    }
    if validate_def(sroot, "projectUpdate", payload).is_err() {
        return Err(RpcError::value_error(
            "Invalid project registration payload",
        ));
    }
    let root_str = obj.get("root").and_then(Value::as_str).unwrap_or("");
    if root_str.contains('\0') {
        return Err(RpcError::value_error(
            "Project root contains a null character",
        ));
    }
    let uid = obj.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let tenant = obj.get("tenant_id").and_then(Value::as_str).unwrap_or("");
    let prefix = format!("{uid}:{}:", &sha256_hex(tenant.as_bytes())[..32]);
    let identity = project_id_for_root(root_str);
    if obj.get("project_key").and_then(Value::as_str) != Some(format!("{prefix}{identity}").as_str())
    {
        return Err(RpcError::value_error(
            "Project registration escaped its owner/root",
        ));
    }
    Ok(identity)
}

pub fn project_payload_op(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("payload").unwrap_or(&Value::Null);
    Ok(Value::String(validate_project_payload(body)?))
}

fn compute_project_digest(payload: &Value) -> RpcResult<String> {
    let mut m = payload
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value_error("payload object required"))?;
    m.remove("now_ms");
    let encoded = canonical_json_utf8(&Value::Object(m)).map_err(RpcError::value_error)?;
    Ok(sha256_hex(encoded.as_bytes()))
}

pub fn project_digest_op(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("payload").unwrap_or(&Value::Null);
    Ok(Value::String(compute_project_digest(body)?))
}

pub fn project_record_op(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let current = payload.get("current").and_then(Value::as_object);
    let identity = validate_project_payload(body)?;
    let obj = body
        .as_object()
        .ok_or_else(|| RpcError::value_error("Invalid project registration fields"))?;
    let contract = storage_schema()["x-project"]["contract"]
        .as_str()
        .unwrap_or("tofu.automation-project/v1");
    let tenant_val = match obj.get("tenant_id").and_then(Value::as_str) {
        Some("") | None => Value::Null,
        Some(s) => Value::String(s.to_owned()),
    };
    let user_id = obj
        .get("user_id")
        .and_then(as_strict_i64)
        .ok_or_else(|| RpcError::value_error("Invalid project registration payload"))?;
    let now_ms = obj
        .get("now_ms")
        .and_then(as_strict_i64)
        .ok_or_else(|| RpcError::value_error("Invalid project registration payload"))?;
    let created = if let Some(cur) = current {
        let Some(old) = cur.get("value").and_then(Value::as_object) else {
            return Err(RpcError::value_error(
                "Stored project registration identity differs",
            ));
        };
        let Some(old_created) = old.get("createdAt").and_then(as_strict_i64) else {
            return Err(RpcError::value_error(
                "Stored project registration identity differs",
            ));
        };
        if old.get("contract").and_then(Value::as_str) != Some(contract)
            || old.get("id").and_then(Value::as_str) != Some(identity.as_str())
            || old.get("ownerId").and_then(as_strict_i64) != Some(user_id)
            || old.get("tenantId") != Some(&tenant_val)
            || old.get("root") != obj.get("root")
        {
            return Err(RpcError::value_error(
                "Stored project registration identity differs",
            ));
        }
        old_created
    } else {
        now_ms
    };
    let digest = compute_project_digest(body)?;
    Ok(json!({
        "contract": contract,
        "id": identity,
        "ownerId": user_id,
        "tenantId": tenant_val,
        "root": obj.get("root").cloned().unwrap_or(Value::Null),
        "label": obj.get("label").cloned().unwrap_or(Value::Null),
        "active": obj.get("active").cloned().unwrap_or(Value::Null),
        "createdAt": created,
        "updatedAt": now_ms,
        "command": {
            "id": obj.get("request_id").cloned().unwrap_or(Value::Null),
            "digest": digest,
            "actorSubjectId": obj.get("actor_subject_id").cloned().unwrap_or(Value::Null),
        },
    }))
}

pub fn project_validate_binding_op(payload: &Value) -> RpcResult<Value> {
    let entity_id = payload
        .get("entity_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = payload.get("version").and_then(as_strict_i64).unwrap_or(0);
    let value = payload.get("value").and_then(Value::as_object);
    let xproj = storage_schema()
        .get("x-project")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RpcError::automation_error(
                "automation_storage_integrity",
                "Invalid project binding schema",
                None,
            )
        })?;
    let contract = xproj.get("contract").and_then(Value::as_str).unwrap_or("");
    let root_max = xproj
        .get("rootCharacters")
        .and_then(Value::as_u64)
        .unwrap_or(2048) as usize;
    let label_max = xproj
        .get("labelCharacters")
        .and_then(Value::as_u64)
        .unwrap_or(160) as usize;
    let ok = value.is_some_and(|v| {
        let root_ok = v.get("root").and_then(Value::as_str).is_some_and(|r| {
            !r.is_empty()
                && r.chars().count() <= root_max
                && !r.contains('\0')
                && project_id_for_root(r) == entity_id
        });
        let label_ok = v
            .get("label")
            .and_then(Value::as_str)
            .is_some_and(|l| !l.is_empty() && l.chars().count() <= label_max);
        let ts_ok = ["createdAt", "updatedAt"].iter().all(|k| {
            v.get(*k)
                .and_then(as_strict_i64)
                .is_some_and(|t| (1..=SAFE_INTEGER_MAX).contains(&t))
        });
        v.get("contract").and_then(Value::as_str) == Some(contract)
            && v.get("active").is_some_and(Value::is_boolean)
            && root_ok
            && label_ok
            && ts_ok
            && version <= SAFE_INTEGER_MAX
    });
    if !ok {
        return Err(RpcError::automation_error(
            "automation_storage_integrity",
            "Invalid project binding",
            None,
        ));
    }
    Ok(json!({"ok": true}))
}
