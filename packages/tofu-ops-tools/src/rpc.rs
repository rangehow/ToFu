#![forbid(unsafe_code)]
//! JSON-lines RPC dispatcher for `tofu-ops-tools-cli`.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};

/// Per-daemon RPC state for `tofu-ops-tools-cli jsonl`.
#[derive(Debug, Default)]
pub struct RpcState {
    pub requests_handled: u64,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Supported domain names exposed by `tofu-ops-tools`.
pub const DOMAINS: &[&str] = &[
    "tofu_db",
    "tofu_workers",
    "desktop",
    "android",
    "environments",
    "overleaf_mcp",
    "scripts",
];

/// Return every registered RPC op name across all domains.
pub fn list_ops() -> Vec<&'static str> {
    let mut ops = vec!["version", "ping", "ops"];
    ops.extend_from_slice(crate::tofu_db::OPS);
    ops.extend_from_slice(crate::tofu_workers::OPS);
    ops.extend_from_slice(crate::desktop::OPS);
    ops.extend_from_slice(crate::android::OPS);
    ops.extend_from_slice(crate::environments::OPS);
    ops.extend_from_slice(crate::overleaf_mcp::OPS);
    ops.extend_from_slice(crate::scripts::OPS);
    ops
}

/// Dispatch a single RPC operation.
pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    state.requests_handled = state.requests_handled.saturating_add(1);
    match op {
        "version" => {
            return Ok(json!({
                "crate": "tofu-ops-tools",
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": crate::PROTOCOL_VERSION,
                "requests_handled": state.requests_handled,
                "pid": std::process::id(),
                "domains": DOMAINS,
            }));
        }
        "ping" => {
            return Ok(json!({
                "pong": true,
                "pid": std::process::id(),
                "requests_handled": state.requests_handled,
            }));
        }
        "ops" => {
            return Ok(json!(list_ops()));
        }
        _ => {}
    }

    if let Some(sub) = op.strip_prefix("tofu_db.") {
        return crate::tofu_db::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("tofu_workers.") {
        return crate::tofu_workers::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("desktop.") {
        return crate::desktop::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("android.") {
        return crate::android::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("environments.") {
        return crate::environments::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("overleaf_mcp.") {
        return crate::overleaf_mcp::dispatch(sub, payload);
    }
    if let Some(sub) = op.strip_prefix("scripts.") {
        return crate::scripts::dispatch(sub, payload);
    }

    Err(RpcError::value_error(format!(
        "unknown tofu-ops-tools op: {op}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_and_version_increment_requests_handled() {
        let mut state = RpcState::new();
        let p1 = dispatch_op(&mut state, "ping", &json!({})).expect("ping 1");
        let v1 = dispatch_op(&mut state, "version", &json!({})).expect("version 1");
        assert_eq!(p1["pong"], true);
        assert_eq!(p1["requests_handled"], 1);
        assert_eq!(v1["crate"], "tofu-ops-tools");
        assert_eq!(v1["requests_handled"], 2);
        assert_eq!(p1["pid"], v1["pid"]);
    }

    #[test]
    fn unknown_op_fails_closed() {
        let mut state = RpcState::new();
        let err = dispatch_op(&mut state, "nope.invalid", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
