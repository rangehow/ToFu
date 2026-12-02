//! JSON-lines RPC dispatcher for `tofu-tasks-core-cli`.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};

/// Per-daemon RPC state for `tofu-tasks-core-cli jsonl`.
#[derive(Debug, Default)]
pub struct RpcState {
    pub requests_served: u64,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Supported domain names exposed by `tofu-tasks-core`.
pub const DOMAINS: &[&str] = &[
    "system_prompt",
    "turn_trace",
    "request_inspector",
    "snapshot_delta",
    "wire_fingerprint",
    "model_and_replay",
    "policy_and_modes",
    "delivery_and_events",
    "execution_and_rounds",
    "runtime_and_workspace",
    "lifecycle_and_delivery",
    "native_runtime",
];

/// Dispatch a single RPC operation.
pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    state.requests_served = state.requests_served.saturating_add(1);
    if op == "version" {
        return Ok(json!({
            "crate": "tofu-tasks-core",
            "version": env!("CARGO_PKG_VERSION"),
            "requests_served": state.requests_served,
            "domains": DOMAINS,
        }));
    }
    if op.starts_with("system_prompt.") {
        return crate::system_prompt::dispatch(op, payload);
    }
    if op.starts_with("turn_trace.") {
        return crate::turn_trace::dispatch(op, payload);
    }
    if op.starts_with("request_inspector.") || op.starts_with("snapshot_delta.") {
        return crate::request_inspector::dispatch(op, payload);
    }
    if op.starts_with("wire_fingerprint.") {
        return crate::wire_fingerprint::dispatch(op, payload);
    }
    if op.starts_with("model_and_replay.") {
        return crate::model_and_replay::dispatch(op, payload);
    }
    if op.starts_with("policy_and_modes.") {
        return crate::policy_and_modes::dispatch(op, payload);
    }
    if op.starts_with("delivery_and_events.") {
        return crate::delivery_and_events::dispatch(op, payload);
    }
    if op.starts_with("execution_and_rounds.") {
        return crate::execution_and_rounds::dispatch(op, payload);
    }
    if op.starts_with("runtime_and_workspace.") {
        return crate::runtime_and_workspace::dispatch(op, payload);
    }
    if op.starts_with("lifecycle_and_delivery.") {
        return crate::lifecycle_and_delivery::dispatch(op, payload);
    }
    if op.starts_with("native_runtime.") {
        return crate::native_runtime::dispatch(op, payload);
    }
    Err(RpcError::value_error(format!(
        "unknown tofu-tasks-core op: {op}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_op_increments_requests_served() {
        let mut state = RpcState::new();
        let v1 = dispatch_op(&mut state, "version", &json!({})).expect("version 1");
        let v2 = dispatch_op(&mut state, "version", &json!({})).expect("version 2");
        assert_eq!(v1["crate"], "tofu-tasks-core");
        assert_eq!(v1["requests_served"], 1);
        assert_eq!(v2["requests_served"], 2);
    }

    #[test]
    fn unknown_op_fails_closed() {
        let mut state = RpcState::new();
        let err = dispatch_op(&mut state, "nope", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn wave14d_domains_and_dispatch_smoke() {
        let mut state = RpcState::new();
        let ver = dispatch_op(&mut state, "version", &json!({})).unwrap();
        let domains = ver["domains"].as_array().unwrap();
        assert!(domains.iter().any(|d| d == "native_runtime"));

        let receipt = dispatch_op(
            &mut state,
            "native_runtime.cost_receipt_id",
            &json!({"producer": "p1", "ordinal": 1}),
        )
        .unwrap();
        assert!(receipt.as_str().unwrap().starts_with("native:"));

        let consts = dispatch_op(&mut state, "policy_and_modes.constants", &json!({})).unwrap();
        assert!(consts.get("plan_mode_extra_ban").is_some());
        assert!(consts.get("task_policy_fields").is_some());

        let bounds = dispatch_op(
            &mut state,
            "delivery_and_events.event_log_normalize_bounds",
            &json!({"mode": "read_limits", "since_event_id": -5, "limit": 50}),
        )
        .unwrap();
        assert_eq!(bounds["requested"], 50);

        let entry = dispatch_op(
            &mut state,
            "runtime_and_workspace.entry_assemble_result",
            &json!({"mode": "assemble", "task": {"id": "t1", "status": "done", "content": "hi"}}),
        )
        .unwrap();
        assert_eq!(entry["content"], "hi");

        let ev = dispatch_op(
            &mut state,
            "execution_and_rounds.round_evidence_plan",
            &json!({"mode": "build_meta", "kind": "request", "round_num": 1, "snapshot_len": 3, "canonical": true}),
        )
        .unwrap();
        assert_eq!(ev["degraded"], false);

        let tt = dispatch_op(
            &mut state,
            "turn_trace.merge_status_projection",
            &json!({"mode": "task_status_history", "history": [{"phase": "working"}], "dropped_count": 0}),
        )
        .unwrap();
        assert_eq!(tt["history"].as_array().unwrap().len(), 1);

        let dr = dispatch_op(
            &mut state,
            "model_and_replay.durable_replay_validate_and_plan",
            &json!({"mode": "validate_owner_query", "task_id": "t1#agent:c1", "user_id": 7, "strip_agent_suffix": true}),
        )
        .unwrap();
        assert_eq!(dr["valid"], true);
        assert_eq!(dr["query_task_id"], "t1");

        let arc = dispatch_op(
            &mut state,
            "request_inspector.shape_archive_chunk",
            &json!({"archive_id": "a1", "part": "req", "offset": -5, "limit": 100, "result": null}),
        )
        .unwrap();
        assert_eq!(arc["state"], "expired");
        assert_eq!(arc["offset"], 0);

        let sp = dispatch_op(
            &mut state,
            "lifecycle_and_delivery.spawn_worker_entry_plan",
            &json!({"mode": "task_identity_scheduled", "task_id": "t1", "has_live_carrier": false, "task_state": "queued"}),
        )
        .unwrap();
        assert_eq!(sp["scheduled"], true);
    }
}
