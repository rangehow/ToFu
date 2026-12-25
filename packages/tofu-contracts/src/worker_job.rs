//! Canonical durable worker-job task kinds and active-job summary wire contract.
//!
//! Shared across `tofu-sql-authority`, `tofu-db`, `tofu-server`, and
//! `tofu-front-rs` so task-kind filters and `worker_job.active.list`
//! projections stay strictly aligned across every layer.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const CONVERSATION_ATTEMPT_TASK_KIND: &str =
    crate::conversation_dispatch::CONVERSATION_JOB_KIND;
pub const CONVERSATION_PLAN_TASK_KIND: &str = "conversation-plan";
pub const CONVERSATION_PLANNER_TASK_KIND: &str = crate::conversation_dispatch::PLANNER_JOB_KIND;

pub const CONVERSATION_ATTEMPT_TASK_PREFIX: &str = "conversation-attempt:";
pub const CONVERSATION_PLAN_TASK_PREFIX: &str = "conversation-plan:";

/// Task kinds checked by live conversation execution / abort / stall queries.
pub const CONVERSATION_ACTIVE_TASK_KINDS: &[&str] =
    &[CONVERSATION_ATTEMPT_TASK_KIND, CONVERSATION_PLAN_TASK_KIND];

/// All conversation-scoped worker job task kinds (including managed planner jobs).
pub const ALL_CONVERSATION_TASK_KINDS: &[&str] = &[
    CONVERSATION_ATTEMPT_TASK_KIND,
    CONVERSATION_PLAN_TASK_KIND,
    CONVERSATION_PLANNER_TASK_KIND,
];

/// Canonical wire projection returned for each row of `worker_job.active.list`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkerJobActiveSummary {
    #[serde(rename = "taskId")]
    pub task_id: String,
    #[serde(rename = "userId")]
    pub user_id: i64,
    #[serde(rename = "taskKind")]
    pub task_kind: String,
    #[serde(rename = "conversationId", default)]
    pub conversation_id: String,
    pub status: String,
    #[serde(rename = "createdAtMs")]
    pub created_at_ms: i64,
    #[serde(rename = "attemptId", default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
}

impl WorkerJobActiveSummary {
    /// Extract the conversation ID from a stored worker-job JSON payload object.
    pub fn conversation_id_from_payload(payload: &Map<String, Value>) -> String {
        match payload.get("conversationId") {
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        }
    }

    /// Extract the non-empty attempt ID from a stored worker-job JSON payload object, if present.
    pub fn attempt_id_from_payload(payload: &Map<String, Value>) -> Option<String> {
        payload
            .get("attemptId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
    }

    /// Construct a canonical active-job summary from storage row metadata and parsed payload object.
    pub fn from_row_and_payload(
        task_id: String,
        user_id: i64,
        task_kind: String,
        status: String,
        created_at_ms: i64,
        payload: &Map<String, Value>,
    ) -> Self {
        Self {
            task_id,
            user_id,
            task_kind,
            conversation_id: Self::conversation_id_from_payload(payload),
            status,
            created_at_ms,
            attempt_id: Self::attempt_id_from_payload(payload),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn canonical_task_kinds_match_wire_contract() {
        assert_eq!(CONVERSATION_ATTEMPT_TASK_KIND, "conversation-attempt");
        assert_eq!(CONVERSATION_PLAN_TASK_KIND, "conversation-plan");
        assert_eq!(CONVERSATION_PLANNER_TASK_KIND, "conversation-planner");
        assert_eq!(
            CONVERSATION_ACTIVE_TASK_KINDS,
            &["conversation-attempt", "conversation-plan"]
        );
        assert_eq!(
            ALL_CONVERSATION_TASK_KINDS,
            &[
                "conversation-attempt",
                "conversation-plan",
                "conversation-planner"
            ]
        );
    }

    #[test]
    fn active_summary_projects_attempt_id_only_when_present_and_roundtrips() {
        let with_attempt_payload = json!({
            "conversationId": "conv-1",
            "attemptId": "att-42",
        })
        .as_object()
        .unwrap()
        .clone();
        let with_attempt = WorkerJobActiveSummary::from_row_and_payload(
            "conversation-attempt:att-42".into(),
            7,
            CONVERSATION_ATTEMPT_TASK_KIND.into(),
            "running".into(),
            1_700_000_000_000,
            &with_attempt_payload,
        );
        let wire = serde_json::to_value(&with_attempt).unwrap();
        assert_eq!(
            wire,
            json!({
                "taskId": "conversation-attempt:att-42",
                "userId": 7,
                "taskKind": "conversation-attempt",
                "conversationId": "conv-1",
                "status": "running",
                "createdAtMs": 1_700_000_000_000_i64,
                "attemptId": "att-42",
            })
        );
        let decoded: WorkerJobActiveSummary = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, with_attempt);

        let without_attempt_payload = json!({
            "conversationId": "conv-2",
            "attemptId": "   ",
        })
        .as_object()
        .unwrap()
        .clone();
        let without_attempt = WorkerJobActiveSummary::from_row_and_payload(
            "timer:1".into(),
            7,
            "timer-poll".into(),
            "queued".into(),
            1_700_000_000_001,
            &without_attempt_payload,
        );
        let wire_without = serde_json::to_value(&without_attempt).unwrap();
        assert!(wire_without.get("attemptId").is_none());
        let decoded_without: WorkerJobActiveSummary = serde_json::from_value(wire_without).unwrap();
        assert_eq!(decoded_without, without_attempt);
    }
}
