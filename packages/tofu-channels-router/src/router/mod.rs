//! Pure-Rust router domain modules (`lib/router/`).

pub mod digest;
pub mod digest_messages;
pub mod office_facts;
pub mod owner_ops;
pub mod portfolio;
pub mod relay_forwarding;
pub mod watchdog;

use serde_json::Value;

use crate::rpc::RpcError;

/// Route `router.*` RPC operations.
pub fn dispatch(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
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
