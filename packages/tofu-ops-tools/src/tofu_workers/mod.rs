#![forbid(unsafe_code)]
//! `tofu_workers` pure-Rust domain operations.

pub mod json_frames;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

pub const OPS: &[&str] = &[
    "tofu_workers.frame_plan_rotation",
    "tofu_workers.frame_snapshot",
    "tofu_workers.canonical_json_frame",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "frame_plan_rotation" => json_frames::op_frame_plan_rotation(payload),
        "frame_snapshot" => json_frames::op_frame_snapshot(payload),
        "canonical_json_frame" => json_frames::op_canonical_json_frame(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown tofu_workers op: {op}"
        ))),
    }
}
