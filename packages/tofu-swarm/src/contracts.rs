//! Structured delegation contracts, template expansion, JSON Schema Draft 2020-12
//! validation, structured answer parsing, worker message tool narrowing, and
//! deterministic persistence key / archive projection helpers.

use std::collections::{BTreeMap, HashSet};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const OUTPUT_SCHEMA_MAX_CHARS: usize = 16_384;
pub const CONTRACT_ERROR_MAX_CHARS: usize = 300;

const TEMPLATE_KEYS: &[&str] = &["objective", "context", "role", "tools", "output_schema"];

pub const SWARM_RUN_RESULT_FIELDS: &[&str] = &[
    "status",
    "final_answer",
    "error_message",
    "contract_error",
    "recovery_reason",
    "elapsed_seconds",
    "rounds_used",
    "tool_calls_made",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "cost_usd",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnContractErr {
    pub code: String,
    pub message: String,
    pub next_action: String,
}

fn reject(message: impl Into<String>, next_action: impl Into<String>) -> SpawnContractErr {
    SpawnContractErr {
        code: "invalid_spawn_contract".to_owned(),
        message: message.into(),
        next_action: next_action.into(),
    }
}

/// Format JSON matching Python's `json.dumps(val, ensure_ascii=False, sort_keys=True)`
/// (default separators `", "` and `": "`, sorted keys recursively).
pub fn py_json_dumps_sorted(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(py_json_dumps_sorted).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let items: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned()),
                        py_json_dumps_sorted(v)
                    )
                })
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// Estimate exact char length of Python's default `json.dumps(value)`
/// (`ensure_ascii=True, separators=(", ", ": ")`).
pub fn py_default_json_dumps_len(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => crate::presentation::py_ascii_json_string_bytes(s),
        Value::Array(arr) => {
            if arr.is_empty() {
                2
            } else {
                2 + arr.iter().map(py_default_json_dumps_len).sum::<usize>() + (arr.len() - 1) * 2
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                2
            } else {
                2 + map
                    .iter()
                    .map(|(k, v)| {
                        crate::presentation::py_ascii_json_string_bytes(k)
                            + 2
                            + py_default_json_dumps_len(v)
                    })
                    .sum::<usize>()
                    + (map.len() - 1) * 2
            }
        }
    }
}

fn validate_templates(templates: &Value) -> Result<Map<String, Value>, SpawnContractErr> {
    if templates.is_null() {
        return Ok(Map::new());
    }
    let Some(obj) = templates.as_object() else {
        return Err(reject(
            "templates must be an object mapping names to templates.",
            r#"Pass templates as {"<name>": {"objective": "..."}}."#,
        ));
    };
    for (name, template) in obj {
        let Some(t_obj) = template.as_object() else {
            return Err(reject(
                format!("templates.{name} must be an object."),
                "Give every template an object of shared agent fields.",
            ));
        };
        let mut unknown: Vec<String> = t_obj
            .keys()
            .filter(|k| !TEMPLATE_KEYS.contains(&k.as_str()))
            .cloned()
            .collect();
        unknown.sort();
        if !unknown.is_empty() {
            return Err(reject(
                format!(
                    "templates.{name} has unsupported field(s): {}.",
                    unknown.join(", ")
                ),
                "Use only objective, context, role, tools and output_schema in a template.",
            ));
        }
        for field in ["objective", "context", "role"] {
            if let Some(v) = t_obj.get(field) {
                if !v.is_string() {
                    return Err(reject(
                        format!("templates.{name}.{field} must be a string."),
                        format!("Pass {field} as a string or omit it."),
                    ));
                }
            }
        }
        if let Some(tools) = t_obj.get("tools") {
            let valid = tools
                .as_array()
                .map(|arr| arr.iter().all(Value::is_string))
                .unwrap_or(false);
            if !valid {
                return Err(reject(
                    format!("templates.{name}.tools must be an array of tool names."),
                    "Pass tools as an array of strings or omit it.",
                ));
            }
        }
        if let Some(schema) = t_obj.get("output_schema") {
            if !schema.is_object() {
                return Err(reject(
                    format!("templates.{name}.output_schema must be a JSON Schema object."),
                    r#"Pass output_schema as an object with "type": "object"."#,
                ));
            }
        }
    }
    Ok(obj.clone())
}

fn parameter_block(params: &Map<String, Value>) -> String {
    if params.is_empty() {
        return String::new();
    }
    let sorted: BTreeMap<&String, &Value> = params.iter().collect();
    let lines: Vec<String> = sorted
        .into_iter()
        .map(|(k, v)| {
            let rendered = match v.as_str() {
                Some(s) => s.to_owned(),
                None => py_json_dumps_sorted(v),
            };
            format!("- {k}: {rendered}")
        })
        .collect();
    format!("\n\n## Parameters\n{}", lines.join("\n"))
}

fn py_repr_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, val)| {
                    format!(
                        "{}: {}",
                        py_repr_value(&Value::String(k.clone())),
                        py_repr_value(val)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Expand per-agent template references into ordinary agent definitions
/// (matches `lib/swarm/spawn_contracts.py:expand_agent_templates`).
pub fn expand_agent_templates(
    templates: &Value,
    agents: &[Value],
) -> Result<Vec<Value>, SpawnContractErr> {
    let catalog = validate_templates(templates)?;
    let mut expanded = Vec::with_capacity(agents.len());

    for (index, agent) in agents.iter().enumerate() {
        let Some(agent_obj) = agent.as_object() else {
            expanded.push(agent.clone());
            continue;
        };
        if !agent_obj.contains_key("template") {
            if agent_obj.contains_key("params") {
                return Err(reject(
                    format!("agents[{index}] has params without a template."),
                    "Name the template the params fill, or remove params.",
                ));
            }
            expanded.push(agent.clone());
            continue;
        }
        let name_val = &agent_obj["template"];
        let name_str = name_val.as_str();
        let template_obj = name_str
            .and_then(|n| catalog.get(n))
            .and_then(Value::as_object);
        let Some(template) = template_obj else {
            return Err(reject(
                format!(
                    "agents[{index}].template {} is not defined in templates.",
                    py_repr_value(name_val)
                ),
                "Reference a name defined in the top-level templates object.",
            ));
        };
        let name = name_str.unwrap_or_default();

        let empty_params = Map::new();
        let params = match agent_obj.get("params") {
            None => &empty_params,
            Some(v) => match v.as_object() {
                Some(m) => m,
                None => {
                    return Err(reject(
                        format!("agents[{index}].params must be a JSON object."),
                        r#"Pass params as {"<key>": <value>}."#,
                    ));
                }
            },
        };

        for field in ["objective", "context"] {
            if let Some(v) = agent_obj.get(field) {
                if !v.is_null() && !v.is_string() {
                    return Err(reject(
                        format!("agents[{index}].{field} must be a string."),
                        format!("Pass {field} as a string or omit it."),
                    ));
                }
            }
        }

        let mut obj_parts: Vec<&str> = Vec::new();
        if let Some(s) = template.get("objective").and_then(Value::as_str) {
            if !s.trim().is_empty() {
                obj_parts.push(s);
            }
        }
        if let Some(s) = agent_obj.get("objective").and_then(Value::as_str) {
            if !s.trim().is_empty() {
                obj_parts.push(s);
            }
        }
        let objective = obj_parts.join("\n\n");
        if objective.is_empty() {
            return Err(reject(
                format!(
                    "agents[{index}] has no objective: template '{}' has none and the agent sets none.",
                    name.replace('\\', "\\\\").replace('\'', "\\'")
                ),
                "Give the template a shared objective or give this agent its own.",
            ));
        }

        let agent_context = agent_obj.get("context").and_then(Value::as_str);
        let mut result = Map::new();
        for key in ["role", "tools", "output_schema"] {
            if let Some(v) = template.get(key) {
                result.insert(key.to_owned(), v.clone());
            }
        }
        for (key, value) in agent_obj {
            if key != "template" && key != "params" {
                result.insert(key.clone(), value.clone());
            }
        }
        result.insert(
            "objective".to_owned(),
            Value::String(format!("{objective}{}", parameter_block(params))),
        );

        let mut ctx_parts: Vec<&str> = Vec::new();
        if let Some(s) = template.get("context").and_then(Value::as_str) {
            if !s.is_empty() {
                ctx_parts.push(s);
            }
        }
        if let Some(s) = agent_context {
            if !s.is_empty() {
                ctx_parts.push(s);
            }
        }
        let context = ctx_parts.join("\n\n");
        if !context.is_empty() {
            result.insert("context".to_owned(), Value::String(context));
        } else {
            result.remove("context");
        }
        expanded.push(Value::Object(result));
    }

    Ok(expanded)
}

const VALID_JSON_SCHEMA_TYPES: &[&str] = &[
    "array", "boolean", "integer", "null", "number", "object", "string",
];

fn is_nonneg_int(v: &Value) -> bool {
    if let Some(u) = v.as_u64() {
        let _ = u;
        return true;
    }
    if let Some(f) = v.as_f64() {
        return f.is_finite() && f >= 0.0 && f.fract() == 0.0;
    }
    false
}

/// Pure-Rust JSON Schema Draft 2020-12 meta-schema checker.
fn check_draft202012_schema(node: &Value) -> Result<(), String> {
    if node.is_boolean() {
        return Ok(());
    }
    let Some(obj) = node.as_object() else {
        return Err(format!(
            "{} is not of type 'object', 'boolean'",
            py_repr_value(node)
        ));
    };
    if let Some(t) = obj.get("type") {
        match t {
            Value::String(s) => {
                if !VALID_JSON_SCHEMA_TYPES.contains(&s.as_str()) {
                    return Err(format!(
                        "{} is not valid under any of the given schemas",
                        py_repr_value(t)
                    ));
                }
            }
            Value::Array(arr) => {
                if arr.is_empty() {
                    return Err("[] should be non-empty".to_owned());
                }
                let mut seen = HashSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(format!("{} is not of type 'string'", py_repr_value(item)));
                    };
                    if !VALID_JSON_SCHEMA_TYPES.contains(&s) || !seen.insert(s) {
                        return Err(format!(
                            "{} is not valid under any of the given schemas",
                            py_repr_value(t)
                        ));
                    }
                }
            }
            _ => {
                return Err(format!(
                    "{} is not valid under any of the given schemas",
                    py_repr_value(t)
                ));
            }
        }
    }
    if let Some(req) = obj.get("required") {
        let Some(arr) = req.as_array() else {
            return Err(format!("{} is not of type 'array'", py_repr_value(req)));
        };
        let mut seen = HashSet::new();
        for item in arr {
            let Some(s) = item.as_str() else {
                return Err(format!("{} is not of type 'string'", py_repr_value(item)));
            };
            if !seen.insert(s) {
                return Err(format!("{} has non-unique elements", py_repr_value(req)));
            }
        }
    }
    for map_kw in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
    ] {
        if let Some(val) = obj.get(map_kw) {
            let Some(map) = val.as_object() else {
                return Err(format!("{} is not of type 'object'", py_repr_value(val)));
            };
            for (k, sub) in map {
                if map_kw == "patternProperties" {
                    Regex::new(k)
                        .map_err(|e| format!("invalid regex in patternProperties: {e}"))?;
                }
                check_draft202012_schema(sub)?;
            }
        }
    }
    for sub_kw in [
        "additionalProperties",
        "items",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "propertyNames",
        "unevaluatedProperties",
        "unevaluatedItems",
    ] {
        if let Some(sub) = obj.get(sub_kw) {
            check_draft202012_schema(sub)?;
        }
    }
    for arr_kw in ["prefixItems", "allOf", "anyOf", "oneOf"] {
        if let Some(val) = obj.get(arr_kw) {
            let Some(arr) = val.as_array() else {
                return Err(format!("{} is not of type 'array'", py_repr_value(val)));
            };
            if arr.is_empty() {
                return Err("[] should be non-empty".to_owned());
            }
            for sub in arr {
                check_draft202012_schema(sub)?;
            }
        }
    }
    if let Some(dr) = obj.get("dependentRequired") {
        let Some(map) = dr.as_object() else {
            return Err(format!("{} is not of type 'object'", py_repr_value(dr)));
        };
        for arr_val in map.values() {
            let Some(arr) = arr_val.as_array() else {
                return Err(format!("{} is not of type 'array'", py_repr_value(arr_val)));
            };
            let mut seen = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(format!("{} is not of type 'string'", py_repr_value(item)));
                };
                if !seen.insert(s) {
                    return Err(format!(
                        "{} has non-unique elements",
                        py_repr_value(arr_val)
                    ));
                }
            }
        }
    }
    if let Some(e) = obj.get("enum") {
        if !e.is_array() {
            return Err(format!("{} is not of type 'array'", py_repr_value(e)));
        }
    }
    for num_kw in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        if let Some(v) = obj.get(num_kw) {
            if !v.is_number() {
                return Err(format!("{} is not of type 'number'", py_repr_value(v)));
            }
        }
    }
    if let Some(v) = obj.get("multipleOf") {
        let ok = v
            .as_f64()
            .map(|f| f.is_finite() && f > 0.0)
            .unwrap_or(false);
        if !ok {
            return Err(format!(
                "{} is less than or equal to the minimum of 0",
                py_repr_value(v)
            ));
        }
    }
    for int_kw in [
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "minProperties",
        "maxProperties",
        "minContains",
        "maxContains",
    ] {
        if let Some(v) = obj.get(int_kw) {
            if !is_nonneg_int(v) {
                return Err(format!("{} is not of type 'integer'", py_repr_value(v)));
            }
        }
    }
    for bool_kw in ["uniqueItems", "readOnly", "writeOnly", "deprecated"] {
        if let Some(v) = obj.get(bool_kw) {
            if !v.is_boolean() {
                return Err(format!("{} is not of type 'boolean'", py_repr_value(v)));
            }
        }
    }
    if let Some(p) = obj.get("pattern") {
        let Some(s) = p.as_str() else {
            return Err(format!("{} is not of type 'string'", py_repr_value(p)));
        };
        Regex::new(s).map_err(|e| format!("invalid regex in pattern: {e}"))?;
    }
    for str_kw in ["title", "description", "format", "$schema", "$comment"] {
        if let Some(v) = obj.get(str_kw) {
            if !v.is_string() {
                return Err(format!("{} is not of type 'string'", py_repr_value(v)));
            }
        }
    }
    Ok(())
}

/// Admit a model-supplied result schema: local, bounded, well-formed
/// (matches `lib/swarm/spawn_contracts.py:validate_output_schema`).
pub fn validate_output_schema(schema: &Value) -> Result<(), SpawnContractErr> {
    let Some(obj) = schema.as_object() else {
        return Err(reject(
            r#"output_schema must be a JSON Schema object whose top-level type is "object"."#,
            r#"Pass output_schema like {"type": "object", "properties": {...}, "required": [...]}."#,
        ));
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(reject(
            r#"output_schema must be a JSON Schema object whose top-level type is "object"."#,
            r#"Pass output_schema like {"type": "object", "properties": {...}, "required": [...]}."#,
        ));
    }
    if py_default_json_dumps_len(schema) > OUTPUT_SCHEMA_MAX_CHARS {
        return Err(reject(
            format!("output_schema exceeds {OUTPUT_SCHEMA_MAX_CHARS} characters."),
            "Keep the schema to the fields the next decision needs; reference bulky material by path or artifact key.",
        ));
    }
    let mut pending: Vec<&Value> = vec![schema];
    while let Some(node) = pending.pop() {
        match node {
            Value::Object(map) => {
                if map.contains_key("$id")
                    || map.contains_key("$anchor")
                    || map.contains_key("$dynamicAnchor")
                {
                    return Err(reject(
                        "output_schema cannot declare $id, $anchor or $dynamicAnchor.",
                        r##"Remove resource identifiers; use local "#/$defs/..." references."##,
                    ));
                }
                for key in ["$ref", "$dynamicRef"] {
                    if let Some(val) = map.get(key) {
                        let ok = val.as_str().map(|s| s.starts_with("#/")).unwrap_or(false);
                        if !ok {
                            return Err(reject(
                                format!(
                                    r##"output_schema {key} must be a local "#/..." reference."##
                                ),
                                r##"Inline the definition or reference "#/$defs/<name>"."##,
                            ));
                        }
                    }
                }
                for v in map.values() {
                    pending.push(v);
                }
            }
            Value::Array(arr) => {
                for v in arr {
                    pending.push(v);
                }
            }
            _ => {}
        }
    }
    if let Err(err) = check_draft202012_schema(schema) {
        let msg: String = format!("output_schema is not a valid JSON Schema: {err}")
            .chars()
            .take(CONTRACT_ERROR_MAX_CHARS)
            .collect();
        return Err(reject(
            msg,
            "Fix the schema so it validates as JSON Schema draft 2020-12.",
        ));
    }
    Ok(())
}

/// Compact Unicode JSON preserving object key order.
pub fn canonical_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// Worker-facing result contract instruction for one validated schema.
pub fn output_contract_text(schema: &Value) -> String {
    format!(
        "Finish with exactly one JSON object and nothing else (no prose, no code fence) that validates against this JSON Schema: {}. Put evidence inside the object; store bulky material in files or store_artifact and reference it.",
        canonical_json(schema)
    )
}

fn json_pointer(path: &[String]) -> String {
    let escaped: Vec<String> = path
        .iter()
        .map(|part| part.replace('~', "~0").replace('/', "~1"))
        .collect();
    format!("/{}", escaped.join("/"))
}

fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let rest = reference.strip_prefix("#/")?;
    let mut cur = root;
    for raw_part in rest.split('/') {
        let part = raw_part.replace("~1", "/").replace("~0", "~");
        match cur {
            Value::Object(map) => cur = map.get(&part)?,
            Value::Array(arr) => {
                let idx: usize = part.parse().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn matches_json_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            if value.is_i64() || value.is_u64() {
                true
            } else if let Some(f) = value.as_f64() {
                f.is_finite() && f.fract() == 0.0
            } else {
                false
            }
        }
        _ => false,
    }
}

fn validate_instance(
    root: &Value,
    schema: &Value,
    value: &Value,
    path: &mut Vec<String>,
    depth: usize,
) -> Option<(Vec<String>, String)> {
    if depth > 64 {
        return None;
    }
    if let Some(b) = schema.as_bool() {
        return if b {
            None
        } else {
            Some((path.clone(), "False schema does not allow value".to_owned()))
        };
    }
    let obj = schema.as_object()?;

    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        if let Some(target) = resolve_local_ref(root, ref_str) {
            if let Some(err) = validate_instance(root, target, value, path, depth + 1) {
                return Some(err);
            }
        }
    }

    if let Some(t) = obj.get("type") {
        match t {
            Value::String(s) => {
                if !matches_json_type(value, s) {
                    return Some((
                        path.clone(),
                        format!("{} is not of type '{s}'", py_repr_value(value)),
                    ));
                }
            }
            Value::Array(types) => {
                let ok = types
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| matches_json_type(value, s));
                if !ok {
                    return Some((
                        path.clone(),
                        format!(
                            "{} is not of type {}",
                            py_repr_value(value),
                            py_repr_value(t)
                        ),
                    ));
                }
            }
            _ => {}
        }
    }

    if let Some(const_val) = obj.get("const") {
        if value != const_val {
            return Some((
                path.clone(),
                format!("{} was expected", py_repr_value(const_val)),
            ));
        }
    }

    if let Some(enum_arr) = obj.get("enum").and_then(Value::as_array) {
        if !enum_arr.contains(value) {
            return Some((
                path.clone(),
                format!(
                    "{} is not one of {}",
                    py_repr_value(value),
                    py_repr_value(&Value::Array(enum_arr.clone()))
                ),
            ));
        }
    }

    if let Some(s) = value.as_str() {
        let len = s.chars().count();
        if let Some(min_l) = obj.get("minLength").and_then(Value::as_u64) {
            if (len as u64) < min_l {
                return Some((
                    path.clone(),
                    format!("{} is too short", py_repr_value(value)),
                ));
            }
        }
        if let Some(max_l) = obj.get("maxLength").and_then(Value::as_u64) {
            if (len as u64) > max_l {
                return Some((
                    path.clone(),
                    format!("{} is too long", py_repr_value(value)),
                ));
            }
        }
        if let Some(pat) = obj.get("pattern").and_then(Value::as_str) {
            if let Ok(re) = Regex::new(pat) {
                if !re.is_match(s) {
                    return Some((
                        path.clone(),
                        format!("{} does not match '{pat}'", py_repr_value(value)),
                    ));
                }
            }
        }
    }

    if let Some(n) = value.as_f64() {
        if let Some(min_v) = obj.get("minimum").and_then(Value::as_f64) {
            if n < min_v {
                return Some((
                    path.clone(),
                    format!("{value} is less than the minimum of {min_v}"),
                ));
            }
        }
        if let Some(max_v) = obj.get("maximum").and_then(Value::as_f64) {
            if n > max_v {
                return Some((
                    path.clone(),
                    format!("{value} is greater than the maximum of {max_v}"),
                ));
            }
        }
        if let Some(ex_min) = obj.get("exclusiveMinimum").and_then(Value::as_f64) {
            if n <= ex_min {
                return Some((
                    path.clone(),
                    format!("{value} is less than or equal to the minimum of {ex_min}"),
                ));
            }
        }
        if let Some(ex_max) = obj.get("exclusiveMaximum").and_then(Value::as_f64) {
            if n >= ex_max {
                return Some((
                    path.clone(),
                    format!("{value} is greater than or equal to the maximum of {ex_max}"),
                ));
            }
        }
        if let Some(mult) = obj.get("multipleOf").and_then(Value::as_f64) {
            if mult > 0.0 {
                let quotient = n / mult;
                if (quotient - quotient.round()).abs() > 1e-9 {
                    return Some((path.clone(), format!("{value} is not a multiple of {mult}")));
                }
            }
        }
    }

    if let Some(arr) = value.as_array() {
        if let Some(min_i) = obj.get("minItems").and_then(Value::as_u64) {
            if (arr.len() as u64) < min_i {
                return Some((
                    path.clone(),
                    format!("{} is too short", py_repr_value(value)),
                ));
            }
        }
        if let Some(max_i) = obj.get("maxItems").and_then(Value::as_u64) {
            if (arr.len() as u64) > max_i {
                return Some((
                    path.clone(),
                    format!("{} is too long", py_repr_value(value)),
                ));
            }
        }
        if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            for i in 0..arr.len() {
                for j in (i + 1)..arr.len() {
                    if arr[i] == arr[j] {
                        return Some((
                            path.clone(),
                            format!("{} has non-unique elements", py_repr_value(value)),
                        ));
                    }
                }
            }
        }
        let mut prefix_len = 0usize;
        if let Some(prefix) = obj.get("prefixItems").and_then(Value::as_array) {
            prefix_len = prefix.len();
            for (idx, sub) in prefix.iter().enumerate() {
                if let Some(item) = arr.get(idx) {
                    path.push(idx.to_string());
                    let res = validate_instance(root, sub, item, path, depth + 1);
                    path.pop();
                    if res.is_some() {
                        return res;
                    }
                }
            }
        }
        if let Some(items_schema) = obj.get("items") {
            for (idx, item) in arr.iter().enumerate().skip(prefix_len) {
                path.push(idx.to_string());
                let res = validate_instance(root, items_schema, item, path, depth + 1);
                path.pop();
                if res.is_some() {
                    return res;
                }
            }
        }
        if let Some(contains_schema) = obj.get("contains") {
            let mut matched = 0u64;
            for (idx, item) in arr.iter().enumerate() {
                path.push(idx.to_string());
                let ok = validate_instance(root, contains_schema, item, path, depth + 1).is_none();
                path.pop();
                if ok {
                    matched += 1;
                }
            }
            let min_c = obj.get("minContains").and_then(Value::as_u64).unwrap_or(1);
            if matched < min_c {
                return Some((
                    path.clone(),
                    format!(
                        "{} does not contain items matching the given schema",
                        py_repr_value(value)
                    ),
                ));
            }
            if let Some(max_c) = obj.get("maxContains").and_then(Value::as_u64) {
                if matched > max_c {
                    return Some((
                        path.clone(),
                        format!("{} contains too many matching items", py_repr_value(value)),
                    ));
                }
            }
        }
    }

    if let Some(map) = value.as_object() {
        if let Some(req) = obj.get("required").and_then(Value::as_array) {
            for r in req {
                if let Some(key) = r.as_str() {
                    if !map.contains_key(key) {
                        return Some((path.clone(), format!("'{key}' is a required property")));
                    }
                }
            }
        }
        if let Some(min_p) = obj.get("minProperties").and_then(Value::as_u64) {
            if (map.len() as u64) < min_p {
                return Some((
                    path.clone(),
                    format!("{} does not have enough properties", py_repr_value(value)),
                ));
            }
        }
        if let Some(max_p) = obj.get("maxProperties").and_then(Value::as_u64) {
            if (map.len() as u64) > max_p {
                return Some((
                    path.clone(),
                    format!("{} has too many properties", py_repr_value(value)),
                ));
            }
        }
        if let Some(prop_names) = obj.get("propertyNames") {
            for k in map.keys() {
                if let Some(err) =
                    validate_instance(root, prop_names, &Value::String(k.clone()), path, depth + 1)
                {
                    return Some(err);
                }
            }
        }
        if let Some(dr) = obj.get("dependentRequired").and_then(Value::as_object) {
            for (k, reqs) in dr {
                if map.contains_key(k) {
                    if let Some(arr) = reqs.as_array() {
                        for r in arr {
                            if let Some(rk) = r.as_str() {
                                if !map.contains_key(rk) {
                                    return Some((
                                        path.clone(),
                                        format!("'{rk}' is a dependency of '{k}'"),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        let pat_props = obj.get("patternProperties").and_then(Value::as_object);
        let add_props = obj.get("additionalProperties");

        for (k, v) in map {
            let mut matched = false;
            if let Some(p_map) = props {
                if let Some(sub) = p_map.get(k) {
                    matched = true;
                    path.push(k.clone());
                    let res = validate_instance(root, sub, v, path, depth + 1);
                    path.pop();
                    if res.is_some() {
                        return res;
                    }
                }
            }
            if let Some(pp_map) = pat_props {
                for (pat, sub) in pp_map {
                    if let Ok(re) = Regex::new(pat) {
                        if re.is_match(k) {
                            matched = true;
                            path.push(k.clone());
                            let res = validate_instance(root, sub, v, path, depth + 1);
                            path.pop();
                            if res.is_some() {
                                return res;
                            }
                        }
                    }
                }
            }
            if !matched {
                if let Some(ap) = add_props {
                    if ap.as_bool() == Some(false) {
                        return Some((
                            path.clone(),
                            format!("Additional properties are not allowed ('{k}' was unexpected)"),
                        ));
                    }
                    if ap.is_object() {
                        path.push(k.clone());
                        let res = validate_instance(root, ap, v, path, depth + 1);
                        path.pop();
                        if res.is_some() {
                            return res;
                        }
                    }
                }
            }
        }
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            if let Some(err) = validate_instance(root, sub, value, path, depth + 1) {
                return Some(err);
            }
        }
    }
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        if !any_of
            .iter()
            .any(|sub| validate_instance(root, sub, value, path, depth + 1).is_none())
        {
            return Some((
                path.clone(),
                format!(
                    "{} is not valid under any of the given schemas",
                    py_repr_value(value)
                ),
            ));
        }
    }
    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let count = one_of
            .iter()
            .filter(|sub| validate_instance(root, sub, value, path, depth + 1).is_none())
            .count();
        if count != 1 {
            return Some((
                path.clone(),
                format!(
                    "{} is not valid under any of the given schemas",
                    py_repr_value(value)
                ),
            ));
        }
    }
    if let Some(not_sub) = obj.get("not") {
        if validate_instance(root, not_sub, value, path, depth + 1).is_none() {
            return Some((
                path.clone(),
                format!(
                    "{} should not be valid under 'not' schema",
                    py_repr_value(value)
                ),
            ));
        }
    }
    if let Some(if_sub) = obj.get("if") {
        if validate_instance(root, if_sub, value, path, depth + 1).is_none() {
            if let Some(then_sub) = obj.get("then") {
                if let Some(err) = validate_instance(root, then_sub, value, path, depth + 1) {
                    return Some(err);
                }
            }
        } else if let Some(else_sub) = obj.get("else") {
            if let Some(err) = validate_instance(root, else_sub, value, path, depth + 1) {
                return Some(err);
            }
        }
    }

    None
}

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Decode and validate a worker's final structured JSON answer
/// (matches `lib/swarm/spawn_contracts.py:parse_structured_answer`).
pub fn parse_structured_answer(text: &Value, schema: &Value) -> (Option<Value>, String) {
    let stripped = text.as_str().map(str::trim).unwrap_or("");
    let mut candidates: Vec<String> = vec![stripped.to_owned()];

    if let Ok(re) = Regex::new(r"(?is)```(?:json)?[ \t]*\n(.*?)```") {
        let fenced: Vec<String> = re
            .captures_iter(stripped)
            .filter_map(|cap| cap.get(1).map(|m| m.as_str().trim().to_owned()))
            .collect();
        if fenced.len() == 1 {
            candidates.push(fenced[0].clone());
        }
    }

    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if start < end {
            candidates.push(stripped[start..=end].to_owned());
        }
    }

    let mut value: Option<Value> = None;
    let mut decode_error = "no JSON object found in the final answer".to_owned();
    for candidate in &candidates {
        match serde_json::from_str::<Value>(candidate) {
            Err(err) => {
                decode_error = format!("invalid JSON: {err}");
            }
            Ok(decoded) => {
                if decoded.is_object() {
                    value = Some(decoded);
                    break;
                }
                decode_error = format!(
                    "the final answer must be a JSON object, not {}",
                    py_type_name(&decoded)
                );
            }
        }
    }

    let Some(obj_val) = value else {
        let err: String = format!("/: {decode_error}")
            .chars()
            .take(CONTRACT_ERROR_MAX_CHARS)
            .collect();
        return (None, err);
    };

    let mut path = Vec::new();
    if let Some((err_path, msg)) = validate_instance(schema, schema, &obj_val, &mut path, 0) {
        let err: String = format!("{}: {msg}", json_pointer(&err_path))
            .chars()
            .take(CONTRACT_ERROR_MAX_CHARS)
            .collect();
        return (None, err);
    }

    (Some(obj_val), String::new())
}

/// Narrow an inherited message tool schema to the worker view declared in
/// `contracts/swarm_messages_v1.json` (matches `lib/swarm/message_contract.py`).
pub fn worker_message_tool(tool: &Value, contract: &Value) -> Result<Value, String> {
    let fn_name = tool
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let view = contract
        .get("teamMessaging")
        .and_then(|tm| tm.get("toolViews"))
        .and_then(|tv| tv.get(fn_name));
    let Some(view) = view else {
        return Ok(tool.clone());
    };

    let mut scoped = tool.clone();
    let function = scoped
        .get_mut("function")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "tool missing function object".to_owned())?;
    if let Some(desc) = view.get("description") {
        function.insert("description".to_owned(), desc.clone());
    }
    let parameters = function
        .get_mut("parameters")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "tool missing parameters object".to_owned())?;

    let allowed: HashSet<String> = view
        .get("fields")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let existing_required: Vec<String> = parameters
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if existing_required.iter().any(|r| !allowed.contains(r)) {
        return Err("Inherited message contract requires fields unavailable to workers".to_owned());
    }

    if let Some(props) = parameters.get("properties").and_then(Value::as_object) {
        let mut filtered = Map::new();
        for (k, v) in props {
            if allowed.contains(k) {
                filtered.insert(k.clone(), v.clone());
            }
        }
        parameters.insert("properties".to_owned(), Value::Object(filtered));
    }

    let mut merged_req: Vec<Value> = Vec::new();
    let mut seen_req: HashSet<String> = HashSet::new();
    for r in existing_required {
        if seen_req.insert(r.clone()) {
            merged_req.push(Value::String(r));
        }
    }
    if let Some(view_req) = view.get("required").and_then(Value::as_array) {
        for r in view_req.iter().filter_map(Value::as_str) {
            if seen_req.insert(r.to_owned()) {
                merged_req.push(Value::String(r.to_owned()));
            }
        }
    }
    parameters.insert("required".to_owned(), Value::Array(merged_req));

    if let Some(one_of) = parameters.get("oneOf").and_then(Value::as_array) {
        let branches: Vec<Value> = one_of
            .iter()
            .filter(|branch| {
                branch
                    .as_object()
                    .map(|b| {
                        b.get("required")
                            .and_then(Value::as_array)
                            .map(|reqs| {
                                reqs.iter()
                                    .filter_map(Value::as_str)
                                    .all(|r| allowed.contains(r))
                            })
                            .unwrap_or(true)
                    })
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if branches.is_empty() {
            return Err(
                "Inherited message contract has no worker-compatible target form".to_owned(),
            );
        }
        parameters.insert("oneOf".to_owned(), Value::Array(branches));
    }
    parameters.insert("additionalProperties".to_owned(), Value::Bool(false));
    Ok(scoped)
}

/// Narrow inherited execution/discovery contract documents for workers.
pub fn worker_message_contracts(documents: &Value, contract: &Value) -> Result<Value, String> {
    let Some(docs_obj) = documents.as_object() else {
        return Ok(documents.clone());
    };
    let mut scoped = docs_obj.clone();
    let Some(tool_views) = contract
        .get("teamMessaging")
        .and_then(|tm| tm.get("toolViews"))
        .and_then(Value::as_object)
    else {
        return Ok(Value::Object(scoped));
    };

    for name in tool_views.keys() {
        let Some(doc) = scoped.get(name).and_then(Value::as_object) else {
            continue;
        };
        if doc.get("name").and_then(Value::as_str) != Some(name.as_str()) {
            continue;
        }
        let Some(schema) = doc.get("arguments_schema") else {
            continue;
        };
        if !schema.is_object() {
            continue;
        }
        let synthetic = json!({
            "function": {
                "name": name,
                "parameters": schema,
            }
        });
        let narrowed = worker_message_tool(&synthetic, contract)?;
        let fn_obj = narrowed.get("function").and_then(Value::as_object);
        if let Some(f) = fn_obj {
            let mut next_doc = doc.clone();
            if let Some(p) = f.get("parameters") {
                next_doc.insert("arguments_schema".to_owned(), p.clone());
            }
            if let Some(d) = f.get("description") {
                next_doc.insert("description".to_owned(), d.clone());
            }
            scoped.insert(name.clone(), Value::Object(next_doc));
        }
    }
    Ok(Value::Object(scoped))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Exact Python `json.dumps([owner, tenant, conversation, run, agent], separators=(',', ':'))`
/// SHA-256 hex digest (`ensure_ascii=True`).
pub fn swarm_mailbox_key(
    owner: i64,
    tenant: &str,
    conversation: &str,
    run: &str,
    agent: &str,
) -> String {
    let encoded = format!(
        "[{},{},{},{},{}]",
        owner,
        crate::presentation::py_ascii_json_string(tenant),
        crate::presentation::py_ascii_json_string(conversation),
        crate::presentation::py_ascii_json_string(run),
        crate::presentation::py_ascii_json_string(agent),
    );
    sha256_hex(encoded.as_bytes())
}

/// Owner-first run result record key (`owner:sha256(run):sha256(agent)`).
pub fn swarm_run_result_key(owner: i64, run: &str, agent: &str) -> String {
    format!(
        "{}:{}:{}",
        owner,
        sha256_hex(run.as_bytes()),
        sha256_hex(agent.as_bytes())
    )
}

/// Project checkpoint evidence identically for archival and verification.
pub fn swarm_archive_result(
    result: &Map<String, Value>,
    rounds_used: Option<i64>,
) -> Map<String, Value> {
    let mut value = Map::new();
    for &name in SWARM_RUN_RESULT_FIELDS {
        if let Some(v) = result.get(name) {
            value.insert(name.to_owned(), v.clone());
        }
    }
    if let Some(r) = rounds_used {
        if r != 0 || value.contains_key("rounds_used") {
            value.insert("rounds_used".to_owned(), json!(r));
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_templates_and_formats_sorted_params() {
        let templates = json!({
            "audit": {
                "objective": "Audit module.",
                "context": "Root: /repo",
                "role": "researcher",
                "tools": ["read_files"]
            }
        });
        let agents = vec![json!({
            "id": "a",
            "template": "audit",
            "params": {"scope": {"b": 1, "a": "中"}, "flags": [true, null]}
        })];
        let out = expand_agent_templates(&templates, &agents).unwrap();
        let obj = out[0]["objective"].as_str().unwrap();
        assert!(obj
            .ends_with("## Parameters\n- flags: [true, null]\n- scope: {\"a\": \"中\", \"b\": 1}"));
    }

    #[test]
    fn parses_and_validates_structured_answer() {
        let schema = json!({
            "type": "object",
            "properties": {
                "verdict": {"type": "string", "enum": ["pass", "fail"]},
                "evidence": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["verdict", "evidence"],
            "additionalProperties": false
        });
        validate_output_schema(&schema).unwrap();
        let (val, err) = parse_structured_answer(
            &json!("```json\n{\"verdict\": \"pass\", \"evidence\": [\"a.py\"]}\n```"),
            &schema,
        );
        assert!(err.is_empty());
        assert_eq!(val.unwrap()["verdict"], "pass");

        let (v2, e2) = parse_structured_answer(
            &json!("{\"verdict\": \"pass\", \"evidence\": [1]}"),
            &schema,
        );
        assert!(v2.is_none());
        assert!(e2.starts_with("/evidence/0: 1 is not of type 'string'"));
    }
}
