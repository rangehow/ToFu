//! Pure-Rust Standalone Tofu Agent domain (`tofu_agent/**`).
//!
//! Owns capability document projection, harness profile policy, model-routing
//! secret & envelope validation, request/result normalization, encrypted store
//! envelope validation, CLI timeout/no_proxy/config/document/exit-code rules,
//! headless server loopback/authority/config/fingerprint/bearer/origin/cursor/SSE
//! logic, and native runtime configuration validation & task profile binding.

pub mod cli_and_server;
pub mod models_and_store;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct TofuAgentState;

pub const OPS: &[&str] = &[
    // Capabilities, harness profile, models, provider store & setup
    "agent_capabilities",
    "agent_validate_harness_profile",
    "agent_apply_harness_profile",
    "agent_validate_secrets",
    "agent_extract_routing_envelope",
    "agent_model_routing_public_dict",
    "agent_validate_request",
    "agent_project_result_payload",
    "agent_result_is_handoff",
    "agent_secret_hint",
    "agent_default_config_path",
    "agent_validate_store_envelope",
    "agent_build_store_document",
    "agent_setup_snapshot",
    // CLI, server & native runtime
    "agent_cli_parse_timeout",
    "agent_cli_no_proxy_entry_matches",
    "agent_cli_compute_no_proxy_patch",
    "agent_cli_prepare_run_config",
    "agent_cli_timeout_document",
    "agent_cli_run_document",
    "agent_cli_exit_code",
    "agent_cli_format_failure",
    "agent_cli_doctor_document",
    "agent_server_is_loopback",
    "agent_server_authority_hostname",
    "agent_server_validate_config",
    "agent_server_canonical_fingerprint",
    "agent_server_parse_bearer",
    "agent_server_same_origin",
    "agent_server_parse_cursor",
    "agent_server_format_sse_chunk",
    "agent_native_validate_config",
    "agent_native_bind_profile",
];

pub fn dispatch(_state: &mut TofuAgentState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "agent_capabilities" => models_and_store::capabilities_op(payload),
        "agent_validate_harness_profile" => models_and_store::validate_harness_profile_op(payload),
        "agent_apply_harness_profile" => models_and_store::apply_harness_profile_op(payload),
        "agent_validate_secrets" => models_and_store::validate_secrets_op(payload),
        "agent_extract_routing_envelope" => models_and_store::extract_routing_envelope_op(payload),
        "agent_model_routing_public_dict" => {
            models_and_store::model_routing_public_dict_op(payload)
        }
        "agent_validate_request" => models_and_store::validate_request_op(payload),
        "agent_project_result_payload" => models_and_store::project_result_payload_op(payload),
        "agent_result_is_handoff" => models_and_store::result_is_handoff_op(payload),
        "agent_secret_hint" => models_and_store::secret_hint_op(payload),
        "agent_default_config_path" => models_and_store::default_config_path_op(payload),
        "agent_validate_store_envelope" => models_and_store::validate_store_envelope_op(payload),
        "agent_build_store_document" => models_and_store::build_store_document_op(payload),
        "agent_setup_snapshot" => models_and_store::setup_snapshot_op(payload),

        "agent_cli_parse_timeout" => cli_and_server::cli_parse_timeout_op(payload),
        "agent_cli_no_proxy_entry_matches" => {
            cli_and_server::cli_no_proxy_entry_matches_op(payload)
        }
        "agent_cli_compute_no_proxy_patch" => {
            cli_and_server::cli_compute_no_proxy_patch_op(payload)
        }
        "agent_cli_prepare_run_config" => cli_and_server::cli_prepare_run_config_op(payload),
        "agent_cli_timeout_document" => cli_and_server::cli_timeout_document_op(payload),
        "agent_cli_run_document" => cli_and_server::cli_run_document_op(payload),
        "agent_cli_exit_code" => cli_and_server::cli_exit_code_op(payload),
        "agent_cli_format_failure" => cli_and_server::cli_format_failure_op(payload),
        "agent_cli_doctor_document" => cli_and_server::cli_doctor_document_op(payload),
        "agent_server_is_loopback" => cli_and_server::server_is_loopback_op(payload),
        "agent_server_authority_hostname" => cli_and_server::server_authority_hostname_op(payload),
        "agent_server_validate_config" => cli_and_server::server_validate_config_op(payload),
        "agent_server_canonical_fingerprint" => {
            cli_and_server::server_canonical_fingerprint_op(payload)
        }
        "agent_server_parse_bearer" => cli_and_server::server_parse_bearer_op(payload),
        "agent_server_same_origin" => cli_and_server::server_same_origin_op(payload),
        "agent_server_parse_cursor" => cli_and_server::server_parse_cursor_op(payload),
        "agent_server_format_sse_chunk" => cli_and_server::server_format_sse_chunk_op(payload),
        "agent_native_validate_config" => cli_and_server::native_validate_config_op(payload),
        "agent_native_bind_profile" => cli_and_server::native_bind_profile_op(payload),

        _ => Err(RpcError::value_error(format!(
            "unknown tofu_agent operation: {op}"
        ))),
    }
}
