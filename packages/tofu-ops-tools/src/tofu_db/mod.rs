#![forbid(unsafe_code)]
//! `tofu_db` pure-Rust domain operations.

pub mod crc_accel;
pub mod loopback;
pub mod wire;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

pub const OPS: &[&str] = &[
    "tofu_db.crc32c",
    "tofu_db.derive_auth_token",
    "tofu_db.admit_request_text",
    "tofu_db.validate_hello_args",
    "tofu_db.validate_hello_ack",
    "tofu_db.validate_commit_envelope",
    "tofu_db.validate_response_chunk",
    "tofu_db.validate_response_frame",
    "tofu_db.plan_request_segments",
    "tofu_db.encode_message",
    "tofu_db.decode_message",
    "tofu_db.crc_cache_key",
    "tofu_db.crc_select_eviction_order",
    "tofu_db.crc_classify_staging_entries",
    "tofu_db.parse_ephemeral_port_range",
    "tofu_db.parse_somaxconn",
    "tofu_db.loopback_retry_eligible",
    "tofu_db.loopback_remaining_timeout",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "crc32c" => wire::op_crc32c(payload),
        "derive_auth_token" => wire::op_derive_auth_token(payload),
        "admit_request_text" => wire::op_admit_request_text(payload),
        "validate_hello_args" => wire::op_validate_hello_args(payload),
        "validate_hello_ack" => wire::op_validate_hello_ack(payload),
        "validate_commit_envelope" => wire::op_validate_commit_envelope(payload),
        "validate_response_chunk" => wire::op_validate_response_chunk(payload),
        "validate_response_frame" => wire::op_validate_response_frame(payload),
        "plan_request_segments" => wire::op_plan_request_segments(payload),
        "encode_message" => wire::op_encode_message(payload),
        "decode_message" => wire::op_decode_message(payload),
        "crc_cache_key" => crc_accel::op_crc_cache_key(payload),
        "crc_select_eviction_order" => crc_accel::op_crc_select_eviction_order(payload),
        "crc_classify_staging_entries" => crc_accel::op_crc_classify_staging_entries(payload),
        "parse_ephemeral_port_range" => loopback::op_parse_ephemeral_port_range(payload),
        "parse_somaxconn" => loopback::op_parse_somaxconn(payload),
        "loopback_retry_eligible" => loopback::op_loopback_retry_eligible(payload),
        "loopback_remaining_timeout" => loopback::op_loopback_remaining_timeout(payload),
        _ => Err(RpcError::value_error(format!("unknown tofu_db op: {op}"))),
    }
}
