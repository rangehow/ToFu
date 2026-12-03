//! Programmatic Tool Calling (PTC) contracts, program admission helpers,
//! and typed user-action requirement parsing.
//!
//! Mirrors `lib/tools/programmatic.py`, `lib/tools/program_contract.py`, and
//! `lib/tools/user_action.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::{ToolsError, ToolsResult};

pub const PROGRAMMATIC_MAX_CALLS: usize = 16;
pub const PROGRAMMATIC_MAX_CONCURRENT_CALLS: usize = 8;
pub const PROGRAMMATIC_MAX_OUTPUT_BYTES: usize = 1_048_576;
pub const PROGRAMMATIC_MAX_CONTINUATIONS: usize = 4;

pub const MAX_SOURCE_BYTES: usize = 32 * 1024;
pub const MAX_TOOL_CALLS: usize = 16;
pub const MAX_OUTPUT_BYTES: usize = 1_048_576;

const LOCAL_CHILD_AUTHORITY_NOTE: &str =
    "Each child must name a task-executable tool and keeps ordinary schema, authority, and approval checks.";

pub const MODEL_ACTIONS_THAT_ASK_THE_USER: &[&str] = &[
    "ask_user_then_request_login",
    "ask_user_to_approve_then_retry",
];
pub const AWAITING_USER_ACTION_CODE: &str = "awaiting_user_action";

pub fn programmatic_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "content": {"type": "string"},
            "truncated": {"type": "boolean"},
        },
        "required": ["content", "truncated"],
        "additionalProperties": false,
    })
}

pub fn local_programmatic_tool_names(tools: &[Value]) -> Vec<String> {
    let mut names: HashSet<String> = HashSet::new();
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("function") {
            continue;
        }
        let func = obj
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        if let Some(name) = func.get("name").and_then(Value::as_str) {
            if !name.trim().is_empty()
                && !matches!(
                    name,
                    "execute" | "execute_tools" | "execute_program" | "search_tools"
                )
            {
                names.insert(name.to_string());
            }
        }
    }
    let mut out: Vec<String> = names.into_iter().collect();
    out.sort();
    out
}

pub fn programmatic_tier(requested: &str, env_override: &str) -> &'static str {
    let ov = env_override.trim().to_lowercase();
    if ov == "program" {
        return "program";
    }
    if ov == "batch" {
        return "batch";
    }
    if matches!(requested, "auto" | "on") {
        "program"
    } else {
        "batch"
    }
}

pub fn local_ptc_guidance(tier: &str) -> String {
    if tier.trim().eq_ignore_ascii_case("program") {
        format!(
            "JavaScript may call any task-executable tool. {LOCAL_CHILD_AUTHORITY_NOTE} A program reduces data; tools.observe returns uncertainty to the model. Direct calls suit per-result judgment; batch independent calls into one calls array, which the pipeline runs in parallel."
        )
    } else {
        format!(
            "{LOCAL_CHILD_AUTHORITY_NOTE} Batch independent calls into one calls array; the pipeline runs them in parallel."
        )
    }
}

pub fn truncate_utf8(value: &str, max_bytes: i64) -> (String, bool) {
    let limit = max_bytes.max(0) as usize;
    if value.len() <= limit {
        return (value.to_string(), false);
    }
    if limit == 0 {
        return (String::new(), true);
    }
    let mut end = limit;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_string(), true)
}

pub fn text_lane_content(content: &Value) -> Value {
    if let Some(obj) = content.as_object() {
        let is_ss = obj
            .get("__screenshot__")
            .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)));
        if is_ss {
            let fb = obj
                .get("_text_fallback")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("[Image captured]");
            return Value::String(fb.to_string());
        }
        let is_batch = obj
            .get("__batch_images__")
            .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)));
        if is_batch {
            let fb = obj
                .get("_text_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("[Images loaded]");
            return Value::String(fb.to_string());
        }
    }
    content.clone()
}

/// Format JSON with Python's default `json.dumps(..., ensure_ascii=False)` spacing (`", "`, `": "`).
fn dump_python_default_json(value: &Value) -> String {
    let mut out = String::new();
    write_python_default_json(&mut out, value);
    out
}

fn write_python_default_json(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => crate::json_exact::write_python_json_string(out, s, false),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_python_default_json(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                crate::json_exact::write_python_json_string(out, k, false);
                out.push_str(": ");
                write_python_default_json(out, v);
            }
            out.push('}');
        }
    }
}

pub fn encode_programmatic_output(
    content: &Value,
    max_bytes: Option<i64>,
) -> (String, usize, bool) {
    let degraded = text_lane_content(content);
    let raw_text = match &degraded {
        Value::String(s) => s.clone(),
        Value::Null => dump_python_default_json(&Value::String(String::new())),
        other => dump_python_default_json(other),
    };
    let (text, truncated) = match max_bytes {
        Some(limit) => truncate_utf8(&raw_text, limit),
        None => (raw_text, false),
    };
    let consumed = text.len();
    let envelope = json!({"content": text, "truncated": truncated});
    (dump_python_default_json(&envelope), consumed, truncated)
}

pub fn split_batch_limits(remaining: usize, call_ids: &[String]) -> Map<String, Value> {
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for cid in call_ids {
        if seen.insert(cid.clone()) {
            ordered.push(cid.clone());
        }
    }
    let mut limits = Map::new();
    if ordered.is_empty() {
        return limits;
    }
    let share = remaining / ordered.len();
    let extra = remaining % ordered.len();
    for (index, cid) in ordered.into_iter().enumerate() {
        let cap = share + usize::from(index < extra);
        limits.insert(cid, Value::Number(cap.into()));
    }
    limits
}

/// Open the transient per-program result lane.
pub fn budget_new(max_bytes: i64) -> Value {
    let max_bytes = max_bytes.max(0);
    json!({
        "maxBytes": max_bytes,
        "rawBytes": 0,
        "outputBytes": 0,
        "remainingBytes": max_bytes,
        "truncatedResults": 0,
    })
}

/// Compute per-call delivery limits for one ordered child batch.
pub fn budget_begin(state: &Value, call_ids: &[Value]) -> Value {
    let remaining = state
        .get("remainingBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as usize;
    let ordered: Vec<String> = call_ids
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect();
    json!({
        "limits": split_batch_limits(remaining, &ordered),
    })
}

/// Commit one finished batch's totals to the lane.
pub fn budget_commit(state: &Value, deliveries: &[Value]) -> Value {
    let remaining = state
        .get("remainingBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let raw_bytes = state.get("rawBytes").and_then(Value::as_i64).unwrap_or(0);
    let output_bytes = state
        .get("outputBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let truncated = state
        .get("truncatedResults")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut raw_delta = 0i64;
    let mut output_delta = 0i64;
    let mut truncated_delta = 0i64;
    for delivery in deliveries {
        raw_delta += delivery
            .get("rawBytes")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        output_delta += delivery
            .get("outputBytes")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        if delivery
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            truncated_delta += 1;
        }
    }
    let consumed = remaining.min(output_delta.max(0));
    json!({
        "maxBytes": state.get("maxBytes").cloned().unwrap_or(json!(0)),
        "rawBytes": raw_bytes + raw_delta,
        "outputBytes": output_bytes + consumed,
        "remainingBytes": remaining - consumed,
        "truncatedResults": truncated + truncated_delta,
    })
}

// ── Program Contract ─────────────────────────────────────────────────────

pub fn catalog_search_arguments(args: &[Value]) -> ToolsResult<Vec<Value>> {
    let retry_hint = "Retry catalog.search({query:\"tool capability\", namespace:\"\", limit:8, cursor:\"\"}), or catalog.search(query, namespace, limit, cursor). Use only these keys; query must be a nonblank string, namespace and cursor strings, and limit an integer from 1 to 20.";
    let reject = |msg: &str| -> ToolsError {
        let mut detail = Map::new();
        detail.insert("retry_hint".into(), Value::String(retry_hint.into()));
        ToolsError::program_error(
            "invalid_search_arguments",
            format!("catalog.search: {msg}"),
            detail,
        )
    };
    if args.is_empty() {
        return Err(reject("query is required"));
    }
    let names = ["query", "namespace", "limit", "cursor"];
    let object_form = args[0].is_object();
    let values: Map<String, Value> = if object_form {
        if args.len() != 1 {
            return Err(reject(
                "pass one options object, not an object plus positional arguments",
            ));
        }
        let map = args[0].as_object().unwrap();
        if map.keys().any(|k| !names.contains(&k.as_str())) {
            return Err(reject(
                "unknown options key; allowed keys are query, namespace, limit, cursor",
            ));
        }
        map.clone()
    } else {
        if args.len() > names.len() {
            return Err(reject("expected at most four positional arguments"));
        }
        let mut m = Map::new();
        for (name, val) in names.iter().zip(args.iter()) {
            m.insert((*name).to_string(), val.clone());
        }
        m
    };

    if !values.contains_key("query") {
        return Err(reject("query is required"));
    }
    for name in names {
        let Some(val) = values.get(name) else {
            continue;
        };
        match name {
            "query" | "namespace" | "cursor" => {
                let max_len = match name {
                    "query" => 512,
                    _ => 128,
                };
                let Some(s) = val.as_str() else {
                    return Err(reject(&format!("{name} must be a string")));
                };
                if s.chars().count() > max_len {
                    return Err(reject(&format!(
                        "{name} must contain at most {max_len} characters"
                    )));
                }
                if name == "query" && s.trim().is_empty() {
                    return Err(reject("query must be a nonblank string"));
                }
            }
            "limit" => {
                let valid =
                    !val.is_boolean() && val.as_i64().is_some_and(|n| (1..=20).contains(&n));
                if !valid {
                    return Err(reject(
                        "limit must be an integer from 1 to 20 (not a boolean)",
                    ));
                }
            }
            _ => {}
        }
    }

    if !object_form {
        return Ok(args.to_vec());
    }
    Ok(vec![
        values.get("query").cloned().unwrap_or(Value::Null),
        values
            .get("namespace")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
        values.get("limit").cloned().unwrap_or_else(|| json!(8)),
        values
            .get("cursor")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    ])
}

pub fn observation_payload(reason: &Value, data: &Value) -> ToolsResult<Value> {
    let Some(r) = reason.as_str() else {
        return Err(ToolsError::program_error(
            "type_error",
            "tools.observe expects a nonblank reason",
            Map::new(),
        ));
    };
    if r.trim().is_empty() {
        return Err(ToolsError::program_error(
            "type_error",
            "tools.observe expects a nonblank reason",
            Map::new(),
        ));
    }
    if r.len() > 2048 {
        return Err(ToolsError::program_error(
            "input_limit",
            "tools.observe reason exceeds 2048 bytes",
            Map::new(),
        ));
    }
    Ok(json!({
        "kind": "observation",
        "reason": r,
        "data": data,
    }))
}

pub fn program_backend(run: &Map<String, Value>) -> String {
    if let Some(declared) = run.get("backend").and_then(Value::as_str) {
        if matches!(
            declared,
            "native_openai" | "local_javascript" | "local_toolscript"
        ) {
            return declared.to_string();
        }
    }
    match run.get("source").and_then(Value::as_str) {
        Some("execute_program" | "local_toolscript") => "local_toolscript".to_string(),
        _ => "native_openai".to_string(),
    }
}

// ── User Action Requirement ──────────────────────────────────────────────

fn parse_mcp_namespaced(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

pub fn called_tool(
    name: &str,
    arguments: &Value,
    mcp_read_tool_name: &str,
    mcp_write_tool_name: &str,
) -> String {
    if (name == mcp_read_tool_name || name == mcp_write_tool_name) && arguments.is_object() {
        if let Some(target) = arguments.get("name").and_then(Value::as_str) {
            let trimmed = target.trim();
            if parse_mcp_namespaced(trimmed).is_some() {
                return trimmed.to_string();
            }
        }
    }
    name.to_string()
}

pub fn requirement_scope(
    name: &str,
    arguments: &Value,
    mcp_read_tool_name: &str,
    mcp_write_tool_name: &str,
) -> String {
    let tool = called_tool(name, arguments, mcp_read_tool_name, mcp_write_tool_name);
    if let Some((server, _)) = parse_mcp_namespaced(&tool) {
        format!("mcp:{server}")
    } else {
        format!("tool:{tool}")
    }
}

fn bounded_str(val: Option<&Value>, limit: usize) -> String {
    val.and_then(Value::as_str)
        .map(|s| s.trim().chars().take(limit).collect())
        .unwrap_or_default()
}

pub fn parse_user_action_requirement(
    name: &str,
    arguments: &Value,
    structured_json: &str,
    mcp_read_tool_name: &str,
    mcp_write_tool_name: &str,
) -> Option<Value> {
    let error: Value = serde_json::from_str(structured_json).ok()?;
    let obj = error.as_object()?;
    let model_action = bounded_str(obj.get("model_action"), 96);
    let user_action_required = obj.get("user_action_required") == Some(&Value::Bool(true));
    if !user_action_required && !MODEL_ACTIONS_THAT_ASK_THE_USER.contains(&model_action.as_str()) {
        return None;
    }
    let scope = requirement_scope(name, arguments, mcp_read_tool_name, mcp_write_tool_name);
    let tool: String = called_tool(name, arguments, mcp_read_tool_name, mcp_write_tool_name)
        .chars()
        .take(128)
        .collect();
    let error_code_val = obj
        .get("error_code")
        .filter(|v| !matches!(v, Value::Null) && v.as_str() != Some(""))
        .or_else(|| obj.get("code"));
    let error_code = bounded_str(error_code_val, 96);
    let rec = bounded_str(obj.get("recovery_action"), 96);
    let required_action = if rec.is_empty() {
        model_action.clone()
    } else {
        rec
    };
    let msg_val = obj
        .get("error")
        .filter(|v| !matches!(v, Value::Null) && v.as_str() != Some(""))
        .or_else(|| obj.get("message"));
    let message = bounded_str(msg_val, 500);
    Some(json!({
        "scope": scope,
        "tool": tool,
        "error_code": error_code,
        "required_action": required_action,
        "model_action": model_action,
        "message": message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_utf8_on_char_boundary() {
        let (out, trunc) = truncate_utf8("你好世界", 7);
        assert_eq!(out, "你好");
        assert!(trunc);
    }

    #[test]
    fn program_budget_splits_and_commits_exact_consumption() {
        let state = budget_new(7);
        assert_eq!(state["remainingBytes"], 7);
        let begin = budget_begin(&state, &[json!("x"), json!("x"), json!("y")]);
        assert_eq!(begin["limits"]["x"], 4);
        assert_eq!(begin["limits"]["y"], 3);
        let committed = budget_commit(
            &state,
            &[
                json!({"rawBytes": 10, "outputBytes": 4, "truncated": true}),
                json!({"rawBytes": 5, "outputBytes": 3, "truncated": false}),
            ],
        );
        assert_eq!(committed["rawBytes"], 15);
        assert_eq!(committed["outputBytes"], 7);
        assert_eq!(committed["remainingBytes"], 0);
        assert_eq!(committed["truncatedResults"], 1);
        let again = budget_commit(&committed, &[json!({"outputBytes": 9})]);
        assert_eq!(again["remainingBytes"], 0);
        assert_eq!(again["outputBytes"], 7);
    }

    #[test]
    fn parses_catalog_search_args_both_forms() {
        let obj = catalog_search_arguments(&[json!({"query": "find files", "limit": 5})]).unwrap();
        assert_eq!(
            obj,
            vec![json!("find files"), json!(""), json!(5), json!("")]
        );
        assert!(catalog_search_arguments(&[json!({"query": "  "})]).is_err());
    }
}
