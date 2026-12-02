#![forbid(unsafe_code)]
//! Pure-Rust HTTP transport domain engine for `tofu-server-platform`.

pub mod http_policy;
pub mod provider_pacing;
pub mod proxy_control;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

#[derive(Debug, Default)]
pub struct HttpTransportState {
    pub pacer_registry: provider_pacing::PacerRegistry,
}

pub fn dispatch(state: &mut HttpTransportState, op: &str, payload: &Value) -> RpcResult<Value> {
    if let Some(result) = provider_pacing::dispatch(&mut state.pacer_registry, op, payload)? {
        return Ok(result);
    }
    if let Some(result) = proxy_control::dispatch(op, payload)? {
        return Ok(result);
    }
    if let Some(result) = http_policy::dispatch(op, payload)? {
        return Ok(result);
    }
    Err(RpcError::value_error(format!(
        "unknown http_transport op: {op}"
    )))
}
