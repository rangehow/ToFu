//! Codex-style full progress snapshots for `todo_write`.
//!
//! Mirrors `packages/tofu-core-rs/src/tools_catalog` pure validation, state migration, Amazon Q
//! command compatibility translation, rendering, and replay compaction.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::tools_catalog::error::{ToolsError, ToolsResult};

pub const VALID_STATUSES: &[&str] = &["pending", "in_progress", "blocked", "completed"];
pub const TODO_STATE_VERSION: i64 = 3;
pub const TODO_MAX_ITEMS: usize = 24;
pub const TODO_MAX_CONTENT_CHARS: usize = 512;
pub const TODO_MAX_EXPLANATION_CHARS: usize = 2048;
pub const TODO_MAX_RESTORED_ITEMS: usize = 144;
pub const TODO_LIST_COMMANDS: &[&str] = &["create", "complete", "load", "add", "remove", "lookup"];

pub fn empty_state() -> Value {
    json!({
        "version": TODO_STATE_VERSION,
        "todos": [],
        "update_count": 0,
        "explanation": ""
    })
}

fn is_strict_int(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        return None;
    }
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
}

pub fn normalize_todos(
    raw: &Value,
    restoring: bool,
    board_projection: bool,
) -> ToolsResult<Vec<Value>> {
    let limit = if restoring {
        TODO_MAX_RESTORED_ITEMS
    } else {
        TODO_MAX_ITEMS
    };
    let Some(arr) = raw.as_array() else {
        return Err(ToolsError::value_error("todos must be an array"));
    };
    if !board_projection && arr.len() > limit {
        return Err(ToolsError::value_error(format!(
            "todos may contain at most {limit} items"
        )));
    }
    let mut rows = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(ToolsError::value_error(
                "each todo must be an object with content and status",
            ));
        };
        let Some(content) = obj.get("content").and_then(Value::as_str) else {
            return Err(ToolsError::value_error(
                "todo content must be a non-empty string",
            ));
        };
        if content.trim().is_empty() {
            return Err(ToolsError::value_error(
                "todo content must be a non-empty string",
            ));
        }
        if !board_projection && content.chars().count() > TODO_MAX_CONTENT_CHARS {
            return Err(ToolsError::value_error(format!(
                "todo content exceeds {TODO_MAX_CONTENT_CHARS} characters"
            )));
        }
        let Some(status) = obj.get("status").and_then(Value::as_str) else {
            return Err(ToolsError::value_error(
                "todo status must be pending, in_progress, blocked, or completed",
            ));
        };
        if !VALID_STATUSES.contains(&status) {
            return Err(ToolsError::value_error(
                "todo status must be pending, in_progress, blocked, or completed",
            ));
        }
        let final_content = if restoring {
            content.to_string()
        } else {
            content.trim().to_string()
        };
        rows.push(json!({"content": final_content, "status": status}));
    }
    Ok(rows)
}

pub fn incomplete_todos(todos: &Value) -> Vec<Value> {
    let Some(arr) = todos.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter(|t| {
            t.as_object()
                .is_some_and(|o| o.get("status").and_then(Value::as_str) != Some("completed"))
        })
        .cloned()
        .collect()
}

pub fn render_todo_list(todos: &Value) -> String {
    let Some(arr) = todos.as_array() else {
        return String::new();
    };
    let mut lines = Vec::with_capacity(arr.len());
    for item in arr {
        let status = item.get("status").and_then(Value::as_str).unwrap_or("");
        let box_s = if status == "completed" { "[x]" } else { "[ ]" };
        let marker = match status {
            "in_progress" => " ⏳",
            "blocked" => " [blocked]",
            _ => "",
        };
        let content = item.get("content").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("- {box_s} {content}{marker}"));
    }
    lines.join("\n")
}

fn board_projection(
    mut state: Map<String, Value>,
    todos: &Value,
    explanation: &Value,
    reference: &Value,
) -> ToolsResult<Value> {
    let Some(ref_obj) = reference.as_object() else {
        return Err(ToolsError::value_error(
            "boardRef must pin a positive bindingRevision and revision",
        ));
    };
    let keys_ok = ref_obj.len() == 2
        && ref_obj.contains_key("bindingRevision")
        && ref_obj.contains_key("revision")
        && ref_obj
            .values()
            .all(|v| is_strict_int(v).is_some_and(|n| n >= 1));
    if !keys_ok {
        return Err(ToolsError::value_error(
            "boardRef must pin a positive bindingRevision and revision",
        ));
    }
    let Some(expl) = explanation.as_str() else {
        return Err(ToolsError::value_error(
            "task board summary must be nonblank text",
        ));
    };
    if expl.trim().is_empty() {
        return Err(ToolsError::value_error(
            "task board summary must be nonblank text",
        ));
    }
    let normalized = normalize_todos(todos, true, true)?;
    state.insert("boardRef".into(), Value::Object(ref_obj.clone()));
    state.insert("explanation".into(), Value::String(expl.to_string()));
    state.insert("todos".into(), Value::Array(normalized));
    Ok(Value::Object(state))
}

pub fn normalise_state(raw: &Value, legacy_todos: Option<&Value>) -> ToolsResult<Value> {
    let mut state = match empty_state() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if raw.is_null() {
        if let Some(leg) = legacy_todos {
            if !leg.is_null() {
                state.insert(
                    "todos".into(),
                    Value::Array(normalize_todos(leg, true, false)?),
                );
            }
        }
        return Ok(Value::Object(state));
    }
    let Some(obj) = raw.as_object() else {
        return Err(ToolsError::value_error("todo state must be an object"));
    };
    let version = obj.get("version").and_then(is_strict_int);
    if !matches!(version, Some(2) | Some(TODO_STATE_VERSION)) {
        return Err(ToolsError::value_error("todo state version must be 2 or 3"));
    }
    let count = match obj.get("update_count") {
        None => Some(0),
        Some(v) => is_strict_int(v).filter(|&n| n >= 0),
    };
    let Some(count_val) = count else {
        return Err(ToolsError::value_error(
            "todo update_count must be a non-negative integer",
        ));
    };
    state.insert("update_count".into(), Value::Number(count_val.into()));

    if version == Some(TODO_STATE_VERSION) {
        if let Some(board_ref) = obj.get("boardRef") {
            let todos_v = obj.get("todos").unwrap_or(&Value::Null);
            let expl_v = obj.get("explanation").unwrap_or(&Value::Null);
            return board_projection(state, todos_v, expl_v, board_ref);
        }
        let expl_val = obj.get("explanation");
        let expl = match expl_val {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            _ => {
                return Err(ToolsError::value_error(
                    "todo explanation must be text of at most 2048 characters",
                ));
            }
        };
        if expl.chars().count() > TODO_MAX_EXPLANATION_CHARS {
            return Err(ToolsError::value_error(
                "todo explanation must be text of at most 2048 characters",
            ));
        }
        state.insert("explanation".into(), Value::String(expl.to_string()));
        let todos_val = obj.get("todos").unwrap_or(&Value::Null);
        state.insert(
            "todos".into(),
            Value::Array(normalize_todos(todos_val, true, false)?),
        );
        return Ok(Value::Object(state));
    }

    // Legacy v2 stack migration
    let Some(stack) = obj.get("stack").and_then(Value::as_array) else {
        return Err(ToolsError::value_error(
            "legacy todo stack must be a list of at most six frames",
        ));
    };
    if stack.len() > 6 {
        return Err(ToolsError::value_error(
            "legacy todo stack must be a list of at most six frames",
        ));
    }
    let mut rows: Vec<Value> = Vec::new();
    for frame in stack {
        let Some(frame_todos) = frame
            .as_object()
            .and_then(|f| f.get("todos"))
            .and_then(Value::as_array)
        else {
            return Err(ToolsError::value_error(
                "legacy todo frame must carry a todo list",
            ));
        };
        if frame_todos.len() > TODO_MAX_ITEMS {
            return Err(ToolsError::value_error(
                "legacy todo frame exceeds 24 items",
            ));
        }
        rows.extend(frame_todos.iter().cloned());
    }
    state.insert(
        "todos".into(),
        Value::Array(normalize_todos(&Value::Array(rows), true, false)?),
    );
    Ok(Value::Object(state))
}

pub fn board_todo_state(
    state: &Value,
    todos: &Value,
    explanation: &Value,
    binding_revision: &Value,
    revision: &Value,
) -> ToolsResult<Value> {
    let base_map = state.as_object().cloned().unwrap_or_default();
    let mut ref_map = Map::new();
    ref_map.insert("bindingRevision".into(), binding_revision.clone());
    ref_map.insert("revision".into(), revision.clone());
    let mut projected = board_projection(base_map, todos, explanation, &Value::Object(ref_map))?;
    if &projected != state {
        if let Some(obj) = projected.as_object_mut() {
            let prev = obj.get("update_count").and_then(Value::as_i64).unwrap_or(0);
            obj.insert("update_count".into(), Value::Number((prev + 1).into()));
        }
    }
    Ok(projected)
}

fn outcome(state: Value, reason: &str, no_op: bool) -> Value {
    let todos = state.get("todos").cloned().unwrap_or_else(|| json!([]));
    json!({
        "state": state,
        "todos": todos,
        "rejected": !reason.is_empty(),
        "no_op": no_op,
        "reason": reason,
    })
}

pub fn todo_list_command_name(args: &Map<String, Value>) -> String {
    let cmd = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if TODO_LIST_COMMANDS.contains(&cmd.as_str()) {
        cmd
    } else {
        String::new()
    }
}

fn todo_list_task_texts(raw: Option<&Value>) -> Vec<String> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    for item in arr {
        let text = if let Some(s) = item.as_str() {
            s
        } else if let Some(obj) = item.as_object() {
            ["content", "description", "title", "task", "text"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_str))
                .unwrap_or("")
        } else {
            continue;
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            texts.push(trimmed.to_string());
        }
    }
    texts
}

fn todo_list_indices(raw: Option<&Value>) -> Vec<usize> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut indices: Vec<usize> = Vec::new();
    for item in arr {
        if item.is_boolean() {
            continue;
        }
        let parsed: Option<i64> = if let Some(i) = item.as_i64() {
            Some(i)
        } else if let Some(u) = item.as_u64() {
            i64::try_from(u).ok()
        } else if let Some(f) = item.as_f64() {
            if f.is_finite() && f.fract() == 0.0 {
                Some(f as i64)
            } else {
                None
            }
        } else if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            let stripped = trimmed.strip_prefix('-').unwrap_or(trimmed);
            if !stripped.is_empty() && stripped.chars().all(|c| c.is_ascii_digit()) {
                trimmed.parse::<i64>().ok()
            } else {
                None
            }
        } else {
            None
        };
        if let Some(idx) = parsed {
            if idx >= 0 {
                let u = idx as usize;
                if !indices.contains(&u) {
                    indices.push(u);
                }
            }
        }
    }
    indices
}

fn translate_todo_list_command(
    state: &Value,
    args: &Map<String, Value>,
    command: &str,
) -> ToolsResult<(Option<Map<String, Value>>, String)> {
    let mut current: Vec<Value> = state
        .get("todos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if matches!(command, "load" | "lookup") {
        return Ok((
            None,
            format!("todo_list {command}: current checklist (no state change)."),
        ));
    }
    if command == "create" {
        let texts = todo_list_task_texts(args.get("tasks"));
        if texts.is_empty() {
            return Err(ToolsError::value_error(
                "todo_list create requires a non-empty tasks array",
            ));
        }
        let explanation = args
            .get("todo_list_description")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let todos: Vec<Value> = texts
            .into_iter()
            .map(|t| json!({"content": t, "status": "pending"}))
            .collect();
        let mut out = Map::new();
        out.insert("todos".into(), Value::Array(todos));
        out.insert("explanation".into(), explanation);
        return Ok((Some(out), String::new()));
    }
    if command == "add" {
        let texts = todo_list_task_texts(args.get("new_tasks"));
        if texts.is_empty() {
            return Err(ToolsError::value_error(
                "todo_list add requires a non-empty new_tasks array",
            ));
        }
        let positions = todo_list_indices(args.get("insert_indices"));
        for (i, text) in texts.into_iter().enumerate() {
            let row = json!({"content": text, "status": "pending"});
            let pos = if i < positions.len() {
                positions[i].min(current.len())
            } else {
                current.len()
            };
            current.insert(pos, row);
        }
    } else {
        if current.is_empty() {
            return Err(ToolsError::value_error(format!(
                "todo_list {command} found no active checklist; create one first"
            )));
        }
        if command == "complete" {
            for index in todo_list_indices(args.get("completed_indices")) {
                if index < current.len() {
                    if let Some(obj) = current[index].as_object_mut() {
                        obj.insert("status".into(), Value::String("completed".into()));
                    }
                }
            }
        } else if command == "remove" {
            let drop_set: HashSet<usize> = todo_list_indices(args.get("remove_indices"))
                .into_iter()
                .collect();
            let prev_len = current.len();
            current = current
                .into_iter()
                .enumerate()
                .filter(|(i, _)| !drop_set.contains(i))
                .map(|(_, v)| v)
                .collect();
            if current.len() == prev_len {
                return Err(ToolsError::value_error(
                    "todo_list remove: no remove_indices matched the checklist",
                ));
            }
        }
    }
    let mut out = Map::new();
    out.insert("todos".into(), Value::Array(current));
    out.insert(
        "explanation".into(),
        state
            .get("explanation")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    Ok((Some(out), String::new()))
}

pub fn apply_todo_operation(current_state: &Value, fn_args: &Value) -> ToolsResult<Value> {
    let state = normalise_state(current_state, None)?;
    let Some(args_obj) = fn_args.as_object() else {
        return Ok(outcome(
            state,
            "arguments must be an object containing todos",
            false,
        ));
    };

    let eval = (|| -> ToolsResult<Result<Value, (Vec<Value>, String)>> {
        if let Some(op_val) = args_obj.get("operation") {
            let ok = op_val.is_null() || matches!(op_val.as_str(), Some("" | "sync" | "replan"));
            if !ok {
                return Err(ToolsError::value_error(
                    "nested or unknown operations are no longer supported; submit the full todo list",
                ));
            }
        }
        let command = todo_list_command_name(args_obj);
        let owned_args;
        let active_args: &Map<String, Value> = if !command.is_empty()
            && (!args_obj.contains_key("todos")
                || args_obj.get("_todo_list_command").is_some_and(|v| {
                    matches!(v, Value::Bool(true)) || matches!(v, Value::String(s) if !s.is_empty())
                })) {
            let (translated, note) = translate_todo_list_command(&state, args_obj, &command)?;
            match translated {
                None => {
                    let mut res = outcome(state.clone(), "", true);
                    if let Some(m) = res.as_object_mut() {
                        m.insert("note".into(), Value::String(note));
                    }
                    return Ok(Ok(res));
                }
                Some(t) => {
                    owned_args = t;
                    &owned_args
                }
            }
        } else {
            args_obj
        };

        let Some(todos_raw) = active_args.get("todos") else {
            return Err(ToolsError::value_error(
                "todos is required; submit the full current plan",
            ));
        };
        let todos = normalize_todos(todos_raw, false, false)?;
        let expl_raw = active_args
            .get("explanation")
            .or_else(|| active_args.get("reason"));
        let explanation = match expl_raw {
            None => String::new(),
            Some(Value::String(s)) => {
                if s.chars().count() > TODO_MAX_EXPLANATION_CHARS {
                    return Err(ToolsError::value_error(format!(
                        "explanation exceeds {TODO_MAX_EXPLANATION_CHARS} characters"
                    )));
                }
                s.trim().to_string()
            }
            Some(_) => return Err(ToolsError::value_error("explanation must be a string")),
        };
        Ok(Err((todos, explanation)))
    })();

    let (todos, explanation) = match eval {
        Err(err) => return Ok(outcome(state, &err.message, false)),
        Ok(Ok(early)) => return Ok(early),
        Ok(Err(pair)) => pair,
    };

    let update_count = state
        .get("update_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_todos = state.get("todos").and_then(Value::as_array);
    let prev_expl = state
        .get("explanation")
        .and_then(Value::as_str)
        .unwrap_or("");
    if update_count > 0 && prev_todos == Some(&todos) && explanation == prev_expl {
        return Ok(outcome(state, "", true));
    }

    Ok(outcome(
        json!({
            "version": TODO_STATE_VERSION,
            "todos": todos,
            "explanation": explanation,
            "update_count": update_count + 1,
        }),
        "",
        false,
    ))
}

pub fn render_todo_snapshot(state: &Value, explanation_label: &str) -> String {
    if state
        .get("boardRef")
        .is_some_and(|v| !v.is_null() && !v.as_object().is_some_and(Map::is_empty))
    {
        let count = state
            .get("todos")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        return format!(
            "Task board with {count} checklist items. Read the current state with update_task_progress(read={{}}); use changes to leave unrelated tasks intact."
        );
    }
    let body = render_todo_list(state.get("todos").unwrap_or(&Value::Null));
    let body = if body.is_empty() {
        "The accepted todo list is empty.".to_string()
    } else {
        body
    };
    let expl = state
        .get("explanation")
        .and_then(Value::as_str)
        .unwrap_or("");
    if expl.is_empty() {
        body
    } else {
        format!("{body}\n{explanation_label}: {expl}")
    }
}

pub fn result_text(outcome_val: &Value) -> String {
    let todos = outcome_val
        .get("todos")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rejected = outcome_val
        .get("rejected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let no_op = outcome_val
        .get("no_op")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut prefix = if rejected {
        let reason = outcome_val
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        format!("Checklist update rejected: {reason}.")
    } else if no_op {
        outcome_val
            .get("note")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Checklist unchanged (identical snapshot).")
            .to_string()
    } else {
        let done = todos
            .iter()
            .filter(|t| t.get("status").and_then(Value::as_str) == Some("completed"))
            .count();
        let mut s = format!("Checklist updated: {done}/{} completed.", todos.len());
        if let Some(note) = outcome_val
            .get("publication")
            .and_then(Value::as_object)
            .and_then(|p| p.get("note"))
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        {
            s.push(' ');
            s.push_str(note);
        }
        s
    };
    let snap = render_todo_snapshot(
        outcome_val.get("state").unwrap_or(&Value::Null),
        "Explanation",
    );
    prefix.push('\n');
    prefix.push_str(&snap);
    prefix
}

pub fn compact_todo_rounds_for_replay(rounds: &[Value]) -> Vec<Value> {
    let todo_indexes: Vec<usize> = rounds
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.as_object()
                .and_then(|o| o.get("toolName"))
                .and_then(Value::as_str)
                == Some("todo_write")
        })
        .map(|(i, _)| i)
        .collect();
    if todo_indexes.len() <= 1 {
        return rounds.to_vec();
    }
    let mut effective: Vec<usize> = Vec::new();
    for &idx in &todo_indexes {
        let row = &rounds[idx];
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        if !status.is_empty() && status != "done" {
            continue;
        }
        let meta = row
            .get("results")
            .and_then(Value::as_array)
            .and_then(|r| r.first())
            .and_then(Value::as_object);
        if let Some(m) = meta {
            let result_status = m
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let is_err = m.get("isError").and_then(Value::as_bool).unwrap_or(false)
                || m.get("is_error").and_then(Value::as_bool).unwrap_or(false)
                || m.get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .eq_ignore_ascii_case("error")
                || matches!(
                    result_status.as_str(),
                    "error" | "failed" | "failure" | "rejected" | "aborted"
                );
            if is_err {
                continue;
            }
            let rej = m
                .get("todoRejected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let noop = m.get("todoNoop").and_then(Value::as_bool).unwrap_or(false);
            if !rej && !noop {
                effective.push(idx);
            }
        } else {
            effective.push(idx);
        }
    }
    let mut keep: HashSet<usize> = HashSet::new();
    if let Some(&last_todo) = todo_indexes.last() {
        keep.insert(last_todo);
    }
    if let Some(&last_eff) = effective.last() {
        keep.insert(last_eff);
    }
    let todo_set: HashSet<usize> = todo_indexes.into_iter().collect();
    rounds
        .iter()
        .enumerate()
        .filter(|(i, _)| !todo_set.contains(i) || keep.contains(i))
        .map(|(_, v)| v.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todo_operation_accepts_and_detects_noop() {
        let out1 = apply_todo_operation(
            &Value::Null,
            &json!({"todos": [{"content": "Ship Rust", "status": "in_progress"}], "explanation": "plan"}),
        )
        .unwrap();
        assert_eq!(out1["rejected"], false);
        assert_eq!(out1["no_op"], false);
        assert_eq!(out1["state"]["update_count"], 1);
        let txt = result_text(&out1);
        assert!(txt.contains("Checklist updated: 0/1 completed."));
        assert!(txt.contains("⏳"));

        let out2 = apply_todo_operation(
            &out1["state"],
            &json!({"todos": [{"content": "Ship Rust", "status": "in_progress"}], "explanation": "plan"}),
        )
        .unwrap();
        assert_eq!(out2["no_op"], true);
    }
}
