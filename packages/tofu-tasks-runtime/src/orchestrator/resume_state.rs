//! Pure-Rust Continue resume-state strict validation & formatting (`_resume_state.py`).

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::crypto::py_json_dumps;
use crate::rpc::RpcError;

pub const TODO_MAX_HISTORY_ENTRIES: usize = 8;
pub const TODO_MAX_ID_CHARS: usize = 64;
pub const TODO_MAX_STACK_DEPTH: usize = 6;
pub const TODO_MAX_STATE_BYTES: usize = 1_500_000;

fn proto_err(field: &str, detail: &str) -> RpcError {
    RpcError::protocol("continue_resume_state", format!("{field}: {detail}"))
}

fn check_int_nonneg(v: &Value) -> bool {
    v.as_i64().is_some_and(|n| n >= 0)
}

pub fn validate_todo_state(payload: &Value) -> Result<Value, RpcError> {
    let field = "checkpointTodoState";
    let Some(raw) = payload.get("value").and_then(Value::as_object) else {
        return Err(proto_err(field, "must be an object"));
    };
    let todo_state_version = payload
        .get("todo_state_version")
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let max_content_chars = payload
        .get("max_content_chars")
        .and_then(Value::as_u64)
        .unwrap_or(512) as usize;
    let max_explanation_chars = payload
        .get("max_explanation_chars")
        .and_then(Value::as_u64)
        .unwrap_or(2048) as usize;
    let max_restored_items = payload
        .get("max_restored_items")
        .and_then(Value::as_u64)
        .unwrap_or(144) as usize;
    let max_items = payload
        .get("max_items")
        .and_then(Value::as_u64)
        .unwrap_or(24) as usize;
    let valid_statuses: HashSet<&str> = payload
        .get("valid_statuses")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let version = raw.get("version").and_then(Value::as_i64);
    let board_projection = version == Some(todo_state_version) && raw.contains_key("boardRef");
    if !board_projection {
        let encoded_len = py_json_dumps(&Value::Object(raw.clone()), true, true, false).len();
        if encoded_len > TODO_MAX_STATE_BYTES {
            return Err(proto_err(
                field,
                &format!("exceeds {TODO_MAX_STATE_BYTES} serialized UTF-8 bytes"),
            ));
        }
    }
    let Some(ver) = version.filter(|&v| v == 2 || v == todo_state_version) else {
        return Err(proto_err(field, "version must equal 2 or 3"));
    };

    if ver == todo_state_version {
        if board_projection {
            return Ok(json!({ "kind": "board_projection" }));
        }
        let expected_keys: HashSet<&str> =
            ["version", "todos", "update_count", "explanation"].into();
        let actual_keys: HashSet<&str> = raw.keys().map(String::as_str).collect();
        if actual_keys != expected_keys {
            return Err(proto_err(
                field,
                "v3 requires only version, todos, update_count, explanation",
            ));
        }
        if !raw.get("update_count").is_some_and(check_int_nonneg) {
            return Err(proto_err(
                field,
                "update_count must be a non-negative integer",
            ));
        }
        let Some(expl) = raw.get("explanation").and_then(Value::as_str) else {
            return Err(proto_err(
                field,
                "explanation must be a string of at most 2048 characters",
            ));
        };
        if expl.chars().count() > max_explanation_chars {
            return Err(proto_err(
                field,
                "explanation must be a string of at most 2048 characters",
            ));
        }
        let Some(todos) = raw.get("todos").and_then(Value::as_array) else {
            return Err(proto_err(
                field,
                "todos must be a list of at most 144 restored items",
            ));
        };
        if todos.len() > max_restored_items {
            return Err(proto_err(
                field,
                "todos must be a list of at most 144 restored items",
            ));
        }
        let item_keys: HashSet<&str> = ["content", "status"].into();
        for item_v in todos {
            let Some(item) = item_v.as_object() else {
                return Err(proto_err(field, "todo requires only content and status"));
            };
            let kset: HashSet<&str> = item.keys().map(String::as_str).collect();
            if kset != item_keys {
                return Err(proto_err(field, "todo requires only content and status"));
            }
            let Some(content) = item.get("content").and_then(Value::as_str) else {
                return Err(proto_err(
                    field,
                    "content must be non-empty and at most 512 characters",
                ));
            };
            if content.trim().is_empty() || content.chars().count() > max_content_chars {
                return Err(proto_err(
                    field,
                    "content must be non-empty and at most 512 characters",
                ));
            }
            let Some(status) = item.get("status").and_then(Value::as_str) else {
                return Err(proto_err(field, "status is invalid"));
            };
            if !valid_statuses.contains(status) {
                return Err(proto_err(field, "status is invalid"));
            }
        }
        return Ok(json!({ "kind": "v3_valid" }));
    }

    // Version 2
    let Some(stack) = raw.get("stack").and_then(Value::as_array) else {
        return Err(proto_err(field, "stack must be a list"));
    };
    if stack.len() > TODO_MAX_STACK_DEPTH {
        return Err(proto_err(
            field,
            &format!("stack exceeds {TODO_MAX_STACK_DEPTH} levels"),
        ));
    }
    let zero = json!(0);
    let update_count = raw.get("update_count").unwrap_or(&zero);
    if !check_int_nonneg(update_count) {
        return Err(proto_err(
            field,
            "update_count must be a non-negative integer",
        ));
    }
    let root_completed = match raw.get("root_completed") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err(proto_err(field, "root_completed must be a boolean")),
    };
    let empty_arr = Vec::new();
    let history = match raw.get("history") {
        None => &empty_arr,
        Some(Value::Array(a)) => a,
        _ => return Err(proto_err(field, "history must be a list of objects")),
    };
    if history.iter().any(|item| !item.is_object()) {
        return Err(proto_err(field, "history must be a list of objects"));
    }
    if history.len() > TODO_MAX_HISTORY_ENTRIES {
        return Err(proto_err(
            field,
            &format!("history exceeds {TODO_MAX_HISTORY_ENTRIES} retained entries"),
        ));
    }
    for entry in history {
        let obj = entry.as_object().unwrap();
        let reason_ok = match obj.get("reason") {
            None => true,
            Some(Value::String(s)) => s.chars().count() <= 2048,
            _ => false,
        };
        if !reason_ok {
            return Err(proto_err(
                field,
                "history reason exceeds 2048 characters or is not text",
            ));
        }
    }
    let zero_hd = json!(0);
    let history_dropped = raw.get("history_dropped").unwrap_or(&zero_hd);
    if !check_int_nonneg(history_dropped) {
        return Err(proto_err(
            field,
            "history_dropped must be a non-negative integer",
        ));
    }

    let mut normalized_stack: Vec<Vec<(String, String)>> = Vec::new();
    for (frame_pos, frame_v) in stack.iter().enumerate() {
        let frame_field = format!("{field}.stack[{frame_pos}]");
        let Some(frame) = frame_v.as_object() else {
            return Err(proto_err(&frame_field, "must be an object"));
        };
        let Some(cid) = frame.get("checklist_id").and_then(Value::as_str) else {
            return Err(proto_err(
                &frame_field,
                "checklist_id must be a non-empty string",
            ));
        };
        if cid.trim().is_empty() {
            return Err(proto_err(
                &frame_field,
                "checklist_id must be a non-empty string",
            ));
        }
        if cid.chars().count() > TODO_MAX_ID_CHARS {
            return Err(proto_err(
                &frame_field,
                "checklist_id exceeds 64 characters",
            ));
        }
        if !frame
            .get("revision")
            .and_then(Value::as_i64)
            .is_some_and(|r| r >= 1)
        {
            return Err(proto_err(
                &frame_field,
                "revision must be a positive integer",
            ));
        }
        let Some(todos) = frame.get("todos").and_then(Value::as_array) else {
            return Err(proto_err(
                &frame_field,
                "todos must be a list; nested frames cannot be empty",
            ));
        };
        if todos.is_empty() && stack.len() > 1 {
            return Err(proto_err(
                &frame_field,
                "todos must be a list; nested frames cannot be empty",
            ));
        }
        if todos.len() > max_items {
            return Err(proto_err(
                &frame_field,
                &format!("todos exceeds {max_items} items"),
            ));
        }

        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut in_progress_count = 0usize;
        let mut norm_todos: Vec<(String, String)> = Vec::new();
        for (todo_pos, item_v) in todos.iter().enumerate() {
            let todo_field = format!("{frame_field}.todos[{todo_pos}]");
            let Some(item) = item_v.as_object() else {
                return Err(proto_err(&todo_field, "must be an object"));
            };
            let Some(tid) = item.get("id").and_then(Value::as_str) else {
                return Err(proto_err(&todo_field, "id must be a non-empty string"));
            };
            if tid.trim().is_empty() {
                return Err(proto_err(&todo_field, "id must be a non-empty string"));
            }
            if tid.trim() != tid {
                return Err(proto_err(&todo_field, "id must already be normalized"));
            }
            if tid.chars().count() > TODO_MAX_ID_CHARS {
                return Err(proto_err(
                    &todo_field,
                    &format!("id exceeds {TODO_MAX_ID_CHARS} characters"),
                ));
            }
            if !seen_ids.insert(tid.to_string()) {
                return Err(proto_err(
                    &frame_field,
                    &format!("duplicate todo id '{tid}'"),
                ));
            }
            let Some(content) = item.get("content").and_then(Value::as_str) else {
                return Err(proto_err(&todo_field, "content must be a non-empty string"));
            };
            if content.trim().is_empty() {
                return Err(proto_err(&todo_field, "content must be a non-empty string"));
            }
            if content.trim() != content {
                return Err(proto_err(&todo_field, "content must already be normalized"));
            }
            if content.chars().count() > max_content_chars {
                return Err(proto_err(
                    &todo_field,
                    &format!("content exceeds {max_content_chars} characters"),
                ));
            }
            let Some(status) = item.get("status").and_then(Value::as_str) else {
                return Err(proto_err(&todo_field, "status is invalid"));
            };
            if !valid_statuses.contains(status) {
                return Err(proto_err(&todo_field, "status is invalid"));
            }
            if status == "in_progress" {
                in_progress_count += 1;
            }
            norm_todos.push((tid.to_string(), status.to_string()));
        }
        if in_progress_count > 1 {
            return Err(proto_err(
                &frame_field,
                "has more than one in_progress item",
            ));
        }

        let parent_todo_id = frame.get("parent_todo_id");
        if frame_pos == 0 {
            if parent_todo_id.is_some_and(|v| !v.is_null()) {
                return Err(proto_err(
                    &frame_field,
                    "root frame cannot have parent_todo_id",
                ));
            }
        } else {
            let Some(ptid) = parent_todo_id
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Err(proto_err(&frame_field, "child frame needs parent_todo_id"));
            };
            if ptid.chars().count() > TODO_MAX_ID_CHARS {
                return Err(proto_err(
                    &frame_field,
                    &format!("parent_todo_id exceeds {TODO_MAX_ID_CHARS} characters"),
                ));
            }
            let parent_items = normalized_stack.last().unwrap();
            let active_parent = parent_items
                .iter()
                .find(|(id, _)| id == ptid)
                .is_some_and(|(_, st)| st == "in_progress");
            if !active_parent {
                return Err(proto_err(
                    &frame_field,
                    "parent_todo_id must identify the active parent item",
                ));
            }
        }
        normalized_stack.push(norm_todos);
    }

    if !stack.is_empty() {
        let derived =
            stack.len() == 1 && normalized_stack[0].iter().all(|(_, st)| st == "completed");
        if root_completed != derived {
            return Err(proto_err(
                field,
                "root_completed disagrees with stack state",
            ));
        }
    }

    Ok(json!({ "kind": "v2_valid" }))
}

pub fn validate_resume_fields(payload: &Value) -> Result<Value, RpcError> {
    let Some(cfg) = payload.get("cfg").and_then(Value::as_object) else {
        return Err(proto_err("config", "must be an object"));
    };
    let note_kinds: HashSet<&str> = payload
        .get("note_kinds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let note_actions: HashSet<&str> = payload
        .get("note_actions")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let note_text_limit = payload
        .get("note_text_limit")
        .and_then(Value::as_u64)
        .unwrap_or(4000) as usize;
    let note_reason_limit = payload
        .get("note_reason_limit")
        .and_then(Value::as_u64)
        .unwrap_or(240) as usize;

    // contentPrefix
    let content_prefix = match cfg.get("contentPrefix") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => {
            let tname = match other {
                Value::Bool(_) => "bool",
                Value::Number(n) if n.is_i64() => "int",
                Value::Number(_) => "float",
                Value::Array(_) => "list",
                Value::Object(_) => "dict",
                _ => "object",
            };
            return Err(proto_err(
                "contentPrefix",
                &format!("must be a string, got {tname}"),
            ));
        }
    };

    // checkpointUsage
    let checkpoint_usage = match cfg.get("checkpointUsage") {
        None | Some(Value::Null) => Value::Null,
        Some(v @ Value::Object(_)) => v.clone(),
        _ => return Err(proto_err("checkpointUsage", "must be an object")),
    };

    // checkpointUsageComplete
    let checkpoint_usage_complete = match cfg.get("checkpointUsageComplete") {
        None | Some(Value::Null) => Value::Null,
        Some(v @ Value::Bool(_)) => v.clone(),
        _ => return Err(proto_err("checkpointUsageComplete", "must be a boolean")),
    };

    // checkpointApiRounds
    let checkpoint_api_rounds = match cfg.get("checkpointApiRounds") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            if arr.iter().any(|item| !item.is_object()) {
                return Err(proto_err(
                    "checkpointApiRounds",
                    "must be a list of objects",
                ));
            }
            arr.clone()
        }
        _ => {
            return Err(proto_err(
                "checkpointApiRounds",
                "must be a list of objects",
            ))
        }
    };

    // checkpointModifiedFiles
    let checkpoint_modified_files = match cfg.get("checkpointModifiedFiles") {
        None | Some(Value::Null) => Value::Null,
        Some(v) if check_int_nonneg(v) => v.clone(),
        _ => {
            return Err(proto_err(
                "checkpointModifiedFiles",
                "must be a non-negative integer",
            ))
        }
    };

    // checkpointModifiedFilesTruncated
    let modified_files_truncated = match cfg.get("checkpointModifiedFilesTruncated") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => {
            return Err(proto_err(
                "checkpointModifiedFilesTruncated",
                "must be a boolean",
            ))
        }
    };

    // checkpointModifiedFileList
    let checkpoint_modified_file_list = match cfg.get("checkpointModifiedFileList") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            for (pos, item) in arr.iter().enumerate() {
                let valid = match item {
                    Value::String(s) => !s.is_empty(),
                    Value::Object(m) => !m.is_empty(),
                    _ => false,
                };
                if !valid {
                    return Err(proto_err(
                        "checkpointModifiedFileList",
                        &format!("item {pos} must be a non-empty object or string"),
                    ));
                }
            }
            arr.clone()
        }
        _ => return Err(proto_err("checkpointModifiedFileList", "must be a list")),
    };

    // checkpointInjectedNotes
    let checkpoint_injected_notes = match cfg.get("checkpointInjectedNotes") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            if arr.iter().any(|item| !item.is_object()) {
                return Err(proto_err(
                    "checkpointInjectedNotes",
                    "must be a list of objects",
                ));
            }
            for (pos, item_v) in arr.iter().enumerate() {
                let item = item_v.as_object().unwrap();
                let kind_ok = item
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| note_kinds.contains(k));
                let text_ok = item
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.trim().is_empty() && t.chars().count() <= note_text_limit);
                let action_ok = item
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("prompt");
                let action_valid = !item.contains_key("action")
                    || (item.get("action").is_some_and(Value::is_string)
                        && note_actions.contains(action_ok));
                let llm_round_ok = match item.get("llmRound") {
                    None | Some(Value::Null) => true,
                    Some(v) => check_int_nonneg(v),
                };
                let str_keys_ok = ["attemptId", "taskId", "blockId", "reason"]
                    .iter()
                    .all(|k| matches!(item.get(*k), None | Some(Value::String(_))));
                let reason_len_ok = item
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .count()
                    <= note_reason_limit;
                if !(kind_ok
                    && text_ok
                    && action_valid
                    && llm_round_ok
                    && str_keys_ok
                    && reason_len_ok)
                {
                    return Err(proto_err(
                        "checkpointInjectedNotes",
                        &format!("note {pos} is malformed"),
                    ));
                }
            }
            arr.clone()
        }
        _ => {
            return Err(proto_err(
                "checkpointInjectedNotes",
                "must be a list of objects",
            ))
        }
    };

    let mut max_api_round = 0i64;
    for row in &checkpoint_api_rounds {
        if let Some(r) = row.get("round").and_then(Value::as_i64) {
            if r > 0 {
                max_api_round = max_api_round.max(r);
            }
        }
    }

    Ok(json!({
        "content_prefix": content_prefix,
        "checkpoint_usage": checkpoint_usage,
        "checkpoint_usage_complete": checkpoint_usage_complete,
        "checkpoint_api_rounds": checkpoint_api_rounds,
        "checkpoint_modified_files": checkpoint_modified_files,
        "checkpoint_modified_files_truncated": modified_files_truncated,
        "checkpoint_modified_file_list": checkpoint_modified_file_list,
        "checkpoint_injected_notes": checkpoint_injected_notes,
        "max_api_round": max_api_round,
    }))
}

pub fn format_interrupted_effect_note(payload: &Value) -> Value {
    let repeated: HashSet<&str> = payload
        .get("repeated_call_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let calls: Vec<&Map<String, Value>> = payload
        .get("effects")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("tool_call_id")
                        .and_then(Value::as_str)
                        .is_none_or(|cid| !repeated.contains(cid))
                })
                .collect()
        })
        .unwrap_or_default();
    if calls.is_empty() {
        return Value::Null;
    }
    let named: Vec<String> = calls
        .iter()
        .map(|c| {
            let tn = c.get("tool_name").and_then(Value::as_str).unwrap_or("");
            let ord = c
                .get("tool_ordinal")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let cid = c.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
            let oid = c.get("operation_id").and_then(Value::as_str).unwrap_or("");
            format!("{tn} #{ord} (call {cid}, operation_id {oid})")
        })
        .collect();
    Value::String(format!(
        "[Interrupted tool calls] An earlier attempt of this work was interrupted before these calls' completions were durably recorded, so each effect is unknown: {}. If a call's result appears above, rely on that result. Otherwise verify what it would have changed before repeating it; inspect_tool_effect with its operation_id records that you checked.",
        named.join("; ")
    ))
}
