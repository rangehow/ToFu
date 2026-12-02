use crate::error::{RpcError, RpcResult};
use crate::llm_fallback::canonical_json_string;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub const EXECUTE_NAME: &str = "execute";
pub const EXECUTE_TOOLS_NAME: &str = "execute_tools";
pub const EXECUTE_PROGRAM_NAME: &str = "execute_program";

const PROGRAM_AUTHORING_ERRORS: &[&str] = &[
    "syntax_error",
    "javascript_error",
    "unawaited_tools",
    "unresolved_promise",
    "type_error",
    "invalid_call",
    "missing_program_result",
    "unhandled_promise_rejection",
];

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn gateway_llm_round(
    round_entry: Option<&Value>,
    fallback_round_num: Option<&Value>,
) -> RpcResult<i64> {
    let raw = round_entry
        .and_then(Value::as_object)
        .and_then(|o| o.get("llmRound"))
        .filter(|v| !v.is_null())
        .or(fallback_round_num);
    match raw {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i >= 0 {
                    return Ok(i);
                }
            }
            Err(RpcError::invalid_input(
                "execute_tools requires a non-negative integer llmRound",
            ))
        }
        _ => Err(RpcError::invalid_input(
            "execute_tools requires a non-negative integer llmRound",
        )),
    }
}

pub fn execute_gateway_receipt_key(
    attempt_id: &str,
    tc_id: &str,
    llm_round: i64,
    world_version: &str,
    fn_args: &Value,
) -> String {
    let canonical = canonical_json_string(fn_args, true);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("{attempt_id}\0{tc_id}\0{llm_round}\0{world_version}\0{digest}")
}

pub fn schema_name(tool: &Value) -> String {
    let Some(obj) = tool.as_object() else {
        return String::new();
    };
    let fn_obj = obj
        .get("function")
        .and_then(Value::as_object)
        .unwrap_or(obj);
    fn_obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn model_visible_tool_names(
    events: Option<&[Value]>,
    tool_schema: Option<&[Value]>,
) -> Vec<String> {
    if let Some(ev_list) = events {
        for event in ev_list.iter().rev() {
            let Some(ev) = event.as_object() else {
                continue;
            };
            if ev.get("type").and_then(Value::as_str) != Some("tool_wire_projection") {
                continue;
            }
            if let Some(names) = ev.get("toolNames").and_then(Value::as_array) {
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for n in names {
                    let s = match n {
                        Value::String(st) => st.trim().to_string(),
                        Value::Null => String::new(),
                        other => other.to_string().trim().to_string(),
                    };
                    if !s.is_empty() && seen.insert(s.clone()) {
                        out.push(s);
                    }
                }
                return out;
            }
        }
    }
    let Some(schemas) = tool_schema else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tool in schemas {
        let name = schema_name(tool);
        if !name.is_empty() && seen.insert(name.clone()) {
            out.push(name);
        }
    }
    out
}

pub fn search_execution_gateway(visible_names: &[String]) -> &'static str {
    let set: HashSet<&str> = visible_names.iter().map(String::as_str).collect();
    if set.contains(EXECUTE_NAME) {
        return EXECUTE_NAME;
    }
    if set.contains(EXECUTE_PROGRAM_NAME) && !set.contains(EXECUTE_TOOLS_NAME) {
        return EXECUTE_PROGRAM_NAME;
    }
    if set.contains(EXECUTE_TOOLS_NAME) {
        EXECUTE_TOOLS_NAME
    } else {
        EXECUTE_NAME
    }
}

pub fn search_query_key(catalog: &[Value], namespace: &str, query: &str) -> String {
    let mut names: Vec<String> = catalog.iter().map(schema_name).collect();
    names.sort();
    let mut hasher = Sha256::new();
    hasher.update(names.join("\0").as_bytes());
    let fp = hex::encode(hasher.finalize());
    format!(
        "{}\0{}\0{}",
        fp,
        namespace.trim().to_lowercase(),
        query.trim().to_lowercase()
    )
}

pub fn build_fail_open_directory(
    catalog: &[Value],
    visible_names: &[String],
    query: &str,
    execution_gateway: &str,
    notice: &str,
) -> Value {
    let visible: HashSet<&str> = visible_names.iter().map(String::as_str).collect();
    let mut items = Vec::new();
    for tool in catalog {
        let Some(fn_obj) = tool
            .as_object()
            .and_then(|o| o.get("function"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let Some(name) = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if visible.contains(name) {
            continue;
        }
        let params = fn_obj.get("parameters").and_then(Value::as_object);
        let properties = params
            .and_then(|p| p.get("properties"))
            .and_then(Value::as_object);
        let mut props_map = Map::new();
        if let Some(props) = properties {
            for (k, schema) in props {
                if let Some(so) = schema.as_object() {
                    let typ = so
                        .get("type")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("any");
                    props_map.insert(k.clone(), json!({"type": typ}));
                }
            }
        }
        let required: Vec<Value> = params
            .and_then(|p| p.get("required"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let desc: String = fn_obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect();
        items.push(json!({
            "name": name,
            "description": desc,
            "arguments_schema": {
                "type": "object",
                "properties": Value::Object(props_map),
                "required": required,
            },
        }));
        if items.len() >= 20 {
            break;
        }
    }
    let total_hidden = catalog
        .iter()
        .map(schema_name)
        .filter(|n| !n.is_empty() && !visible.contains(n.as_str()))
        .count();
    let total = items.len();
    json!({
        "status": "ok",
        "query": query,
        "items": items,
        "total": total,
        "next_cursor": Value::Null,
        "execute_with": execution_gateway,
        "fail_open": true,
        "directory_truncated": total < total_hidden,
        "warning": "Local search failed; hidden executable catalog restored.",
        "notice": notice,
    })
}

pub fn gateway_round_base(tool_rounds: &[Value]) -> i64 {
    let mut best: i64 = 8_699_999;
    for row in tool_rounds {
        let Some(rn) = row
            .as_object()
            .and_then(|o| o.get("roundNum"))
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
        else {
            continue;
        };
        if (8_700_000..8_800_000).contains(&rn) && rn > best {
            best = rn;
        }
    }
    best + 1
}

pub fn approval_summary(round_entry: Option<&Value>) -> Value {
    let Some(row) = round_entry.and_then(Value::as_object) else {
        return json!({"required": false, "status": "not_required"});
    };
    let required = row.get("approvalId").is_some_and(value_is_truthy)
        || row.get("approvalMeta").is_some_and(value_is_truthy);
    if !required {
        return json!({"required": false, "status": "not_required"});
    }
    let status = if row.get("status").and_then(Value::as_str) == Some("rejected") {
        "rejected"
    } else {
        "approved"
    };
    json!({"required": true, "status": status})
}

pub fn delegated_child_receipt(call: &Value, direct_call_id: &str) -> Value {
    let obj = call.as_object();
    let name = obj
        .and_then(|o| o.get("function"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let call_id = obj
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let source = obj
        .and_then(|o| o.get("source"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("execute_calls");
    let reason = format!(
        "Not executed here: this occurrence is identical to direct sibling {direct_call_id} in the same assistant response. The direct {name} call is authoritative; use its separate tool result."
    );
    json!({
        "call_id": call_id,
        "name": name,
        "status": "delegated",
        "delegation": {
            "kind": "same_response_direct_call",
            "direct_call_id": direct_call_id,
        },
        "approval": {"required": false, "status": "not_required"},
        "duration": 0,
        "source": source,
        "output": reason,
    })
}

fn shape_of(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let keys: Vec<&String> = map.keys().collect();
            let shown_keys: Vec<Value> = keys
                .iter()
                .take(8)
                .map(|k| Value::String(k.chars().take(64).collect()))
                .collect();
            let shortened = keys.iter().take(8).any(|k| k.chars().count() > 64);
            json!({
                "type": "object",
                "keys": shown_keys,
                "omittedKeys": keys.len().saturating_sub(8),
                "shortenedKeys": shortened,
            })
        }
        Value::Array(items) => {
            let mut out = Map::new();
            out.insert("type".to_string(), Value::String("array".to_string()));
            out.insert("length".to_string(), Value::from(items.len()));
            if let Some(first) = items.first() {
                if !first.is_array() {
                    out.insert("firstItem".to_string(), shape_of(first));
                }
            }
            Value::Object(out)
        }
        Value::Null => json!({"type": "null"}),
        Value::Bool(_) => json!({"type": "boolean"}),
        Value::Number(_) => json!({"type": "number"}),
        Value::String(_) => json!({"type": "string"}),
    }
}

pub fn program_input_shapes(entries: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(e) = entry.as_object() else {
            continue;
        };
        let mut row = Map::new();
        row.insert(
            "tool".to_string(),
            e.get("tool")
                .cloned()
                .unwrap_or(Value::String(String::new())),
        );
        row.insert(
            "callId".to_string(),
            e.get("callId")
                .cloned()
                .unwrap_or(Value::String(String::new())),
        );
        if let Some(es) = e.get("executionStatus").filter(|v| !v.is_null()) {
            row.insert("executionStatus".to_string(), es.clone());
        }
        if let Some(source) = e.get("inlineText").and_then(Value::as_str) {
            let shaped = match serde_json::from_str::<Value>(source) {
                Ok(parsed) => shape_of(&parsed),
                Err(_) => json!({"type": "text", "chars": source.chars().count()}),
            };
            row.insert("shape".to_string(), shaped);
        }
        if let Some(cref) = e.get("canonicalRef").filter(|v| value_is_truthy(v)) {
            row.insert("canonicalRef".to_string(), cref.clone());
        }
        if let Some(rerr) = e.get("retentionError").filter(|v| value_is_truthy(v)) {
            row.insert("retentionError".to_string(), rerr.clone());
        }
        out.push(Value::Object(row));
    }
    out
}

pub fn program_error_retry_hint(
    error_code: &str,
    existing_hint: Option<&str>,
    has_child_activity: bool,
) -> Value {
    let is_authoring = PROGRAM_AUTHORING_ERRORS.contains(&error_code);
    let fallback = if is_authoring {
        "Correct the reported code error or use other available tools."
    } else if matches!(
        error_code,
        "output_limit" | "memory_limit" | "execution_limit"
    ) {
        "Process or page smaller inputs and return only the needed findings."
    } else if matches!(error_code, "runtime_unavailable" | "runtime_integrity") {
        "Use available tools directly or execute calls[]. Repair the reported runtime problem before using JavaScript again."
    } else if error_code == "cancelled" {
        "Respect cancellation; do not resume the cancelled operation."
    } else {
        "Inspect the reported cause before retrying; use other available tools for independent work."
    };
    let recovery = if has_child_activity && error_code != "cancelled" {
        "Do not repeat completed child operations; inspect uncertain outcomes. Reuse retained data via tools.inputs and tools.result. "
    } else {
        ""
    };
    let base = existing_hint.filter(|s| !s.is_empty()).unwrap_or(fallback);
    let hint: String = format!("{recovery}{base}").chars().take(300).collect();
    let retryable = is_authoring
        || matches!(
            error_code,
            "output_limit" | "memory_limit" | "execution_limit"
        );
    json!({
        "retryHint": hint,
        "isAuthoringError": is_authoring,
        "retryable": retryable,
    })
}

pub fn program_disabled_payload(mode_off: bool, authoring_fallback: bool) -> Value {
    let (reason, message) = if mode_off {
        (
            "mode_off",
            "Program execution is disabled by programmaticCalling=off.",
        )
    } else if authoring_fallback {
        (
            "authoring_failures",
            "Program execution is disabled for this task after repeated authoring failures.",
        )
    } else {
        (
            "batch_tier",
            "Program execution is disabled by the configured batch tier.",
        )
    };
    json!({
        "status": "error",
        "error": {
            "code": "program_disabled",
            "reason": reason,
            "message": message,
            "retry_hint": "Use ordinary tools directly, or execute a calls[] batch for independent work.",
        },
    })
}

// ── RPC entry points ─────────────────────────────────────────

pub fn rpc_gateway_llm_round(payload: &Value) -> RpcResult<Value> {
    let r = gateway_llm_round(
        payload.get("round_entry").filter(|v| !v.is_null()),
        payload.get("fallback_round_num"),
    )?;
    Ok(Value::from(r))
}

pub fn rpc_execute_gateway_receipt_key(payload: &Value) -> RpcResult<Value> {
    let llm_round = gateway_llm_round(
        payload.get("round_entry").filter(|v| !v.is_null()),
        payload.get("fallback_round_num"),
    )?;
    Ok(Value::String(execute_gateway_receipt_key(
        payload
            .get("attempt_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("tc_id").and_then(Value::as_str).unwrap_or(""),
        llm_round,
        payload
            .get("world_version")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("fn_args").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_schema_name(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(schema_name(
        payload.get("tool").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_model_visible_tool_names(payload: &Value) -> RpcResult<Value> {
    let events = payload
        .get("events")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let schema = payload
        .get("tool_schema")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    Ok(Value::Array(
        model_visible_tool_names(events, schema)
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

pub fn rpc_search_execution_gateway(payload: &Value) -> RpcResult<Value> {
    let visible: Vec<String> = payload
        .get("visible_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::String(
        search_execution_gateway(&visible).to_string(),
    ))
}

pub fn rpc_search_query_key(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::String(search_query_key(
        catalog,
        payload
            .get("namespace")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("query").and_then(Value::as_str).unwrap_or(""),
    )))
}

pub fn rpc_build_fail_open_directory(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let visible: Vec<String> = payload
        .get("visible_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(build_fail_open_directory(
        catalog,
        &visible,
        payload.get("query").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("execution_gateway")
            .and_then(Value::as_str)
            .unwrap_or(EXECUTE_NAME),
        payload.get("notice").and_then(Value::as_str).unwrap_or(""),
    ))
}

pub fn rpc_gateway_round_base(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::from(gateway_round_base(rounds)))
}

pub fn rpc_approval_summary(payload: &Value) -> RpcResult<Value> {
    Ok(approval_summary(
        payload.get("round_entry").filter(|v| !v.is_null()),
    ))
}

pub fn rpc_delegated_child_receipt(payload: &Value) -> RpcResult<Value> {
    Ok(delegated_child_receipt(
        payload.get("call").unwrap_or(&Value::Null),
        payload
            .get("direct_call_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
    ))
}

pub fn rpc_program_input_shapes(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::Array(program_input_shapes(entries)))
}

pub fn rpc_program_error_retry_hint(payload: &Value) -> RpcResult<Value> {
    Ok(program_error_retry_hint(
        payload
            .get("error_code")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("existing_hint").and_then(Value::as_str),
        payload
            .get("has_child_activity")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    ))
}

pub fn rpc_program_disabled_payload(payload: &Value) -> RpcResult<Value> {
    Ok(program_disabled_payload(
        payload
            .get("mode_off")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload
            .get("authoring_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_round_base_increments_band() {
        assert_eq!(gateway_round_base(&[]), 8_700_000);
        assert_eq!(
            gateway_round_base(&[json!({"roundNum": 8_700_005}), json!({"roundNum": 3})]),
            8_700_006
        );
    }

    #[test]
    fn program_input_shapes_summarizes_json_and_text() {
        let out = program_input_shapes(&[
            json!({"tool": "t1", "callId": "c1", "executionStatus": "ok", "inlineText": "{\"a\":1,\"b\":2}"}),
            json!({"tool": "t2", "callId": "c2", "inlineText": "plain text"}),
        ]);
        assert_eq!(out[0]["shape"]["type"], "object");
        assert_eq!(out[0]["shape"]["omittedKeys"], 0);
        assert_eq!(out[1]["shape"]["type"], "text");
        assert_eq!(out[1]["shape"]["chars"], 10);
    }
}
