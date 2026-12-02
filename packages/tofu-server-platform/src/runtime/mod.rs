#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `lib/runtime/`.

pub mod build_identity;
pub mod checkout_distributions;
pub mod layout;
pub mod loopback_relay;
pub mod paths;
pub mod pinned_helper;
pub mod pinned_import;
pub mod protected_steps;
pub mod state_store;
pub mod util;
pub mod work_process_priority;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

#[derive(Debug, Default)]
pub struct RuntimeState {
    pub state_store: state_store::StateStoreState,
    pub pinned_import: pinned_import::PinnedImportState,
    pub pinned_helper: pinned_helper::PinnedHelperState,
}

pub fn dispatch(state: &mut RuntimeState, op: &str, payload: &Value) -> RpcResult<Value> {
    if op.starts_with("runtime.state_store.") {
        return state_store::dispatch(&mut state.state_store, op, payload);
    }
    if op.starts_with("runtime.pinned_import.") {
        return pinned_import::dispatch(&mut state.pinned_import, op, payload);
    }
    if op.starts_with("runtime.loopback_relay.") {
        return loopback_relay::dispatch(op, payload);
    }
    if op.starts_with("runtime.layout.") {
        return layout::dispatch(op, payload);
    }
    if op.starts_with("runtime.protected_steps.") {
        return protected_steps::dispatch(op, payload);
    }
    if op.starts_with("runtime.work_process_priority.") {
        return work_process_priority::dispatch(op, payload);
    }
    if op.starts_with("runtime.paths.") {
        return paths::dispatch(op, payload);
    }
    if op.starts_with("runtime.pinned_helper.") {
        return pinned_helper::dispatch(&mut state.pinned_helper, op, payload);
    }
    if op.starts_with("runtime.build_identity.") {
        return build_identity::dispatch(op, payload);
    }
    if op.starts_with("runtime.checkout_distributions.") {
        return checkout_distributions::dispatch(op, payload);
    }
    Err(RpcError::value_error(format!("unknown runtime op: {op}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_runtime_op_returns_value_error() {
        let mut st = RuntimeState::default();
        let err = dispatch(&mut st, "runtime.nonexistent", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
