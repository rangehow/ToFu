//! Central RPC state and operation dispatcher for `tofu-business-domains-cli`.

use serde_json::{json, Value};

use crate::error::{RpcError, RpcResult};
use crate::{automations, billing, conv_ref, goal_runs, myday, pdf_parser, tofu_agent};

#[derive(Default)]
pub struct RpcState {
    pub pdf_parser: pdf_parser::PdfParserState,
    pub billing: billing::BillingState,
    pub goal_runs: goal_runs::GoalRunsState,
    pub tofu_agent: tofu_agent::TofuAgentState,
    pub automations: automations::AutomationsState,
    pub conv_ref: conv_ref::ConvRefState,
    pub myday: myday::MyDayState,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn registered_ops() -> Vec<&'static str> {
    let mut ops = vec!["version", "ops", "ping"];
    ops.extend(pdf_parser::OPS);
    ops.extend(billing::OPS);
    ops.extend(goal_runs::OPS);
    ops.extend(tofu_agent::OPS);
    ops.extend(automations::OPS);
    ops.extend(conv_ref::OPS);
    ops.extend(myday::OPS);
    ops
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-business-domains",
            "version": crate::VERSION,
            "protocol_version": crate::PROTOCOL_VERSION,
        })),
        "ops" => Ok(json!(registered_ops())),
        "ping" => Ok(json!({
            "pong": true,
            "pid": std::process::id(),
            "version": crate::VERSION,
        })),
        _ if op.starts_with("pdf_") => pdf_parser::dispatch(&mut state.pdf_parser, op, payload),
        _ if op.starts_with("bill_") => billing::dispatch(&mut state.billing, op, payload),
        _ if op.starts_with("goal_") => goal_runs::dispatch(&mut state.goal_runs, op, payload),
        _ if op.starts_with("agent_") => tofu_agent::dispatch(&mut state.tofu_agent, op, payload),
        _ if op.starts_with("auto_") => automations::dispatch(&mut state.automations, op, payload),
        _ if op.starts_with("convref_") => conv_ref::dispatch(&mut state.conv_ref, op, payload),
        _ if op.starts_with("myday_") => myday::dispatch(&mut state.myday, op, payload),
        _ => Err(RpcError::value_error(format!("unknown operation: {op}"))),
    }
}
