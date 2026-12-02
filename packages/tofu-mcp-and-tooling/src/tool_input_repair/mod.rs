//! Tool-input repair pure-Rust domain module.

pub mod classify;
pub mod codex_patch;
pub mod concat;
pub mod local_file;
pub mod repair;
pub mod salvage;
pub mod transform;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

pub const OPS: &[&str] = &[
    "tir_resolve_tool_name",
    "tir_name_similarity",
    "tir_suggest_tool_names",
    "tir_classify_tool_call",
    "tir_looks_like_codex_patch",
    "tir_parse_codex_patch",
    "tir_split_concatenated_tool_name",
    "tir_local_file_fetch_paths",
    "tir_redirect_local_file_fetch",
    "tir_parse_value_fragment",
    "tir_salvage_object_array",
    "tir_try_schema_array_salvage",
    "tir_apply_param_aliases",
    "tir_apply_item_param_aliases",
    "tir_apply_structural_transform",
    "tir_transform_multiedit",
    "tir_transform_askuserquestion",
    "tir_try_parse_json",
    "tir_coerce_primitive",
    "tir_strip_leaked_tool_call_syntax",
    "tir_json_type_of",
    "tir_repair_one_value",
    "tir_validate_then_repair",
    "tir_edit_batch_path_gap",
    "tir_schema_hint",
    "tir_with_argument_warnings",
    "tir_tool_name_drop_reason",
    "tir_with_legacy_insert_position",
    "tir_build_repeat_notice",
    "tir_build_rejection_message",
    "tir_arguments_digest",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "tir_resolve_tool_name" => classify::op_resolve_tool_name(payload),
        "tir_name_similarity" => classify::op_name_similarity(payload),
        "tir_suggest_tool_names" => classify::op_suggest_tool_names(payload),
        "tir_classify_tool_call" => classify::op_classify_tool_call(payload),
        "tir_looks_like_codex_patch" => codex_patch::op_looks_like_codex_patch(payload),
        "tir_parse_codex_patch" => codex_patch::op_parse_codex_patch(payload),
        "tir_split_concatenated_tool_name" => concat::op_split_concatenated_tool_name(payload),
        "tir_local_file_fetch_paths" => local_file::op_local_file_fetch_paths(payload),
        "tir_redirect_local_file_fetch" => local_file::op_redirect_local_file_fetch(payload),
        "tir_parse_value_fragment" => salvage::op_parse_value_fragment(payload),
        "tir_salvage_object_array" => salvage::op_salvage_object_array(payload),
        "tir_try_schema_array_salvage" => salvage::op_try_schema_array_salvage(payload),
        "tir_apply_param_aliases" => transform::op_apply_param_aliases(payload),
        "tir_apply_item_param_aliases" => transform::op_apply_item_param_aliases(payload),
        "tir_apply_structural_transform" => transform::op_apply_structural_transform(payload),
        "tir_transform_multiedit" => transform::op_transform_multiedit(payload),
        "tir_transform_askuserquestion" => transform::op_transform_askuserquestion(payload),
        "tir_try_parse_json" => repair::op_try_parse_json(payload),
        "tir_coerce_primitive" => repair::op_coerce_primitive(payload),
        "tir_strip_leaked_tool_call_syntax" => repair::op_strip_leaked_tool_call_syntax(payload),
        "tir_json_type_of" => repair::op_json_type_of(payload),
        "tir_repair_one_value" => repair::op_repair_one_value(payload),
        "tir_validate_then_repair" => repair::op_validate_then_repair(payload),
        "tir_edit_batch_path_gap" => repair::op_edit_batch_path_gap(payload),
        "tir_schema_hint" => repair::op_schema_hint(payload),
        "tir_with_argument_warnings" => repair::op_with_argument_warnings(payload),
        "tir_tool_name_drop_reason" => repair::op_tool_name_drop_reason(payload),
        "tir_with_legacy_insert_position" => repair::op_with_legacy_insert_position(payload),
        "tir_build_repeat_notice" => repair::op_build_repeat_notice(payload),
        "tir_build_rejection_message" => repair::op_build_rejection_message(payload),
        "tir_arguments_digest" => repair::op_arguments_digest(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown tool_input_repair op: {op}"
        ))),
    }
}
