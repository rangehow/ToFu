#![forbid(unsafe_code)]
//! Pure-Rust production domain engine (`lib/production/`).

pub mod contracts;
pub mod critic;
pub mod deliverable_launch;
pub mod jobs;
pub mod research;
pub mod stages;
pub mod stock_media;
pub mod t2v_media;
pub mod util;
pub mod work_unit;
pub mod workflows;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

#[derive(Debug, Default)]
pub struct ProductionState;

pub fn dispatch(_state: &mut ProductionState, op: &str, payload: &Value) -> RpcResult<Value> {
    if op.starts_with("production.contracts.") {
        return contracts::dispatch(op, payload);
    }
    if op.starts_with("production.critic.") {
        return critic::dispatch(op, payload);
    }
    if op.starts_with("production.deliverable_launch.") {
        return deliverable_launch::dispatch(op, payload);
    }
    if op.starts_with("production.jobs.") {
        return jobs::dispatch(op, payload);
    }
    if op.starts_with("production.research.") {
        return research::dispatch(op, payload);
    }
    if op.starts_with("production.stages.") {
        return stages::dispatch(op, payload);
    }
    if op.starts_with("production.stock_media.") {
        return stock_media::dispatch(op, payload);
    }
    if op.starts_with("production.t2v_media.") {
        return t2v_media::dispatch(op, payload);
    }
    if op.starts_with("production.work_unit.") {
        return work_unit::dispatch(op, payload);
    }
    if op.starts_with("production.workflows.") {
        return workflows::dispatch(op, payload);
    }
    Err(RpcError::value_error(format!(
        "unknown production op: {op}"
    )))
}
