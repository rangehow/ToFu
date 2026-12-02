//! Tool call correlation-id repair, caller authority normalization, and history pairing.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::RpcResult;

pub const MAX_TOOL_CALLER_ID_CHARS: usize = 512;

fn value_to_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn op_ensure_unique_call_ids(payload: &Value) -> RpcResult<Value> {
    let calls = payload
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut claimed: HashSet<String> = payload
        .get("claimed_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let raw_prefix = payload
        .get("id_prefix")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .map(value_to_str)
        .unwrap_or_else(|| "call".to_owned());
    let safe_prefix: String = raw_prefix
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let safe_prefix = if safe_prefix.is_empty() {
        "call".to_owned()
    } else {
        safe_prefix
    };

    let mut updates: Vec<Value> = Vec::new();
    let mut new_claimed: Vec<String> = Vec::new();
    let mut repaired = 0usize;

    for (pos, tc) in calls.iter().enumerate() {
        let Some(obj) = tc.as_object() else {
            continue;
        };
        let raw_id = obj.get("id");
        let raw_str = match raw_id {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(v) => value_to_str(v),
        };
        let mut call_id = raw_str.trim().to_owned();
        if call_id.is_empty() || claimed.contains(&call_id) {
            loop {
                let hex = Uuid::new_v4().simple().to_string();
                let candidate = format!("{safe_prefix}_{pos}_{}", &hex[..12]);
                if !claimed.contains(&candidate) {
                    call_id = candidate;
                    break;
                }
            }
            updates.push(json!([pos, call_id]));
            repaired += 1;
        } else {
            let same_as_raw = matches!(raw_id, Some(Value::String(s)) if s == &call_id);
            if !same_as_raw {
                updates.push(json!([pos, call_id]));
                repaired += 1;
            }
        }
        if claimed.insert(call_id.clone()) {
            new_claimed.push(call_id);
        }
    }

    Ok(json!({
        "updates": updates,
        "repaired": repaired,
        "new_claimed": new_claimed,
    }))
}

pub fn normalize_tool_caller(
    value: &Value,
    require_program_identity: bool,
) -> (Option<Value>, Option<String>) {
    if value.is_null() {
        return (None, None);
    }
    let Some(obj) = value.as_object() else {
        return (None, Some("caller must be an object".to_owned()));
    };
    let caller_type = obj.get("type").and_then(Value::as_str);
    let (ctype, identity_field, identity_required) = match caller_type {
        Some("program") => ("program", "caller_id", require_program_identity),
        Some("multi_agent") => ("multi_agent", "agent_name", true),
        _ => {
            return (
                None,
                Some("caller.type must be program or multi_agent".to_owned()),
            );
        }
    };
    let identity = obj.get(identity_field);
    if !identity_required && matches!(identity, None | Some(Value::Null)) {
        return (Some(json!({"type": ctype})), None);
    }
    match identity {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                if !identity_required && s.is_empty() {
                    return (Some(json!({"type": ctype})), None);
                }
                return (
                    None,
                    Some(format!("caller.{identity_field} must be non-empty text")),
                );
            }
            if trimmed.chars().count() > MAX_TOOL_CALLER_ID_CHARS {
                return (
                    None,
                    Some(format!(
                        "caller.{identity_field} exceeds {MAX_TOOL_CALLER_ID_CHARS} characters"
                    )),
                );
            }
            (Some(json!({"type": ctype, identity_field: trimmed})), None)
        }
        _ => (
            None,
            Some(format!("caller.{identity_field} must be non-empty text")),
        ),
    }
}

pub fn op_normalize_tool_caller(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let req = payload
        .get("require_program_identity")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let (caller, error) = normalize_tool_caller(value, req);
    Ok(json!({
        "caller": caller,
        "error": error,
    }))
}

pub fn op_tool_caller_authority(payload: &Value) -> RpcResult<Value> {
    let obj = payload.get("caller").and_then(Value::as_object);
    if obj.and_then(|o| o.get("type")).and_then(Value::as_str) == Some("program") {
        let id = obj
            .and_then(|o| o.get("caller_id"))
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(value_to_str)
            .unwrap_or_default();
        return Ok(json!(["program", id]));
    }
    let name = obj
        .and_then(|o| o.get("agent_name"))
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .map(value_to_str)
        .unwrap_or_default();
    Ok(json!(["multi_agent", name]))
}

pub fn op_adjacent_call_result_pairs(payload: &Value) -> RpcResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut pairs: Vec<Value> = Vec::new();
    let mut pos = 0usize;
    while pos < messages.len() {
        let Some(msg) = messages[pos].as_object() else {
            pos += 1;
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            pos += 1;
            continue;
        }
        let calls = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut results_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
        let mut rpos = pos + 1;
        while rpos < messages.len() {
            let Some(res) = messages[rpos].as_object() else {
                break;
            };
            if res.get("role").and_then(Value::as_str) != Some("tool") {
                break;
            }
            let cid = res
                .get("tool_call_id")
                .map(value_to_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if !cid.is_empty() {
                results_by_id.entry(cid).or_default().push_back(rpos);
            }
            rpos += 1;
        }
        for (cidx, call) in calls.iter().enumerate() {
            let Some(cobj) = call.as_object() else {
                continue;
            };
            let cid = cobj
                .get("id")
                .map(value_to_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if !cid.is_empty() {
                if let Some(q) = results_by_id.get_mut(&cid) {
                    if let Some(result_msg_idx) = q.pop_front() {
                        pairs.push(json!([pos, cidx, result_msg_idx]));
                    }
                }
            }
        }
        pos = (pos + 1).max(rpos);
    }
    Ok(Value::Array(pairs))
}
