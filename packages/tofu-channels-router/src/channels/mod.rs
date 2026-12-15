//! Pure-Rust channel domain modules.

pub mod attachments;
pub mod codec;
pub mod contracts;
pub mod delivery;
pub mod github;
#[cfg(feature = "native-outbox")]
pub mod github_inbox;
#[cfg(feature = "native-outbox")]
pub mod github_sender;
pub mod model;
pub mod outbox;
#[cfg(feature = "native-outbox")]
pub mod pending_delivery;
pub mod platforms;
pub mod policy;
pub mod protocol_host;
pub mod quotes;
pub mod registry;
pub mod render;
pub mod reporting;
pub mod runtime;

use serde_json::Value;

use crate::error::RpcError;

/// Dispatch a `channels.*` RPC operation.
pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    contracts::with_overrides(payload.get("_overrides"), || dispatch_inner(op, payload))
}

fn dispatch_inner(op: &str, payload: &Value) -> Result<Value, RpcError> {
    if op.starts_with("channels.contract.") {
        return contracts::dispatch(op, payload);
    }
    if op.starts_with("channels.model.") || op.starts_with("channels.bots_ids.") {
        return model::dispatch(op, payload);
    }
    if op.starts_with("channels.policy.") {
        return policy::dispatch(op, payload);
    }
    if op.starts_with("channels.codec.") {
        return codec::dispatch(op, payload);
    }
    if op.starts_with("channels.attachments.") {
        return attachments::dispatch(op, payload);
    }
    if op.starts_with("channels.outbox.") {
        return outbox::dispatch(op, payload);
    }
    if op.starts_with("channels.quotes.") {
        return quotes::dispatch(op, payload);
    }
    if op.starts_with("channels.delivery.") || op.starts_with("channels.assistant.") {
        return delivery::dispatch(op, payload);
    }
    if op.starts_with("channels.github.") {
        return github::dispatch(op, payload);
    }
    if op.starts_with("channels.wechat.")
        || op.starts_with("channels.qq.")
        || op.starts_with("channels.wecom.")
        || op.starts_with("channels.bots.")
    {
        return platforms::dispatch(op, payload);
    }
    if op.starts_with("channels.media.")
        || op.starts_with("channels.store.")
        || op.starts_with("channels.service.")
        || op.starts_with("channels.tools.")
        || op.starts_with("channels.autoreply.")
        || op.starts_with("channels.ingress.")
        || op.starts_with("channels.renditions.")
        || op.starts_with("channels.host.")
        || op.starts_with("channels.catchup.")
    {
        return runtime::dispatch(op, payload);
    }
    Err(RpcError::unknown_op(op))
}
