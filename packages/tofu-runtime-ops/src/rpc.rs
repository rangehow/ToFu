//! Central JSONL & CLI RPC operation dispatcher for `tofu-runtime-ops`.

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

#[derive(Default)]
pub struct RpcState;

impl RpcState {
    pub fn new() -> Self {
        Self
    }
}

pub fn registered_ops() -> Vec<&'static str> {
    let mut ops = vec!["ping", "version", "ops"];
    ops.extend(crate::desktop_dist::OP_NAMES);
    ops.extend(crate::desktop::OP_NAMES);
    ops.extend(crate::serverctl::OP_NAMES);
    ops.extend(crate::rootless_vm::OP_NAMES);
    ops
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "ping" => Ok(json!({
            "pong": true,
            "pid": std::process::id(),
            "version": crate::VERSION,
            "protocol": crate::PROTOCOL_VERSION,
        })),
        "version" => Ok(json!({
            "name": "tofu-runtime-ops",
            "version": crate::VERSION,
            "protocol": crate::PROTOCOL_VERSION,
            "pid": std::process::id(),
        })),
        "ops" => Ok(json!({
            "ops": registered_ops(),
        })),
        _ if op.starts_with("desktop_dist_") => crate::desktop_dist::dispatch(state, op, payload),
        _ if op.starts_with("desktop_") => crate::desktop::dispatch(state, op, payload),
        _ if op.starts_with("serverctl_") => crate::serverctl::dispatch(state, op, payload),
        _ if op.starts_with("rootless_vm_") => crate::rootless_vm::dispatch(state, op, payload),
        _ => Err(OpsError::value_error(format!(
            "unknown tofu-runtime-ops operation: {op}"
        ))),
    }
}
