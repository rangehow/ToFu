//! Tool results pure-Rust domain module.

pub mod artifacts;
pub mod credential_redaction;
pub mod tool_changes;
pub mod tool_identity;
pub mod tool_rejection;
pub mod tool_round_replay;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct ToolResultsState {
    pub redactors: credential_redaction::RedactorStore,
}

pub const OPS: &[&str] = &[
    "tr_cred_variants",
    "tr_cred_build",
    "tr_cred_matches",
    "tr_cred_redact",
    "tr_cred_redact_stream",
    "tr_cred_parse_server_config",
    "tr_extract_file_changes",
    "tr_split_root",
    "tr_rejection_descriptor",
    "tr_stamp_rejection",
    "tr_rejection_tool_name",
    "tr_rejection_reason",
    "tr_is_unavailable_rejection",
    "tr_terminal_rejection",
    "tr_ensure_unique_call_ids",
    "tr_normalize_tool_caller",
    "tr_tool_caller_authority",
    "tr_adjacent_call_result_pairs",
    "tr_normalize_replay_args",
    "tr_is_superseded_round",
    "tr_scan_replayable_prefix",
    "tr_pair_announced_calls",
    "tr_checkpoint_retention_positions",
    "tr_canonical_resume_anchor",
    "tr_build_tool_history_round",
    "tr_origin_key",
    "tr_alias_slug",
    "tr_validate_digest_ref",
    "tr_validate_manifest",
    "tr_continuation_origin_meta",
    "tr_continuation_display_label",
    "tr_format_preview_text",
    "tr_cleanup_abandoned_spools",
];

pub fn dispatch(state: &mut ToolResultsState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "tr_cred_variants" => credential_redaction::op_variants(payload),
        "tr_cred_build" => credential_redaction::op_build(&mut state.redactors, payload),
        "tr_cred_matches" => credential_redaction::op_matches(&state.redactors, payload),
        "tr_cred_redact" => credential_redaction::op_redact(&state.redactors, payload),
        "tr_cred_redact_stream" => {
            credential_redaction::op_redact_stream(&state.redactors, payload)
        }
        "tr_cred_parse_server_config" => credential_redaction::op_parse_server_config(payload),
        "tr_extract_file_changes" => tool_changes::op_extract_file_changes(payload),
        "tr_split_root" => tool_changes::op_split_root(payload),
        "tr_rejection_descriptor" => tool_rejection::op_rejection_descriptor(payload),
        "tr_stamp_rejection" => tool_rejection::op_stamp_rejection(payload),
        "tr_rejection_tool_name" => tool_rejection::op_rejection_tool_name(payload),
        "tr_rejection_reason" => tool_rejection::op_rejection_reason(payload),
        "tr_is_unavailable_rejection" => tool_rejection::op_is_unavailable_rejection(payload),
        "tr_terminal_rejection" => tool_rejection::op_terminal_rejection(payload),
        "tr_ensure_unique_call_ids" => tool_identity::op_ensure_unique_call_ids(payload),
        "tr_normalize_tool_caller" => tool_identity::op_normalize_tool_caller(payload),
        "tr_tool_caller_authority" => tool_identity::op_tool_caller_authority(payload),
        "tr_adjacent_call_result_pairs" => tool_identity::op_adjacent_call_result_pairs(payload),
        "tr_normalize_replay_args" => tool_round_replay::op_normalize_replay_args(payload),
        "tr_is_superseded_round" => tool_round_replay::op_is_superseded_round(payload),
        "tr_scan_replayable_prefix" => tool_round_replay::op_scan_replayable_prefix(payload),
        "tr_pair_announced_calls" => tool_round_replay::op_pair_announced_calls(payload),
        "tr_checkpoint_retention_positions" => {
            tool_round_replay::op_checkpoint_retention_positions(payload)
        }
        "tr_canonical_resume_anchor" => tool_round_replay::op_canonical_resume_anchor(payload),
        "tr_build_tool_history_round" => tool_round_replay::op_build_tool_history_round(payload),
        "tr_origin_key" => artifacts::op_origin_key(payload),
        "tr_alias_slug" => artifacts::op_alias_slug(payload),
        "tr_validate_digest_ref" => artifacts::op_validate_digest_ref(payload),
        "tr_validate_manifest" => artifacts::op_validate_manifest(payload),
        "tr_continuation_origin_meta" => artifacts::op_continuation_origin_meta(payload),
        "tr_continuation_display_label" => artifacts::op_continuation_display_label(payload),
        "tr_format_preview_text" => artifacts::op_format_preview_text(payload),
        "tr_cleanup_abandoned_spools" => artifacts::op_cleanup_abandoned_spools(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown tool_results op: {op}"
        ))),
    }
}
