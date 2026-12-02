//! Model info pure-Rust domain module.

pub mod context_and_release;
pub mod family;
pub mod taxonomy_and_facts;

use std::collections::HashSet;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct ModelInfoState {
    pub gpt56_model_ids: HashSet<String>,
    pub gpt56_context_window: i64,
    pub gpt56_max_output_tokens: i64,
    pub gpt56_default_effort: String,
    pub gpt56_efforts: Vec<String>,
    pub gpt56_loaded: bool,
}

pub const OPS: &[&str] = &[
    "mi_family_probe",
    "mi_claude_line_version",
    "mi_glm_line_version",
    "mi_deepseek_line_version",
    "mi_load_gpt56_contract",
    "mi_gpt56_normalize_effort",
    "mi_gpt56_pricing_rows",
    "mi_gpt56_slot_configs",
    "mi_reasoning_effort",
    "mi_effort_maps",
    "mi_max_output",
    "mi_video_frame_budget",
    "mi_static_context_profile",
    "mi_release_rules",
    "mi_release_date",
    "mi_family_key",
    "mi_version_tuple",
    "mi_fold_signature",
    "mi_build_fold_index",
    "mi_sanitize_learned_limits",
    "mi_route_output_limit_key",
    "mi_parse_token_limit_evidence",
    "mi_taxonomy_constants",
    "mi_is_chat_model",
    "mi_model_kind",
    "mi_is_media_kind",
    "mi_media_price_units_for",
    "mi_taxonomy_payload",
    "mi_row_is_chat_supply",
    "mi_eligible_catalog_rows",
    "mi_declares_chat_supply",
    "mi_media_pricing_unit_issues",
    "mi_admit_media_fact_catalog",
    "mi_token_unit_family",
    "mi_validate_token_unit_catalog",
];

pub fn dispatch(state: &mut ModelInfoState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "mi_family_probe" => family::op_family_probe(payload),
        "mi_claude_line_version" => family::op_claude_line_version(payload),
        "mi_glm_line_version" => family::op_glm_line_version(payload),
        "mi_deepseek_line_version" => family::op_deepseek_line_version(payload),
        "mi_load_gpt56_contract" => family::op_load_gpt56_contract(state, payload),
        "mi_gpt56_normalize_effort" => family::op_gpt56_normalize_effort(state, payload),
        "mi_gpt56_pricing_rows" => family::op_gpt56_pricing_rows(payload),
        "mi_gpt56_slot_configs" => family::op_gpt56_slot_configs(payload),
        "mi_reasoning_effort" => family::op_reasoning_effort(state, payload),
        "mi_effort_maps" => family::op_effort_maps(),
        "mi_max_output" => family::op_max_output(state, payload),
        "mi_video_frame_budget" => family::op_video_frame_budget(payload),
        "mi_static_context_profile" => {
            context_and_release::op_static_context_profile(state, payload)
        }
        "mi_release_rules" => context_and_release::op_release_rules(),
        "mi_release_date" => context_and_release::op_release_date(payload),
        "mi_family_key" => context_and_release::op_family_key(payload),
        "mi_version_tuple" => context_and_release::op_version_tuple(payload),
        "mi_fold_signature" => context_and_release::op_fold_signature(payload),
        "mi_build_fold_index" => context_and_release::op_build_fold_index(payload),
        "mi_sanitize_learned_limits" => context_and_release::op_sanitize_learned_limits(payload),
        "mi_route_output_limit_key" => context_and_release::op_route_output_limit_key(payload),
        "mi_parse_token_limit_evidence" => {
            context_and_release::op_parse_token_limit_evidence(payload)
        }
        "mi_taxonomy_constants" => taxonomy_and_facts::op_taxonomy_constants(),
        "mi_is_chat_model" => taxonomy_and_facts::op_is_chat_model(payload),
        "mi_model_kind" => taxonomy_and_facts::op_model_kind(payload),
        "mi_is_media_kind" => taxonomy_and_facts::op_is_media_kind(payload),
        "mi_media_price_units_for" => taxonomy_and_facts::op_media_price_units_for(payload),
        "mi_taxonomy_payload" => taxonomy_and_facts::op_taxonomy_payload(payload),
        "mi_row_is_chat_supply" => taxonomy_and_facts::op_row_is_chat_supply(payload),
        "mi_eligible_catalog_rows" => taxonomy_and_facts::op_eligible_catalog_rows(payload),
        "mi_declares_chat_supply" => taxonomy_and_facts::op_declares_chat_supply(payload),
        "mi_media_pricing_unit_issues" => taxonomy_and_facts::op_media_pricing_unit_issues(payload),
        "mi_admit_media_fact_catalog" => taxonomy_and_facts::op_admit_media_fact_catalog(payload),
        "mi_token_unit_family" => taxonomy_and_facts::op_token_unit_family(payload),
        "mi_validate_token_unit_catalog" => {
            taxonomy_and_facts::op_validate_token_unit_catalog(payload)
        }
        _ => Err(RpcError::value_error(format!(
            "unknown model_info op: {op}"
        ))),
    }
}
