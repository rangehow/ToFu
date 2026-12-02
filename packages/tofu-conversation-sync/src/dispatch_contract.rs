//! Durable classification and lineage receipt validation for accepted-attempt
//! recovery, ported from `lib/conversation_sync/dispatch_contract.py`.

use serde_json::{json, Map, Value};

pub const CONVERSATION_EXECUTOR_DISPATCH_MODE: &str = "conversation_executor";
const RESUME_OPERATIONS: &[&str] = &["continue", "checkpoint_resume", "answer_guidance"];
const RESUMABLE_STATUSES: &[&str] = &["interrupted", "truncated", "failed"];

pub fn normalize_attempt_dispatch_mode(value: Option<&str>) -> Result<String, String> {
    let mode = value.unwrap_or("");
    if mode.is_empty() || mode == CONVERSATION_EXECUTOR_DISPATCH_MODE {
        Ok(mode.to_owned())
    } else {
        Err("Invalid conversation attempt dispatch mode".to_owned())
    }
}

pub fn validate_resume_source_request(
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    projection_revision: i64,
) -> Result<(), String> {
    let c_len = conversation_id.chars().count();
    let t_len = turn_id.chars().count();
    let a_len = attempt_id.chars().count();
    if c_len == 0
        || c_len > 256
        || t_len == 0
        || t_len > 128
        || a_len == 0
        || a_len > 128
        || projection_revision < 0
    {
        return Err("prospective resume requires an exact source pin".to_owned());
    }
    Ok(())
}

/// Parse the storage response of `turn.resume.plan.read`.
pub fn parse_resume_source_snapshot(
    result: &Value,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    projection_revision: i64,
) -> Result<Value, String> {
    let err = || "Malformed resume source snapshot".to_owned();
    let Some(obj) = result.as_object() else {
        return Err(err());
    };
    let status = obj.get("status").and_then(Value::as_str);
    if obj.len() == 1 && matches!(status, Some("source_unavailable" | "stale_source")) {
        return Ok(json!({"kind": "status", "status": status.unwrap()}));
    }
    let rev_ok = match obj.get("projectionRevision") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64() == Some(projection_revision),
        _ => false,
    };
    let source_status = obj
        .get("sourceStatus")
        .and_then(Value::as_str)
        .unwrap_or("");
    if obj.len() == 6
        && status == Some("source_pinned")
        && obj.get("conversationId").and_then(Value::as_str) == Some(conversation_id)
        && obj.get("turnId").and_then(Value::as_str) == Some(turn_id)
        && obj.get("attemptId").and_then(Value::as_str) == Some(attempt_id)
        && rev_ok
        && matches!(source_status, "failed" | "interrupted" | "truncated")
    {
        return Ok(json!({
            "kind": "snapshot",
            "conversationId": conversation_id,
            "turnId": turn_id,
            "attemptId": attempt_id,
            "projectionRevision": projection_revision,
            "sourceStatus": source_status,
        }));
    }
    Err(err())
}

pub fn validate_accepted_resume_target(
    accepted: &Value,
    attempt_id: &str,
    task_id: &str,
    turn_id: &str,
    conversation_id: &str,
) -> Result<(), String> {
    let Some(obj) = accepted.as_object() else {
        return Err("resume lineage target differs from accepted execution".to_owned());
    };
    let op = obj.get("operation").and_then(Value::as_str).unwrap_or("");
    if obj.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
        || obj.get("taskId").and_then(Value::as_str) != Some(task_id)
        || obj.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || obj.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || !RESUME_OPERATIONS.contains(&op)
        || obj.get("status").and_then(Value::as_str) != Some("running")
    {
        return Err("resume lineage target differs from accepted execution".to_owned());
    }
    Ok(())
}

pub fn extract_resume_source_receipt(
    accepted: &Map<String, Value>,
    attempt_id: &str,
    task_id: &str,
) -> Result<Map<String, Value>, String> {
    let err = || "resume lineage source receipt is missing or ambiguous".to_owned();
    let Some(receipt) = accepted
        .get("config")
        .and_then(Value::as_object)
        .and_then(|c| c.get("_resumeSource"))
        .and_then(Value::as_object)
    else {
        return Err(err());
    };
    if receipt.len() != 4
        || !receipt.contains_key("attemptId")
        || !receipt.contains_key("taskId")
        || !receipt.contains_key("status")
        || !receipt.contains_key("cause")
        || !receipt.values().all(Value::is_string)
    {
        return Err(err());
    }
    let src_att = receipt
        .get("attemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let src_task = receipt.get("taskId").and_then(Value::as_str).unwrap_or("");
    if src_att.is_empty() || src_task.is_empty() || src_att == attempt_id || src_task == task_id {
        return Err(err());
    }
    Ok(receipt.clone())
}

pub fn validate_resume_source_attempt(
    source: &Value,
    receipt: &Map<String, Value>,
    conversation_id: &str,
    turn_id: &str,
) -> Result<(), String> {
    let Some(obj) = source.as_object() else {
        return Err("resume lineage source differs from accepted receipt".to_owned());
    };
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    if obj.get("attemptId") != receipt.get("attemptId")
        || obj.get("taskId") != receipt.get("taskId")
        || obj.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || obj.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || !RESUMABLE_STATUSES.contains(&status)
        || Some(status) != receipt.get("status").and_then(Value::as_str)
    {
        return Err("resume lineage source differs from accepted receipt".to_owned());
    }
    Ok(())
}

pub fn validate_current_turn_running(
    current: &Value,
    turn_id: &str,
    conversation_id: &str,
    attempt_id: &str,
) -> Result<(), String> {
    let Some(obj) = current.as_object() else {
        return Err("resume lineage was superseded".to_owned());
    };
    if obj.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || obj.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || obj.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id)
        || obj.get("status").and_then(Value::as_str) != Some("running")
    {
        return Err("resume lineage was superseded".to_owned());
    }
    Ok(())
}

pub fn validate_ancestry_attempt(
    accepted: &Value,
    attempt_id: &str,
    task_id: &str,
    turn_id: &str,
    conversation_id: &str,
) -> Result<(), String> {
    let Some(obj) = accepted.as_object() else {
        return Err("resume producer is outside accepted ancestry".to_owned());
    };
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    let op = obj.get("operation").and_then(Value::as_str).unwrap_or("");
    if obj.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
        || obj.get("taskId").and_then(Value::as_str) != Some(task_id)
        || obj.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || obj.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || !RESUMABLE_STATUSES.contains(&status)
        || !RESUME_OPERATIONS.contains(&op)
    {
        return Err("resume producer is outside accepted ancestry".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dispatch_modes_and_validates_snapshots() {
        assert_eq!(normalize_attempt_dispatch_mode(None).unwrap(), "");
        assert_eq!(
            normalize_attempt_dispatch_mode(Some("conversation_executor")).unwrap(),
            "conversation_executor"
        );
        assert!(normalize_attempt_dispatch_mode(Some("invalid")).is_err());

        let pinned = json!({
            "status": "source_pinned",
            "conversationId": "c1",
            "turnId": "t1",
            "attemptId": "a1",
            "projectionRevision": 3,
            "sourceStatus": "interrupted"
        });
        let parsed = parse_resume_source_snapshot(&pinned, "c1", "t1", "a1", 3).unwrap();
        assert_eq!(parsed["kind"], "snapshot");
        assert_eq!(parsed["sourceStatus"], "interrupted");
    }
}
