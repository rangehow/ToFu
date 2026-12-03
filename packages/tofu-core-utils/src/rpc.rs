//! Central JSONL & CLI RPC operation dispatcher for `tofu-core-utils`.

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

#[derive(Default)]
pub struct RpcState;

impl RpcState {
    pub fn new() -> Self {
        Self
    }
}

pub fn registered_ops() -> Vec<&'static str> {
    let mut ops = vec!["ping", "version", "ops"];
    ops.extend(crate::model_catalog::OP_NAMES);
    ops.extend(crate::file_history::OP_NAMES);
    ops.extend(crate::key_stats::OP_NAMES);
    ops.extend(crate::experiments::OP_NAMES);
    ops.extend(crate::self_update::OP_NAMES);
    ops.extend(crate::design_sys::OP_NAMES);
    ops.extend(crate::cost_experiments::OP_NAMES);
    ops.extend(crate::llm_sanitize::OP_NAMES);
    ops.extend(crate::repo_map::OP_NAMES);
    ops.extend(crate::database_panel::OP_NAMES);
    ops.extend(crate::artifacts::OP_NAMES);
    ops.extend(crate::feishu::OP_NAMES);
    ops.extend(crate::error_envelope::OP_NAMES);
    ops.extend(crate::pricing::OP_NAMES);
    ops.extend(crate::durable_worker::OP_NAMES);
    ops.extend(crate::video_analysis::OP_NAMES);
    ops.extend(crate::compat::OP_NAMES);
    ops
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "ping" => Ok(json!({
            "pong": true,
            "pid": std::process::id(),
            "version": crate::VERSION,
            "protocol_version": crate::PROTOCOL_VERSION,
        })),
        "version" => Ok(json!({
            "name": "tofu-core-utils",
            "version": crate::VERSION,
            "protocol_version": crate::PROTOCOL_VERSION,
            "pid": std::process::id(),
        })),
        "ops" => Ok(json!(registered_ops())),
        _ if op.starts_with("mc_") => crate::model_catalog::dispatch(state, op, payload),
        _ if op.starts_with("fh_") => crate::file_history::dispatch(state, op, payload),
        _ if op.starts_with("ks_") => crate::key_stats::dispatch(state, op, payload),
        _ if op.starts_with("exp_") => crate::experiments::dispatch(state, op, payload),
        _ if op.starts_with("su_") => crate::self_update::dispatch(state, op, payload),
        _ if op.starts_with("ds_") => crate::design_sys::dispatch(state, op, payload),
        _ if op.starts_with("ce_") => crate::cost_experiments::dispatch(state, op, payload),
        _ if op.starts_with("ls_") => crate::llm_sanitize::dispatch(state, op, payload),
        _ if op.starts_with("rm_") => crate::repo_map::dispatch(state, op, payload),
        _ if op.starts_with("dbp_") => crate::database_panel::dispatch(state, op, payload),
        _ if op.starts_with("art_") => crate::artifacts::dispatch(state, op, payload),
        _ if op.starts_with("fs_") => crate::feishu::dispatch(state, op, payload),
        _ if op.starts_with("ee_") => crate::error_envelope::dispatch(state, op, payload),
        _ if op.starts_with("pr_") => crate::pricing::dispatch(state, op, payload),
        _ if op.starts_with("dw_") => crate::durable_worker::dispatch(state, op, payload),
        _ if op.starts_with("va_") => crate::video_analysis::dispatch(state, op, payload),
        _ if op.starts_with("cmp_") => crate::compat::dispatch(state, op, payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown tofu-core-utils operation: {op}"
        ))),
    }
}
