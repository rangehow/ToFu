#![forbid(unsafe_code)]
//! Fixed, inspectable agent-tool workflows: canonical hashing, definition
//! schema validation, self-contained output-schema security inspection,
//! prefix fingerprint compilation, and Draft 2020-12 output contract
//! validation (`lib/production/workflows.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{canonical_json_compact, payload_obj, sha256_hex, slice_chars};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

const SCHEMA_VERSION: &str = "tofu.agent-tool-workflow/v1";
const VALID_MODES: &[&str] = &["sequence", "independent"];
const VALID_EXECUTIONS: &[&str] = &["deterministic", "model", "human"];
const VALID_JSON_TYPES: &[&str] = &[
    "null", "boolean", "object", "array", "number", "string", "integer",
];
const FORBIDDEN_SCHEMA_KEYS: &[&str] = &["$id", "$anchor", "$dynamicRef", "$dynamicAnchor"];
const MAX_OUTPUT_ERRORS: usize = 8;

fn workflow_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_.-]*$").expect("valid workflow name regex"))
}

fn simple_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("valid key regex"))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.workflows.describe" => op_describe(payload),
        "production.workflows.compile" => op_compile(payload),
        "production.workflows.validate_output" => op_validate_output(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn digest_value(v: &Value) -> RpcResult<String> {
    let canonical = canonical_json_compact(v)?;
    Ok(sha256_hex(canonical.as_bytes()))
}

fn inspect_output_schema_security(value: &Value) -> RpcResult<()> {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                if FORBIDDEN_SCHEMA_KEYS.contains(&key.as_str()) {
                    return Err(RpcError::value_error(format!(
                        "output contract does not allow {key}"
                    )));
                }
                if key == "$ref" {
                    let ok = item.as_str().is_some_and(|s| s.starts_with("#/"));
                    if !ok {
                        return Err(RpcError::value_error(
                            "output contract references must be local",
                        ));
                    }
                }
                inspect_output_schema_security(item)?;
            }
            Ok(())
        }
        Value::Array(arr) => {
            for item in arr {
                inspect_output_schema_security(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn is_nonneg_int(v: &Value) -> bool {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i >= 0
            } else {
                n.as_u64().is_some()
            }
        }
        _ => false,
    }
}

fn check_subschema(schema: &Value) -> RpcResult<()> {
    match schema {
        Value::Bool(_) => Ok(()),
        Value::Object(map) => {
            if let Some(ty) = map.get("type") {
                match ty {
                    Value::String(s) => {
                        if !VALID_JSON_TYPES.contains(&s.as_str()) {
                            return Err(RpcError::value_error(format!(
                                "invalid agent-tool workflow: unknown schema type {s}"
                            )));
                        }
                    }
                    Value::Array(arr) => {
                        let mut seen = HashSet::new();
                        if arr.is_empty() {
                            return Err(RpcError::value_error(
                                "invalid agent-tool workflow: schema type list must be non-empty",
                            ));
                        }
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Err(RpcError::value_error(
                                    "invalid agent-tool workflow: schema type entry must be string",
                                ));
                            };
                            if !VALID_JSON_TYPES.contains(&s) || !seen.insert(s) {
                                return Err(RpcError::value_error(format!(
                                    "invalid agent-tool workflow: invalid schema type {s}"
                                )));
                            }
                        }
                    }
                    _ => {
                        return Err(RpcError::value_error(
                            "invalid agent-tool workflow: schema type must be string or array",
                        ));
                    }
                }
            }
            if let Some(req) = map.get("required") {
                let Some(arr) = req.as_array() else {
                    return Err(RpcError::value_error(
                        "invalid agent-tool workflow: required must be an array",
                    ));
                };
                if !arr.iter().all(Value::is_string) {
                    return Err(RpcError::value_error(
                        "invalid agent-tool workflow: required entries must be strings",
                    ));
                }
            }
            for key in ["properties", "patternProperties", "$defs", "definitions"] {
                if let Some(val) = map.get(key) {
                    let Some(obj) = val.as_object() else {
                        return Err(RpcError::value_error(format!(
                            "invalid agent-tool workflow: {key} must be an object"
                        )));
                    };
                    for (k, sub) in obj {
                        if key == "patternProperties" {
                            Regex::new(k).map_err(|e| {
                                RpcError::value_error(format!(
                                    "invalid agent-tool workflow: invalid pattern {k}: {e}"
                                ))
                            })?;
                        }
                        check_subschema(sub)?;
                    }
                }
            }
            for key in [
                "items",
                "additionalProperties",
                "not",
                "if",
                "then",
                "else",
                "contains",
                "propertyNames",
            ] {
                if let Some(sub) = map.get(key) {
                    check_subschema(sub)?;
                }
            }
            for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
                if let Some(val) = map.get(key) {
                    let Some(arr) = val.as_array() else {
                        return Err(RpcError::value_error(format!(
                            "invalid agent-tool workflow: {key} must be an array"
                        )));
                    };
                    if arr.is_empty() {
                        return Err(RpcError::value_error(format!(
                            "invalid agent-tool workflow: {key} must be non-empty"
                        )));
                    }
                    for sub in arr {
                        check_subschema(sub)?;
                    }
                }
            }
            if let Some(en) = map.get("enum") {
                if !en.is_array() {
                    return Err(RpcError::value_error(
                        "invalid agent-tool workflow: enum must be an array",
                    ));
                }
            }
            if let Some(pat) = map.get("pattern") {
                let Some(s) = pat.as_str() else {
                    return Err(RpcError::value_error(
                        "invalid agent-tool workflow: pattern must be a string",
                    ));
                };
                Regex::new(s).map_err(|e| {
                    RpcError::value_error(format!(
                        "invalid agent-tool workflow: invalid regex pattern: {e}"
                    ))
                })?;
            }
            for key in [
                "minLength",
                "maxLength",
                "minItems",
                "maxItems",
                "minProperties",
                "maxProperties",
            ] {
                if let Some(val) = map.get(key) {
                    if !is_nonneg_int(val) {
                        return Err(RpcError::value_error(format!(
                            "invalid agent-tool workflow: {key} must be a non-negative integer"
                        )));
                    }
                }
            }
            for key in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
                if let Some(val) = map.get(key) {
                    if !val.is_number() {
                        return Err(RpcError::value_error(format!(
                            "invalid agent-tool workflow: {key} must be a number"
                        )));
                    }
                }
            }
            if let Some(val) = map.get("multipleOf") {
                let ok = val.as_f64().is_some_and(|f| f.is_finite() && f > 0.0);
                if !ok {
                    return Err(RpcError::value_error(
                        "invalid agent-tool workflow: multipleOf must be > 0",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(RpcError::value_error(
            "invalid agent-tool workflow: output_schema must be an object",
        )),
    }
}

fn validate_definition(definition: &Value) -> RpcResult<()> {
    // Ensure canonical JSON succeeds (matches `_canonical(definition)`).
    let _ = canonical_json_compact(definition)?;
    let obj = definition
        .as_object()
        .ok_or_else(|| RpcError::value_error("invalid agent-tool workflow: root must be object"))?;

    let allowed_top: HashSet<&str> = ["schema_version", "name", "version", "mode", "nodes"]
        .into_iter()
        .collect();
    for k in obj.keys() {
        if !allowed_top.contains(k.as_str()) {
            return Err(RpcError::value_error(format!(
                "invalid agent-tool workflow: unexpected property {k}"
            )));
        }
    }
    if obj.get("schema_version").and_then(Value::as_str) != Some(SCHEMA_VERSION) {
        return Err(RpcError::value_error(format!(
            "invalid agent-tool workflow: schema_version must be {SCHEMA_VERSION}"
        )));
    }
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("invalid agent-tool workflow: name must be string"))?;
    if !workflow_name_re().is_match(name) {
        return Err(RpcError::value_error(format!(
            "invalid agent-tool workflow: invalid workflow name {name}"
        )));
    }
    let version = obj.get("version").and_then(Value::as_str).ok_or_else(|| {
        RpcError::value_error("invalid agent-tool workflow: version must be string")
    })?;
    if version.is_empty() {
        return Err(RpcError::value_error(
            "invalid agent-tool workflow: version must be non-empty",
        ));
    }
    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("invalid agent-tool workflow: mode must be string"))?;
    if !VALID_MODES.contains(&mode) {
        return Err(RpcError::value_error(format!(
            "invalid agent-tool workflow: invalid mode {mode}"
        )));
    }
    let nodes = obj
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("invalid agent-tool workflow: nodes must be array"))?;
    if nodes.is_empty() {
        return Err(RpcError::value_error(
            "invalid agent-tool workflow: nodes must have at least 1 item",
        ));
    }

    let allowed_node: HashSet<&str> = [
        "name",
        "execution",
        "output_schema",
        "gate",
        "retry",
        "resumable",
        "checkpoint_version",
        "resume_ttl_s",
    ]
    .into_iter()
    .collect();
    let mut seen_names: HashSet<String> = HashSet::new();

    for node in nodes {
        let nmap = node.as_object().ok_or_else(|| {
            RpcError::value_error("invalid agent-tool workflow: node must be object")
        })?;
        for k in nmap.keys() {
            if !allowed_node.contains(k.as_str()) {
                return Err(RpcError::value_error(format!(
                    "invalid agent-tool workflow: unexpected node field {k}"
                )));
            }
        }
        let nname = nmap.get("name").and_then(Value::as_str).ok_or_else(|| {
            RpcError::value_error("invalid agent-tool workflow: node name must be string")
        })?;
        if nname.is_empty() {
            return Err(RpcError::value_error(
                "invalid agent-tool workflow: node name must be non-empty",
            ));
        }
        if !seen_names.insert(nname.to_string()) {
            return Err(RpcError::value_error(format!(
                "duplicate workflow node: {nname}"
            )));
        }
        let execution = nmap
            .get("execution")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RpcError::value_error("invalid agent-tool workflow: execution must be string")
            })?;
        if !VALID_EXECUTIONS.contains(&execution) {
            return Err(RpcError::value_error(format!(
                "invalid agent-tool workflow: invalid execution {execution}"
            )));
        }
        let output_schema = nmap.get("output_schema").ok_or_else(|| {
            RpcError::value_error("invalid agent-tool workflow: output_schema is required")
        })?;
        if !output_schema.is_object() {
            return Err(RpcError::value_error(
                "invalid agent-tool workflow: output_schema must be object",
            ));
        }
        if !nmap.get("gate").is_some_and(Value::is_boolean) {
            return Err(RpcError::value_error(
                "invalid agent-tool workflow: gate must be boolean",
            ));
        }
        let retry = nmap.get("retry").ok_or_else(|| {
            RpcError::value_error("invalid agent-tool workflow: retry is required")
        })?;
        let retry_ok = retry.as_i64().is_some_and(|i| i >= 0);
        if !retry_ok {
            return Err(RpcError::value_error(
                "invalid agent-tool workflow: retry must be integer >= 0",
            ));
        }
        if !nmap.get("resumable").is_some_and(Value::is_boolean) {
            return Err(RpcError::value_error(
                "invalid agent-tool workflow: resumable must be boolean",
            ));
        }
        if !nmap.get("checkpoint_version").is_some_and(Value::is_string) {
            return Err(RpcError::value_error(
                "invalid agent-tool workflow: checkpoint_version must be string",
            ));
        }
        if let Some(ttl) = nmap.get("resume_ttl_s") {
            let ttl_ok = ttl.is_null() || ttl.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0);
            if !ttl_ok {
                return Err(RpcError::value_error(
                    "invalid agent-tool workflow: resume_ttl_s must be number >= 0 or null",
                ));
            }
        }
    }

    // Security + meta-schema checks on every node's output_schema.
    for node in nodes {
        let output_schema = node
            .as_object()
            .and_then(|m| m.get("output_schema"))
            .expect("validated above");
        inspect_output_schema_security(output_schema)?;
        check_subschema(output_schema)?;
    }

    Ok(())
}

fn op_describe(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let definition = obj
        .get("definition")
        .ok_or_else(|| RpcError::value_error("definition is required"))?;
    validate_definition(definition)?;
    let digest = digest_value(definition)?;
    Ok(json!({
        "definition": definition,
        "digest": digest,
    }))
}

fn op_compile(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let definition = obj
        .get("definition")
        .ok_or_else(|| RpcError::value_error("definition is required"))?;
    validate_definition(definition)?;
    let def_obj = definition.as_object().expect("validated");
    let name = def_obj["name"].as_str().expect("validated");
    let version = def_obj["version"].as_str().expect("validated");
    let mode = def_obj["mode"].as_str().expect("validated");
    let has_dependents = obj
        .get("has_dependent_stage_names")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_dependents && mode != "independent" {
        return Err(RpcError::value_error(
            "dependent_stage_names requires independent workflow nodes",
        ));
    }
    let root = digest_value(&json!({
        "name": name,
        "version": version,
        "mode": mode,
    }))?;
    let mut prefix = root.clone();
    let mut contracts: Vec<String> = Vec::new();
    for row in def_obj["nodes"].as_array().expect("validated") {
        let base_prefix = if mode == "independent" {
            root.as_str()
        } else {
            prefix.as_str()
        };
        prefix = digest_value(&json!({
            "prefix": base_prefix,
            "node": row,
        }))?;
        contracts.push(prefix.clone());
    }
    let workflow_digest = digest_value(definition)?;
    let event = json!({
        "type": "workflow_started",
        "workflow": definition,
        "workflow_digest": workflow_digest,
    });
    Ok(json!({
        "definition": definition,
        "contracts": contracts,
        "workflow_digest": workflow_digest,
        "event": event,
    }))
}

// ── Draft 2020-12 core validator ─────────────────────────────────────────────

fn resolve_local_ref<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    let rest = pointer.strip_prefix("#/")?;
    let mut cur = root;
    for raw_seg in rest.split('/') {
        let seg = raw_seg.replace("~1", "/").replace("~0", "~");
        match cur {
            Value::Object(map) => {
                cur = map.get(&seg)?;
            }
            Value::Array(arr) => {
                let idx: usize = seg.parse().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn matches_json_type(val: &Value, expected: &str) -> bool {
    match expected {
        "null" => val.is_null(),
        "boolean" => val.is_boolean(),
        "object" => val.is_object(),
        "array" => val.is_array(),
        "string" => val.is_string(),
        "number" => val.is_number(),
        "integer" => match val {
            Value::Number(n) => {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        _ => false,
    }
}

fn json_values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (na.as_i64(), nb.as_i64()) {
                ia == ib
            } else if let (Some(fa), Some(fb)) = (na.as_f64(), nb.as_f64()) {
                fa == fb
            } else {
                na == nb
            }
        }
        (Value::Array(aa), Value::Array(ab)) => {
            aa.len() == ab.len() && aa.iter().zip(ab).all(|(x, y)| json_values_equal(x, y))
        }
        (Value::Object(oa), Value::Object(ob)) => {
            oa.len() == ob.len()
                && oa
                    .iter()
                    .all(|(k, va)| ob.get(k).is_some_and(|vb| json_values_equal(va, vb)))
        }
        _ => a == b,
    }
}

fn push_err(errors: &mut Vec<String>, path: &str, msg: &str) {
    if errors.len() < MAX_OUTPUT_ERRORS {
        errors.push(format!(
            "output contract at {}: {}",
            slice_chars(path, 256),
            slice_chars(msg, 1000)
        ));
    }
}

fn child_prop_path(path: &str, key: &str) -> String {
    if simple_key_re().is_match(key) {
        format!("{path}.{key}")
    } else {
        let escaped = key.replace('\\', "\\\\").replace('\'', "\\'");
        format!("{path}['{escaped}']")
    }
}

fn validate_instance(
    root: &Value,
    schema: &Value,
    val: &Value,
    path: &str,
    errors: &mut Vec<String>,
    depth: usize,
) {
    if errors.len() >= MAX_OUTPUT_ERRORS {
        return;
    }
    if depth > 64 {
        push_err(errors, path, "schema reference nesting limit exceeded");
        return;
    }
    match schema {
        Value::Bool(true) => (),
        Value::Bool(false) => {
            push_err(errors, path, "False schema does not allow any value");
        }
        Value::Object(map) => validate_schema_obj(root, map, val, path, errors, depth),
        _ => {}
    }
}

fn validate_schema_obj(
    root: &Value,
    schema: &Map<String, Value>,
    val: &Value,
    path: &str,
    errors: &mut Vec<String>,
    depth: usize,
) {
    if let Some(ref_str) = schema.get("$ref").and_then(Value::as_str) {
        if let Some(target) = resolve_local_ref(root, ref_str) {
            validate_instance(root, target, val, path, errors, depth + 1);
        } else {
            push_err(errors, path, &format!("unresolved reference {ref_str}"));
        }
    }

    if let Some(ty) = schema.get("type") {
        let ok = match ty {
            Value::String(s) => matches_json_type(val, s),
            Value::Array(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .any(|s| matches_json_type(val, s)),
            _ => true,
        };
        if !ok {
            push_err(errors, path, &format!("{val} is not of type {ty}"));
        }
    }

    if let Some(c) = schema.get("const") {
        if !json_values_equal(val, c) {
            push_err(errors, path, &format!("{c} was expected"));
        }
    }

    if let Some(en) = schema.get("enum").and_then(Value::as_array) {
        if !en.iter().any(|candidate| json_values_equal(val, candidate)) {
            push_err(errors, path, &format!("{val} is not one of {en:?}"));
        }
    }

    if let Some(all_of) = schema.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_instance(root, sub, val, path, errors, depth + 1);
            if errors.len() >= MAX_OUTPUT_ERRORS {
                return;
            }
        }
    }

    if let Some(any_of) = schema.get("anyOf").and_then(Value::as_array) {
        let matched = any_of.iter().any(|sub| {
            let mut probe = Vec::new();
            validate_instance(root, sub, val, path, &mut probe, depth + 1);
            probe.is_empty()
        });
        if !matched {
            push_err(
                errors,
                path,
                "value is not valid under any of the given schemas",
            );
        }
    }

    if let Some(one_of) = schema.get("oneOf").and_then(Value::as_array) {
        let matches = one_of
            .iter()
            .filter(|sub| {
                let mut probe = Vec::new();
                validate_instance(root, sub, val, path, &mut probe, depth + 1);
                probe.is_empty()
            })
            .count();
        if matches != 1 {
            push_err(
                errors,
                path,
                &format!("value matched {matches} schemas in oneOf (expected 1)"),
            );
        }
    }

    if let Some(not_sub) = schema.get("not") {
        let mut probe = Vec::new();
        validate_instance(root, not_sub, val, path, &mut probe, depth + 1);
        if probe.is_empty() {
            push_err(errors, path, "value should not be valid under 'not' schema");
        }
    }

    if let Some(if_sub) = schema.get("if") {
        let mut probe = Vec::new();
        validate_instance(root, if_sub, val, path, &mut probe, depth + 1);
        if probe.is_empty() {
            if let Some(then_sub) = schema.get("then") {
                validate_instance(root, then_sub, val, path, errors, depth + 1);
            }
        } else if let Some(else_sub) = schema.get("else") {
            validate_instance(root, else_sub, val, path, errors, depth + 1);
        }
    }

    // String keywords
    if let Some(s) = val.as_str() {
        let char_len = s.chars().count();
        if let Some(min_len) = schema.get("minLength").and_then(Value::as_u64) {
            if (char_len as u64) < min_len {
                push_err(
                    errors,
                    path,
                    &format!("string length {char_len} is less than minimum {min_len}"),
                );
            }
        }
        if let Some(max_len) = schema.get("maxLength").and_then(Value::as_u64) {
            if (char_len as u64) > max_len {
                push_err(
                    errors,
                    path,
                    &format!("string length {char_len} exceeds maximum {max_len}"),
                );
            }
        }
        if let Some(pat) = schema.get("pattern").and_then(Value::as_str) {
            if let Ok(re) = Regex::new(pat) {
                if !re.is_match(s) {
                    push_err(
                        errors,
                        path,
                        &format!("string does not match pattern {pat:?}"),
                    );
                }
            }
        }
    }

    // Number keywords
    if let Some(num) = val.as_f64() {
        if let Some(min_v) = schema.get("minimum").and_then(Value::as_f64) {
            if num < min_v {
                push_err(
                    errors,
                    path,
                    &format!("{num} is less than the minimum of {min_v}"),
                );
            }
        }
        if let Some(max_v) = schema.get("maximum").and_then(Value::as_f64) {
            if num > max_v {
                push_err(
                    errors,
                    path,
                    &format!("{num} is greater than the maximum of {max_v}"),
                );
            }
        }
        if let Some(emin) = schema.get("exclusiveMinimum").and_then(Value::as_f64) {
            if num <= emin {
                push_err(
                    errors,
                    path,
                    &format!("{num} is less than or equal to {emin}"),
                );
            }
        }
        if let Some(emax) = schema.get("exclusiveMaximum").and_then(Value::as_f64) {
            if num >= emax {
                push_err(
                    errors,
                    path,
                    &format!("{num} is greater than or equal to {emax}"),
                );
            }
        }
        if let Some(mult) = schema.get("multipleOf").and_then(Value::as_f64) {
            if mult > 0.0 {
                let quotient = num / mult;
                let nearest = quotient.round();
                if (quotient - nearest).abs() > 1e-9 {
                    push_err(errors, path, &format!("{num} is not a multiple of {mult}"));
                }
            }
        }
    }

    // Array keywords
    if let Some(arr) = val.as_array() {
        if let Some(min_i) = schema.get("minItems").and_then(Value::as_u64) {
            if (arr.len() as u64) < min_i {
                push_err(
                    errors,
                    path,
                    &format!("array is too short (minItems {min_i})"),
                );
            }
        }
        if let Some(max_i) = schema.get("maxItems").and_then(Value::as_u64) {
            if (arr.len() as u64) > max_i {
                push_err(
                    errors,
                    path,
                    &format!("array is too long (maxItems {max_i})"),
                );
            }
        }
        if schema.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            'outer: for i in 0..arr.len() {
                for j in (i + 1)..arr.len() {
                    if json_values_equal(&arr[i], &arr[j]) {
                        push_err(errors, path, "array has non-unique elements");
                        break 'outer;
                    }
                }
            }
        }
        let mut prefix_len = 0usize;
        if let Some(prefix_items) = schema.get("prefixItems").and_then(Value::as_array) {
            prefix_len = prefix_items.len();
            for (i, (sub, item)) in prefix_items.iter().zip(arr.iter()).enumerate() {
                let child = format!("{path}[{i}]");
                validate_instance(root, sub, item, &child, errors, depth + 1);
                if errors.len() >= MAX_OUTPUT_ERRORS {
                    return;
                }
            }
        }
        if let Some(items_schema) = schema.get("items") {
            for (i, item) in arr.iter().enumerate().skip(prefix_len) {
                let child = format!("{path}[{i}]");
                validate_instance(root, items_schema, item, &child, errors, depth + 1);
                if errors.len() >= MAX_OUTPUT_ERRORS {
                    return;
                }
            }
        }
        if let Some(contains) = schema.get("contains") {
            let count = arr
                .iter()
                .filter(|item| {
                    let mut probe = Vec::new();
                    validate_instance(root, contains, item, path, &mut probe, depth + 1);
                    probe.is_empty()
                })
                .count();
            let min_c = schema
                .get("minContains")
                .and_then(Value::as_u64)
                .unwrap_or(1) as usize;
            if count < min_c {
                push_err(errors, path, "array does not contain enough matching items");
            }
            if let Some(max_c) = schema.get("maxContains").and_then(Value::as_u64) {
                if count > max_c as usize {
                    push_err(errors, path, "array contains too many matching items");
                }
            }
        }
    }

    // Object keywords
    if let Some(obj) = val.as_object() {
        if let Some(min_p) = schema.get("minProperties").and_then(Value::as_u64) {
            if (obj.len() as u64) < min_p {
                push_err(
                    errors,
                    path,
                    &format!("object has too few properties (min {min_p})"),
                );
            }
        }
        if let Some(max_p) = schema.get("maxProperties").and_then(Value::as_u64) {
            if (obj.len() as u64) > max_p {
                push_err(
                    errors,
                    path,
                    &format!("object has too many properties (max {max_p})"),
                );
            }
        }
        if let Some(req) = schema.get("required").and_then(Value::as_array) {
            for r in req {
                if let Some(key) = r.as_str() {
                    if !obj.contains_key(key) {
                        push_err(errors, path, &format!("'{key}' is a required property"));
                    }
                }
            }
        }
        if let Some(dep_req) = schema.get("dependentRequired").and_then(Value::as_object) {
            for (k, reqs) in dep_req {
                if obj.contains_key(k) {
                    if let Some(arr) = reqs.as_array() {
                        for r in arr {
                            if let Some(rk) = r.as_str() {
                                if !obj.contains_key(rk) {
                                    push_err(
                                        errors,
                                        path,
                                        &format!("'{rk}' is a dependency of '{k}'"),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(pn_schema) = schema.get("propertyNames") {
            for k in obj.keys() {
                let k_val = Value::String(k.clone());
                validate_instance(root, pn_schema, &k_val, path, errors, depth + 1);
            }
        }
        let props = schema.get("properties").and_then(Value::as_object);
        let pat_props: Vec<(Regex, &Value)> = schema
            .get("patternProperties")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(pat, sub)| Regex::new(pat).ok().map(|re| (re, sub)))
                    .collect()
            })
            .unwrap_or_default();
        let add_props = schema.get("additionalProperties");

        for (k, v) in obj {
            let child = child_prop_path(path, k);
            let mut matched = false;
            if let Some(ps) = props {
                if let Some(sub) = ps.get(k) {
                    matched = true;
                    validate_instance(root, sub, v, &child, errors, depth + 1);
                }
            }
            for (re, sub) in &pat_props {
                if re.is_match(k) {
                    matched = true;
                    validate_instance(root, sub, v, &child, errors, depth + 1);
                }
            }
            if !matched {
                if let Some(ap) = add_props {
                    match ap {
                        Value::Bool(false) => {
                            push_err(
                                errors,
                                path,
                                &format!(
                                    "Additional properties are not allowed ('{k}' was unexpected)"
                                ),
                            );
                        }
                        Value::Bool(true) => {}
                        sub => validate_instance(root, sub, v, &child, errors, depth + 1),
                    }
                }
            }
            if errors.len() >= MAX_OUTPUT_ERRORS {
                return;
            }
        }
    }
}

fn op_validate_output(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let schema = obj
        .get("schema")
        .ok_or_else(|| RpcError::value_error("schema is required"))?;
    let artifact = obj.get("artifact").unwrap_or(&Value::Null);
    let mut errors = Vec::new();
    validate_instance(schema, schema, artifact, "$", &mut errors, 0);
    Ok(Value::Array(
        errors.into_iter().map(Value::String).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_def() -> Value {
        json!({
            "schema_version": "tofu.agent-tool-workflow/v1",
            "name": "example.tool",
            "version": "1",
            "mode": "sequence",
            "nodes": [
                {
                    "name": "generate",
                    "execution": "model",
                    "output_schema": {
                        "type": "object",
                        "required": ["value"],
                        "properties": {"value": {"type": "integer"}}
                    },
                    "gate": false,
                    "retry": 0,
                    "resumable": true,
                    "checkpoint_version": "",
                    "resume_ttl_s": null
                }
            ]
        })
    }

    #[test]
    fn validates_definition_and_rejects_remote_ref() {
        let res = dispatch(
            "production.workflows.compile",
            &json!({"definition": sample_def(), "has_dependent_stage_names": false}),
        )
        .unwrap();
        assert_eq!(res["contracts"].as_array().unwrap().len(), 1);

        let mut bad = sample_def();
        bad["nodes"][0]["output_schema"] = json!({"$ref": "https://example.com/schema"});
        let err =
            dispatch("production.workflows.describe", &json!({"definition": bad})).unwrap_err();
        assert!(err.message.contains("local"));
    }

    #[test]
    fn validates_output_contract_errors() {
        let schema = json!({
            "type": "object",
            "required": ["value"],
            "properties": {"value": {"type": "integer"}}
        });
        let ok = dispatch(
            "production.workflows.validate_output",
            &json!({"schema": schema, "artifact": {"value": 4}}),
        )
        .unwrap();
        assert_eq!(ok, json!([]));

        let errs = dispatch(
            "production.workflows.validate_output",
            &json!({"schema": schema, "artifact": {"value": "invented"}}),
        )
        .unwrap();
        assert!(!errs.as_array().unwrap().is_empty());
        assert!(errs[0]
            .as_str()
            .unwrap()
            .starts_with("output contract at $.value:"));
    }
}
