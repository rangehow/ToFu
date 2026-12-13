//! Durable classification and lineage receipt validation for accepted-attempt
//! recovery, ported from `packages/tofu-conversation-sync/src`.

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

/// Validate raw JSON-encoded resume source pin parameters (type & i64-bound checks).
pub fn validate_resume_source_request_value(
    conversation_id: &Value,
    turn_id: &Value,
    attempt_id: &Value,
    projection_revision: &Value,
) -> Result<(), String> {
    let err = || "prospective resume requires an exact source pin".to_owned();
    let cid = conversation_id.as_str().ok_or_else(err)?;
    let tid = turn_id.as_str().ok_or_else(err)?;
    let aid = attempt_id.as_str().ok_or_else(err)?;
    let rev = match projection_revision {
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
    .ok_or_else(err)?;
    validate_resume_source_request(cid, tid, aid, rev)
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

pub fn classify_resume_source_error(code: &str, message: &str) -> &'static str {
    if matches!(code, "unknown_operation" | "operation_not_implemented")
        || (code == "database_protocol_error" && message == "Unknown storage operation")
    {
        "source_unavailable"
    } else {
        "reraise"
    }
}

pub fn extract_task_resume_identities(task: &Map<String, Value>) -> Result<Value, String> {
    let config = task.get("config").and_then(Value::as_object);
    let pick = |primary: Option<&Value>, fallback: Option<&Value>| -> Option<String> {
        primary
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| fallback.and_then(Value::as_str).filter(|s| !s.is_empty()))
            .map(str::to_owned)
    };
    let attempt_id = pick(
        task.get("_attemptId"),
        config.and_then(|c| c.get("_attemptId")),
    );
    let turn_id = pick(task.get("_turnId"), config.and_then(|c| c.get("_turnId")));
    let conv_id = pick(task.get("convId"), None);
    let task_id = pick(task.get("id"), None);
    match (attempt_id, turn_id, conv_id, task_id) {
        (Some(a), Some(t), Some(c), Some(id)) => Ok(json!({
            "attemptId": a,
            "turnId": t,
            "conversationId": c,
            "taskId": id,
        })),
        _ => Err("resume lineage requires bound task identities".to_owned()),
    }
}

pub fn step_producer_ancestry_budget(
    attempt_id: &str,
    task_id: &str,
    seen: &[String],
    remaining: i64,
) -> Result<i64, String> {
    let next = remaining - (attempt_id.len() as i64) - (task_id.len() as i64) - 128;
    if seen.iter().any(|s| s == attempt_id) || next < 0 {
        return Err("resume producer ancestry is cyclic or exceeds its byte bound".to_owned());
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dispatch_modes_and_validates_snapshots() {
        assert_eq!(normalize_attempt_dispatch_mode(None).unwrap(), "");
        assert_eq!(normalize_attempt_dispatch_mode(Some("")).unwrap(), "");
        assert_eq!(
            normalize_attempt_dispatch_mode(Some("conversation_executor")).unwrap(),
            "conversation_executor"
        );
        assert_eq!(
            normalize_attempt_dispatch_mode(Some("invalid")),
            Err("Invalid conversation attempt dispatch mode".to_owned())
        );

        // Snapshot parsing: pinned (all 3 resumable statuses), status-only variants, and malformed rejections.
        for src_status in ["interrupted", "failed", "truncated"] {
            let pinned = json!({
                "status": "source_pinned",
                "conversationId": "c1",
                "turnId": "t1",
                "attemptId": "a1",
                "projectionRevision": 3,
                "sourceStatus": src_status
            });
            let parsed = parse_resume_source_snapshot(&pinned, "c1", "t1", "a1", 3).unwrap();
            assert_eq!(parsed["kind"], "snapshot");
            assert_eq!(parsed["sourceStatus"], src_status);
            assert_eq!(parsed["projectionRevision"], 3);
        }
        assert_eq!(
            parse_resume_source_snapshot(
                &json!({"status": "source_unavailable"}),
                "c1",
                "t1",
                "a1",
                3
            ),
            Ok(json!({"kind": "status", "status": "source_unavailable"}))
        );
        assert_eq!(
            parse_resume_source_snapshot(&json!({"status": "stale_source"}), "c1", "t1", "a1", 3),
            Ok(json!({"kind": "status", "status": "stale_source"}))
        );
        for bad_snap in [
            json!(null),
            json!({"status": "source_unavailable", "extra": 1}),
            json!({"status": "source_pinned", "conversationId": "c1", "turnId": "t1", "attemptId": "a1", "projectionRevision": 3, "sourceStatus": "completed"}),
            json!({"status": "source_pinned", "conversationId": "c2", "turnId": "t1", "attemptId": "a1", "projectionRevision": 3, "sourceStatus": "failed"}),
            json!({"status": "source_pinned", "conversationId": "c1", "turnId": "t1", "attemptId": "a1", "projectionRevision": 3.0, "sourceStatus": "failed"}),
            json!({"status": "source_pinned", "conversationId": "c1", "turnId": "t1", "attemptId": "a1", "projectionRevision": 4, "sourceStatus": "failed"}),
        ] {
            assert_eq!(
                parse_resume_source_snapshot(&bad_snap, "c1", "t1", "a1", 3),
                Err("Malformed resume source snapshot".to_owned()),
                "must reject {bad_snap}"
            );
        }

        // Resume error classification.
        assert_eq!(
            classify_resume_source_error("unknown_operation", ""),
            "source_unavailable"
        );
        assert_eq!(
            classify_resume_source_error("operation_not_implemented", ""),
            "source_unavailable"
        );
        assert_eq!(
            classify_resume_source_error("database_protocol_error", "Unknown storage operation"),
            "source_unavailable"
        );
        assert_eq!(
            classify_resume_source_error("database_protocol_error", "other error"),
            "reraise"
        );
        assert_eq!(
            classify_resume_source_error("timeout", "Unknown storage operation"),
            "reraise"
        );

        // Resume source request validation boundaries.
        let pin_err = Err("prospective resume requires an exact source pin".to_owned());
        assert_eq!(
            validate_resume_source_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!("a1"),
                &json!(0)
            ),
            Ok(())
        );
        assert_eq!(
            validate_resume_source_request_value(
                &json!("c".repeat(256)),
                &json!("t".repeat(128)),
                &json!("a".repeat(128)),
                &json!(i64::MAX)
            ),
            Ok(())
        );
        for (c, t, a, r) in [
            (json!("c1"), json!("t1"), json!("a1"), json!(true)),
            (json!("c1"), json!("t1"), json!("a1"), json!(1.0)),
            (json!("c1"), json!("t1"), json!("a1"), json!(-1)),
            (
                json!("c1"),
                json!("t1"),
                json!("a1"),
                json!(9_223_372_036_854_775_808_u64),
            ),
            (json!(""), json!("t1"), json!("a1"), json!(0)),
            (json!("c".repeat(257)), json!("t1"), json!("a1"), json!(0)),
            (json!("c1"), json!("t".repeat(129)), json!("a1"), json!(0)),
            (json!("c1"), json!("t1"), json!("a".repeat(129)), json!(0)),
            (json!(1), json!("t1"), json!("a1"), json!(0)),
        ] {
            assert_eq!(
                validate_resume_source_request_value(&c, &t, &a, &r),
                pin_err
            );
        }
    }

    #[test]
    fn validates_lineage_target_receipt_source_ancestry_and_budget() {
        // Accepted resume target accepts all 3 resume operations while running, refuses others.
        for op in ["continue", "checkpoint_resume", "answer_guidance"] {
            let target = json!({
                "attemptId": "a2",
                "taskId": "task-2",
                "turnId": "t1",
                "conversationId": "c1",
                "operation": op,
                "status": "running"
            });
            assert_eq!(
                validate_accepted_resume_target(&target, "a2", "task-2", "t1", "c1"),
                Ok(())
            );
        }
        let target_err = Err("resume lineage target differs from accepted execution".to_owned());
        assert_eq!(
            validate_accepted_resume_target(&Value::Null, "a2", "task-2", "t1", "c1"),
            target_err
        );
        assert_eq!(
            validate_accepted_resume_target(
                &json!({"attemptId": "a2", "taskId": "task-2", "turnId": "t1", "conversationId": "c1", "operation": "start", "status": "running"}),
                "a2",
                "task-2",
                "t1",
                "c1"
            ),
            target_err
        );
        assert_eq!(
            validate_accepted_resume_target(
                &json!({"attemptId": "a2", "taskId": "task-2", "turnId": "t1", "conversationId": "c1", "operation": "continue", "status": "completed"}),
                "a2",
                "task-2",
                "t1",
                "c1"
            ),
            target_err
        );

        // Resume source receipt extraction enforces 4 string keys and forbids self-reference.
        let receipt_err = Err("resume lineage source receipt is missing or ambiguous".to_owned());
        let accepted = json!({
            "config": {
                "_resumeSource": {
                    "attemptId": "a1",
                    "taskId": "task-1",
                    "status": "interrupted",
                    "cause": "restart"
                }
            }
        });
        let extracted =
            extract_resume_source_receipt(accepted.as_object().unwrap(), "a2", "task-2").unwrap();
        assert_eq!(extracted["attemptId"], "a1");
        assert_eq!(extracted["taskId"], "task-1");
        // Self-referencing attemptId or taskId is refused.
        assert_eq!(
            extract_resume_source_receipt(accepted.as_object().unwrap(), "a1", "task-2"),
            receipt_err
        );
        assert_eq!(
            extract_resume_source_receipt(accepted.as_object().unwrap(), "a2", "task-1"),
            receipt_err
        );
        // Extra key, non-string value, empty id, or missing receipt are refused.
        for bad_acc in [
            json!({}),
            json!({"config": {"_resumeSource": {"attemptId": "a1", "taskId": "task-1", "status": "failed", "cause": "x", "extra": "y"}}}),
            json!({"config": {"_resumeSource": {"attemptId": "a1", "taskId": 1, "status": "failed", "cause": "x"}}}),
            json!({"config": {"_resumeSource": {"attemptId": "", "taskId": "task-1", "status": "failed", "cause": "x"}}}),
        ] {
            assert_eq!(
                extract_resume_source_receipt(bad_acc.as_object().unwrap(), "a2", "task-2"),
                receipt_err
            );
        }

        // Source attempt validation matches receipt and resumable status.
        let src_ok = json!({
            "attemptId": "a1",
            "taskId": "task-1",
            "conversationId": "c1",
            "turnId": "t1",
            "status": "interrupted"
        });
        assert_eq!(
            validate_resume_source_attempt(&src_ok, &extracted, "c1", "t1"),
            Ok(())
        );
        let src_err = Err("resume lineage source differs from accepted receipt".to_owned());
        assert_eq!(
            validate_resume_source_attempt(&Value::Null, &extracted, "c1", "t1"),
            src_err
        );
        assert_eq!(
            validate_resume_source_attempt(&src_ok, &extracted, "c2", "t1"),
            src_err
        );
        let mut wrong_status = src_ok.clone();
        wrong_status["status"] = json!("failed");
        assert_eq!(
            validate_resume_source_attempt(&wrong_status, &extracted, "c1", "t1"),
            src_err
        );

        // Current turn running check rejects superseded attemptId or terminal turn.
        let running = json!({
            "turnId": "t1",
            "conversationId": "c1",
            "currentAttemptId": "a2",
            "status": "running"
        });
        assert_eq!(
            validate_current_turn_running(&running, "t1", "c1", "a2"),
            Ok(())
        );
        let sup_err = Err("resume lineage was superseded".to_owned());
        assert_eq!(
            validate_current_turn_running(&Value::Null, "t1", "c1", "a2"),
            sup_err
        );
        assert_eq!(
            validate_current_turn_running(&running, "t1", "c1", "a1"),
            sup_err
        );

        // Ancestry attempt requires resumable status + resume operation.
        let anc_ok = json!({
            "attemptId": "a1",
            "taskId": "task-1",
            "turnId": "t1",
            "conversationId": "c1",
            "status": "truncated",
            "operation": "checkpoint_resume"
        });
        assert_eq!(
            validate_ancestry_attempt(&anc_ok, "a1", "task-1", "t1", "c1"),
            Ok(())
        );
        let anc_err = Err("resume producer is outside accepted ancestry".to_owned());
        assert_eq!(
            validate_ancestry_attempt(&Value::Null, "a1", "task-1", "t1", "c1"),
            anc_err
        );
        let mut anc_bad = anc_ok.clone();
        anc_bad["status"] = json!("completed");
        assert_eq!(
            validate_ancestry_attempt(&anc_bad, "a1", "task-1", "t1", "c1"),
            anc_err
        );

        // Task identity extraction prefers top-level fields over config fallback and rejects incomplete rows.
        let ids = extract_task_resume_identities(
            json!({"id": "t-1", "convId": "c1", "_attemptId": "top-a", "config": {"_attemptId": "cfg-a", "_turnId": "turn1"}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            ids,
            json!({"attemptId": "top-a", "turnId": "turn1", "conversationId": "c1", "taskId": "t-1"})
        );
        assert_eq!(
            extract_task_resume_identities(
                json!({"id": "t-1", "convId": "c1"}).as_object().unwrap()
            ),
            Err("resume lineage requires bound task identities".to_owned())
        );

        // Producer ancestry budget detects cycles and exact byte-bound exhaustion.
        let budget_err =
            Err("resume producer ancestry is cyclic or exceeds its byte bound".to_owned());
        assert_eq!(
            step_producer_ancestry_budget("a1", "t1", &["a1".into()], 1024),
            budget_err
        );
        assert_eq!(
            step_producer_ancestry_budget("a2", "t1", &["a1".into()], 200),
            Ok(68)
        );
        assert_eq!(step_producer_ancestry_budget("a2", "t1", &[], 132), Ok(0));
        assert_eq!(
            step_producer_ancestry_budget("a2", "t1", &[], 131),
            budget_err
        );
    }
}
