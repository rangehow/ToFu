//! Pure-Rust router domain modules (`packages/tofu-channels-router/src/router/`).

pub mod autonomy_rpc;
pub mod decision_gate;
pub mod digest;
pub mod digest_messages;
pub mod office_facts;
pub mod owner_ops;
pub mod portfolio;
pub mod relay_forwarding;
pub mod role_policy;
pub mod scoped_directive;
pub mod sweep_fence;
pub mod watchdog;

pub use sweep_fence::{
    is_storage_restart_error, GuardedSweepResult, RouterSweepFence, SweepErrorAction,
    SweepFenceState, SweepGateOutcome,
};

use serde_json::Value;

use crate::error::RpcError;

/// Route `router.*` RPC operations.
pub fn dispatch(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    if let Some(rest) = sub_op.strip_prefix("directive.") {
        return autonomy_rpc::dispatch_directive(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("decision.") {
        return autonomy_rpc::dispatch_decision(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("memo.") {
        return autonomy_rpc::dispatch_memo(rest, payload);
    }
    // Physical kill-switch: the retired multi-project/worker broadcast surface
    // is refused before any other prefix can claim the operation.
    if let Some(rest) = sub_op.strip_prefix("broadcast.") {
        return autonomy_rpc::dispatch_broadcast(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("digest_messages.") {
        return digest_messages::dispatch(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("digest.") {
        return digest::dispatch(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("portfolio.") {
        return portfolio::dispatch(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("relay.") {
        return relay_forwarding::dispatch_relay(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("forwarding.") {
        return relay_forwarding::dispatch_forwarding(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("owner_settings.") {
        return owner_ops::dispatch_owner_settings(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("owner_delegation.") {
        return owner_ops::dispatch_owner_delegation(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("misc.") {
        return owner_ops::dispatch_projects_misc(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("watchdog.") {
        return watchdog::dispatch(rest, payload);
    }
    if let Some(rest) = sub_op.strip_prefix("office_facts.") {
        return office_facts::dispatch(rest, payload);
    }
    Err(RpcError::unknown_op(format!("router.{sub_op}")))
}
