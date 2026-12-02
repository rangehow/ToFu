//! Provider pure-Rust domain module.

pub mod headers_and_profiles;
pub mod probe;
pub mod templates;
pub mod usage;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

pub const OPS: &[&str] = &[
    "prov_is_credential_header",
    "prov_split_header_secrecy",
    "prov_merge_header_layers",
    "prov_sanitise_extra_headers",
    "prov_validate_gateway_trait",
    "prov_parse_gateway_profile",
    "prov_gateway_trait",
    "prov_parse_local_credential",
    "prov_secret_envelope",
    "prov_parse_command_code_usage",
    "prov_command_code_org_id",
    "prov_command_code_status_reason",
    "prov_parse_opencode_go_usage",
    "prov_summarize_plan_usage",
    "prov_unreadable_plan_summary",
    "prov_redact_probe_text",
    "prov_classify_status",
    "prov_chat_json_text",
    "prov_sse_generated_text",
    "prov_validate_chat_response",
    "prov_validate_modality",
    "prov_nonchat_surface",
    "prov_http_status_from_detail",
    "prov_recommend_disable",
    "prov_recount_summary",
    "prov_normalize_probe_snapshot",
    "prov_align_probe_snapshot",
    "prov_probe_cache_hash",
    "prov_silence_wav_b64",
    "prov_validate_template_shell",
    "prov_probe_supply_recipes",
    "prov_seed_times",
    "prov_listing_times",
    "prov_project_catalog_feed_rows",
    "prov_merge_feed_recipes",
    "prov_boundary_digest",
    "prov_subscription_prepare_rows",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "prov_is_credential_header" => headers_and_profiles::op_is_credential_header(payload),
        "prov_split_header_secrecy" => headers_and_profiles::op_split_header_secrecy(payload),
        "prov_merge_header_layers" => headers_and_profiles::op_merge_header_layers(payload),
        "prov_sanitise_extra_headers" => headers_and_profiles::op_sanitise_extra_headers(payload),
        "prov_validate_gateway_trait" => headers_and_profiles::op_validate_gateway_trait(payload),
        "prov_parse_gateway_profile" => headers_and_profiles::op_parse_gateway_profile(payload),
        "prov_gateway_trait" => headers_and_profiles::op_gateway_trait(payload),
        "prov_parse_local_credential" => headers_and_profiles::op_parse_local_credential(payload),
        "prov_secret_envelope" => headers_and_profiles::op_secret_envelope(payload),
        "prov_parse_command_code_usage" => usage::op_parse_command_code_usage(payload),
        "prov_command_code_org_id" => usage::op_command_code_org_id(payload),
        "prov_command_code_status_reason" => usage::op_command_code_status_reason(payload),
        "prov_parse_opencode_go_usage" => usage::op_parse_opencode_go_usage(payload),
        "prov_summarize_plan_usage" => usage::op_summarize_plan_usage(payload),
        "prov_unreadable_plan_summary" => usage::op_unreadable_plan_summary(payload),
        "prov_redact_probe_text" => probe::op_redact_probe_text(payload),
        "prov_classify_status" => probe::op_classify_status(payload),
        "prov_chat_json_text" => probe::op_chat_json_text(payload),
        "prov_sse_generated_text" => probe::op_sse_generated_text(payload),
        "prov_validate_chat_response" => probe::op_validate_chat_response(payload),
        "prov_validate_modality" => probe::op_validate_modality(payload),
        "prov_nonchat_surface" => probe::op_nonchat_surface(payload),
        "prov_http_status_from_detail" => probe::op_http_status_from_detail(payload),
        "prov_recommend_disable" => probe::op_recommend_disable(payload),
        "prov_recount_summary" => probe::op_recount_summary(payload),
        "prov_normalize_probe_snapshot" => probe::op_normalize_probe_snapshot(payload),
        "prov_align_probe_snapshot" => probe::op_align_probe_snapshot(payload),
        "prov_probe_cache_hash" => probe::op_probe_cache_hash(payload),
        "prov_silence_wav_b64" => probe::op_silence_wav_b64(payload),
        "prov_validate_template_shell" => templates::op_validate_template_shell(payload),
        "prov_probe_supply_recipes" => templates::op_probe_supply_recipes(payload),
        "prov_seed_times" => templates::op_seed_times(payload),
        "prov_listing_times" => templates::op_listing_times(payload),
        "prov_project_catalog_feed_rows" => templates::op_project_catalog_feed_rows(payload),
        "prov_merge_feed_recipes" => templates::op_merge_feed_recipes(payload),
        "prov_boundary_digest" => templates::op_boundary_digest(payload),
        "prov_subscription_prepare_rows" => templates::op_subscription_prepare_rows(payload),
        _ => Err(RpcError::value_error(format!("unknown provider op: {op}"))),
    }
}
