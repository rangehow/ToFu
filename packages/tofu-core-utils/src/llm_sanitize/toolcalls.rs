//! Tool-call wire-shape healing and occurrence-local orphan/adjacency repair
//! (`lib/llm_sanitize/_toolcalls.py`).

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::fields::strip_tool_calls;
use super::py_compat::{
    dumps_spaced, dumps_spaced_sorted, py_blank, py_prefix, py_str, py_str_or_empty_stripped,
    py_truthy, sha1_hex, without_key,
};

pub const UNNAMED_TOOL_NAME: &str = "unnamed_tool_call";
pub const TOOL_NAME_MAX: usize = 64;

fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= TOOL_NAME_MAX
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn sanitize_tool_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    py_prefix(&replaced, TOOL_NAME_MAX).to_owned()
}

/// Deterministic `call_<sha1[:12]>` over `(msg_idx, call_idx, id-less canonical JSON)`.
pub fn mint_tool_call_id(msg_idx: usize, call_idx: usize, tc: &Map<String, Value>) -> String {
    let without_id = without_key(tc, "id");
    let payload = dumps_spaced_sorted(&Value::Object(without_id));
    let preimage = format!("{msg_idx}:{call_idx}:{payload}");
    let digest = sha1_hex(preimage.as_bytes());
    format!("call_{}", &digest[..12])
}

/// Mint a deterministic call id that does not collide with `claimed_ids`.
pub fn mint_unique_tool_call_id(
    msg_idx: usize,
    call_idx: usize,
    tc: &Map<String, Value>,
    claimed_ids: &HashSet<String>,
) -> String {
    let base = mint_tool_call_id(msg_idx, call_idx, tc);
    let mut candidate = base.clone();
    let mut occurrence = 1usize;
    while claimed_ids.contains(&candidate) {
        occurrence += 1;
        candidate = format!("{base}_{occurrence}");
    }
    candidate
}

#[derive(Debug, Default)]
pub struct WireShapeStats {
    pub fixed_name: usize,
    pub fixed_type: usize,
    pub fixed_args: usize,
    pub fixed_id: usize,
    pub paired_tid: usize,
    pub dropped_entry: usize,
    pub dropped_message: usize,
    pub dropped_tool: usize,
    pub name_locations: Vec<String>,
}

/// Heal OpenAI-style `tool_calls` and adjacent `tool` receipts on the wire.
pub fn fix_tool_call_wire_shape(messages: &[Value]) -> (Vec<Value>, WireShapeStats) {
    let mut stats = WireShapeStats::default();
    if messages.is_empty() {
        return (Vec::new(), stats);
    }

    let mut out = Vec::with_capacity(messages.len());
    let mut unclaimed: Vec<(String, String)> = Vec::new();
    let mut claimed_ids: HashSet<String> = HashSet::new();

    for (idx, msg_val) in messages.iter().enumerate() {
        let Some(orig_obj) = msg_val.as_object() else {
            stats.dropped_message += 1;
            unclaimed.clear();
            continue;
        };
        let mut msg = orig_obj.clone();
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");

        if role == "assistant" && msg.contains_key("tool_calls") {
            let tcs = match msg.get("tool_calls") {
                Some(Value::Array(items)) if !items.is_empty() => items.clone(),
                _ => {
                    msg.shift_remove("tool_calls");
                    unclaimed.clear();
                    out.push(Value::Object(msg));
                    continue;
                }
            };
            let mut kept: Vec<Value> = Vec::with_capacity(tcs.len());
            let mut kept_claims: Vec<(String, String)> = Vec::with_capacity(tcs.len());
            for (tc_i, tc_val) in tcs.into_iter().enumerate() {
                let Value::Object(mut tc) = tc_val else {
                    stats.dropped_entry += 1;
                    continue;
                };
                if let Some(tcid_val) = tc.get("id").filter(|v| !v.is_null() && !v.is_string()) {
                    let coerced = py_str(tcid_val);
                    tc.insert("id".to_owned(), Value::String(coerced));
                    stats.fixed_id += 1;
                }
                let original_id = match tc.get("id") {
                    Some(v) if py_truthy(Some(v)) => py_str(v),
                    _ => String::new(),
                };
                if original_id.is_empty() || claimed_ids.contains(&original_id) {
                    let minted = mint_unique_tool_call_id(idx, tc_i, &tc, &claimed_ids);
                    tc.insert("id".to_owned(), Value::String(minted));
                    stats.fixed_id += 1;
                }
                let effective_id = tc.get("id").map(py_str).unwrap_or_default();
                claimed_ids.insert(effective_id.clone());

                if tc.get("type").and_then(Value::as_str) != Some("function") {
                    tc.insert("type".to_owned(), Value::String("function".to_owned()));
                    stats.fixed_type += 1;
                }
                if !tc.get("function").is_some_and(Value::is_object) {
                    tc.insert("function".to_owned(), Value::Object(Map::new()));
                }
                if let Some(fn_obj) = tc.get_mut("function").and_then(Value::as_object_mut) {
                    let fixed_name = match fn_obj.get("name") {
                        Some(Value::String(name)) if !py_blank(name) => {
                            if is_valid_tool_name(name) {
                                None
                            } else {
                                Some(sanitize_tool_name(name))
                            }
                        }
                        _ => Some(UNNAMED_TOOL_NAME.to_owned()),
                    };
                    if let Some(name) = fixed_name {
                        fn_obj.insert("name".to_owned(), Value::String(name));
                        stats.fixed_name += 1;
                        if stats.name_locations.len() < 6 {
                            stats.name_locations.push(format!("#{idx}"));
                        }
                    }
                    let fixed_args = match fn_obj.get("arguments") {
                        Some(Value::String(_)) => None,
                        Some(val @ (Value::Object(_) | Value::Array(_))) => Some(dumps_spaced(val)),
                        _ => Some("{}".to_owned()),
                    };
                    if let Some(args) = fixed_args {
                        fn_obj.insert("arguments".to_owned(), Value::String(args));
                        stats.fixed_args += 1;
                    }
                }
                kept.push(Value::Object(tc));
                kept_claims.push((original_id, effective_id));
            }
            if kept.is_empty() {
                msg.shift_remove("tool_calls");
                unclaimed.clear();
            } else {
                msg.insert("tool_calls".to_owned(), Value::Array(kept));
                unclaimed = kept_claims;
            }
            out.push(Value::Object(msg));
            continue;
        }

        if role == "tool" {
            if let Some(tcid_val) = msg
                .get("tool_call_id")
                .filter(|v| !v.is_null() && !v.is_string())
            {
                let coerced = py_str(tcid_val);
                msg.insert("tool_call_id".to_owned(), Value::String(coerced));
                stats.fixed_id += 1;
            }
            let tcid = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(id_str) = tcid {
                if let Some(claim_idx) = unclaimed
                    .iter()
                    .position(|(orig, eff)| orig == &id_str || eff == &id_str)
                {
                    let (_orig, eff) = unclaimed.remove(claim_idx);
                    if id_str != eff {
                        msg.insert("tool_call_id".to_owned(), Value::String(eff));
                        stats.fixed_id += 1;
                    }
                } else {
                    stats.dropped_tool += 1;
                    continue;
                }
            } else if !unclaimed.is_empty() {
                let (_orig, eff) = unclaimed.remove(0);
                msg.insert("tool_call_id".to_owned(), Value::String(eff));
                stats.paired_tid += 1;
            } else {
                stats.dropped_tool += 1;
                continue;
            }
            out.push(Value::Object(msg));
            continue;
        }

        unclaimed.clear();
        out.push(Value::Object(msg));
    }

    (out, stats)
}

fn survives_tool_call_strip(message: &Map<String, Value>) -> bool {
    if py_truthy(message.get("content")) {
        return true;
    }
    const PRESERVED_FIELDS: &[&str] = &[
        "function_call",
        "reasoning_content",
        "reasoning_details",
        "thinking_signature",
        "_responses_items",
        "_anthropic_content_blocks",
    ];
    PRESERVED_FIELDS
        .iter()
        .any(|field| py_truthy(message.get(*field)))
}

#[derive(Debug, Default)]
pub struct RepairStats {
    pub stripped_calls: usize,
    pub dropped_results: usize,
    pub dropped_messages: usize,
}

/// Occurrence-pair assistant calls with their immediately adjacent `tool` run.
pub fn repair_adjacent_tool_runs(messages: &[Value]) -> (Vec<Value>, RepairStats) {
    let mut stats = RepairStats::default();
    if messages.is_empty() {
        return (Vec::new(), stats);
    }

    let mut repaired: Vec<Value> = Vec::with_capacity(messages.len());
    let mut position = 0usize;

    while position < messages.len() {
        let Some(message) = messages[position].as_object() else {
            stats.dropped_messages += 1;
            position += 1;
            continue;
        };

        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            stats.dropped_results += 1;
            position += 1;
            continue;
        }

        let raw_calls = message.get("tool_calls");
        if role != "assistant" || !py_truthy(raw_calls) {
            repaired.push(messages[position].clone());
            position += 1;
            continue;
        }

        let Some(calls_arr) = raw_calls.and_then(Value::as_array) else {
            stats.stripped_calls += 1;
            let stripped = strip_tool_calls(message);
            if survives_tool_call_strip(&stripped) {
                repaired.push(Value::Object(stripped));
            }
            position += 1;
            continue;
        };

        let mut result_end = position + 1;
        let mut adjacent_results: Vec<&Map<String, Value>> = Vec::new();
        while result_end < messages.len() {
            let Some(res_obj) = messages[result_end].as_object() else {
                break;
            };
            if res_obj.get("role").and_then(Value::as_str) != Some("tool") {
                break;
            }
            adjacent_results.push(res_obj);
            result_end += 1;
        }

        let mut call_positions_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
        for (call_position, call) in calls_arr.iter().enumerate() {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let call_id = py_str_or_empty_stripped(call_obj.get("id"));
            if !call_id.is_empty() {
                call_positions_by_id
                    .entry(call_id)
                    .or_default()
                    .push_back(call_position);
            }
        }

        let mut matched_call_positions: HashSet<usize> = HashSet::new();
        let mut matched_results: Vec<Value> = Vec::new();
        for result in adjacent_results {
            let result_id = py_str_or_empty_stripped(result.get("tool_call_id"));
            let matched = if result_id.is_empty() {
                None
            } else {
                call_positions_by_id
                    .get_mut(&result_id)
                    .and_then(VecDeque::pop_front)
            };
            if let Some(call_pos) = matched {
                matched_call_positions.insert(call_pos);
                matched_results.push(Value::Object(result.clone()));
            } else {
                stats.dropped_results += 1;
            }
        }

        let kept_calls: Vec<Value> = calls_arr
            .iter()
            .enumerate()
            .filter(|(pos, _)| matched_call_positions.contains(pos))
            .map(|(_, call)| call.clone())
            .collect();
        stats.stripped_calls += calls_arr.len() - kept_calls.len();

        if !kept_calls.is_empty() {
            if kept_calls.len() == calls_arr.len() {
                repaired.push(messages[position].clone());
            } else {
                let mut kept_message = message.clone();
                kept_message.insert("tool_calls".to_owned(), Value::Array(kept_calls));
                repaired.push(Value::Object(kept_message));
            }
            repaired.extend(matched_results);
        } else {
            let stripped = strip_tool_calls(message);
            if survives_tool_call_strip(&stripped) {
                repaired.push(Value::Object(stripped));
            }
        }

        position = result_end;
    }

    (repaired, stats)
}

pub fn op_mint_tool_call_id(payload: &Value) -> CoreUtilsResult<Value> {
    let msg_idx = payload
        .get("msg_idx")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreUtilsError::type_error("msg_idx must be an integer"))?
        as usize;
    let call_idx = payload
        .get("call_idx")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreUtilsError::type_error("call_idx must be an integer"))?
        as usize;
    let tc = payload
        .get("tc")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error("tc must be a dict"))?;
    if let Some(claimed_arr) = payload.get("claimed_ids").and_then(Value::as_array) {
        let claimed: HashSet<String> = claimed_arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        return Ok(Value::String(mint_unique_tool_call_id(
            msg_idx, call_idx, tc, &claimed,
        )));
    }
    Ok(Value::String(mint_tool_call_id(msg_idx, call_idx, tc)))
}

pub fn op_fix_tool_call_wire_shape(payload: &Value) -> CoreUtilsResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("messages must be a list"))?;
    let (out, stats) = fix_tool_call_wire_shape(messages);
    Ok(json!({
        "messages": out,
        "stats": {
            "fixed_name": stats.fixed_name,
            "fixed_type": stats.fixed_type,
            "fixed_args": stats.fixed_args,
            "fixed_id": stats.fixed_id,
            "paired_tid": stats.paired_tid,
            "dropped_entry": stats.dropped_entry,
            "dropped_message": stats.dropped_message,
            "dropped_tool": stats.dropped_tool,
            "name_locations": stats.name_locations,
        },
    }))
}

pub fn op_repair_adjacent_tool_runs(payload: &Value) -> CoreUtilsResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("messages must be a list"))?;
    let (repaired, stats) = repair_adjacent_tool_runs(messages);
    Ok(json!({
        "messages": repaired,
        "stripped_calls": stats.stripped_calls,
        "dropped_results": stats.dropped_results,
        "dropped_messages": stats.dropped_messages,
    }))
}
