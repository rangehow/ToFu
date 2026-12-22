//! Tool-call wire-shape healing and occurrence-local orphan/adjacency repair
//! (`packages/tofu-core-utils/src/llm_sanitize`).

use std::collections::{HashMap, HashSet, VecDeque};

#[cfg(test)]
use serde_json::json;
use serde_json::{Map, Value};

#[cfg(test)]
use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::fields::strip_tool_calls;
use super::py_compat::{
    dumps_spaced, dumps_spaced_sorted, py_blank, py_str, py_str_or_empty_stripped, py_truthy,
    sha1_hex, without_key,
};

pub const UNNAMED_TOOL_NAME: &str = "unnamed_tool_call";
pub const TOOL_NAME_MAX: usize = 64;

fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= TOOL_NAME_MAX
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn sanitize_tool_name(name: &str) -> String {
    name.chars()
        .take(TOOL_NAME_MAX)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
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
    #[cfg(test)]
    pub fixed_name: usize,
    #[cfg(test)]
    pub fixed_type: usize,
    #[cfg(test)]
    pub fixed_args: usize,
    #[cfg(test)]
    pub fixed_id: usize,
    #[cfg(test)]
    pub paired_tid: usize,
    #[cfg(test)]
    pub dropped_entry: usize,
    #[cfg(test)]
    pub dropped_message: usize,
    #[cfg(test)]
    pub dropped_tool: usize,
    #[cfg(test)]
    pub name_locations: Vec<String>,
}

impl WireShapeStats {
    #[inline]
    fn inc_fixed_name(&mut self, _idx: usize) {
        #[cfg(test)]
        {
            self.fixed_name += 1;
            if self.name_locations.len() < 6 {
                self.name_locations.push(format!("#{_idx}"));
            }
        }
    }

    #[inline]
    fn inc_fixed_type(&mut self) {
        #[cfg(test)]
        {
            self.fixed_type += 1;
        }
    }

    #[inline]
    fn inc_fixed_args(&mut self) {
        #[cfg(test)]
        {
            self.fixed_args += 1;
        }
    }

    #[inline]
    fn inc_fixed_id(&mut self) {
        #[cfg(test)]
        {
            self.fixed_id += 1;
        }
    }

    #[inline]
    fn inc_paired_tid(&mut self) {
        #[cfg(test)]
        {
            self.paired_tid += 1;
        }
    }

    #[inline]
    fn inc_dropped_entry(&mut self) {
        #[cfg(test)]
        {
            self.dropped_entry += 1;
        }
    }

    #[inline]
    fn inc_dropped_message(&mut self) {
        #[cfg(test)]
        {
            self.dropped_message += 1;
        }
    }

    #[inline]
    fn inc_dropped_tool(&mut self) {
        #[cfg(test)]
        {
            self.dropped_tool += 1;
        }
    }
}

/// The next receipt usually claims the first remaining call. Only build an
/// index for out-of-order IDs. Both spellings point to the same consumable slot.
#[derive(Default)]
struct PendingCalls {
    slots: Vec<Option<(String, String)>>,
    first: usize,
    by_id: Option<HashMap<String, Vec<usize>>>,
}

impl PendingCalls {
    fn take(&mut self, id: &str) -> Option<String> {
        while self.slots.get(self.first)?.is_none() {
            self.first += 1;
        }
        let (original, effective) = self.slots[self.first].as_ref()?;
        if id.is_empty() || id == original || id == effective {
            return self.slots[self.first]
                .take()
                .map(|(_, effective)| effective);
        }
        let index = self.by_id.get_or_insert_with(|| {
            let mut index = HashMap::<String, Vec<usize>>::new();
            // Pop the earliest occurrence for duplicate IDs.
            for (i, slot) in self.slots.iter().enumerate().skip(self.first).rev() {
                let Some((original, effective)) = slot else {
                    continue;
                };
                index.entry(effective.clone()).or_default().push(i);
                if !original.is_empty() && original != effective {
                    index.entry(original.clone()).or_default().push(i);
                }
            }
            index
        });
        let positions = index.get_mut(id)?;
        while let Some(i) = positions.pop() {
            if let Some((_, effective)) = self.slots[i].take() {
                return Some(effective);
            }
        }
        None
    }
}

/// Heal live provider messages in place using the engine's ID spelling.
pub fn repair_tool_call_maps(
    messages: Vec<Map<String, Value>>,
    stringify: fn(&Value) -> String,
) -> Vec<Map<String, Value>> {
    repair(messages, |msg| Some(msg), stringify).0
}

pub(super) fn fix_tool_call_wire_shape(messages: Vec<Value>) -> (Vec<Value>, WireShapeStats) {
    repair(messages, Value::as_object_mut, py_str)
}

fn repair<T>(
    messages: Vec<T>,
    object: fn(&mut T) -> Option<&mut Map<String, Value>>,
    stringify: fn(&Value) -> String,
) -> (Vec<T>, WireShapeStats) {
    let mut stats = WireShapeStats::default();
    let mut out = Vec::with_capacity(messages.len());
    let mut unclaimed = PendingCalls::default();
    let mut claimed_ids = HashSet::new();

    for (idx, mut row) in messages.into_iter().enumerate() {
        let Some(msg) = object(&mut row) else {
            stats.inc_dropped_message();
            unclaimed = PendingCalls::default();
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");

        if role == "assistant" && msg.contains_key("tool_calls") {
            let tcs = match msg.get_mut("tool_calls") {
                Some(Value::Array(items)) if !items.is_empty() => std::mem::take(items),
                _ => {
                    msg.shift_remove("tool_calls");
                    unclaimed = PendingCalls::default();
                    out.push(row);
                    continue;
                }
            };
            let mut kept: Vec<Value> = Vec::with_capacity(tcs.len());
            unclaimed = PendingCalls {
                slots: Vec::with_capacity(tcs.len()),
                ..Default::default()
            };
            for (tc_i, tc_val) in tcs.into_iter().enumerate() {
                let Value::Object(mut tc) = tc_val else {
                    stats.inc_dropped_entry();
                    continue;
                };
                if let Some(tcid_val) = tc.get("id").filter(|v| !v.is_null() && !v.is_string()) {
                    let coerced = stringify(tcid_val);
                    tc.insert("id".to_owned(), Value::String(coerced));
                    stats.inc_fixed_id();
                }
                let original_id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let effective_id = if original_id.is_empty() || claimed_ids.contains(&original_id) {
                    let minted = mint_unique_tool_call_id(idx, tc_i, &tc, &claimed_ids);
                    tc.insert("id".to_owned(), Value::String(minted.clone()));
                    stats.inc_fixed_id();
                    minted
                } else {
                    original_id.clone()
                };
                claimed_ids.insert(effective_id.clone());

                if tc.get("type").and_then(Value::as_str) != Some("function") {
                    tc.insert("type".to_owned(), Value::String("function".to_owned()));
                    stats.inc_fixed_type();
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
                        stats.inc_fixed_name(idx);
                    }
                    let fixed_args = match fn_obj.get("arguments") {
                        Some(Value::String(_)) => None,
                        Some(val @ (Value::Object(_) | Value::Array(_))) => Some(dumps_spaced(val)),
                        _ => Some("{}".to_owned()),
                    };
                    if let Some(args) = fixed_args {
                        fn_obj.insert("arguments".to_owned(), Value::String(args));
                        stats.inc_fixed_args();
                    }
                }
                kept.push(Value::Object(tc));
                unclaimed.slots.push(Some((original_id, effective_id)));
            }
            if kept.is_empty() {
                msg.shift_remove("tool_calls");
            } else {
                msg.insert("tool_calls".to_owned(), Value::Array(kept));
            }
            out.push(row);
            continue;
        }

        if role == "tool" {
            if let Some(tcid_val) = msg
                .get("tool_call_id")
                .filter(|v| !v.is_null() && !v.is_string())
            {
                let coerced = stringify(tcid_val);
                msg.insert("tool_call_id".to_owned(), Value::String(coerced));
                stats.inc_fixed_id();
            }
            let id = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(effective) = unclaimed.take(id) else {
                stats.inc_dropped_tool();
                continue;
            };
            if id != effective {
                if id.is_empty() {
                    stats.inc_paired_tid();
                } else {
                    stats.inc_fixed_id();
                }
                msg.insert("tool_call_id".to_owned(), Value::String(effective));
            }
            out.push(row);
            continue;
        }

        unclaimed = PendingCalls::default();
        out.push(row);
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

/// Occurrence-pair assistant calls with their immediately adjacent `tool` run.
pub fn repair_adjacent_tool_runs(messages: &[Value]) -> Vec<Value> {
    if messages.is_empty() {
        return Vec::new();
    }

    let mut repaired: Vec<Value> = Vec::with_capacity(messages.len());
    let mut position = 0usize;

    while position < messages.len() {
        let Some(message) = messages[position].as_object() else {
            position += 1;
            continue;
        };

        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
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
            }
        }

        let kept_calls: Vec<Value> = calls_arr
            .iter()
            .enumerate()
            .filter(|(pos, _)| matched_call_positions.contains(pos))
            .map(|(_, call)| call.clone())
            .collect();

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

    repaired
}

#[cfg(test)]
pub fn op_fix_tool_call_wire_shape(payload: &Value) -> CoreUtilsResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("messages must be a list"))?;
    let (out, stats) = fix_tool_call_wire_shape(messages.clone());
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
