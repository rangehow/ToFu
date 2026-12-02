//! Central RPC state and operation dispatcher for `tofu-mcp-and-tooling-cli`.

use serde_json::{json, Value};

use crate::error::{RpcError, RpcResult};
use crate::{mcp, model_info, provider, token_counter, tool_input_repair, tool_results};

#[derive(Default)]
pub struct RpcState {
    pub tool_results: tool_results::ToolResultsState,
    pub model_info: model_info::ModelInfoState,
    pub token_counter: token_counter::TokenCounterState,
    pub mcp: mcp::McpState,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn registered_ops() -> Vec<&'static str> {
    let mut ops = vec!["version", "ops", "ping"];
    ops.extend(tool_results::OPS);
    ops.extend(tool_input_repair::OPS);
    ops.extend(model_info::OPS);
    ops.extend(token_counter::OPS);
    ops.extend(provider::OPS);
    ops.extend(mcp::OPS);
    ops
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-mcp-and-tooling",
            "version": crate::VERSION,
            "protocol_version": crate::PROTOCOL_VERSION,
        })),
        "ops" => Ok(json!(registered_ops())),
        "ping" => Ok(json!({
            "pong": true,
            "pid": std::process::id(),
            "version": crate::VERSION,
        })),
        _ if op.starts_with("tr_") => tool_results::dispatch(&mut state.tool_results, op, payload),
        _ if op.starts_with("tir_") => tool_input_repair::dispatch(op, payload),
        _ if op.starts_with("mi_") => model_info::dispatch(&mut state.model_info, op, payload),
        _ if op.starts_with("tc_") => {
            token_counter::dispatch(&mut state.token_counter, op, payload)
        }
        _ if op.starts_with("prov_") => provider::dispatch(op, payload),
        _ if op.starts_with("mcp_") => mcp::dispatch(&mut state.mcp, op, payload),
        _ => Err(RpcError::value_error(format!("unknown operation: {op}"))),
    }
}
