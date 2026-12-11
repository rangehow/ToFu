//! Deep Part 2 pure-Rust helpers for `packages/tofu-core-rs/src/tools_catalog/`:
//! - gateway wire/budget/execute request planners
//! - environment capability schemas, refusals, and search availability
//! - tool result artifact contracts & failure envelope planning
//! - program results validation, hashing, and unavailable envelopes
//! - result value MCP capture, UTF-8 chunking, and verdict mapping
//! - rich response schema expansion & tool declarations

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::tools_catalog::contracts::tool_schema_name;
use crate::tools_catalog::error::{ToolsError, ToolsResult};
use crate::tools_catalog::gateway_schema::{
    execute_program_schema, execute_schema, gateway_tool_schemas, normalize_provider_tool_schema,
    sanitize_wire_tools, source_wire_tool_schema_error, wire_tool_schema_error,
    without_schema_annotations,
};
use crate::tools_catalog::gateway_search::normalize_unified_execute_payload;
use crate::tools_catalog::json_exact::dump_python_json;

const BACKGROUND_TOOL_NAMES: &[&str] = &["poll", "kill"];
const EXECUTION_GATEWAY_NAMES: &[&str] = &["execute", "execute_tools", "execute_program"];
const GATEWAY_TOOL_NAMES: &[&str] = &[
    "execute",
    "execute_tools",
    "execute_program",
    "search_tools",
];
const CODE_CORE_DIRECT_TOOL_NAMES: &[&str] = &[
    "read_files",
    "search_files",
    "find_files",
    "edit_file",
    "run_command",
];

// ── 1. Gateway planners ──────────────────────────────────────────────────

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_f64() && n.as_i64().is_none() && n.as_u64().is_none() {
                "float"
            } else {
                "int"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Preflight + rank tools for `fit_tool_schema_budget` in a single Rust pass.
pub fn gateway_budget_preflight(payload: &Value) -> ToolsResult<Value> {
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let kimi = payload
        .get("kimi")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let required_names: HashSet<String> = payload
        .get("required_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let priority_names: HashSet<String> = payload
        .get("priority_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut values: Vec<Value> = Vec::new();
    let mut events: Vec<Value> = Vec::new();
    let mut error_logs: Vec<Value> = Vec::new();
    let mut warning_logs: Vec<Value> = Vec::new();

    for tool in tools {
        if !tool.is_object() {
            events.push(json!({
                "tool_name": "",
                "stage": "budget_preflight",
                "reason_code": "non_object_schema",
                "detail": format!("expected object, got {}", py_type_name(tool)),
            }));
            continue;
        }
        let name = tool_schema_name(tool);
        let source_err = source_wire_tool_schema_error(tool, kimi);
        if !source_err.is_empty() {
            error_logs.push(
                json!({"tool": if name.is_empty() { "?" } else { &name }, "error": source_err}),
            );
            events.push(json!({
                "tool_name": name,
                "stage": "budget_preflight",
                "reason_code": "invalid_schema",
                "detail": source_err,
            }));
            continue;
        }
        let (norm_val, repairs, norm_err, unchanged) = normalize_provider_tool_schema(tool, kimi);
        if !norm_err.is_empty() {
            error_logs.push(
                json!({"tool": if name.is_empty() { "?" } else { &name }, "error": norm_err}),
            );
            events.push(json!({
                "tool_name": name,
                "stage": "budget_preflight",
                "reason_code": "invalid_schema",
                "detail": norm_err,
            }));
            continue;
        }
        if !repairs.is_empty() {
            let paths: Vec<String> = repairs.into_iter().take(8).collect();
            warning_logs.push(json!({"tool": if name.is_empty() { "?" } else { &name }, "paths": paths.join(",")}));
        }
        let effective = if unchanged { tool.clone() } else { norm_val };
        let wire_err = wire_tool_schema_error(&effective, kimi);
        if !wire_err.is_empty() {
            error_logs.push(
                json!({"tool": if name.is_empty() { "?" } else { &name }, "error": wire_err}),
            );
            events.push(json!({
                "tool_name": name,
                "stage": "budget_preflight",
                "reason_code": "invalid_schema",
                "detail": wire_err,
            }));
            continue;
        }
        values.push(effective);
    }

    let mut required = required_names;
    for b in BACKGROUND_TOOL_NAMES {
        required.insert((*b).to_string());
    }
    let essential: HashSet<&str> = CODE_CORE_DIRECT_TOOL_NAMES
        .iter()
        .copied()
        .chain([
            "web_search",
            "fetch_url",
            "read_tool_artifact",
            "search_tool_artifact",
        ])
        .collect();

    let mut gateway_indices: Vec<usize> = Vec::new();
    let mut direct_indices: Vec<usize> = Vec::new();
    let mut required_indices: Vec<usize> = Vec::new();
    let mut optional_rows: Vec<(u8, usize)> = Vec::new();

    for (idx, tool) in values.iter().enumerate() {
        let name = tool_schema_name(tool);
        if GATEWAY_TOOL_NAMES.contains(&name.as_str()) {
            gateway_indices.push(idx);
            continue;
        }
        direct_indices.push(idx);
        if required.contains(&name) {
            required_indices.push(idx);
        } else {
            let tier = if essential.contains(name.as_str()) {
                0
            } else if priority_names.contains(&name) {
                1
            } else {
                2
            };
            optional_rows.push((tier, idx));
        }
    }
    optional_rows.sort_by_key(|&(tier, idx)| (tier, idx));

    let mut compacted: Map<String, Value> = Map::new();
    let mut compact_errors: Map<String, Value> = Map::new();
    for &(_, idx) in &optional_rows {
        let cand = without_schema_annotations(&values[idx]);
        let err = wire_tool_schema_error(&cand, false);
        if !err.is_empty() {
            compact_errors.insert(idx.to_string(), Value::String(err));
        } else {
            compacted.insert(idx.to_string(), cand);
        }
    }

    let mut sorted_required: Vec<String> = required.into_iter().collect();
    sorted_required.sort();

    Ok(json!({
        "values": values,
        "events": events,
        "error_logs": error_logs,
        "warning_logs": warning_logs,
        "gateway_indices": gateway_indices,
        "direct_indices": direct_indices,
        "required_indices": required_indices,
        "ranked_optional_indices": optional_rows.into_iter().map(|(_, i)| i).collect::<Vec<_>>(),
        "compacted": compacted,
        "compact_errors": compact_errors,
        "required_sorted": sorted_required,
    }))
}

/// Plan `sanitize_wire_tools` in one batch Rust call with isolation diagnostics.
pub fn gateway_sanitize_wire_batch(payload: &Value) -> ToolsResult<Value> {
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let kimi = payload
        .get("kimi")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(sanitize_wire_tools(tools, kimi))
}

/// Plan `local_wire_tools` surface without re-implementing policy in Python.
pub fn gateway_plan_local_wire(payload: &Value) -> ToolsResult<Value> {
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let policy = payload
        .get("discovery_policy_by_name")
        .and_then(Value::as_object);
    let include_search = payload
        .get("include_search")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let keep_discovery = payload
        .get("keep_discovery")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let budget_exceeded = payload
        .get("budget_exceeded")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let tools: Vec<Value> = catalog.iter().filter(|t| t.is_object()).cloned().collect();
    let names: HashSet<String> = tools.iter().map(tool_schema_name).collect();
    let gateways: Vec<Value> = gateway_tool_schemas(include_search, None, false)
        .into_iter()
        .filter(|g| !names.contains(&tool_schema_name(g)))
        .collect();

    let total: usize = payload
        .get("discovery_catalog_size")
        .and_then(Value::as_i64)
        .map(|n| tools.len().max(n.max(0) as usize))
        .unwrap_or(tools.len());

    let visible_searchable: usize = tools
        .iter()
        .filter(|t| {
            let n = tool_schema_name(t);
            policy
                .and_then(|m| m.get(&n))
                .and_then(Value::as_str)
                .unwrap_or("eager")
                == "searchable"
        })
        .count();
    let searchable: usize = payload
        .get("searchable_count")
        .and_then(Value::as_i64)
        .map(|n| visible_searchable.max(n.max(0) as usize))
        .unwrap_or(visible_searchable);

    if total < 12 || searchable == 0 {
        let mut surface = tools;
        if keep_discovery || budget_exceeded {
            for g in gateways {
                if !names.contains(&tool_schema_name(&g)) {
                    surface.push(g);
                }
            }
        }
        return Ok(json!({"surface": surface}));
    }

    let mut eager: Vec<Value> = tools
        .into_iter()
        .filter(|t| {
            let n = tool_schema_name(t);
            policy
                .and_then(|m| m.get(&n))
                .and_then(Value::as_str)
                .unwrap_or("eager")
                == "eager"
                || BACKGROUND_TOOL_NAMES.contains(&n.as_str())
        })
        .collect();
    let eager_names: HashSet<String> = eager.iter().map(tool_schema_name).collect();
    for g in gateways {
        if !eager_names.contains(&tool_schema_name(&g)) {
            eager.push(g);
        }
    }
    Ok(json!({"surface": eager}))
}

/// Plan `ptc_local_wire_tools` fallback/gateway_only/additive surface.
pub fn gateway_plan_ptc_wire(payload: &Value) -> ToolsResult<Value> {
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let include_program = payload
        .get("tier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("program");
    let exposure = payload
        .get("exposure")
        .and_then(Value::as_str)
        .unwrap_or("additive")
        .trim()
        .to_lowercase();
    let gateway_only = exposure == "gateway_only";
    let execute = if include_program {
        execute_program_schema()
    } else {
        execute_schema(false)
    };

    let mut out: Vec<Value> = Vec::new();
    let mut added_execute = false;
    for tool in catalog {
        if !tool.is_object() {
            continue;
        }
        let name = tool_schema_name(tool);
        if EXECUTION_GATEWAY_NAMES.contains(&name.as_str()) {
            if !added_execute {
                out.push(execute.clone());
                added_execute = true;
            }
        } else if !gateway_only || BACKGROUND_TOOL_NAMES.contains(&name.as_str()) {
            out.push(tool.clone());
        }
    }
    if !added_execute {
        out.push(execute);
    }
    Ok(Value::Array(out))
}

/// Parse & validate outer structure of `normalize_execute_request` before per-call normalization.
pub fn gateway_prepare_execute_request(payload: &Value) -> ToolsResult<Value> {
    let mut raw = payload.get("payload").cloned().unwrap_or(Value::Null);
    let program_entry = payload
        .get("program_entry")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let unified_entry = payload
        .get("unified_entry")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if unified_entry {
        match normalize_unified_execute_payload(&raw) {
            Ok(v) => raw = v,
            Err(e) => {
                return Ok(json!({
                    "done": true,
                    "result": {
                        "calls": [],
                        "program": null,
                        "execution": "auto",
                        "warnings": [],
                        "errors": [{"code": "invalid_request", "message": e.to_string()}],
                    }
                }));
            }
        }
    }
    if program_entry {
        let ok = raw
            .as_object()
            .map(|m| {
                m.len() == 1
                    && m.get("code")
                        .and_then(Value::as_str)
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        if !ok {
            return Ok(json!({
                "done": true,
                "result": {
                    "calls": [],
                    "program": null,
                    "execution": "auto",
                    "warnings": [],
                    "errors": [{"code": "invalid_request", "message": "execute_program requires only a non-empty code string"}],
                }
            }));
        }
        let code = raw["code"].clone();
        raw = json!({"program": code});
    }
    let Some(obj) = raw.as_object() else {
        return Ok(json!({
            "done": true,
            "result": {
                "calls": [],
                "program": null,
                "execution": "auto",
                "warnings": [],
                "errors": [{"code": "invalid_request", "message": "execute_tools arguments must be an object"}],
            }
        }));
    };

    let program = obj
        .get("program")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut warnings: Vec<Value> = Vec::new();
    let mut raw_calls = obj.get("calls").cloned();
    if raw_calls.as_ref().map(Value::is_null).unwrap_or(true)
        && (obj.contains_key("name") || obj.contains_key("tool") || obj.contains_key("function"))
    {
        raw_calls = Some(Value::Object(obj.clone()));
        warnings.push(json!({
            "code": "wrapped_single_call",
            "message": "A top-level tool call was treated as calls[0].",
        }));
    }
    let calls_nonempty = match raw_calls.as_ref() {
        None | Some(Value::Null) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(_) => true,
    };
    if program.is_some() && calls_nonempty {
        warnings.push(json!({
            "code": "program_preferred_over_calls",
            "message": "Both program and calls were supplied; program was executed and calls were ignored.",
        }));
        raw_calls = Some(Value::Array(Vec::new()));
    }

    let parsed_calls: Option<Vec<Value>> = match raw_calls {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(Value::Object(m)) => Some(vec![Value::Object(m)]),
        Some(Value::Array(a)) => Some(a),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(&s) {
            Ok(Value::Object(m)) => Some(vec![Value::Object(m)]),
            Ok(Value::Array(a)) => Some(a),
            _ => None,
        },
        Some(_) => None,
    };

    let Some(mut calls_list) = parsed_calls else {
        return Ok(json!({
            "done": true,
            "result": {
                "calls": [],
                "program": program,
                "execution": "auto",
                "warnings": warnings,
                "errors": [{"code": "invalid_calls", "message": "calls must be an object or array"}],
            }
        }));
    };

    let raw_exec = obj
        .get("execution")
        .and_then(|v| match v {
            Value::Null => None,
            Value::String(s) if s.is_empty() => None,
            Value::String(s) => Some(s.to_lowercase()),
            other => Some(other.to_string().to_lowercase()),
        })
        .unwrap_or_else(|| "auto".to_string());
    let mut errors: Vec<Value> = Vec::new();
    let execution = if matches!(raw_exec.as_str(), "auto" | "sequential" | "parallel") {
        raw_exec
    } else {
        errors.push(json!({
            "code": "invalid_execution",
            "message": "execution must be auto, sequential, or parallel",
        }));
        "auto".to_string()
    };

    if calls_list.len() > 16 {
        errors.push(json!({
            "code": "too_many_calls",
            "limit": 16,
            "actual": calls_list.len(),
        }));
        calls_list.truncate(16);
    }

    Ok(json!({
        "done": false,
        "calls": calls_list,
        "program": program,
        "execution": execution,
        "warnings": warnings,
        "errors": errors,
    }))
}

// ── 2. Environment Capabilities ──────────────────────────────────────────

const ENV_CAPABILITIES: &[&str] = &[
    "shell",
    "git",
    "python",
    "uv",
    "node",
    "browser",
    "devices",
    "lan_discovery",
];
const ENV_REASONS: &[&str] = &["not_installed", "local_kernel", "loopback_bind", "disabled"];

fn env_label(cap: &str) -> Option<&'static str> {
    match cap {
        "shell" => Some("a POSIX shell (/bin/sh)"),
        "git" => Some("git"),
        "python" => Some("Python 3"),
        "uv" => Some("uv (uv and uvx)"),
        "node" => Some("Node.js (node and npx)"),
        "browser" => Some("a headless Chromium for Playwright"),
        "devices" => Some("a reachable device"),
        "lan_discovery" => Some("LAN discovery"),
        _ => None,
    }
}

fn env_install_cmd(cap: &str) -> Option<&'static str> {
    match cap {
        "shell" => Some("apt install dash"),
        "git" => Some("apt install git"),
        "python" => Some("apt install python3"),
        "uv" => Some("curl -LsSf https://astral.sh/uv/install.sh | sh"),
        "node" => Some("apt install nodejs npm"),
        "browser" => Some("playwright install --only-shell chromium"),
        _ => None,
    }
}

fn env_unreachable(cap: &str) -> Option<(&'static str, &'static str)> {
    match cap {
        "devices" => Some((
            "devices cannot reach this loopback-only phone kernel, which refuses device pairing",
            "Use a URL or SSH kernel that devices can reach.",
        )),
        "lan_discovery" => Some((
            "LAN discovery is off for this server",
            "Pair devices with a pairing code instead.",
        )),
        _ => None,
    }
}

pub fn env_caps_section_schema() -> Value {
    let mut cap_props = Map::new();
    let mut reason_enum: Vec<Value> = ENV_REASONS.iter().map(|r| json!(r)).collect();
    reason_enum.push(Value::Null);
    for cap in ENV_CAPABILITIES {
        cap_props.insert(
            (*cap).to_string(),
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["available", "reason"],
                "properties": {
                    "available": {"type": "boolean"},
                    "reason": {
                        "type": ["string", "null"],
                        "enum": reason_enum,
                    },
                },
            }),
        );
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["revision", "local_kernel", "capabilities"],
        "description": "This kernel's environment-capability snapshot: probed once at boot and again only after a shell command finishes or an explicit re-scan. Equal revisions mean equal tool exposure.",
        "properties": {
            "revision": {"type": "integer", "minimum": 1},
            "local_kernel": {
                "type": "boolean",
                "description": "Started as the Android local kernel.",
            },
            "capabilities": {
                "type": "object",
                "additionalProperties": false,
                "required": ENV_CAPABILITIES,
                "properties": cap_props,
            },
        },
    })
}

pub fn env_caps_public_section(payload: &Value) -> Value {
    let revision = payload.get("revision").and_then(Value::as_i64).unwrap_or(1);
    let local_kernel = payload
        .get("local_kernel")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let unavail = payload.get("unavailable").and_then(Value::as_object);
    let mut caps = Map::new();
    for cap in ENV_CAPABILITIES {
        let reason = unavail
            .and_then(|m| m.get(*cap))
            .cloned()
            .unwrap_or(Value::Null);
        caps.insert(
            (*cap).to_string(),
            json!({
                "available": reason.is_null(),
                "reason": reason,
            }),
        );
    }
    json!({
        "revision": revision,
        "local_kernel": local_kernel,
        "capabilities": caps,
    })
}

pub fn env_caps_missing(
    requirements: &HashSet<String>,
    unavail: &Map<String, Value>,
) -> Vec<String> {
    ENV_CAPABILITIES
        .iter()
        .filter(|cap| requirements.contains(**cap) && unavail.contains_key(**cap))
        .map(|cap| (*cap).to_string())
        .collect()
}

fn env_refusal_text(name: &str, missing: &[String], local_kernel: bool) -> (String, String) {
    let installable: Vec<&str> = missing
        .iter()
        .map(String::as_str)
        .filter(|c| env_install_cmd(c).is_some())
        .collect();
    let unreachable: Vec<&str> = missing
        .iter()
        .map(String::as_str)
        .filter(|c| env_unreachable(c).is_some())
        .collect();
    let where_str = if local_kernel {
        "this kernel"
    } else {
        "this server"
    };
    let mut parts: Vec<String> = Vec::new();
    if !installable.is_empty() {
        let labels = installable
            .iter()
            .filter_map(|c| env_label(c))
            .collect::<Vec<_>>()
            .join(" and ");
        let verb = if installable.len() == 1 { "is" } else { "are" };
        parts.push(format!("{labels} {verb} not installed in {where_str}"));
    }
    for cap in &unreachable {
        if let Some((what, _)) = env_unreachable(cap) {
            parts.push(what.to_string());
        }
    }
    let message = format!("`{name}` is unavailable: {}.", parts.join("; "));
    let mut hints: Vec<String> = Vec::new();
    if !installable.is_empty() {
        let commands = installable
            .iter()
            .filter_map(|c| env_install_cmd(c))
            .collect::<Vec<_>>()
            .join(" && ");
        if local_kernel {
            hints.push(format!(
                "In the phone's userland run `{commands}` (run_command can do it), or switch to an SSH or URL kernel."
            ));
        } else {
            hints.push(format!(
                "Install it on the server host, for example `{commands}`."
            ));
        }
        hints.push(
            "The tool becomes available from the next turn after the install command finishes."
                .to_string(),
        );
    }
    for cap in &unreachable {
        if let Some((_, remedy)) = env_unreachable(cap) {
            hints.push(remedy.to_string());
        }
    }
    (message, hints.join(" "))
}

pub fn env_caps_unavailable_tool(payload: &Value) -> Value {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let local_kernel = payload
        .get("local_kernel")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reqs: HashSet<String> = payload
        .get("requirements")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if reqs.is_empty() {
        return Value::Null;
    }
    let empty = Map::new();
    let unavail = payload
        .get("unavailable")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let missing = env_caps_missing(&reqs, unavail);
    if missing.is_empty() {
        return Value::Null;
    }
    let (message, hint) = env_refusal_text(name, &missing, local_kernel);
    json!({
        "tool_name": name,
        "missing_capabilities": missing,
        "reason_code": "environment_capability_missing",
        "message": message,
        "recovery_hint": hint,
    })
}

pub fn env_caps_search_availability(payload: &Value) -> Value {
    let empty = Map::new();
    let unavail = payload
        .get("unavailable")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if unavail.is_empty() {
        return Value::Array(Vec::new());
    }
    let local_kernel = payload
        .get("local_kernel")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let usable: HashSet<String> = payload
        .get("usable_tool_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_lowercase))
                .collect()
        })
        .unwrap_or_default();
    let text = format!(
        "{} {}",
        payload.get("query").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("namespace")
            .and_then(Value::as_str)
            .unwrap_or("")
    )
    .to_lowercase();
    let specs = payload
        .get("specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Collect union of requirements per tool across all specs (matching environment_unavailable_tool)
    let mut all_reqs_by_name: HashMap<String, HashSet<String>> = HashMap::new();
    for spec in specs {
        if let Some(reqs_map) = spec
            .get("environment_requirements_by_name")
            .and_then(Value::as_object)
        {
            for (name, arr) in reqs_map {
                if let Some(list) = arr.as_array() {
                    let entry = all_reqs_by_name.entry(name.clone()).or_default();
                    for cap in list.iter().filter_map(Value::as_str) {
                        entry.insert(cap.to_string());
                    }
                }
            }
        }
    }

    let mut evidence: Vec<Value> = Vec::new();
    for spec in specs {
        let Some(reqs_map) = spec
            .get("environment_requirements_by_name")
            .and_then(Value::as_object)
        else {
            continue;
        };
        let cat = spec.get("category").and_then(Value::as_str).unwrap_or("");
        let key = spec.get("key").and_then(Value::as_str).unwrap_or("");
        let ns = if !cat.is_empty() { cat } else { key };
        let sorted_names: BTreeSet<&String> = reqs_map.keys().collect();
        for name in sorted_names {
            if usable.contains(&name.to_lowercase()) {
                continue;
            }
            let spec_reqs: HashSet<String> = reqs_map
                .get(name)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let missing_here = env_caps_missing(&spec_reqs, unavail);
            if missing_here.is_empty() {
                continue;
            }
            if !text.contains(&name.to_lowercase())
                && !missing_here.iter().any(|cap| text.contains(cap.as_str()))
            {
                continue;
            }
            let full_reqs = all_reqs_by_name.get(name).cloned().unwrap_or(spec_reqs);
            let full_missing = env_caps_missing(&full_reqs, unavail);
            if full_missing.is_empty() {
                continue;
            }
            let (message, hint) = env_refusal_text(name, &full_missing, local_kernel);
            evidence.push(json!({
                "capability": "environment",
                "namespace": ns,
                "available": false,
                "tool_name": name,
                "missing_capabilities": full_missing,
                "reason_code": "environment_capability_missing",
                "message": message,
                "recovery_hint": hint,
                "matched_tools": [name],
            }));
        }
    }
    Value::Array(evidence)
}

// ── 3. Tool Result Artifact Contracts ────────────────────────────────────

pub fn decoded_artifact_result_schema(operation: &str) -> Value {
    let mut props = Map::new();
    props.insert("status".into(), json!({"enum": ["ok"]}));
    props.insert("artifactRef".into(), json!({"type": "string"}));
    props.insert("nextCursor".into(), json!({"type": ["string", "null"]}));
    props.insert("truncated".into(), json!({"type": "boolean"}));
    props.insert(
        "coverage".into(),
        json!({"enum": ["complete", "incomplete", "unavailable"]}),
    );
    props.insert("sourceCoverage".into(), json!({"type": "string"}));
    props.insert("retentionCoverage".into(), json!({"type": "string"}));
    let mut required = vec![
        "status",
        "artifactRef",
        "nextCursor",
        "truncated",
        "coverage",
    ];
    if operation == "read" {
        props.insert("content".into(), json!({"type": "string"}));
        props.insert("offset".into(), json!({"type": "integer"}));
        props.insert("sizeBytes".into(), json!({"type": "integer"}));
        required.extend(["content", "offset"]);
    } else {
        props.insert("query".into(), json!({"type": "string"}));
        props.insert(
            "items".into(),
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "offset": {"type": "integer"},
                        "text": {"type": "string"},
                        "artifactRef": {"type": "string"},
                    },
                    "required": ["offset", "text", "artifactRef"],
                }
            }),
        );
        required.extend(["query", "items"]);
    }
    let page = json!({
        "type": "object",
        "properties": props,
        "required": required,
    });
    let error = json!({
        "type": "object",
        "properties": {
            "status": {"enum": ["error"]},
            "artifactRef": {"type": "string"},
            "error": {
                "type": "object",
                "properties": {"code": {"type": "string"}},
                "required": ["code"],
            },
        },
        "required": ["status", "error"],
    });
    let variants = json!([{"$ref": "#/$defs/page"}, {"$ref": "#/$defs/error"}]);
    let indexed = json!({
        "allOf": [
            {"anyOf": variants},
            {
                "type": "object",
                "properties": {"index": {"type": "integer", "minimum": 0}},
                "required": ["index"],
            }
        ]
    });
    let batch = json!({
        "type": "object",
        "properties": {
            "status": {"enum": ["ok", "partial_failure"]},
            "items": {"type": "array", "items": indexed},
        },
        "required": ["status", "items"],
    });
    json!({
        "$defs": {"page": page, "error": error},
        "anyOf": [{"$ref": "#/$defs/page"}, {"$ref": "#/$defs/error"}, batch],
    })
}

pub fn tool_result_artifact_contracts_data(payload: &Value) -> Value {
    let model_help = payload
        .get("inherited_model_help")
        .and_then(Value::as_str)
        .unwrap_or("");
    let help_suffix = payload
        .get("inherited_help")
        .and_then(Value::as_str)
        .unwrap_or("");
    let offsets_field = payload
        .get("offsets_field")
        .and_then(Value::as_str)
        .unwrap_or("offsets");
    let selector = json!({
        "type": "string",
        "maxLength": 1024,
        "description": "Optional RFC6901 JSON pointer into JSON parts.",
    });

    json!({
        "read": {
            "name": "read_tool_artifact",
            "namespace": "artifacts",
            "model_description": format!("Read one or more bounded ranges from prior large tool results. {model_help}"),
            "detailed_help": format!("For one artifact, use artifact_ref plus optional cursor/limit. For independent ranges, pass reads (maximum 16); they run with bounded parallelism and return in input order. Each artifact is owner-scoped and expires. Canonical batches traverse retained children, not previews; selector is an optional RFC6901 pointer. Pass nextCursor unchanged. Missing evidence is not recovered by repeating the original tool. {help_suffix}"),
            "search_metadata": ["large result continuation range cursor", "继续读取 大结果 游标 分段"],
            "parameters": {
                "type": "object",
                "properties": {
                    "reads": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 16,
                        "items": {
                            "type": "object",
                            "properties": {
                                "artifact_ref": {"type": "string", "minLength": 1, "maxLength": 96},
                                "cursor": {"type": "string", "default": "0", "maxLength": 2048},
                                "limit": {"type": "integer", "minimum": 1, "maximum": 8192},
                                "selector": selector,
                            },
                            "required": ["artifact_ref"],
                            "additionalProperties": false,
                        },
                    },
                    "artifact_ref": {"type": "string", "minLength": 1, "maxLength": 96},
                    "cursor": {"type": "string", "default": "0", "maxLength": 2048},
                    "selector": selector,
                },
                "additionalProperties": false,
            },
            "decoded_result_schema": decoded_artifact_result_schema("read"),
        },
        "search": {
            "name": "search_tool_artifact",
            "namespace": "artifacts",
            "model_description": format!("Search retained text; grouped hits list all {offsets_field}. {model_help}"),
            "detailed_help": format!("For one artifact, use artifact_ref and query. For independent searches, pass searches (maximum 16); they run with bounded parallelism and return in input order. Continue each item with its nextCursor when truncated. Search covers retained text, not image pixels. Check coverage/unavailable: zero hits on an incomplete scope cannot prove absence in unseen content. Model views group only identical adjacent excerpts from the same source/path; decoded program results retain every hit separately. {help_suffix}"),
            "search_metadata": ["find grep prior tool output artifact", "搜索 工具结果 证据 大文本"],
            "parameters": {
                "type": "object",
                "properties": {
                    "searches": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 16,
                        "items": {
                            "type": "object",
                            "properties": {
                                "artifact_ref": {"type": "string", "minLength": 1, "maxLength": 96},
                                "query": {"type": "string", "minLength": 1, "maxLength": 200},
                                "cursor": {"type": "string", "default": "0", "maxLength": 2048},
                                "limit": {"type": "integer", "minimum": 1, "maximum": 200},
                            },
                            "required": ["artifact_ref", "query"],
                            "additionalProperties": false,
                        },
                    },
                    "artifact_ref": {"type": "string", "minLength": 1, "maxLength": 96},
                    "query": {"type": "string", "minLength": 1, "maxLength": 200},
                    "cursor": {"type": "string", "default": "0", "maxLength": 2048},
                },
                "additionalProperties": false,
            },
            "decoded_result_schema": decoded_artifact_result_schema("search"),
        }
    })
}

// ── 4. Program Results pure validators & helpers ─────────────────────────

pub fn program_results_validate_query(query: &Value) -> ToolsResult<Value> {
    let err = || {
        ToolsError::program_error(
            "type_error",
            "tools.inputs expects {name?, offset?:nonnegative integer, limit?:1..16}",
            Map::new(),
        )
    };
    let Some(obj) = query.as_object() else {
        return Err(err());
    };
    for k in obj.keys() {
        if !matches!(k.as_str(), "name" | "offset" | "limit") {
            return Err(err());
        }
    }
    if let Some(name) = obj.get("name") {
        let Some(s) = name.as_str() else {
            return Err(err());
        };
        let char_len = s.chars().count();
        if char_len == 0 || char_len > 200 {
            return Err(err());
        }
    }
    if let Some(offset) = obj.get("offset") {
        let Some(n) = offset.as_i64() else {
            return Err(err());
        };
        if n < 0 {
            return Err(err());
        }
    }
    if let Some(limit) = obj.get("limit") {
        let Some(n) = limit.as_i64() else {
            return Err(err());
        };
        if !(1..=16).contains(&n) {
            return Err(err());
        }
    }
    Ok(query.clone())
}

pub fn program_results_validate_selector(
    selector: &Value,
    arguments: &Value,
) -> ToolsResult<Value> {
    let args_empty = arguments.as_object().map(|m| m.is_empty()).unwrap_or(false);
    let valid = selector
        .as_object()
        .map(|m| {
            m.len() == 1
                && m.get("ref")
                    .and_then(Value::as_str)
                    .map(|s| {
                        s.len() == 38
                            && s.starts_with("input_")
                            && s[6..]
                                .bytes()
                                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
                    .unwrap_or(false)
        })
        .unwrap_or(false)
        && args_empty;
    if valid {
        return Ok(Value::Null);
    }
    let artifact = selector
        .as_object()
        .and_then(|m| m.get("ref"))
        .and_then(Value::as_str)
        .map(|s| s.starts_with("tool-result:"))
        .unwrap_or(false);
    let mut detail = Map::new();
    detail.insert(
        "reason".into(),
        json!(if artifact {
            "artifact_reference"
        } else {
            "invalid_input_selector"
        }),
    );
    detail.insert(
        "retry_hint".into(),
        json!("Use programInput.read or tools.inputs({name:toolName}), then tools.result({ref:input.ref}). For artifactRef, use visible read_tool_artifact({artifact_ref:ref}) and process its pages. Do not repeat completed tool effects."),
    );
    Err(ToolsError::program_error(
        "type_error",
        if artifact {
            "tools.result received an artifact reference, not a retained input handle"
        } else {
            "tools.result expects one {ref:input_reference} selector"
        },
        detail,
    ))
}

pub fn program_results_unavailable(name: &Value, reason: &str) -> Value {
    let next_action = if reason == "input_byte_budget" {
        "Do not re-execute the source tool. Read retained inputs in smaller groups across programs, or page an existing artifact through an available tool. Return only the needed findings."
    } else {
        "Do not re-execute the source tool to recover historical output. This lookup made no call; absence does not prove no earlier operation ran. Use tools.inputs to locate an accessible retained input or read an existing artifact for historical output; never repeat completed or uncertain effects to recover it. To obtain new data with an authorized read tool, explicitly use tools.invoke(name,args) in a new program. That is a new observation, not historical recovery. Otherwise report the evidence gap and continue independent work."
    };
    json!({
        "status": "error",
        "error": {
            "code": "retained_result_unavailable",
            "reason": reason,
            "tool": name,
            "retryable": false,
            "next_action": next_action,
        },
        "output_truncated": false,
    })
}

pub fn program_results_binding(payload: &Value) -> Value {
    let Some(name) = payload.get("name").and_then(Value::as_str) else {
        return Value::Null;
    };
    if name.is_empty() || name.chars().count() > 200 {
        return Value::Null;
    }
    let Some(args) = payload.get("arguments").filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let max_bytes = payload
        .get("max_source_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(32 * 1024) as usize;
    let encoded = dump_python_json(&json!([name, args]), false, true);
    if encoded.len() > max_bytes {
        return Value::Null;
    }
    let digest = hex::encode(Sha256::digest(encoded.as_bytes()));
    json!({"key": digest, "binding_json": encoded})
}

pub fn program_results_snapshot_json_type(source: &str) -> Value {
    let Ok(val) = serde_json::from_str::<Value>(source) else {
        return Value::Null;
    };
    let kind = match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    Value::String(kind.to_string())
}

// ── 5. Result Value helpers ──────────────────────────────────────────────

pub fn result_value_text_chunks(text: &str, max_chunk_bytes: usize) -> Vec<String> {
    let limit = max_chunk_bytes.max(1);
    let data = text.as_bytes();
    let total = data.len();
    let mut start = 0usize;
    let mut out = Vec::new();
    while total - start > limit {
        let mut end = start + limit;
        while end > start && (data[end] & 0xC0) == 0x80 {
            end -= 1;
        }
        if end == start {
            end += 1;
            while end < total && (data[end] & 0xC0) == 0x80 {
                end += 1;
            }
        }
        if let Ok(chunk) = std::str::from_utf8(&data[start..end]) {
            out.push(chunk.to_string());
        }
        start = end;
    }
    if start < total {
        if let Ok(chunk) = std::str::from_utf8(&data[start..]) {
            out.push(chunk.to_string());
        }
    }
    out
}

pub fn result_value_capture_mcp(payload: &Value) -> Value {
    let blocks = payload
        .get("content_blocks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let media_refs = payload
        .get("media_refs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let is_error = payload
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let retention_error = payload
        .get("retention_error")
        .map(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            _ => true,
        })
        .unwrap_or(false);
    let exec_status = payload
        .get("execution_status")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if is_error {
                "error".into()
            } else {
                "ok".into()
            }
        });
    let source_coverage = payload
        .get("source_coverage")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    // Preserve insertion order for remaining media refs
    let mut ref_order: Vec<Option<Value>> = Vec::new();
    let mut refs_by_ord: HashMap<String, Value> = HashMap::new();
    for m in media_refs {
        if let Some(obj) = m.as_object() {
            let ord_key = obj
                .get("sourceOrdinal")
                .map(ToString::to_string)
                .unwrap_or_else(|| "null".into());
            if !refs_by_ord.contains_key(&ord_key) {
                ref_order.push(Some(Value::String(ord_key.clone())));
            }
            refs_by_ord.insert(ord_key, Value::Object(obj.clone()));
        }
    }

    let mut parts: Vec<Value> = Vec::new();
    let mut any_unavail = false;

    for (ordinal, block) in blocks.iter().enumerate() {
        let Some(b_obj) = block.as_object() else {
            continue;
        };
        let src_ord = b_obj
            .get("sourceOrdinal")
            .cloned()
            .unwrap_or_else(|| json!(ordinal));
        let mut meta = Map::new();
        meta.insert("sourceOrdinal".into(), src_ord.clone());
        for key in ["uri", "omittedCount", "status", "reason"] {
            if let Some(v) = b_obj.get(key) {
                meta.insert(key.into(), v.clone());
            }
        }
        if let Some(text) = b_obj.get("text").and_then(Value::as_str) {
            if meta.get("status").and_then(Value::as_str) == Some("unavailable") {
                any_unavail = true;
            }
            parts.push(json!({
                "kind": "text",
                "text": text,
                "reference": "",
                "mime_type": "",
                "metadata": meta,
            }));
        } else {
            let ord_key = src_ord.to_string();
            let media = refs_by_ord.remove(&ord_key).unwrap_or_else(|| json!({}));
            if let Some(m_obj) = media.as_object() {
                for key in ["view", "sha256", "byteSize", "caption", "status", "reason"] {
                    if let Some(v) = m_obj.get(key) {
                        meta.insert(key.into(), v.clone());
                    }
                }
            }
            let reference = media
                .get("mediaRef")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    media
                        .get("reference")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("")
                .to_string();
            if reference.is_empty() {
                meta.insert("status".into(), json!("unavailable"));
                let reason = b_obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unsupported_or_unretained_part");
                meta.insert("reason".into(), json!(reason));
            }
            if meta.get("status").and_then(Value::as_str) == Some("unavailable") {
                any_unavail = true;
            }
            let mime = media.get("mimeType").and_then(Value::as_str).unwrap_or("");
            parts.push(json!({
                "kind": "media",
                "text": "",
                "reference": reference,
                "mime_type": mime,
                "metadata": meta,
            }));
        }
    }

    let structured = payload.get("structured_json").filter(|v| !v.is_null());
    if blocks.is_empty() && !retention_error && structured.is_none() {
        let text = payload
            .get("document_text")
            .and_then(Value::as_str)
            .or_else(|| payload.get("fallback_str").and_then(Value::as_str))
            .unwrap_or("");
        if !text.is_empty() {
            parts.push(json!({
                "kind": "text",
                "text": text,
                "reference": "",
                "mime_type": "",
                "metadata": {},
            }));
        }
    }
    if let Some(st) = structured {
        let st_str = match st {
            Value::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        parts.push(json!({
            "kind": "json",
            "text": st_str,
            "reference": "",
            "mime_type": "",
            "metadata": {},
        }));
    }
    for ord_opt in ref_order {
        if let Some(Value::String(ord_key)) = ord_opt {
            if let Some(media) = refs_by_ord.remove(&ord_key) {
                let mut meta = Map::new();
                if let Some(m_obj) = media.as_object() {
                    for key in [
                        "sourceOrdinal",
                        "view",
                        "sha256",
                        "byteSize",
                        "caption",
                        "status",
                        "reason",
                    ] {
                        if let Some(v) = m_obj.get(key) {
                            meta.insert(key.into(), v.clone());
                        }
                    }
                }
                if meta.get("status").and_then(Value::as_str) == Some("unavailable") {
                    any_unavail = true;
                }
                let reference = media
                    .get("mediaRef")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| media.get("reference").and_then(Value::as_str))
                    .unwrap_or("");
                let mime = media.get("mimeType").and_then(Value::as_str).unwrap_or("");
                parts.push(json!({
                    "kind": "media",
                    "text": "",
                    "reference": reference,
                    "mime_type": mime,
                    "metadata": meta,
                }));
            }
        }
    }
    if retention_error && parts.is_empty() {
        any_unavail = true;
        parts.push(json!({
            "kind": "media",
            "text": "",
            "reference": "",
            "mime_type": "",
            "metadata": {"status": "unavailable", "reason": "document_retention_limit"},
        }));
    }

    let retention_coverage = if retention_error || any_unavail {
        "partial"
    } else {
        "complete"
    };
    json!({
        "parts": parts,
        "execution_status": exec_status,
        "source_coverage": source_coverage,
        "retention_coverage": retention_coverage,
    })
}

// ── 6. Rich Response schema expansion & tool declarations ────────────────

fn expand_schema_refs(val: &Value, defs: &Map<String, Value>) -> Value {
    match val {
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|i| expand_schema_refs(i, defs)).collect())
        }
        Value::Object(obj) => {
            if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
                if let Some(key) = ref_str.rsplit('/').next() {
                    if let Some(target) = defs.get(key) {
                        return expand_schema_refs(target, defs);
                    }
                }
            }
            let mut out = Map::new();
            for (k, v) in obj {
                if matches!(k.as_str(), "$defs" | "$id" | "$schema") {
                    continue;
                }
                out.insert(k.clone(), expand_schema_refs(v, defs));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn rich_response_build_tools(raw_schema: &Value) -> Value {
    let empty = Map::new();
    let defs = raw_schema
        .get("$defs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let expanded = expand_schema_refs(raw_schema, defs);
    json!([
        {
            "type": "function",
            "function": {
                "name": "publish_response_file",
                "description": "Publish an existing document or attachment from verified task project roots into an owned durable artifact. Use after generating HTML/Markdown/SVG/text/PDF/ZIP/office files, including self-contained interactive prototypes. A workspace path is not a web URL. Returns verified byte/hash metadata and browser delivery URLs; reference the artifact ID with native open/download actions. Safe preview blocks document scripts by default; script execution is a separate human choice. Multi-file directories are not mounted or dependency-resolved. Never publish private files without user authorization.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "minLength": 1},
                        "title": {"type": "string", "maxLength": 300},
                    },
                    "required": ["path"],
                    "additionalProperties": false,
                },
            },
        },
        {
            "type": "function",
            "function": {
                "name": "publish_response_asset",
                "description": "Publish a PNG/JPEG/WebP/GIF from verified task project roots as an owned durable response image. Use explicitly after run_command image generation. Never publish shell-output paths automatically.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "alt": {"type": "string", "maxLength": 1000},
                    },
                    "required": ["path", "alt"],
                    "additionalProperties": false,
                },
            },
        },
        {
            "type": "function",
            "function": {
                "name": "publish_rich_response",
                "description": "Publish a native interactive workspace: optional stack/grid/tabs layout groups, metric_grid indicators with unknown values and trends, workflow progress and next steps, notice explanations, resource_panel live compute capacity (provider ID from environment_providers/compute_catalog; use connection for an owned connector exposing read-only compute_catalog; for get_queue_resource use provider=queue, connection and exact queue), measured comparison/chart, general data_chart (line/scatter/bar/pie), timing diagram (timeline), table, image gallery, supplied-source citations, server-issued choice_prompt or form_prompt (ask_human free_text/batch), evidence, artifact reference or read-only actions. Prefer native blocks over ASCII diagrams or code-only answers when these components fit the explanation. Data is schema-validated and rendered automatically in this tool card and the artifact panel; retain a concise textual answer as fallback. For inline answers you may also emit the same valid JSON in a tofu-ui fenced block. Only owned same-conversation asset/artifact IDs are permitted. Publish local PNG/JPEG/WebP/GIF through publish_response_asset first; never use workspace paths as image URLs. Relative improvement cannot override failed or unknown acceptance. Citation blocks contain supplied HTTP(S) sources; reference them in prose as [[cite:blockId/sourceId]]. Previews never fetch or claim source verification. choice_prompt/form_prompt only references an existing ask_human interactionId; question/options/answer state come from the owned server turn, never this payload. Use ask_human to create a real question, not invented IDs. Resource panels refresh through the owned task provider connection without model polling; snapshots are historical evidence. No model HTML or JavaScript executes.",
                "parameters": {
                    "type": "object",
                    "properties": {"payload": expanded},
                    "required": ["payload"],
                    "additionalProperties": false,
                },
            },
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_caps_refusal_formats_installable_and_unreachable() {
        let out = env_caps_unavailable_tool(&json!({
            "name": "desktop_screenshot",
            "requirements": ["devices", "git"],
            "local_kernel": true,
            "unavailable": {"devices": "local_kernel", "git": "not_installed"},
        }));
        assert_eq!(out["reason_code"], "environment_capability_missing");
        assert!(out["message"]
            .as_str()
            .unwrap()
            .contains("git is not installed in this kernel"));
        assert!(out["recovery_hint"]
            .as_str()
            .unwrap()
            .contains("apt install git"));
    }

    #[test]
    fn program_results_selector_rejects_artifact_ref() {
        let err = program_results_validate_selector(&json!({"ref": "tool-result:abc"}), &json!({}))
            .unwrap_err();
        assert!(err.to_string().contains("artifact reference"));
    }

    #[test]
    fn utf8_text_chunks_never_split_codepoints() {
        let chunks = result_value_text_chunks("你好世界abc", 4);
        assert_eq!(chunks.concat(), "你好世界abc");
        assert!(chunks.iter().all(|c| c.len() <= 4));
    }
}
