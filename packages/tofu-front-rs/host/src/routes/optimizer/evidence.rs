//! Read optimizer evidence from the authenticated owner's durable records.

use super::NativeRoutes;
use crate::routes::RouteStorageError;
use serde_json::{json, Map, Value};
use tofu_knowledge_studio::optimizer::signals;

pub(super) const DEFAULT_WINDOW_HOURS: i64 = 24;
pub(super) const MAX_WINDOW_HOURS: i64 = 336;
// The native proposer reads at most fifteen prior action receipts.
const PRIOR_ACTIONS_IN_PROMPT: i64 = 15;

#[derive(Debug)]
pub(super) enum EvidenceError {
    Storage(RouteStorageError),
    Invalid,
}

impl From<RouteStorageError> for EvidenceError {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

pub(super) async fn collect(
    routes: &NativeRoutes,
    owner: i64,
    window_hours: i64,
) -> Result<Value, EvidenceError> {
    let payload = |fields: Value| {
        let mut map = fields.as_object().expect("static evidence payload").clone();
        map.insert("user_id".into(), json!(owner));
        map
    };
    let (tasks, daily_cost, actions) = tokio::try_join!(
        routes.query(
            "scheduler.task.list",
            payload(json!({"limit":0,"enabled_only":true}))
        ),
        routes.query("daily_cost.latest", payload(json!({}))),
        routes.query(
            "optimizer.action.list",
            payload(json!({
                "limit":PRIOR_ACTIONS_IN_PROMPT,"include_reverted":true
            }))
        ),
    )?;
    project(
        tasks,
        daily_cost,
        actions,
        window_hours,
        &crate::routes::local_iso_now(),
    )
}

fn project(
    tasks: Value,
    daily_cost: Value,
    actions: Value,
    window_hours: i64,
    generated_at: &str,
) -> Result<Value, EvidenceError> {
    if !tasks.is_array()
        || !actions.is_array()
        || (!daily_cost.is_null()
            && (!daily_cost["date"].is_string() || !daily_cost["conversations"].is_object()))
    {
        return Err(EvidenceError::Invalid);
    }
    let scheduler = signals::op_analyze_scheduler_signals(&json!({"rows":tasks}))
        .map_err(|_| EvidenceError::Invalid)?;
    let cost = signals::op_analyze_cost_outliers(&json!({"row":daily_cost}))
        .map_err(|_| EvidenceError::Invalid)?;
    let action_fields = [
        ("id", "id"),
        ("p_action_type", "action_type"),
        ("p_status", "proposal_status"),
        ("applied_at", "applied_at"),
        ("expires_at", "expires_at"),
        ("reverted_at", "reverted_at"),
    ];
    let prior_actions = actions
        .as_array()
        .expect("validated actions")
        .iter()
        .map(|row| {
            action_fields
                .into_iter()
                .map(|(source, target)| (target.to_owned(), row[source].clone()))
                .collect::<Map<String, Value>>()
        })
        .collect::<Vec<_>>();
    // These observations are snapshots, not samples within a rolling window.
    Ok(json!({
        "window_hours":window_hours, "generated_at":generated_at,
        "failing_scheduled_tasks":scheduler["failing_scheduled_tasks"],
        "idle_proactive_tasks":scheduler["idle_proactive_tasks"],
        "top_cost_conversations":cost["top_cost_conversations"],
        "prior_actions":prior_actions,
        "unavailable_signals":[
            "application_log", "audit_log", "error_log", "conversation_tool_distribution",
            "cache_read_share_divergence", "daily_report_snippets", "post_apply_metrics"
        ],
        "source_coverage":{
            "scheduler":"lifetime", "latest_cost_date":daily_cost["date"],
            "prior_actions":"latest_receipts"
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_optimizer_evidence_preserves_scope_and_drops_raw_payloads() {
        let report = project(
            json!([{"id":"task","name":"Failing task","run_count":10,"fail_count":9,
                    "command":"private task command"}]),
            json!({"date":"2026-12-04","conversations":{"owner-conv":{"cost":4.25}}}),
            json!([{"id":"receipt","p_action_type":"other","p_status":"reverted",
                    "p_action_args":"private configuration","outcome_metric":"private metric"}]),
            12,
            "2026-12-06T10:00:00",
        )
        .unwrap();
        assert_eq!(report["window_hours"], 12);
        assert_eq!(report["failing_scheduled_tasks"][0]["fail_count"], 9);
        assert_eq!(report["top_cost_conversations"][0]["cost_usd"], 4.25);
        assert_eq!(report["prior_actions"][0]["proposal_status"], "reverted");
        assert_eq!(report["source_coverage"]["latest_cost_date"], "2026-12-04");
        assert!(report["unavailable_signals"]
            .as_array()
            .unwrap()
            .contains(&json!("audit_log")));
        assert!(!report.to_string().contains("private"));
    }
}
