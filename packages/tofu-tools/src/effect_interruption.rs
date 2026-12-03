//! Close lost-worker file calls with an interruption observation, never success.
//!
//! Mirrors `lib/tools/effect_interruption.py`. The stored occurrence remains
//! the only evidence owner; this function only closes the model protocol pair.
//! No filesystem query, retry, approval, worker or new journal runs.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::result_envelope::{model_projection, tool_error_next_action};

fn is_lower_hex(value: &Value, size: usize) -> bool {
    value.as_str().is_some_and(|s| {
        s.len() == size
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

fn interruption_text(operation: &str, turn: &str) -> Option<String> {
    let arguments = json!({"operation_id": operation, "turn_id": turn}).to_string();
    let action = format!(
        "Call inspect_tool_effect({arguments}). Do not repeat the write automatically."
    );
    // A clipped identity would make the advertised query uncallable.
    if tool_error_next_action(Some(&action)) != action {
        return None;
    }
    let message = "The producing executor was retired before a tool response was captured. \
File publication remains unknown. This is an interruption observation, not a handler response, \
publication proof, task completion or approval.";
    let mut envelope = Map::new();
    envelope.insert("status".into(), json!("error"));
    envelope.insert("summary".into(), json!(message));
    envelope.insert("items".into(), json!([]));
    envelope.insert("artifactRef".into(), json!(""));
    envelope.insert("cursor".into(), json!(""));
    envelope.insert("truncated".into(), json!(false));
    envelope.insert("rawBytes".into(), json!(0));
    envelope.insert("visibleBytes".into(), json!(0));
    envelope.insert(
        "freshness".into(),
        json!({"observedAtMs": 0, "worldVersion": ""}),
    );
    envelope.insert("evidenceId".into(), json!(""));
    envelope.insert(
        "error".into(),
        json!({
            "code": "tool_effect_unknown",
            "retryable": false,
            "next_action": action,
            "message": message,
        }),
    );
    let (text, _) = model_projection(&envelope);
    Some(text)
}

/// Plan the exact current-attempt occurrences that own an interruption observation.
///
/// Each change names one row index and the three fields the Python transport
/// applies in place, so callers that still hold row references observe the
/// mutation. Invalid or foreign rows produce no change.
pub fn interrupted_file_effect_changes(
    projection: &Value,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    task_id: &str,
) -> Vec<Value> {
    if [conversation_id, turn_id, attempt_id, task_id]
        .iter()
        .any(|value| value.is_empty())
    {
        return Vec::new();
    }
    let Some(rounds) = projection.get("toolRounds").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut counts: HashMap<String, usize> = HashMap::new();
    for row in rounds {
        if let Some(operation) = row
            .get("executionEffect")
            .and_then(Value::as_object)
            .and_then(|effect| effect.get("operationId"))
            .and_then(Value::as_str)
        {
            *counts.entry(operation.to_owned()).or_insert(0) += 1;
        }
    }
    let mut changes = Vec::new();
    for (index, row) in rounds.iter().enumerate() {
        let Some(row) = row.as_object() else {
            continue;
        };
        if row.get("toolName").and_then(Value::as_str) != Some("write_file")
            || row.get("taskId").and_then(Value::as_str) != Some(task_id)
            || row.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
            || row.get("toolContent").is_some_and(|value| !value.is_null())
            || row.get("_providerAttemptDiscarded") == Some(&Value::Bool(true))
            || row.get("toolModelContent").is_some_and(|value| {
                !value.is_null() && value.as_array().is_none_or(|items| !items.is_empty())
            })
        {
            continue;
        }
        let Some(effect) = row.get("executionEffect").and_then(Value::as_object) else {
            continue;
        };
        if effect.get("scope").and_then(Value::as_str) != Some("attempt")
            || effect.get("recovery").and_then(Value::as_str) != Some("reconcile")
            || !matches!(
                effect.get("state").and_then(Value::as_str),
                Some("entered" | "unknown")
            )
        {
            continue;
        }
        let Some(operation) = effect.get("operationId").and_then(Value::as_str) else {
            continue;
        };
        let Some(reference) = effect.get("inspection").and_then(Value::as_object) else {
            continue;
        };
        let Some(publication) = effect.get("reconciliation").and_then(Value::as_object) else {
            continue;
        };
        let duplicate = counts.get(operation).copied().unwrap_or(0) != 1;
        if !is_lower_hex(&Value::String(operation.to_owned()), 32)
            || duplicate
            || reference.get("operationId").and_then(Value::as_str) != Some(operation)
            || reference.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
            || reference.get("turnId").and_then(Value::as_str) != Some(turn_id)
            || !is_lower_hex(reference.get("ownerScope").unwrap_or(&Value::Null), 24)
            || publication.get("kind").and_then(Value::as_str) != Some("project_file_write")
            || publication.get("taskId").and_then(Value::as_str) != Some(task_id)
        {
            continue;
        }
        let Some(text) = interruption_text(operation, turn_id) else {
            continue;
        };
        changes.push(json!({
            "index": index,
            "toolContent": text,
            "status": "aborted",
            "state": "unknown",
        }));
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Value {
        json!({
            "taskId": "task", "attemptId": "attempt", "toolCallId": "call",
            "toolName": "write_file",
            "toolArgs": {"path": "a.txt", "content": "hello", "append": true},
            "status": "running",
            "executionEffect": {
                "scope": "attempt", "recovery": "reconcile", "state": "entered",
                "operationId": "a".repeat(32),
                "inspection": {
                    "conversationId": "conv", "turnId": "turn",
                    "operationId": "a".repeat(32), "ownerScope": "b".repeat(24)
                },
                "reconciliation": {"kind": "project_file_write", "taskId": "task"}
            }
        })
    }

    fn apply(projection: &mut Value, changes: &[Value]) {
        for change in changes {
            let index = change["index"].as_u64().unwrap() as usize;
            let row = &mut projection["toolRounds"][index];
            row["toolContent"] = change["toolContent"].clone();
            row["status"] = change["status"].clone();
            row["executionEffect"]["state"] = change["state"].clone();
        }
    }

    #[test]
    fn records_exact_unknown_effect_and_is_idempotent() {
        let mut projection = json!({"toolRounds": [row()]});
        let changes = interrupted_file_effect_changes(&projection, "conv", "turn", "attempt", "task");
        assert_eq!(changes.len(), 1);
        apply(&mut projection, &changes);
        let row = &projection["toolRounds"][0];
        let content: Value = serde_json::from_str(row["toolContent"].as_str().unwrap()).unwrap();
        assert_eq!(content["status"], "error");
        assert_eq!(content["code"], "tool_effect_unknown");
        assert_eq!(content["retryable"], false);
        assert!(content["nextAction"]
            .as_str()
            .unwrap()
            .contains("\"turn_id\":\"turn\""));
        assert_eq!(row["status"], "aborted");
        assert_eq!(row["executionEffect"]["state"], "unknown");
        assert!(interrupted_file_effect_changes(&projection, "conv", "turn", "attempt", "task")
            .is_empty());
    }

    #[test]
    fn foreign_or_captured_rows_are_unchanged() {
        for mutate in [
            |row: &mut Value| row["taskId"] = json!("other"),
            |row: &mut Value| row["attemptId"] = json!("other"),
            |row: &mut Value| row["executionEffect"]["inspection"]["conversationId"] = json!("other"),
            |row: &mut Value| row["executionEffect"]["inspection"]["turnId"] = json!("other"),
            |row: &mut Value| row["executionEffect"]["inspection"]["operationId"] = json!("c".repeat(32)),
            |row: &mut Value| row["executionEffect"]["scope"] = json!("process"),
            |row: &mut Value| row["executionEffect"]["recovery"] = json!("read_only"),
            |row: &mut Value| row["executionEffect"]["state"] = json!("returned"),
            |row: &mut Value| row["toolName"] = json!("read_file"),
            |row: &mut Value| row["toolContent"] = json!(""),
            |row: &mut Value| row["toolModelContent"] = json!([{"a": 1}]),
            |row: &mut Value| row["_providerAttemptDiscarded"] = json!(true),
        ] {
            let mut changed = row();
            mutate(&mut changed);
            let projection = json!({"toolRounds": [changed]});
            assert!(interrupted_file_effect_changes(&projection, "conv", "turn", "attempt", "task")
                .is_empty());
        }
    }

    #[test]
    fn duplicate_operation_identity_is_not_observable_once() {
        let projection = json!({"toolRounds": [row(), row()]});
        assert!(interrupted_file_effect_changes(&projection, "conv", "turn", "attempt", "task")
            .is_empty());
    }
}
