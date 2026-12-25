//! Identity of durable project Worker assignment records.

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const NAMESPACE: &str = "project.worker.assignment.v1";
pub const LEGACY_KEY_PREFIX: &str = "asgn-";
pub const SQL_OWNER_SCOPED_CAPABILITY: &str = "ownerScopedWorkerAssignments";

/// Terminal assignment statuses (mirrored by the coordinator runtime).
pub fn is_terminal_status(status: Option<&str>) -> bool {
    matches!(status, Some("completed" | "failed" | "cancelled"))
}

/// An authoritative assignment record is live while it is non-terminal or
/// still carries an unsettled attempt.
///
/// Coordinator-initiated cancellations (`status == "cancelled"`) clear
/// `settled_attempt_id` and `pending_launch` after cancelling the worker turn;
/// when no pending launch or newer attempt supersedes an earlier settlement, a
/// cancelled record without `settled_attempt_id` is terminal and inactive.
pub fn assignment_record_is_active(doc: &Value) -> bool {
    let status = doc.get("status").and_then(Value::as_str);
    if !is_terminal_status(status) {
        return true;
    }
    if doc.get("pending_launch").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let attempt = doc
        .get("attempt_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let settled = doc
        .get("settled_attempt_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if status == Some("cancelled") && settled.is_none() {
        return false;
    }
    match attempt {
        Some(active) => settled != Some(active),
        None => false,
    }
}

/// The Worker conversation id for `assignment_id`.
///
/// This is the single identity used when a delegated Worker conversation is
/// created (`worker_conversation_id` on the assignment record), when that
/// Worker's `integration_checkpoint` submits its own `conversation_id` to the
/// landing queue, and when the queue canonicalizes an assignment id
/// (`asgn-*`) submitted by the Coordinator's `review_project_work`.
pub fn worker_conversation_id(assignment_id: &str) -> String {
    let digest = Sha256::digest(assignment_id.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("worker-{}", &hex[..16])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn worker_conversation_id_matches_the_delegated_worker_conversation_name() {
        assert_eq!(
            worker_conversation_id("asgn-711fda8d669e"),
            "worker-13a2f913db45b4a4"
        );
    }

    #[test]
    fn coordinator_cancelled_assignment_without_settled_attempt_is_inactive() {
        assert!(!assignment_record_is_active(&json!({
            "status": "cancelled",
            "attempt_id": "att-1",
            "cancel_cause": "coordinator_abort",
        })));
        assert!(!assignment_record_is_active(&json!({
            "status": "cancelled",
        })));
        assert!(assignment_record_is_active(&json!({
            "status": "cancelled",
            "attempt_id": "att-1",
            "pending_launch": true,
        })));
        assert!(assignment_record_is_active(&json!({
            "status": "cancelled",
            "attempt_id": "att-2",
            "settled_attempt_id": "att-1",
        })));
        assert!(!assignment_record_is_active(&json!({
            "status": "cancelled",
            "attempt_id": "att-2",
            "settled_attempt_id": "att-2",
        })));
        assert!(assignment_record_is_active(&json!({
            "status": "completed",
            "attempt_id": "att-2",
            "settled_attempt_id": "att-1",
        })));
        assert!(!assignment_record_is_active(&json!({
            "status": "completed",
            "attempt_id": "att-2",
            "settled_attempt_id": "att-2",
        })));
        assert!(assignment_record_is_active(&json!({
            "status": "running",
            "attempt_id": "att-1",
        })));
    }
}
