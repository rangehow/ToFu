//! Gateway schemas, provider-compatible schema normalization (root object
//! projection + Kimi MFJS distribution), wire preflight sanitization,
//! annotation stripping, and budget-fit ranking.
//!
//! Mirrors the schema & wire-preflight half of `packages/tofu-core-rs/src/tools_catalog`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::tools_catalog::background_guidance::project_background_tool_guidance;
use crate::tools_catalog::contracts::{
    decoded_result_description, encode_decoded_result_schema, tool_schema_name,
};
use crate::tools_catalog::json_exact::dump_python_json;
use crate::tools_catalog::moonshot_schema::{mfjs_schema_error, project_mfjs_schema};
use crate::tools_catalog::wire_schema::canonicalize_tool_definition;

pub const SEARCH_TOOLS_NAME: &str = "search_tools";
pub const EXECUTE_NAME: &str = "execute";
pub const EXECUTE_TOOLS_NAME: &str = "execute_tools";
pub const EXECUTE_PROGRAM_NAME: &str = "execute_program";
pub const LOCAL_TOOL_SEARCH_MIN_FUNCTIONS: usize = 12;
pub const LOCAL_TOOL_SEARCH_DEFAULT_LIMIT: usize = 8;
pub const LOCAL_TOOL_SEARCH_MAX_LIMIT: usize = 20;
pub const LOCAL_TOOL_SEARCH_MAX_QUERY_CHARS: usize = 512;
pub const LOCAL_TOOL_SEARCH_MAX_NAMESPACE_CHARS: usize = 128;
pub const LOCAL_TOOL_SEARCH_MAX_CURSOR_CHARS: usize = 128;
pub const LOCAL_TOOL_SEARCH_MAX_RESULT_CHARS: usize = 24_000;

const PROGRAM_EXECUTION_SCOPE: &str =
    "Same permissions/approvals. No imports/timers/files/processes/network; external effects use tools.*. ";

const SCHEMA_ANNOTATION_KEYS: &[&str] =
    &["$comment", "description", "example", "examples", "title"];
const SCHEMA_MAP_OF_SCHEMAS_KEYS: &[&str] = &[
    "$defs",
    "definitions",
    "dependentSchemas",
    "patternProperties",
    "properties",
];
const SCHEMA_LIST_OF_SCHEMAS_KEYS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems"];
const SCHEMA_SINGLE_SCHEMA_KEYS: &[&str] = &[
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
const JSON_SCHEMA_INSTANCE_TYPES: &[&str] = &[
    "array", "boolean", "integer", "null", "number", "object", "string",
];

pub fn is_execution_gateway_name(name: &str) -> bool {
    matches!(
        name,
        EXECUTE_NAME | EXECUTE_TOOLS_NAME | EXECUTE_PROGRAM_NAME
    )
}

pub fn is_gateway_tool_name(name: &str) -> bool {
    name == SEARCH_TOOLS_NAME || is_execution_gateway_name(name)
}

pub fn is_background_tool_name(name: &str) -> bool {
    matches!(name, "poll" | "kill")
}

pub fn search_tools_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": SEARCH_TOOLS_NAME,
            "description": "Discover hidden tools. Pass namespace alone (e.g. MCP server) first for a compact full tool-name list, then describe (comma-separated names) for exact TS signatures & arg notes, or query for BM25 search. Or call catalog.search(...) inside execute.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": LOCAL_TOOL_SEARCH_MAX_QUERY_CHARS,
                    },
                    "namespace": {
                        "type": "string",
                        "maxLength": LOCAL_TOOL_SEARCH_MAX_NAMESPACE_CHARS,
                        "description": "Namespace or MCP server (<server>, mcp__<server>, mcp).",
                    },
                    "describe": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": LOCAL_TOOL_SEARCH_MAX_QUERY_CHARS,
                        "description": "Exact or comma-separated tool names.",
                    },
                    "names": {
                        "type": "array",
                        "items": {"type": "string"},
                        "maxItems": LOCAL_TOOL_SEARCH_MAX_LIMIT,
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": LOCAL_TOOL_SEARCH_MAX_LIMIT,
                        "default": LOCAL_TOOL_SEARCH_DEFAULT_LIMIT,
                    },
                    "cursor": {
                        "type": "string",
                        "maxLength": LOCAL_TOOL_SEARCH_MAX_CURSOR_CHARS,
                    },
                    "detail": {
                        "type": "string",
                        "enum": ["compact", "full"],
                        "default": "compact",
                    },
                    "include_schema": {
                        "type": "boolean",
                    },
                },
                "additionalProperties": false,
            },
        },
    })
}

pub fn execute_tools_schema(include_program: bool) -> Value {
    let description = if include_program {
        format!(
            "{PROGRAM_EXECUTION_SCOPE}Run task-available tools. calls batches independent work; program is an async JavaScript function body for data-dependent work and compact results. Use standard JS: await, destructuring, try/catch, loops, map/filter/reduce. await tools.invoke(name,args) returns decoded complete JSON or text. Large JSON integers are BigInt; use String() for JSON serialization. await tools.call(name,args) returns a receipt; await tools.value(receipt) decodes it. Failed/incomplete evidence stops for model judgment. Promise.all schedules sibling calls as a parallel batch; await tools.callMany(calls,execution) and await tools.parallel(calls) return receipts. catalog.search({{query,namespace?,limit?,cursor?}}) finds schemas without executing tools. tools.observe(reason,data) ends the whole program for model judgment, including through try/catch/finally. Return only needed evidence. Direct calls suit steps needing model judgment. Use exact task names/schemas; search_tools is optional. Choose one lane per action and continue from evidence without repeating effects. Source 32 KiB, 16 child calls, result 1 MiB."
        )
    } else {
        "Run independent calls with known JSON arguments using execution=parallel. Use direct tools for single actions. Sequential preserves order: inspect prior results before dependent calls. Find exact schemas with search_tools. Never repeat direct calls here. Permissions/approvals apply.".to_string()
    };

    let mut properties = Map::new();
    properties.insert(
        "calls".into(),
        json!({
            "type": "array",
            "maxItems": 16,
            "description": "Tool calls. Use a task-executable exact name and arguments that match its schema; search_tools is optional.",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "arguments": {"type": "object"},
                    "call_id": {"type": "string"},
                },
                "required": ["name", "arguments"],
                "additionalProperties": false,
            },
        }),
    );
    properties.insert(
        "execution".into(),
        json!({
            "type": "string",
            "enum": ["auto", "sequential", "parallel"],
            "default": "auto",
        }),
    );
    if include_program {
        properties.insert(
            "program".into(),
            json!({
                "type": "string",
                "description": "Async JavaScript function body. Await tool results, process them locally, then return compact evidence or tools.observe. Example: const rows=await tools.invoke(name,args); return rows.filter(r=>r.score>threshold).map(r=>r.id);",
            }),
        );
    }

    json!({
        "type": "function",
        "function": {
            "name": EXECUTE_TOOLS_NAME,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": Value::Object(properties),
                "additionalProperties": false,
            },
        },
    })
}

pub fn execute_program_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": EXECUTE_PROGRAM_NAME,
            "description": format!(
                "{PROGRAM_EXECUTION_SCOPE}Async JS body, no wrapper; return, not console.log. Example: return {{sum:1+2+3}}; await tools.invoke(name,args) runs NEW calls and stops on failure; Promise.all batches. await tools.call(name,args) returns a receipt: check .status, then await tools.value(receipt). programInput is metadata, NOT a global; paste programInput.read. tools.result(name,args) or tools.result({{ref}}): retained decoded data only; unavailable hands off. tools.inputs({{name,offset:0,limit:16}}): {{inputs,total,nextOffset}}; check inputs.length before inputs[i].ref. Empty page is not empty source. Use input_ refs; artifactRef needs read_tool_artifact. jsonType=type, not coverage. tools.keep(value): computed JSON only. tools.observe(reason,data): unresolved judgment; stops with no resume. tools.parseJSON(text) preserves BigInt; serialize with String(). Never replay completed actions. 32KiB code;16 calls/reads/queries/keeps each;1MiB inputs."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "minLength": 1,
                    },
                },
                "required": ["code"],
                "additionalProperties": false,
            },
        },
    })
}

/// Shown with a requested MCP inventory when execute supports programs.
pub const MCP_PROGRAM_GUIDE: &str = "Account access can vary across listed tools. Check the governing source, scope and exceptions before acting. In execute JS, tools.inputs() lists earlier snapshots and tools.status() summarizes attempts. For a batch, tools.plan([{name,arguments}]) and tools.reconcile() check exact calls. Verify actual results before reporting totals.";

/// Full JavaScript Programmatic Tool Calling (PTC) host API manual, disclosed
/// on demand (e.g., via `search_tools` / explicit PTC disclosure) rather than
/// eagerly pasted into every Turn's Round-0 wire `execute` tool description.
pub const PTC_PROGRAM_MANUAL: &str = "In JavaScript, no imports/timers/files/processes/network; external effects use tools.*. Only what you return enters context, so filter/join/count in JS (never console.log). Discovery inside JS: await catalog.search({namespace}) lists all tool names in an MCP server; await catalog.search(\"query\") or catalog.search({query, namespace}) returns compact TypeScript signatures; await catalog.search({describe: \"a, b\"}) or catalog.search([\"a\", \"b\"]) describes exact tools with arg notes. Invocation: await tools.invoke(name, args) accepts exact or unambiguous short MCP tool names and stops the program on failure, even in try/catch. For optional independent lookups use const r=await tools.call(name,args); check r.status === 'ok' before await tools.value(r). Keep errors distinct from empty results. Verify prior effects before resuming; Promise.all([...]), tools.parallel(calls), and tools.callMany(calls, execution) batch sibling calls. Reuse historical data across programs in this turn with tools.inputs({name?,offset?,limit?}) then tools.result({ref}) or tools.result(name,args). tools.keep(value) freezes JSON and returns metadata with ref. Unavailable snapshots stop the program. Calls always run fresh. For independent actions tools.plan([{name,arguments}]) sets distinct expectations. tools.reconcile() compares them with observed host receipts, including missing, failed, repeated and unknown. tools.status() groups retained observations by operation. tools.status(name,args) checks one binding. Incomplete sources and errors use zero-based child indexes. Confirmed means tool success only. Verify business outcomes separately. tools.observe(reason, data) (ends program), tools.parseJSON(text) (BigInt-safe). programInput is metadata, NOT a global. Limits: 32 KiB source, 16 calls/searches/keeps, 1 MiB result. Not a shell executor.";

pub fn execute_schema(include_program: bool) -> Value {
    let mut action = execute_tools_schema(false);
    if let Some(func) = action.get_mut("function").and_then(Value::as_object_mut) {
        func.insert("name".into(), Value::String(EXECUTE_NAME.into()));
        if let Some(props) = func
            .get_mut("parameters")
            .and_then(|p| p.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            props.remove("execution");
            props.insert(
                "input".into(),
                json!({
                    "type": "string",
                    "minLength": 1,
                    "description": if include_program {
                        "An async JS body or JSON batch. Filter locally. Derive totals from verified outcomes. Return JSON."
                    } else {
                        "Raw JSON batch {\"calls\":[...]}. Mutually exclusive with calls."
                    },
                }),
            );
        }
        let description = if include_program {
            "Use async JS input or calls. await catalog.search(q). await tools.invoke(name,args) stops on failure even in try/catch. Optional: const r=await tools.call(name,args); return r.status==='ok'?await tools.value(r):r.output. search_tools(query=\"execute\")"
        } else {
            "Run discovered or batched tools via `calls` (array of {name, arguments}) or `input` (raw JSON batch). Use search_tools to discover hidden tool schemas. Permissions and approvals apply."
        };
        func.insert("description".into(), Value::String(description.to_owned()));
    }
    action
}

pub fn gateway_tool_schemas(
    include_search: bool,
    include_execute: Option<bool>,
    include_program_action: bool,
) -> Vec<Value> {
    let inc_exec = include_execute.unwrap_or(include_search);
    let mut out = Vec::new();
    if include_search {
        out.push(search_tools_schema());
    }
    if inc_exec || include_program_action {
        out.push(execute_tools_schema(include_program_action));
    }
    out
}

pub fn tool_schema_fingerprint(tools: &[Value]) -> String {
    let serialized = dump_python_json(&Value::Array(tools.to_vec()), false, false);
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    hex::encode(hasher.finalize())
}

pub(crate) fn catalog_entries(catalog: &[Value]) -> impl Iterator<Item = (String, &Value)> {
    catalog.iter().filter_map(|tool| {
        let name = tool_schema_name(tool);
        (!name.is_empty()).then_some((name, tool))
    })
}

pub fn catalog_index(catalog: &[Value]) -> Map<String, Value> {
    let mut out = Map::new();
    for (name, tool) in catalog_entries(catalog) {
        out.entry(name).or_insert_with(|| tool.clone());
    }
    out
}

pub fn resolve_tool_search_backend(mode: &str) -> &'static str {
    if mode.trim().eq_ignore_ascii_case("off") {
        "full"
    } else {
        "local"
    }
}

pub fn preserve_background_wire_tools(tools: &[Value], authority_catalog: &[Value]) -> Vec<Value> {
    let mut controls_map: HashMap<String, Value> = HashMap::new();
    let mut controls_order: Vec<String> = Vec::new();
    for tool in authority_catalog {
        if !tool.is_object() {
            continue;
        }
        let name = tool_schema_name(tool);
        if is_background_tool_name(&name) {
            if !controls_map.contains_key(&name) {
                controls_order.push(name.clone());
            }
            controls_map.insert(name, tool.clone());
        }
    }
    let mut visible: Vec<Value> = Vec::with_capacity(tools.len() + controls_order.len());
    let mut seen: HashSet<String> = HashSet::new();
    for tool in tools {
        if !tool.is_object() {
            visible.push(tool.clone());
            continue;
        }
        let name = tool_schema_name(tool);
        if !is_background_tool_name(&name) {
            visible.push(tool.clone());
        } else if let Some(ctrl) = controls_map.get(&name) {
            if seen.insert(name) {
                visible.push(ctrl.clone());
            }
        }
    }
    for name in controls_order {
        if !seen.contains(&name) {
            if let Some(ctrl) = controls_map.get(&name) {
                visible.push(ctrl.clone());
            }
        }
    }
    project_background_tool_guidance(&visible, authority_catalog)
}

// ── Schema Type Utilities & Provider Normalization ───────────────────────

pub fn schema_type_names(value: &Value, path: &str) -> Result<Vec<String>, String> {
    let candidates: Vec<&Value> = match value {
        Value::String(_) => vec![value],
        Value::Array(arr) if !arr.is_empty() => arr.iter().collect(),
        _ => {
            return Err(format!(
                "{path}.type must be a type name or non-empty type array"
            ));
        }
    };
    let mut names: Vec<String> = Vec::new();
    let mut invalid: Vec<String> = Vec::new();
    for cand in candidates {
        let Some(s) = cand.as_str() else {
            return Err(format!("{path}.type must contain only type names"));
        };
        if !JSON_SCHEMA_INSTANCE_TYPES.contains(&s) {
            invalid.push(s.to_string());
        } else if !names.iter().any(|existing| existing == s) {
            names.push(s.to_string());
        }
    }
    if !invalid.is_empty() {
        return Err(format!(
            "{path}.type contains unknown names: {}",
            invalid.join(", ")
        ));
    }
    Ok(names)
}

pub fn intersect_schema_types(parent_types: &[String], branch_types: &[String]) -> Vec<String> {
    let parent: HashSet<&str> = parent_types.iter().map(String::as_str).collect();
    let branch: HashSet<&str> = branch_types.iter().map(String::as_str).collect();
    let mut result: Vec<String> = ["null", "boolean", "object", "array", "string"]
        .iter()
        .filter(|&&n| parent.contains(n) && branch.contains(n))
        .map(|&n| n.to_string())
        .collect();
    let parent_num = parent.contains("number");
    let branch_num = branch.contains("number");
    let parent_int = parent_num || parent.contains("integer");
    let branch_int = branch_num || branch.contains("integer");
    if parent_num && branch_num {
        result.push("number".to_string());
    } else if parent_int && branch_int {
        result.push("integer".to_string());
    }
    result
}

fn schema_allows_object(schema: &Map<String, Value>, path: &str) -> Result<bool, String> {
    let Some(t) = schema.get("type") else {
        return Ok(true);
    };
    let names = schema_type_names(t, path)?;
    Ok(names.iter().any(|n| n == "object"))
}

pub fn project_moonshot_root_object(
    schema: &Map<String, Value>,
    path: &str,
) -> (Value, Vec<String>, String, bool) {
    match schema_allows_object(schema, path) {
        Err(err) => return (Value::Object(schema.clone()), Vec::new(), err, true),
        Ok(false) => {
            return (
                Value::Object(schema.clone()),
                Vec::new(),
                format!("{path}.type must allow object for tool arguments"),
                true,
            );
        }
        Ok(true) => {}
    }

    let combinators: Vec<&str> = ["anyOf", "oneOf", "allOf"]
        .iter()
        .copied()
        .filter(|k| schema.contains_key(*k))
        .collect();

    if combinators.len() > 1 {
        let mut projected = Map::new();
        projected.insert("type".into(), Value::String("object".into()));
        for (k, v) in schema {
            if k != "type" && !combinators.contains(&k.as_str()) {
                projected.insert(k.clone(), v.clone());
            }
        }
        let repairs = combinators.iter().map(|k| format!("{path}.{k}")).collect();
        return (Value::Object(projected), repairs, String::new(), false);
    }

    if combinators.is_empty() {
        if schema.get("type").and_then(Value::as_str) == Some("object") {
            return (
                Value::Object(schema.clone()),
                Vec::new(),
                String::new(),
                true,
            );
        }
        let mut projected = Map::new();
        projected.insert("type".into(), Value::String("object".into()));
        for (k, v) in schema {
            if k != "type" {
                projected.insert(k.clone(), v.clone());
            }
        }
        return (
            Value::Object(projected),
            vec![path.to_string()],
            String::new(),
            false,
        );
    }

    let combinator = combinators[0];
    let Some(branches) = schema.get(combinator).and_then(Value::as_array) else {
        return (
            Value::Object(schema.clone()),
            Vec::new(),
            format!("{path}.{combinator} must be a non-empty schema array"),
            true,
        );
    };
    if branches.is_empty() {
        return (
            Value::Object(schema.clone()),
            Vec::new(),
            format!("{path}.{combinator} must be a non-empty schema array"),
            true,
        );
    }

    let mut viable: Vec<Map<String, Value>> = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        let branch_path = format!("{path}.{combinator}[{index}]");
        if branch == &Value::Bool(false) {
            if combinator == "allOf" {
                let mut projected = Map::new();
                projected.insert("type".into(), Value::String("object".into()));
                for (k, v) in schema {
                    if k != "type" && k != combinator {
                        projected.insert(k.clone(), v.clone());
                    }
                }
                return (
                    Value::Object(projected),
                    vec![format!("{path}.{combinator}")],
                    String::new(),
                    false,
                );
            }
            continue;
        }
        if branch == &Value::Bool(true) {
            viable.push(Map::new());
            continue;
        }
        let Some(bm) = branch.as_object() else {
            return (
                Value::Object(schema.clone()),
                Vec::new(),
                format!("{branch_path} must be an object schema"),
                true,
            );
        };
        let allows = match schema_allows_object(bm, &branch_path) {
            Ok(b) => b,
            Err(err) => return (Value::Object(schema.clone()), Vec::new(), err, true),
        };
        if combinator == "allOf" && !allows {
            return (
                Value::Object(schema.clone()),
                Vec::new(),
                format!("{branch_path}.type is incompatible with object arguments"),
                true,
            );
        }
        if allows {
            viable.push(bm.clone());
        }
    }
    if viable.is_empty() {
        return (
            Value::Object(schema.clone()),
            Vec::new(),
            format!("{path}.{combinator} has no object-compatible branch"),
            true,
        );
    }

    let parent_properties = schema.get("properties");
    if let Some(pp) = parent_properties {
        if !pp.is_null() && !pp.is_object() {
            return (
                Value::Object(schema.clone()),
                Vec::new(),
                format!("{path}.properties must be an object"),
                true,
            );
        }
    }
    let mut merged_properties: Map<String, Value> = parent_properties
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut cand_order: Vec<String> = Vec::new();
    let mut branch_cands: HashMap<String, Vec<Value>> = HashMap::new();
    let mut branch_presence: HashMap<String, usize> = HashMap::new();

    for (index, branch) in viable.iter().enumerate() {
        if let Some(props) = branch.get("properties") {
            if !props.is_null() {
                let Some(pm) = props.as_object() else {
                    return (
                        Value::Object(schema.clone()),
                        Vec::new(),
                        format!("{path}.{combinator}[{index}].properties must be an object"),
                        true,
                    );
                };
                for (name, child) in pm {
                    if !merged_properties.contains_key(name) {
                        if !branch_cands.contains_key(name) {
                            cand_order.push(name.clone());
                        }
                        branch_cands
                            .entry(name.clone())
                            .or_default()
                            .push(child.clone());
                        *branch_presence.entry(name.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    for name in cand_order {
        let candidates = &branch_cands[&name];
        let mut unique: Vec<Value> = Vec::new();
        for cand in candidates {
            if !unique.iter().any(|prev| prev == cand) {
                unique.push(cand.clone());
            }
        }
        if combinator == "anyOf" || combinator == "oneOf" {
            if branch_presence[&name] < viable.len() {
                merged_properties.insert(name, Value::Object(Map::new()));
            } else if unique.len() > 1 {
                merged_properties.insert(name, json!({"anyOf": unique}));
            } else if let Some(first) = unique.into_iter().next() {
                merged_properties.insert(name, first);
            }
        } else if let Some(first) = unique.into_iter().next() {
            merged_properties.insert(name, first);
        }
    }

    let parent_required: Vec<Value> = schema
        .get("required")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let branch_required: Vec<Vec<Value>> = viable
        .iter()
        .map(|b| {
            b.get("required")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .collect();

    let mut merged_required: Vec<Value> = Vec::new();
    let push_unique = |list: &mut Vec<Value>, item: &Value| {
        if !list.iter().any(|x| x == item) {
            list.push(item.clone());
        }
    };
    for req in &parent_required {
        push_unique(&mut merged_required, req);
    }
    if combinator == "allOf" {
        for names in &branch_required {
            for name in names {
                push_unique(&mut merged_required, name);
            }
        }
    } else {
        for names in &branch_required {
            for name in names {
                if branch_required
                    .iter()
                    .all(|other| other.iter().any(|x| x == name))
                {
                    push_unique(&mut merged_required, name);
                }
            }
        }
    }

    let mut projected = Map::new();
    projected.insert("type".into(), Value::String("object".into()));
    for (k, v) in schema {
        if !matches!(k.as_str(), "type" | "properties" | "required") && k != combinator {
            projected.insert(k.clone(), v.clone());
        }
    }
    if !merged_properties.is_empty() || parent_properties.is_some_and(|p| !p.is_null()) {
        projected.insert("properties".into(), Value::Object(merged_properties));
    }
    if !merged_required.is_empty() {
        projected.insert("required".into(), Value::Array(merged_required));
    }
    if !schema.contains_key("additionalProperties")
        && viable
            .iter()
            .all(|b| b.get("additionalProperties") == Some(&Value::Bool(false)))
    {
        projected.insert("additionalProperties".into(), Value::Bool(false));
    }
    (
        Value::Object(projected),
        vec![format!("{path}.{combinator}")],
        String::new(),
        false,
    )
}

pub fn normalize_provider_schema_anyof_types(
    schema: &Map<String, Value>,
    path: &str,
) -> (Value, Vec<String>, String, bool) {
    let mut result = schema.clone();
    let mut changed = false;
    let mut repairs: Vec<String> = Vec::new();

    if result.contains_key("allOf") {
        if result.contains_key("anyOf") || result.contains_key("oneOf") {
            result.remove("allOf");
            changed = true;
            repairs.push(format!("{path}.allOf"));
        } else {
            let Some(all_of) = result.get("allOf").and_then(Value::as_array).cloned() else {
                return (
                    Value::Object(schema.clone()),
                    Vec::new(),
                    format!("{path}.allOf must be a non-empty schema array"),
                    true,
                );
            };
            if all_of.is_empty() {
                return (
                    Value::Object(schema.clone()),
                    Vec::new(),
                    format!("{path}.allOf must be a non-empty schema array"),
                    true,
                );
            }
            let mut merged = result.clone();
            merged.remove("allOf");
            let base_without_allof = merged.clone();
            for (index, branch) in all_of.iter().enumerate() {
                if branch == &Value::Bool(true) {
                    continue;
                }
                if branch == &Value::Bool(false) {
                    merged = base_without_allof;
                    break;
                }
                let Some(bm) = branch.as_object() else {
                    return (
                        Value::Object(schema.clone()),
                        Vec::new(),
                        format!("{path}.allOf[{index}] must be an object schema"),
                        true,
                    );
                };
                for (key, value) in bm {
                    let Some(current) = merged.get(key).cloned() else {
                        merged.insert(key.clone(), value.clone());
                        continue;
                    };
                    if &current == value {
                        continue;
                    }
                    if key == "required" {
                        if let (Some(c_arr), Some(v_arr)) = (current.as_array(), value.as_array()) {
                            let mut combined = c_arr.clone();
                            for item in v_arr {
                                if !combined.iter().any(|x| x == item) {
                                    combined.push(item.clone());
                                }
                            }
                            merged.insert(key.clone(), Value::Array(combined));
                        }
                    } else if key == "properties" {
                        if let (Some(c_obj), Some(v_obj)) = (current.as_object(), value.as_object())
                        {
                            let mut combined = c_obj.clone();
                            for (name, child) in v_obj {
                                combined
                                    .entry(name.clone())
                                    .or_insert_with(|| child.clone());
                            }
                            merged.insert(key.clone(), Value::Object(combined));
                        }
                    } else if key == "type" {
                        let left = match schema_type_names(&current, path) {
                            Ok(t) => t,
                            Err(err) => {
                                return (Value::Object(schema.clone()), repairs, err, true);
                            }
                        };
                        let right = match schema_type_names(value, path) {
                            Ok(t) => t,
                            Err(err) => {
                                return (Value::Object(schema.clone()), repairs, err, true);
                            }
                        };
                        let inter = intersect_schema_types(&left, &right);
                        if inter.is_empty() {
                            return (
                                Value::Object(schema.clone()),
                                repairs,
                                format!("{path}.allOf has incompatible type constraints"),
                                true,
                            );
                        }
                        let new_t = if inter.len() == 1 {
                            Value::String(inter[0].clone())
                        } else {
                            Value::Array(inter.into_iter().map(Value::String).collect())
                        };
                        merged.insert(key.clone(), new_t);
                    } else if key == "additionalProperties"
                        && (current == Value::Bool(false) || value == &Value::Bool(false))
                    {
                        merged.insert(key.clone(), Value::Bool(false));
                    }
                }
            }
            result = merged;
            changed = true;
            repairs.push(format!("{path}.allOf"));
        }
    }

    if result.contains_key("oneOf") {
        if result.contains_key("anyOf") {
            result.remove("oneOf");
        } else {
            let valid = result
                .get("oneOf")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if !valid {
                return (
                    Value::Object(schema.clone()),
                    Vec::new(),
                    format!("{path}.oneOf must be a non-empty schema array"),
                    true,
                );
            }
            let mut renamed = Map::with_capacity(result.len());
            for (k, v) in result {
                let target_k = if k == "oneOf" { "anyOf".to_string() } else { k };
                renamed.insert(target_k, v);
            }
            result = renamed;
        }
        changed = true;
        repairs.push(format!("{path}.oneOf"));
    }

    if let Some(constant) = result.remove("const") {
        match &constant {
            Value::String(_) | Value::Number(_) => {
                result
                    .entry("enum".to_string())
                    .or_insert_with(|| Value::Array(vec![constant]));
            }
            Value::Bool(_) => {
                result
                    .entry("type".to_string())
                    .or_insert_with(|| Value::String("boolean".into()));
            }
            Value::Null => {
                result
                    .entry("type".to_string())
                    .or_insert_with(|| Value::String("null".into()));
            }
            Value::Object(_) => {
                result
                    .entry("type".to_string())
                    .or_insert_with(|| Value::String("object".into()));
            }
            Value::Array(_) => {
                result
                    .entry("type".to_string())
                    .or_insert_with(|| Value::String("array".into()));
            }
        }
        changed = true;
        repairs.push(format!("{path}.const"));
    }

    if !result.contains_key("anyOf") {
        if let Some(raw_type) = result.get("type").filter(|v| v.is_array()) {
            let type_names = match schema_type_names(raw_type, path) {
                Ok(t) => t,
                Err(err) => return (Value::Object(schema.clone()), repairs, err, true),
            };
            result.remove("type");
            result.insert(
                "anyOf".into(),
                Value::Array(type_names.into_iter().map(|n| json!({"type": n})).collect()),
            );
            changed = true;
            repairs.push(format!("{path}.type"));
        }
    }

    if let Some(parent_type_val) = result
        .contains_key("anyOf")
        .then(|| result.get("type").cloned())
        .flatten()
    {
        let Some(any_of) = result.get("anyOf").and_then(Value::as_array).cloned() else {
            return (
                Value::Object(schema.clone()),
                Vec::new(),
                format!("{path}.anyOf must be a non-empty schema array"),
                true,
            );
        };
        if any_of.is_empty() {
            return (
                Value::Object(schema.clone()),
                Vec::new(),
                format!("{path}.anyOf must be a non-empty schema array"),
                true,
            );
        }
        let parent_types = match schema_type_names(&parent_type_val, path) {
            Ok(t) => t,
            Err(err) => return (Value::Object(schema.clone()), Vec::new(), err, true),
        };
        let mut normalized_branches: Vec<Value> = Vec::new();
        for (index, branch) in any_of.iter().enumerate() {
            let branch_path = format!("{path}.anyOf[{index}]");
            if branch == &Value::Bool(false) {
                continue;
            }
            if branch == &Value::Bool(true) {
                normalized_branches.push(json!({"type": parent_type_val}));
                continue;
            }
            let Some(bm) = branch.as_object() else {
                return (
                    Value::Object(schema.clone()),
                    Vec::new(),
                    format!("{branch_path} must be an object schema"),
                    true,
                );
            };
            if let Some(branch_type_val) = bm.get("type") {
                let branch_types = match schema_type_names(branch_type_val, &branch_path) {
                    Ok(t) => t,
                    Err(err) => return (Value::Object(schema.clone()), Vec::new(), err, true),
                };
                let inter = intersect_schema_types(&parent_types, &branch_types);
                if inter.is_empty() {
                    continue;
                }
                let norm_type = if inter.len() == 1 {
                    Value::String(inter[0].clone())
                } else {
                    Value::Array(inter.into_iter().map(Value::String).collect())
                };
                let mut nb = bm.clone();
                nb.insert("type".into(), norm_type);
                normalized_branches.push(Value::Object(nb));
            } else {
                let mut nb = Map::new();
                nb.insert("type".into(), parent_type_val.clone());
                for (k, v) in bm {
                    nb.insert(k.clone(), v.clone());
                }
                normalized_branches.push(Value::Object(nb));
            }
        }
        if normalized_branches.is_empty() {
            result.remove("anyOf");
            repairs.push(format!("{path}.anyOf"));
            return (Value::Object(result), repairs, String::new(), false);
        }
        result.remove("type");
        result.insert("anyOf".into(), Value::Array(normalized_branches));
        changed = true;
        repairs.push(path.to_string());
    }

    if let Some(any_of) = result.get("anyOf").and_then(Value::as_array).cloned() {
        let sibling_keys: Vec<&str> = ["properties", "required", "additionalProperties"]
            .iter()
            .copied()
            .filter(|k| result.contains_key(*k))
            .collect();
        let can_fold =
            !sibling_keys.is_empty() && !any_of.is_empty() && any_of.iter().all(Value::is_object);
        if can_fold {
            let parent_props = result.get("properties").and_then(Value::as_object).cloned();
            let parent_req = result.get("required").and_then(Value::as_array).cloned();
            let parent_add = result.get("additionalProperties").cloned();
            let mut folded: Vec<Value> = Vec::with_capacity(any_of.len());
            for branch in any_of {
                let Some(bm) = branch.as_object() else {
                    folded.push(branch);
                    continue;
                };
                if let Some(bt) = bm.get("type") {
                    let btypes = match schema_type_names(bt, path) {
                        Ok(t) => t,
                        Err(err) => return (Value::Object(schema.clone()), repairs, err, true),
                    };
                    if !btypes.iter().any(|n| n == "object") {
                        folded.push(branch);
                        continue;
                    }
                }
                let mut merged_branch = bm.clone();
                if let Some(ref pp) = parent_props {
                    if !pp.is_empty() {
                        let mut combined = pp.clone();
                        if let Some(bp) = merged_branch.get("properties").and_then(Value::as_object)
                        {
                            for (k, v) in bp {
                                combined.insert(k.clone(), v.clone());
                            }
                        }
                        merged_branch.insert("properties".into(), Value::Object(combined));
                    }
                }
                if let Some(ref pr) = parent_req {
                    if !pr.is_empty() {
                        let mut combined = pr.clone();
                        if let Some(br) = merged_branch.get("required").and_then(Value::as_array) {
                            for item in br {
                                if !combined.iter().any(|x| x == item) {
                                    combined.push(item.clone());
                                }
                            }
                        }
                        merged_branch.insert("required".into(), Value::Array(combined));
                    }
                }
                if parent_add == Some(Value::Bool(false)) {
                    merged_branch.insert("additionalProperties".into(), Value::Bool(false));
                } else if let Some(ref pa) = parent_add {
                    if !pa.is_null() && !merged_branch.contains_key("additionalProperties") {
                        merged_branch.insert("additionalProperties".into(), pa.clone());
                    }
                }
                folded.push(Value::Object(merged_branch));
            }
            for k in &sibling_keys {
                result.remove(*k);
            }
            result.insert("anyOf".into(), Value::Array(folded));
            changed = true;
            repairs.push(path.to_string());
        }
    }

    // Recurse into child schema containers
    for &key in SCHEMA_MAP_OF_SCHEMAS_KEYS {
        if let Some(Value::Object(children)) = result.get(key).cloned() {
            let mut norm_children = children.clone();
            let mut map_changed = false;
            for (name, child) in &children {
                let Some(cm) = child.as_object() else {
                    continue;
                };
                let (nc, cr, err, c_unchanged) =
                    normalize_provider_schema_anyof_types(cm, &format!("{path}.{key}.{name}"));
                if !err.is_empty() {
                    return (Value::Object(schema.clone()), repairs, err, true);
                }
                repairs.extend(cr);
                if !c_unchanged {
                    norm_children.insert(name.clone(), nc);
                    map_changed = true;
                }
            }
            if map_changed {
                result.insert(key.into(), Value::Object(norm_children));
                changed = true;
            }
        }
    }

    for &key in SCHEMA_LIST_OF_SCHEMAS_KEYS {
        if let Some(Value::Array(children)) = result.get(key).cloned() {
            let mut norm_children = children.clone();
            let mut arr_changed = false;
            for (index, child) in children.iter().enumerate() {
                let Some(cm) = child.as_object() else {
                    continue;
                };
                let (nc, cr, err, c_unchanged) =
                    normalize_provider_schema_anyof_types(cm, &format!("{path}.{key}[{index}]"));
                if !err.is_empty() {
                    return (Value::Object(schema.clone()), repairs, err, true);
                }
                repairs.extend(cr);
                if !c_unchanged {
                    norm_children[index] = nc;
                    arr_changed = true;
                }
            }
            if arr_changed {
                result.insert(key.into(), Value::Array(norm_children));
                changed = true;
            }
        }
    }

    for &key in SCHEMA_SINGLE_SCHEMA_KEYS {
        if let Some(child) = result.get(key).cloned() {
            if let Some(cm) = child.as_object() {
                let (nc, cr, err, c_unchanged) =
                    normalize_provider_schema_anyof_types(cm, &format!("{path}.{key}"));
                if !err.is_empty() {
                    return (Value::Object(schema.clone()), repairs, err, true);
                }
                repairs.extend(cr);
                if !c_unchanged {
                    result.insert(key.into(), nc);
                    changed = true;
                }
            } else if let Some(arr) = child.as_array() {
                let mut norm_arr = arr.clone();
                let mut arr_changed = false;
                for (index, item) in arr.iter().enumerate() {
                    let Some(im) = item.as_object() else {
                        continue;
                    };
                    let (ni, ir, err, i_unchanged) = normalize_provider_schema_anyof_types(
                        im,
                        &format!("{path}.{key}[{index}]"),
                    );
                    if !err.is_empty() {
                        return (Value::Object(schema.clone()), repairs, err, true);
                    }
                    repairs.extend(ir);
                    if !i_unchanged {
                        norm_arr[index] = ni;
                        arr_changed = true;
                    }
                }
                if arr_changed {
                    result.insert(key.into(), Value::Array(norm_arr));
                    changed = true;
                }
            }
        }
    }

    (Value::Object(result), repairs, String::new(), !changed)
}

pub fn normalize_provider_tool_schema(
    tool: &Value,
    kimi: bool,
) -> (Value, Vec<String>, String, bool) {
    let Some(tool_map) = tool.as_object() else {
        return (tool.clone(), Vec::new(), String::new(), true);
    };
    let (has_function, schema_key, parameters, path) =
        if let Some(func) = tool_map.get("function").and_then(Value::as_object) {
            (
                true,
                "parameters",
                func.get("parameters"),
                "$.function.parameters",
            )
        } else if let Some(inp) = tool_map.get("input_schema").filter(|v| !v.is_null()) {
            (false, "input_schema", Some(inp), "$.input_schema")
        } else {
            (
                false,
                "parameters",
                tool_map.get("parameters"),
                "$.parameters",
            )
        };

    let replace_params = |new_params: Value| -> Value {
        let mut norm_tool = tool_map.clone();
        if has_function {
            if let Some(mut norm_fn) = tool_map.get("function").and_then(Value::as_object).cloned()
            {
                norm_fn.insert(schema_key.into(), new_params);
                norm_tool.insert("function".into(), Value::Object(norm_fn));
            }
        } else {
            norm_tool.insert(schema_key.into(), new_params);
        }
        Value::Object(norm_tool)
    };

    if parameters.is_none_or(Value::is_null) && has_function {
        return (
            replace_params(json!({"type": "object", "properties": {}})),
            vec![path.to_string()],
            String::new(),
            false,
        );
    }
    if parameters == Some(&Value::Bool(true)) {
        return (
            replace_params(json!({"type": "object"})),
            vec![path.to_string()],
            String::new(),
            false,
        );
    }
    if parameters == Some(&Value::Bool(false)) {
        return (
            tool.clone(),
            Vec::new(),
            format!("{path} does not permit object tool arguments"),
            true,
        );
    }
    let Some(params_val) = parameters.filter(|v| v.is_object()) else {
        return (tool.clone(), Vec::new(), String::new(), true);
    };

    // Compile `$defs`/`definitions`/`$ref` inline through the single canonical
    // grammar-compatible schema compiler before root projection or MFJS.
    let inlined_val = crate::schema::inline_schema_defs(params_val);
    let defs_changed = &inlined_val != params_val;
    let Some(inlined_map) = inlined_val.as_object() else {
        return (tool.clone(), Vec::new(), String::new(), true);
    };

    let (root_val, mut repairs, err, root_unchanged) =
        project_moonshot_root_object(inlined_map, path);
    if defs_changed {
        repairs.insert(0, format!("{path}.$defs"));
    }
    if !err.is_empty() {
        return (tool.clone(), repairs, err, true);
    }
    let mut normalized = root_val;
    let mut unchanged = root_unchanged && !defs_changed;

    if kimi {
        let Some(norm_obj) = normalized.as_object() else {
            return (
                tool.clone(),
                repairs,
                format!("{path} must be an object schema"),
                true,
            );
        };
        let (nested_val, nested_repairs, nested_err, nested_unchanged) =
            normalize_provider_schema_anyof_types(norm_obj, path);
        repairs.extend(nested_repairs);
        if !nested_err.is_empty() {
            return (tool.clone(), repairs, nested_err, true);
        }
        normalized = nested_val;
        unchanged = unchanged && nested_unchanged;

        let proj = project_mfjs_schema(&normalized, path);
        repairs.extend(proj.repairs);
        if !proj.error.is_empty() {
            return (tool.clone(), repairs, proj.error, true);
        }
        let post_inlined = crate::schema::inline_schema_defs(&proj.schema);
        let post_changed = post_inlined != proj.schema;
        normalized = post_inlined;
        unchanged = unchanged && proj.unchanged && !post_changed;
    }

    if unchanged {
        return (tool.clone(), repairs, String::new(), true);
    }
    (replace_params(normalized), repairs, String::new(), false)
}

pub fn without_json_schema_annotations(schema: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (key, item) in schema {
        if SCHEMA_ANNOTATION_KEYS.contains(&key.as_str()) {
            continue;
        }
        if SCHEMA_MAP_OF_SCHEMAS_KEYS.contains(&key.as_str()) {
            if let Some(map) = item.as_object() {
                let mut child_out = Map::new();
                for (name, child) in map {
                    child_out.insert(
                        name.clone(),
                        match child.as_object() {
                            Some(cm) => without_json_schema_annotations(cm),
                            None => child.clone(),
                        },
                    );
                }
                out.insert(key.clone(), Value::Object(child_out));
                continue;
            }
        }
        if SCHEMA_LIST_OF_SCHEMAS_KEYS.contains(&key.as_str()) {
            if let Some(arr) = item.as_array() {
                let child_out: Vec<Value> = arr
                    .iter()
                    .map(|c| match c.as_object() {
                        Some(cm) => without_json_schema_annotations(cm),
                        None => c.clone(),
                    })
                    .collect();
                out.insert(key.clone(), Value::Array(child_out));
                continue;
            }
        }
        if SCHEMA_SINGLE_SCHEMA_KEYS.contains(&key.as_str()) {
            if let Some(cm) = item.as_object() {
                out.insert(key.clone(), without_json_schema_annotations(cm));
                continue;
            }
            if let Some(arr) = item.as_array() {
                let child_out: Vec<Value> = arr
                    .iter()
                    .map(|c| match c.as_object() {
                        Some(cm) => without_json_schema_annotations(cm),
                        None => c.clone(),
                    })
                    .collect();
                out.insert(key.clone(), Value::Array(child_out));
                continue;
            }
        }
        out.insert(key.clone(), item.clone());
    }
    Value::Object(out)
}

pub fn without_schema_annotations(value: &Value) -> Value {
    let Some(map) = value.as_object() else {
        return value.clone();
    };
    let mut out = map.clone();
    if let Some(func) = out.get_mut("function").and_then(Value::as_object_mut) {
        for &k in SCHEMA_ANNOTATION_KEYS {
            func.remove(k);
        }
        if let Some(params) = func.get("parameters").and_then(Value::as_object) {
            let stripped = without_json_schema_annotations(params);
            func.insert("parameters".into(), stripped);
        }
        return Value::Object(out);
    }
    for &k in SCHEMA_ANNOTATION_KEYS {
        out.remove(k);
    }
    for key in ["input_schema", "parameters"] {
        if let Some(schema) = out.get(key).and_then(Value::as_object) {
            let stripped = without_json_schema_annotations(schema);
            out.insert(key.into(), stripped);
        }
    }
    Value::Object(out)
}

pub fn required_property_error(
    schema: &Map<String, Value>,
    path: &str,
    inherited_properties: &HashSet<String>,
) -> String {
    if let Some(req) = schema.get("required") {
        if !req.is_null() {
            let Some(req_arr) = req.as_array() else {
                return format!("{path}.required must be an array of strings");
            };
            if req_arr.iter().any(|v| !v.is_string()) {
                return format!("{path}.required must be an array of strings");
            }
            let props = schema.get("properties").and_then(Value::as_object);
            let missing: Vec<&str> = req_arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| {
                    !props.is_some_and(|p| p.contains_key(*name))
                        && !inherited_properties.contains(*name)
                })
                .collect();
            if !missing.is_empty() {
                return format!(
                    "{path}.required references properties not declared at that level: {}",
                    missing.join(", ")
                );
            }
        }
    }

    let branch_inherited: HashSet<String> = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    let empty_set: HashSet<String> = HashSet::new();

    for &key in SCHEMA_MAP_OF_SCHEMAS_KEYS {
        if let Some(children) = schema.get(key).and_then(Value::as_object) {
            for (name, child) in children {
                if let Some(cm) = child.as_object() {
                    let err =
                        required_property_error(cm, &format!("{path}.{key}.{name}"), &empty_set);
                    if !err.is_empty() {
                        return err;
                    }
                }
            }
        }
    }
    for &key in SCHEMA_LIST_OF_SCHEMAS_KEYS {
        if let Some(children) = schema.get(key).and_then(Value::as_array) {
            for (index, child) in children.iter().enumerate() {
                if let Some(cm) = child.as_object() {
                    let err = required_property_error(
                        cm,
                        &format!("{path}.{key}[{index}]"),
                        &branch_inherited,
                    );
                    if !err.is_empty() {
                        return err;
                    }
                }
            }
        }
    }
    for &key in SCHEMA_SINGLE_SCHEMA_KEYS {
        if let Some(child) = schema.get(key) {
            if let Some(cm) = child.as_object() {
                let err = required_property_error(cm, &format!("{path}.{key}"), &empty_set);
                if !err.is_empty() {
                    return err;
                }
            } else if let Some(arr) = child.as_array() {
                for (index, item) in arr.iter().enumerate() {
                    if let Some(im) = item.as_object() {
                        let err = required_property_error(
                            im,
                            &format!("{path}.{key}[{index}]"),
                            &empty_set,
                        );
                        if !err.is_empty() {
                            return err;
                        }
                    }
                }
            }
        }
    }
    String::new()
}

pub fn moonshot_schema_shape_error(schema: &Map<String, Value>, path: &str, root: bool) -> String {
    if root {
        return mfjs_schema_error(&Value::Object(schema.clone()), path, true);
    }
    if let Some(raw_type) = schema.get("type") {
        if !raw_type.is_null() {
            if raw_type.is_array() {
                return format!("{path}.type must be one MFJS type string, not an array");
            }
            if let Err(err) = schema_type_names(raw_type, path) {
                return err;
            }
        }
    }
    if schema.contains_key("type") && schema.contains_key("anyOf") {
        return format!("{path}.type must be declared inside anyOf branches");
    }
    for unsupported in ["oneOf", "allOf", "const"] {
        if schema.contains_key(unsupported) {
            return format!("{path}.{unsupported} was not projected into MFJS");
        }
    }
    if let Some(any_of) = schema.get("anyOf") {
        if !any_of.is_null() {
            let Some(arr) = any_of.as_array() else {
                return format!("{path}.anyOf must be a non-empty schema array");
            };
            if arr.is_empty() {
                return format!("{path}.anyOf must be a non-empty schema array");
            }
            for (index, branch) in arr.iter().enumerate() {
                if !branch.is_object() {
                    return format!("{path}.anyOf[{index}] must be an object schema");
                }
            }
        }
    }
    for &key in SCHEMA_MAP_OF_SCHEMAS_KEYS {
        if let Some(children) = schema.get(key).and_then(Value::as_object) {
            for (name, child) in children {
                let Some(cm) = child.as_object() else {
                    return format!("{path}.{key}.{name} must be an object schema");
                };
                let err = moonshot_schema_shape_error(cm, &format!("{path}.{key}.{name}"), false);
                if !err.is_empty() {
                    return err;
                }
            }
        }
    }
    for &key in SCHEMA_LIST_OF_SCHEMAS_KEYS {
        if let Some(children) = schema.get(key).and_then(Value::as_array) {
            for (index, child) in children.iter().enumerate() {
                if let Some(cm) = child.as_object() {
                    let err =
                        moonshot_schema_shape_error(cm, &format!("{path}.{key}[{index}]"), false);
                    if !err.is_empty() {
                        return err;
                    }
                }
            }
        }
    }
    for &key in SCHEMA_SINGLE_SCHEMA_KEYS {
        if let Some(child) = schema.get(key) {
            if let Some(cm) = child.as_object() {
                let err = moonshot_schema_shape_error(cm, &format!("{path}.{key}"), false);
                if !err.is_empty() {
                    return err;
                }
            } else if let Some(arr) = child.as_array() {
                for (index, item) in arr.iter().enumerate() {
                    if let Some(im) = item.as_object() {
                        let err = moonshot_schema_shape_error(
                            im,
                            &format!("{path}.{key}[{index}]"),
                            false,
                        );
                        if !err.is_empty() {
                            return err;
                        }
                    }
                }
            }
        }
    }
    String::new()
}

pub fn wire_tool_schema_error(tool: &Value, kimi: bool) -> String {
    let Some(map) = tool.as_object() else {
        return String::new();
    };
    let (parameters, path) = if let Some(func) = map.get("function").and_then(Value::as_object) {
        (func.get("parameters"), "$.function.parameters")
    } else if let Some(inp) = map.get("input_schema").filter(|v| !v.is_null()) {
        (Some(inp), "$.input_schema")
    } else {
        (map.get("parameters"), "$.parameters")
    };
    let Some(params) = parameters.filter(|p| !p.is_null()) else {
        return String::new();
    };
    let Some(pm) = params.as_object() else {
        return format!("{path} must be an object schema");
    };
    if crate::schema::has_schema_defs_or_refs(params) {
        return format!("{path} contains unexpanded $defs/definitions/$ref");
    }
    let err = required_property_error(pm, path, &HashSet::new());
    if !err.is_empty() {
        return err;
    }
    if kimi {
        return moonshot_schema_shape_error(pm, path, true);
    }
    String::new()
}

pub fn source_wire_tool_schema_error(tool: &Value, kimi: bool) -> String {
    let Some(map) = tool.as_object() else {
        return String::new();
    };
    let (parameters, path) = if let Some(func) = map.get("function").and_then(Value::as_object) {
        (func.get("parameters"), "$.function.parameters")
    } else if let Some(inp) = map.get("input_schema").filter(|v| !v.is_null()) {
        (Some(inp), "$.input_schema")
    } else {
        (map.get("parameters"), "$.parameters")
    };
    if !kimi {
        if parameters.is_some_and(crate::schema::has_schema_defs_or_refs) {
            return String::new();
        }
        return wire_tool_schema_error(tool, false);
    }
    match parameters {
        None | Some(Value::Null) | Some(Value::Bool(true)) => String::new(),
        Some(Value::Bool(false)) => format!("{path} does not permit object tool arguments"),
        Some(Value::Object(_)) => String::new(),
        Some(_) => format!("{path} must be an object schema"),
    }
}

pub fn project_decoded_result_schema(tool: &Value) -> Value {
    let Some(map) = tool.as_object() else {
        return tool.clone();
    };
    let mut projected = map.clone();
    let declared = projected.remove("decoded_result_schema");
    if let Some(decl_val) = declared.filter(|v| !v.is_null()) {
        if let Some(func) = projected.get("function").and_then(Value::as_object) {
            if let Ok(serialized) = encode_decoded_result_schema(&decl_val) {
                let mut new_func = func.clone();
                let desc = func
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                new_func.insert(
                    "description".into(),
                    Value::String(decoded_result_description(desc, &serialized)),
                );
                projected.insert("function".into(), Value::Object(new_func));
            }
        }
    }
    Value::Object(projected)
}

fn python_value_type_label(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn make_isolation_event(tool_name: &str, stage: &str, reason_code: &str, detail: &str) -> Value {
    let name: String = if tool_name.is_empty() {
        "unknown tool".into()
    } else {
        tool_name.chars().take(160).collect()
    };
    let st: String = if stage.is_empty() {
        "wire_preflight".into()
    } else {
        stage.chars().take(80).collect()
    };
    let rc: String = if reason_code.is_empty() {
        "invalid_schema".into()
    } else {
        reason_code.chars().take(160).collect()
    };
    let det: String = detail.chars().take(400).collect();
    json!({
        "toolName": name,
        "stage": st,
        "reasonCode": rc,
        "detail": det,
        "action": "omitted",
    })
}

/// Sanitize a provider wire `tools` array in a single pass.
/// Returns `{changed, tools, offenders, repairedTypes, repairedSchemas, isolations}`.
pub fn sanitize_wire_tools(tools: &[Value], kimi: bool) -> Value {
    let source_validates_wire = !kimi;
    let mut offenders: Vec<String> = Vec::new();
    let mut repaired_types: Vec<String> = Vec::new();
    let mut repaired_schemas: Vec<String> = Vec::new();
    let mut isolations: Vec<Value> = Vec::new();
    let mut kept_names: HashSet<String> = HashSet::new();
    let mut out: Vec<Value> = Vec::with_capacity(tools.len());
    let mut any_changed = false;

    for (idx, tool) in tools.iter().enumerate() {
        let Some(tool_map) = tool.as_object() else {
            let tname = python_value_type_label(tool);
            offenders.push(format!("#{idx}:non-dict({tname})"));
            isolations.push(make_isolation_event(
                "",
                "wire_preflight",
                "non_object_schema",
                &format!("expected object, got {tname}"),
            ));
            any_changed = true;
            continue;
        };
        let name = tool_schema_name(tool);
        if name.is_empty() {
            let mut keys: Vec<String> = tool_map.keys().cloned().collect();
            keys.sort();
            keys.truncate(6);
            let keys_repr = keys
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ");
            offenders.push(format!("#{idx}:nameless(keys=[{keys_repr}])"));
            isolations.push(make_isolation_event(
                "",
                "wire_preflight",
                "missing_tool_name",
                "tool schema has no function/name field",
            ));
            any_changed = true;
            continue;
        }

        let source_err = source_wire_tool_schema_error(tool, kimi);
        let (mut keep, repair_paths, schema_err, mut row_changed) = if !source_err.is_empty() {
            (tool.clone(), Vec::new(), source_err, false)
        } else {
            let (norm_tool, rpaths, norm_err, norm_unchanged) =
                normalize_provider_tool_schema(tool, kimi);
            let mut final_err = norm_err;
            if final_err.is_empty() && (!norm_unchanged || !source_validates_wire) {
                final_err = wire_tool_schema_error(&norm_tool, kimi);
            }
            (norm_tool, rpaths, final_err, !norm_unchanged)
        };

        if !schema_err.is_empty() {
            offenders.push(format!("#{idx}:{name}:invalid-schema({schema_err})"));
            isolations.push(make_isolation_event(
                &name,
                "wire_preflight",
                "invalid_schema",
                &schema_err,
            ));
            any_changed = true;
            continue;
        }
        if !repair_paths.is_empty() {
            let head: Vec<&str> = repair_paths.iter().take(8).map(String::as_str).collect();
            repaired_schemas.push(format!("#{idx}:{name}({})", head.join(",")));
        }

        if kept_names.contains(&name) {
            offenders.push(format!("#{idx}:{name}:duplicate-name"));
            isolations.push(make_isolation_event(
                &name,
                "wire_preflight",
                "duplicate_name",
                "another entry already defines this provider name",
            ));
            any_changed = true;
            continue;
        }

        if let Some(km) = keep.as_object_mut() {
            if km.get("function").is_some_and(Value::is_object)
                && km.get("type").and_then(Value::as_str) != Some("function")
            {
                km.insert("type".into(), Value::String("function".into()));
                repaired_types.push(format!("#{idx}:{name}"));
                row_changed = true;
            }
        }
        if keep
            .as_object()
            .is_some_and(|km| km.contains_key("decoded_result_schema"))
        {
            keep = project_decoded_result_schema(&keep);
            row_changed = true;
        }
        let (canon, canon_changed) = canonicalize_tool_definition(&keep);
        if canon_changed {
            keep = canon;
            row_changed = true;
        }
        if row_changed {
            any_changed = true;
        }
        kept_names.insert(name);
        out.push(keep);
    }

    json!({
        "changed": any_changed,
        "tools": out,
        "offenders": offenders,
        "repairedTypes": repaired_types,
        "repairedSchemas": repaired_schemas,
        "isolations": isolations,
    })
}

/// Preflight & normalize tools for `fit_tool_schema_budget`, plus compute ranking
/// and compacted annotation-stripped candidates.
pub fn prepare_budget_preflight(
    tools: &[Value],
    kimi: bool,
    priority_names: &HashSet<String>,
    required_names: &HashSet<String>,
) -> Value {
    let mut values: Vec<Value> = Vec::with_capacity(tools.len());
    let mut isolations: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();

    for tool in tools {
        if !tool.is_object() {
            let tname = python_value_type_label(tool);
            isolations.push(make_isolation_event(
                "",
                "budget_preflight",
                "non_object_schema",
                &format!("expected object, got {tname}"),
            ));
            continue;
        }
        let name = tool_schema_name(tool);
        let source_err = source_wire_tool_schema_error(tool, kimi);
        if !source_err.is_empty() {
            errors.push(
                json!({"tool": if name.is_empty() { "?" } else { &name }, "error": source_err}),
            );
            isolations.push(make_isolation_event(
                &name,
                "budget_preflight",
                "invalid_schema",
                &source_err,
            ));
            continue;
        }
        let (norm_tool, repair_paths, norm_err, _) = normalize_provider_tool_schema(tool, kimi);
        if !norm_err.is_empty() {
            errors.push(
                json!({"tool": if name.is_empty() { "?" } else { &name }, "error": norm_err}),
            );
            isolations.push(make_isolation_event(
                &name,
                "budget_preflight",
                "invalid_schema",
                &norm_err,
            ));
            continue;
        }
        if !repair_paths.is_empty() {
            let head: Vec<&str> = repair_paths.iter().take(8).map(String::as_str).collect();
            warnings.push(json!({
                "tool": if name.is_empty() { "?" } else { &name },
                "paths": head.join(","),
            }));
        }
        let final_err = wire_tool_schema_error(&norm_tool, kimi);
        if !final_err.is_empty() {
            errors.push(
                json!({"tool": if name.is_empty() { "?" } else { &name }, "error": final_err}),
            );
            isolations.push(make_isolation_event(
                &name,
                "budget_preflight",
                "invalid_schema",
                &final_err,
            ));
            continue;
        }
        values.push(norm_tool);
    }

    let mut required: HashSet<String> = required_names
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect();
    required.insert("poll".into());
    required.insert("kill".into());

    const ESSENTIAL: &[&str] = &[
        "read_files",
        "search_files",
        "find_files",
        "edit_file",
        "run_command",
        "web_search",
        "fetch_url",
        "read_tool_artifact",
        "search_tool_artifact",
    ];

    let mut gateway_indices: Vec<usize> = Vec::new();
    let mut direct_indices: Vec<usize> = Vec::new();
    let mut required_direct_indices: Vec<usize> = Vec::new();
    let mut optional_ranked: Vec<(u8, usize)> = Vec::new();

    for (index, tool) in values.iter().enumerate() {
        let name = tool_schema_name(tool);
        if is_gateway_tool_name(&name) {
            gateway_indices.push(index);
        } else {
            direct_indices.push(index);
            if required.contains(&name) {
                required_direct_indices.push(index);
            } else {
                let rank = if ESSENTIAL.contains(&name.as_str()) {
                    0
                } else if priority_names.contains(&name) {
                    1
                } else {
                    2
                };
                optional_ranked.push((rank, index));
            }
        }
    }
    optional_ranked.sort_by_key(|&(rank, idx)| (rank, idx));
    let ranked_indices: Vec<usize> = optional_ranked.into_iter().map(|(_, idx)| idx).collect();
    let mut req_sorted: Vec<String> = required.into_iter().collect();
    req_sorted.sort();

    json!({
        "values": values,
        "isolations": isolations,
        "errors": errors,
        "warnings": warnings,
        "gatewayIndices": gateway_indices,
        "directIndices": direct_indices,
        "requiredDirectIndices": required_direct_indices,
        "rankedOptionalIndices": ranked_indices,
        "requiredNamesSorted": req_sorted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_and_normalizes_kimi_wire_tools() {
        let tools = vec![
            json!({
                "function": {
                    "name": "demo_tool",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "x": {"type": ["string", "null"], "minLength": 1}
                        }
                    }
                }
            }),
            json!({"function": {"name": "demo_tool", "parameters": {"type": "object"}}}),
            Value::Null,
        ];
        let res = sanitize_wire_tools(&tools, true);
        assert_eq!(res["changed"], true);
        let out = res["tools"].as_array().unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["type"], "function");
        assert_eq!(res["isolations"].as_array().unwrap().len(), 2);
        // MFJS error check should pass cleanly on projected parameters
        assert_eq!(wire_tool_schema_error(&out[0], true), "");
    }

    #[test]
    fn gateway_schemas_use_the_stable_execute_tools_name() {
        let names = |tools: Vec<Value>| -> Vec<String> {
            tools
                .iter()
                .map(|tool| {
                    tool["function"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect()
        };
        assert_eq!(
            names(gateway_tool_schemas(true, Some(true), false)),
            vec!["search_tools", "execute_tools"]
        );
        assert_eq!(
            names(gateway_tool_schemas(true, Some(false), false)),
            vec!["search_tools"]
        );
        assert_eq!(
            names(gateway_tool_schemas(false, None, true)),
            vec!["execute_tools"]
        );
        assert_eq!(execute_schema(false)["function"]["name"], "execute");
    }

    #[test]
    fn sanitize_wire_tools_inlines_defs_and_never_reemits_defs_or_refs() {
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "nested_defs_tool",
                "parameters": {
                    "type": "object",
                    "$defs": {
                        "Item": {
                            "type": "object",
                            "properties": {"id": {"type": "string"}},
                            "required": ["id"]
                        }
                    },
                    "properties": {
                        "item": {"$ref": "#/$defs/Item"}
                    },
                    "required": ["item"]
                }
            }
        })];
        for kimi in [false, true] {
            let res = sanitize_wire_tools(&tools, kimi);
            let out = res["tools"].as_array().unwrap();
            assert_eq!(out.len(), 1, "kimi={kimi}: {res}");
            let params = &out[0]["function"]["parameters"];
            assert!(
                !crate::schema::has_schema_defs_or_refs(params),
                "kimi={kimi} re-emitted $defs/$ref: {params}"
            );
            assert_eq!(
                params["properties"]["item"]["properties"]["id"]["type"],
                "string"
            );
            assert_eq!(wire_tool_schema_error(&out[0], kimi), "");
        }
    }
}
