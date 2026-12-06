#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `lib/logging_pkg/`.

mod aggregates;
mod client_crash;
mod common;
mod compression;
mod diagnostics;
mod lead_audit;
mod policy;
mod rate_limit;
mod retention;
mod signals;

pub use common::{is_truthy, pid_is_alive_native, secure_private_log_file};

use crate::error::{RpcError, RpcResult};
use serde_json::Value;
use std::collections::HashMap;

pub use aggregates::{fingerprint_text, replay_log_lines_slice};
pub use diagnostics::incident_fingerprint;

#[derive(Debug, Default)]
pub struct LoggingState {
    pub(crate) lead_audit_pruned_days: HashMap<String, String>,
    pub(crate) agg_stores: aggregates::AggregateStoreMap,
    pub(crate) rate_limits: rate_limit::CoalesceStateMap,
}

pub fn dispatch(state: &mut LoggingState, op: &str, payload: &Value) -> RpcResult<Value> {
    if op.starts_with("logging_pkg.policy_") {
        return policy::dispatch(op, payload);
    }
    if op.starts_with("logging_pkg.aggregates_") {
        return aggregates::dispatch(&mut state.agg_stores, op, payload);
    }
    if op.starts_with("logging_pkg.signals_") {
        return signals::dispatch(op, payload);
    }
    if op.starts_with("logging_pkg.client_crash_") {
        return client_crash::dispatch(op, payload);
    }
    if op.starts_with("logging_pkg.lead_audit_") {
        return lead_audit::dispatch(&mut state.lead_audit_pruned_days, op, payload);
    }
    if op.starts_with("logging_pkg.compression_") {
        return compression::dispatch(op, payload);
    }
    if op.starts_with("logging_pkg.diagnostics_") {
        return diagnostics::dispatch(op, payload);
    }
    if op.starts_with("logging_pkg.retention_") {
        return retention::dispatch(op, payload);
    }
    if op.starts_with("logging_pkg.rate_limit_") {
        return rate_limit::dispatch(&mut state.rate_limits, op, payload);
    }
    Err(RpcError::value_error(format!(
        "unknown logging_pkg op: {op}"
    )))
}
