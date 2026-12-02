//! Terminal turn classification, candidate deduplication, boot-sweep filtering,
//! live-task extraction, and payload builders (`lib/translate/terminal.py`).

use crate::error::StudioResult;
use crate::translate::commit::is_py_truthy;
use crate::translate::text_ratios::{py_strip, value_to_py_str};
use crate::util::opt_str;
use indexmap::IndexSet;
use serde_json::{json, Value};
use std::collections::HashSet;

fn is_in_progress_status(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting_for_user")
}

pub fn op_terminal_visible_candidates(payload: &Value) -> StudioResult<Value> {
    let root_turn_id = opt_str(payload, "root_turn_id").unwrap_or("");
    let mut scheduled: HashSet<String> = HashSet::new();
    if let Some(arr) = payload.get("scheduled").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                scheduled.insert(s.to_string());
            }
        }
    }
    let mut out: IndexSet<String> = IndexSet::new();
    if let Some(arr) = payload.get("visible_ids").and_then(Value::as_array) {
        for v in arr {
            if !is_py_truthy(v) {
                continue;
            }
            let s = value_to_py_str(v);
            if s.is_empty() || s == root_turn_id || scheduled.contains(&s) {
                continue;
            }
            out.insert(s);
        }
    }
    let list: Vec<String> = out.into_iter().collect();
    Ok(json!(list))
}

pub fn op_terminal_classify_visible_turn(payload: &Value) -> StudioResult<Value> {
    let turn = payload.get("turn").unwrap_or(&Value::Null);
    let refused = payload
        .get("content_guard_refused")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
    if is_in_progress_status(status) {
        return Ok(json!({"action": "wait", "content": ""}));
    }
    let projection = turn.get("projection").unwrap_or(&Value::Null);
    let content_raw = projection
        .get("content")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let content = py_strip(&content_raw).to_string();
    let has_translated = projection
        .get("translatedContent")
        .is_some_and(is_py_truthy);
    let has_done = projection.get("_translateDone").is_some_and(is_py_truthy);
    if content.is_empty() || has_translated || has_done || refused {
        return Ok(json!({"action": "admitted_noop", "content": content}));
    }
    Ok(json!({"action": "translate", "content": content}))
}

pub fn op_terminal_settled_candidates(payload: &Value) -> StudioResult<Value> {
    let root_turn_id = opt_str(payload, "root_turn_id").unwrap_or("");
    let mut eagerly: HashSet<String> = HashSet::new();
    if let Some(arr) = payload.get("eagerly_scheduled").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                eagerly.insert(s.to_string());
            }
        }
    }
    let mut seen: IndexSet<String> = IndexSet::new();
    if !root_turn_id.is_empty() {
        seen.insert(root_turn_id.to_string());
    }
    if let Some(arr) = payload.get("visible_ids").and_then(Value::as_array) {
        for v in arr {
            if !is_py_truthy(v) {
                continue;
            }
            let s = value_to_py_str(v);
            if !s.is_empty() {
                seen.insert(s);
            }
        }
    }
    let list: Vec<String> = seen
        .into_iter()
        .filter(|tid| tid == root_turn_id || !eagerly.contains(tid))
        .collect();
    Ok(json!(list))
}

pub fn op_terminal_classify_settled_turn(payload: &Value) -> StudioResult<Value> {
    let turn = payload.get("turn").unwrap_or(&Value::Null);
    let is_root = payload
        .get("is_root")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let refused = payload
        .get("content_guard_refused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let idle_wait_text = opt_str(payload, "idle_wait_text").unwrap_or("");
    let tool_loop_clean_reason = opt_str(payload, "tool_loop_clean_reason").unwrap_or("");
    let assistant_msg_id = opt_str(payload, "assistant_msg_id").unwrap_or("");

    let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
    if is_in_progress_status(status) {
        return Ok(json!({
            "action": "skip_in_progress",
            "stamp_root": false,
            "content": "",
            "message_id": "",
        }));
    }
    let msg_id = if is_root { assistant_msg_id } else { "" };
    let projection = turn.get("projection").unwrap_or(&Value::Null);
    let content_raw = projection
        .get("content")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let content = py_strip(&content_raw).to_string();
    let has_translated = projection
        .get("translatedContent")
        .is_some_and(is_py_truthy);
    if content.is_empty() || has_translated || refused {
        return Ok(json!({
            "action": "skip_terminal",
            "stamp_root": is_root,
            "content": content,
            "message_id": msg_id,
        }));
    }
    if is_root && content == idle_wait_text && tool_loop_clean_reason == "coordinator_idle_wait" {
        return Ok(json!({
            "action": "mark_idle_wait",
            "stamp_root": true,
            "content": content,
            "message_id": msg_id,
        }));
    }
    Ok(json!({
        "action": "check_translate",
        "stamp_root": is_root,
        "content": content,
        "message_id": msg_id,
    }))
}

pub fn op_terminal_filter_boot_rows(payload: &Value) -> StudioResult<Value> {
    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let max_age_ms = payload
        .get("max_age_ms")
        .and_then(Value::as_i64)
        .unwrap_or(7 * 24 * 3600 * 1000);
    let mut eligible: Vec<Value> = Vec::new();
    if let Some(rows) = payload.get("rows").and_then(Value::as_array) {
        for row in rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let updated_val = obj
                .get("updated_at")
                .filter(|v| is_py_truthy(v))
                .or_else(|| obj.get("updatedAt").filter(|v| is_py_truthy(v)));
            let age = match updated_val {
                None => now_ms,
                Some(v) => {
                    if let Some(n) = v.as_i64() {
                        now_ms - n
                    } else if let Some(f) = v.as_f64() {
                        now_ms - (f as i64)
                    } else if let Some(s) = v.as_str() {
                        match s.trim().parse::<i64>() {
                            Ok(n) => now_ms - n,
                            Err(_) => 0,
                        }
                    } else {
                        0
                    }
                }
            };
            if age > max_age_ms {
                continue;
            }
            let conv_id = obj
                .get("id")
                .filter(|v| is_py_truthy(v))
                .or_else(|| obj.get("conv_id").filter(|v| is_py_truthy(v)))
                .map(value_to_py_str)
                .unwrap_or_default();
            if conv_id.is_empty() {
                continue;
            }
            let config = obj
                .get("settings")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or(Value::Null);
            eligible.push(json!({
                "conv_id": conv_id,
                "config": config,
            }));
        }
    }
    Ok(Value::Array(eligible))
}

pub fn op_terminal_classify_sweep_turn(payload: &Value) -> StudioResult<Value> {
    let row = payload.get("row").unwrap_or(&Value::Null);
    let refused = payload
        .get("content_guard_refused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let unavailable = payload
        .get("unavailable_recorded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut active_turns: HashSet<String> = HashSet::new();
    if let Some(arr) = payload.get("active_turn_ids").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                active_turns.insert(s.to_string());
            }
        }
    }

    let Some(obj) = row.as_object() else {
        return Ok(json!({"eligible": false}));
    };
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    if is_in_progress_status(status) {
        return Ok(json!({"eligible": false}));
    }
    if obj.get("actor").and_then(Value::as_str) == Some("human") {
        return Ok(json!({"eligible": false}));
    }
    let projection = obj.get("projection").unwrap_or(&Value::Null);
    let content_raw = projection
        .get("content")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let content = py_strip(&content_raw).to_string();
    if content.is_empty() || refused || unavailable {
        return Ok(json!({"eligible": false}));
    }
    let verdict_status = projection
        .get("translation")
        .and_then(Value::as_object)
        .and_then(|t| t.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(verdict_status, "completed" | "skipped")
        || projection.get("_translateDone") == Some(&Value::Bool(true))
    {
        return Ok(json!({"eligible": false}));
    }
    let turn_id = obj
        .get("turnId")
        .filter(|v| is_py_truthy(v))
        .or_else(|| obj.get("id").filter(|v| is_py_truthy(v)))
        .map(value_to_py_str)
        .unwrap_or_default();
    if turn_id.is_empty() || active_turns.contains(&turn_id) {
        return Ok(json!({"eligible": false}));
    }
    Ok(json!({
        "eligible": true,
        "turn_id": turn_id,
        "content": content,
    }))
}

pub fn op_terminal_active_whole_turn_keys(payload: &Value) -> StudioResult<Value> {
    let mut keys: IndexSet<(String, String)> = IndexSet::new();
    if let Some(tasks) = payload.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            let Some(obj) = task.as_object() else {
                continue;
            };
            if obj.get("field").and_then(Value::as_str) != Some("translatedContent") {
                continue;
            }
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "pending" | "queued" | "running") {
                continue;
            }
            let conv_id = obj
                .get("convId")
                .filter(|v| is_py_truthy(v))
                .map(value_to_py_str)
                .unwrap_or_default();
            let turn_id = obj
                .get("turnId")
                .filter(|v| is_py_truthy(v))
                .map(value_to_py_str)
                .unwrap_or_default();
            if !conv_id.is_empty() && !turn_id.is_empty() {
                keys.insert((conv_id, turn_id));
            }
        }
    }
    let out: Vec<Value> = keys.into_iter().map(|(c, t)| json!([c, t])).collect();
    Ok(Value::Array(out))
}

pub fn op_terminal_build_payloads(payload: &Value) -> StudioResult<Value> {
    let mode = opt_str(payload, "mode").unwrap_or("");
    let conv_id = opt_str(payload, "conversation_id").unwrap_or("");
    let turn_id = opt_str(payload, "turn_id").unwrap_or("");
    let msg_id = opt_str(payload, "message_id").unwrap_or("");
    if mode == "noop" {
        return Ok(json!({
            "type": "done",
            "status": "done",
            "noop": true,
            "reason": "already_target",
            "model": "skipped",
            "convId": conv_id,
            "turnId": turn_id,
            "msgId": msg_id,
            "field": "translatedContent",
        }));
    }
    let target = opt_str(payload, "target").unwrap_or("");
    let text_len = payload.get("text_len").and_then(Value::as_u64).unwrap_or(0);
    let user_id = payload.get("user_id").cloned().unwrap_or(Value::Null);
    Ok(json!({
        "meta": {
            "convId": conv_id,
            "turnId": turn_id,
            "msgId": msg_id,
            "userId": user_id,
            "field": "translatedContent",
            "targetLang": target,
            "textLen": text_len,
        },
        "fields": {
            "model": Value::Null,
            "progress": Value::Null,
            "convId": conv_id,
            "turnId": turn_id,
            "msgId": msg_id,
            "userId": user_id,
            "field": "translatedContent",
            "targetLang": target,
            "textLen": text_len,
            "completed_at": Value::Null,
        },
        "running_fields": {
            "model": Value::Null,
            "progress": Value::Null,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sweep_and_active_keys() {
        let active = op_terminal_active_whole_turn_keys(&json!({
            "tasks": [
                {"field": "translatedContent", "status": "running", "convId": "c1", "turnId": "t1"},
                {"field": "translatedContent", "status": "done", "convId": "c1", "turnId": "t2"},
                {"field": "content", "status": "running", "convId": "c1", "turnId": "t3"},
            ]
        }))
        .unwrap();
        assert_eq!(active, json!([["c1", "t1"]]));

        let ok = op_terminal_classify_sweep_turn(&json!({
            "row": {"turnId": "t9", "status": "completed", "actor": "assistant", "projection": {"content": "hello"}},
            "active_turn_ids": ["t1"],
            "content_guard_refused": false,
            "unavailable_recorded": false,
        }))
        .unwrap();
        assert_eq!(ok["eligible"], true);
        assert_eq!(ok["turn_id"], "t9");

        let human = op_terminal_classify_sweep_turn(&json!({
            "row": {"turnId": "t9", "status": "completed", "actor": "human", "projection": {"content": "hello"}},
        }))
        .unwrap();
        assert_eq!(human["eligible"], false);
    }
}
