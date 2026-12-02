#![forbid(unsafe_code)]
//! JSON-lines RPC dispatcher for `tofu-server-platform-cli`.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Value};

/// Per-daemon RPC state for `tofu-server-platform-cli jsonl`.
#[derive(Debug, Default)]
pub struct RpcState {
    pub requests_served: u64,
    pub server: crate::server::ServerState,
    pub http_transport: crate::http_transport::HttpTransportState,
    pub logging_pkg: crate::logging_pkg::LoggingState,
    pub production: crate::production::ProductionState,
    pub local_serve: crate::local_serve::LocalServeState,
    pub runtime: crate::runtime::RuntimeState,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Supported domain names exposed by `tofu-server-platform`.
pub const DOMAINS: &[&str] = &[
    "server",
    "http_transport",
    "logging_pkg",
    "production",
    "local_serve",
    "runtime",
];

/// Dispatch a single RPC operation.
pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    state.requests_served = state.requests_served.saturating_add(1);
    if op == "version" {
        return Ok(json!({
            "crate": "tofu-server-platform",
            "version": env!("CARGO_PKG_VERSION"),
            "requests_served": state.requests_served,
            "pid": std::process::id(),
            "domains": DOMAINS,
        }));
    }
    if op.starts_with("server.") {
        return crate::server::dispatch(&mut state.server, op, payload);
    }
    if op.starts_with("http_transport.") {
        return crate::http_transport::dispatch(&mut state.http_transport, op, payload);
    }
    if op.starts_with("logging_pkg.") {
        return crate::logging_pkg::dispatch(&mut state.logging_pkg, op, payload);
    }
    if op.starts_with("production.") {
        return crate::production::dispatch(&mut state.production, op, payload);
    }
    if op.starts_with("local_serve.") {
        return crate::local_serve::dispatch(&mut state.local_serve, op, payload);
    }
    if op.starts_with("runtime.") {
        return crate::runtime::dispatch(&mut state.runtime, op, payload);
    }
    Err(RpcError::value_error(format!(
        "unknown tofu-server-platform op: {op}"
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
        assert_eq!(v1["crate"], "tofu-server-platform");
        assert_eq!(v1["requests_served"], 1);
        assert_eq!(v2["requests_served"], 2);
        assert_eq!(v1["pid"], v2["pid"]);
    }

    #[test]
    fn unknown_op_fails_closed() {
        let mut state = RpcState::new();
        let err = dispatch_op(&mut state, "nope", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
