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
}
