use serde_json::{json, Map, Value};

use super::*;

/// Plan the file-changes CAS transition (`replay`, `pending_projection`, or error).
pub fn plan_file_changes_transition(
    operation: &str,
    command_id: &str,
    turn: &Map<String, Value>,
    local_undo_ok: bool,
) -> Result<Value, (String, String)> {
    let source_state = if operation == "undo" {
        "applied"
    } else {
        "undone"
    };
    let pending_state = if operation == "undo" {
        "undoing"
    } else {
        "redoing"
    };
    let target_state = if operation == "undo" {
        "undone"
    } else {
        "applied"
    };
    let projection = turn
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(raw_block) = projection.get("fileChanges").and_then(Value::as_object) else {
        return Err((
            "bad_request".to_owned(),
            "turn has no authoritative file changes block".to_owned(),
        ));
    };
    if !is_truthy(raw_block.get("files")) {
        return Err((
            "bad_request".to_owned(),
            "turn has no authoritative file changes block".to_owned(),
        ));
    }
    if raw_block.get("undoAvailable") == Some(&Value::Bool(false)) || !local_undo_ok {
        return Err((
            "bad_request".to_owned(),
            "Undo is unavailable for these file changes".to_owned(),
        ));
    }
    let state = raw_block
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("applied");
    let replay = raw_block.get("commandId").and_then(Value::as_str) == Some(command_id);
    if replay && state == target_state {
        return Ok(json!({
            "action": "idempotent_replay",
            "effect": raw_block.get("effect").cloned().unwrap_or(Value::Null),
            "sourceState": source_state,
            "targetState": target_state,
        }));
    }
    let block_task_id = raw_block
        .get("taskId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut needs_pending_write = false;
    let mut pending_projection = Value::Null;
    if !(replay && state == pending_state) {
        if state != source_state {
            return Err((
                "bad_request".to_owned(),
                format!("file changes are {state}; cannot {operation}"),
            ));
        }
        let mut next_block = raw_block.clone();
        next_block.insert("state".to_owned(), Value::String(pending_state.to_owned()));
        next_block.insert("commandId".to_owned(), Value::String(command_id.to_owned()));
        next_block.insert("error".to_owned(), Value::Null);
        let mut next_proj = projection;
        next_proj.insert("fileChanges".to_owned(), Value::Object(next_block));
        pending_projection = Value::Object(next_proj);
        needs_pending_write = true;
    }
    Ok(json!({
        "action": "proceed",
        "needsPendingWrite": needs_pending_write,
        "pendingProjection": pending_projection,
        "blockTaskId": block_task_id,
        "sourceState": source_state,
        "targetState": target_state,
    }))
}

/// Merge settled file-changes verdict into the current turn projection.
pub fn merge_file_changes_settlement(
    current: &Map<String, Value>,
    command_id: &str,
    state: &str,
    effect: Option<&Value>,
    error: Option<&Value>,
) -> Result<Map<String, Value>, String> {
    let mut projection = current
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(raw_block) = projection.get("fileChanges").and_then(Value::as_object) else {
        return Err("The file changes block disappeared before this command settled.".to_owned());
    };
    if raw_block.get("commandId").and_then(Value::as_str) != Some(command_id) {
        return Err("A newer file changes command replaced this command.".to_owned());
    }
    let mut block = raw_block.clone();
    block.insert("state".to_owned(), Value::String(state.to_owned()));
    if let Some(eff) = effect.filter(|v| !v.is_null()) {
        block.insert("effect".to_owned(), eff.clone());
    }
    if let Some(err_val) = error.filter(|v| is_truthy(Some(*v))) {
        block.insert("error".to_owned(), err_val.clone());
    } else {
        block.remove("error");
    }
    projection.insert("fileChanges".to_owned(), Value::Object(block));
    Ok(projection)
}

/// Classify project file mutation result in `runtime._mutate_file_changes`.
pub fn classify_file_mutation_outcome(operation: &str, result: &Value) -> Value {
    let Some(outcome) = result.as_object() else {
        return json!({
            "kind": "fault",
            "message": "Project file command returned an invalid result",
        });
    };
    let failed: Vec<&Map<String, Value>> = outcome
        .get("details")
        .and_then(Value::as_object)
        .and_then(|d| d.get("failed"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let reasons: String = failed
        .iter()
        .map(|row| {
            format!(
                "{}: {}",
                row.get("path")
                    .map(|v| v
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string()))
                    .unwrap_or_else(|| "None".to_owned()),
                row.get("reason")
                    .map(|v| v
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string()))
                    .unwrap_or_else(|| "None".to_owned()),
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    if failed
        .iter()
        .any(|row| row.get("refused") != Some(&Value::Bool(true)))
    {
        return json!({"kind": "fault", "message": format!("Could not {operation} {reasons}")});
    }
    if outcome.get("ok") == Some(&Value::Bool(false)) {
        if outcome.get("refused") != Some(&Value::Bool(true)) {
            return json!({
                "kind": "fault",
                "message": format!("Could not {operation} the turn's file changes: internal error"),
            });
        }
        let msg = outcome
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Project file command failed");
        return json!({"kind": "bad_request", "message": msg});
    }
    if operation == "undo" {
        if !failed.is_empty() {
            return json!({"kind": "bad_request", "message": format!("Could not undo {reasons}")});
        }
        if !is_truthy(outcome.get("undone")) {
            return json!({
                "kind": "bad_request",
                "message": "No recorded file changes remain to undo for this turn",
            });
        }
    }
    json!({"kind": "ok", "outcome": Value::Object(outcome.clone())})
}

/// Host-local file-change check matching `lib.project_mod.receipts.is_host_file_change`.
pub fn is_host_file_change(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    let src_ok = match obj.get("source") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s == "local",
        _ => false,
    };
    let root = match obj.get("rootPath") {
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    src_ok && !root.starts_with("remote:")
}

/// Local undo availability matching `lib.conversation_sync.file_change_policy.local_undo_available`.
pub fn local_undo_available(files: &Value, truncated: bool) -> bool {
    if truncated {
        return false;
    }
    let Some(arr) = files.as_array() else {
        return false;
    };
    if arr.is_empty() {
        return false;
    }
    arr.iter().all(|row| {
        is_host_file_change(row)
            && row
                .as_object()
                .is_some_and(|o| o.get("undoAvailable") != Some(&Value::Bool(false)))
    })
}

/// Validate `mutate_turn_file_changes` inputs and plan the transition in one pass.
pub fn plan_file_changes_command(
    operation: &str,
    body: &Map<String, Value>,
    turn: &Map<String, Value>,
    local_undo_override: Option<bool>,
) -> Value {
    if operation != "undo" && operation != "redo" {
        return json!({"ok": false, "kind": "value_error", "message": "invalid file changes operation"});
    }
    let command_id = body.get("commandId").and_then(Value::as_str).unwrap_or("");
    if command_id.is_empty() {
        return json!({"ok": false, "kind": "bad_request", "field": "commandId", "message": "commandId required"});
    }
    if body
        .get("expectedProjectionRevision")
        .is_none_or(Value::is_null)
    {
        return json!({"ok": false, "kind": "bad_request", "field": "expectedProjectionRevision", "message": "expectedProjectionRevision required"});
    }
    let local_undo_ok = local_undo_override.unwrap_or_else(|| {
        turn.get("projection")
            .and_then(Value::as_object)
            .and_then(|p| p.get("fileChanges"))
            .and_then(Value::as_object)
            .is_some_and(|fc| {
                let truncated = is_truthy(fc.get("truncated"));
                fc.get("files")
                    .is_some_and(|files| local_undo_available(files, truncated))
            })
    });
    match plan_file_changes_transition(operation, command_id, turn, local_undo_ok) {
        Ok(plan) => json!({
            "ok": true,
            "commandId": command_id,
            "plan": plan,
            "currentAttemptId": turn.get("currentAttemptId").and_then(Value::as_str).unwrap_or(""),
        }),
        Err((kind, msg)) => json!({"ok": false, "kind": kind, "message": msg}),
    }
}
