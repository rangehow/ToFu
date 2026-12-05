//! Pure-Rust domain operations for `rootless_vm/`.

pub mod base_disk;
pub mod cli_format;
pub mod common;
pub mod deepseek_minimal_tools;
pub mod dockerfile;
pub mod egress_proxy;
pub mod guest_agent;
pub mod harbor_codex_kimi_agent;
pub mod harbor_deepseek_minimal_agent;
pub mod harbor_environment;
pub mod harbor_opencode_agent;
pub mod harbor_runner;
pub mod harbor_tofu_agent;
pub mod harbor_tofu_runtime_agent;
pub mod harness_profiles;
pub mod host_paths;
pub mod image_cache;
pub mod image_store;
pub mod integrity;
pub mod loopback_service;
#[cfg(target_os = "linux")]
pub mod native_preflight;
pub mod project_command;
pub mod qemu;
pub mod session;
pub mod trajectory;

#[cfg(test)]
mod tests;

use serde_json::Value;

use crate::error::{OpsError, OpsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // Wave A: pure leaf modules
    "rootless_vm_dockerfile_base_image",
    "rootless_vm_snapshot_tree",
    "rootless_vm_harness_profile",
    "rootless_vm_harness_profile_ids",
    "rootless_vm_harness_profiles",
    "rootless_vm_profile_for_agent",
    "rootless_vm_network_volume",
    "rootless_vm_local_storage_opt_in",
    "rootless_vm_local_scratch_base",
    "rootless_vm_validate_host_path",
    "rootless_vm_private_temporary_root",
    "rootless_vm_child_storage_environment",
    "rootless_vm_resolve_image_store_entry",
    "rootless_vm_harbor_argv",
    "rootless_vm_trajectory_host_audit_to_atif",
    "rootless_vm_trajectory_persist_host_atif",
    "rootless_vm_trajectory_sanitize",
    "rootless_vm_trajectory_validate",
    "rootless_vm_trajectory_normalize_usage",
    "rootless_vm_trajectory_write_collected",
    "rootless_vm_trajectory_redact_text",
    // Wave B: core VM planning & image/disk engine
    "rootless_vm_qemu_preflight_timeout",
    "rootless_vm_qemu_resolve_executable",
    "rootless_vm_qemu_parse_version",
    "rootless_vm_qemu_parse_accelerators",
    "rootless_vm_qemu_probe_plan",
    "rootless_vm_qemu_parse_probe",
    "rootless_vm_qemu_read_process_security",
    "rootless_vm_qemu_qmp_validate",
    "rootless_vm_qga_build_frames",
    "rootless_vm_qga_parse_response",
    "rootless_vm_qga_exec_arguments",
    "rootless_vm_qga_decode_exec_status",
    "rootless_vm_qga_validate_upload_start",
    "rootless_vm_qga_decode_read_chunk",
    "rootless_vm_project_guest_path",
    "rootless_vm_project_launch_arguments",
    "rootless_vm_base_disk_private_dir",
    "rootless_vm_base_disk_digest",
    "rootless_vm_base_disk_load_lock",
    "rootless_vm_base_disk_seed_plan",
    "rootless_vm_base_disk_build_plan",
    "rootless_vm_base_disk_publish_metadata",
    "rootless_vm_sha256_file",
    "rootless_vm_cache_private_dir",
    "rootless_vm_cache_build_context_digest",
    "rootless_vm_cache_recipe_identity",
    "rootless_vm_cache_init",
    "rootless_vm_cache_marker_payload",
    "rootless_vm_cache_check_hit",
    "rootless_vm_cache_prepare_scripts",
    "rootless_vm_cache_parse_inspect",
    "rootless_vm_cache_rebase_argv",
    "rootless_vm_session_qmp_start_timeout",
    "rootless_vm_session_private_state_root",
    "rootless_vm_session_validate_loopback_forward",
    "rootless_vm_session_validate_spec_pre",
    "rootless_vm_session_validate_spec_post",
    "rootless_vm_session_parse_ldd",
    "rootless_vm_session_plan_disk_chain",
    "rootless_vm_session_plan_overlay",
    "rootless_vm_session_command",
    "rootless_vm_session_qmp_qga_ready",
    "rootless_vm_session_validate_delete",
    // Wave C: Harbor environment & agent adapters
    "rootless_vm_harbor_env_parse_forwards",
    "rootless_vm_harbor_env_verify_sha256",
    "rootless_vm_harbor_env_merged_environment",
    "rootless_vm_harbor_env_container_rootfs_path",
    "rootless_vm_harbor_env_timed_command",
    "rootless_vm_harbor_env_verifier_timeout",
    "rootless_vm_harbor_env_guest_network_setup",
    "rootless_vm_harbor_env_oci_config",
    "rootless_vm_harbor_env_init_validate",
    "rootless_vm_harbor_env_validate_definition",
    "rootless_vm_harbor_env_network_env",
    "rootless_vm_harbor_env_start_plan",
    "rootless_vm_harbor_env_runc_user_parse",
    "rootless_vm_harbor_env_exec_plan",
    "rootless_vm_harbor_env_transfer_cmd",
    "rootless_vm_tofu_agent_constants",
    "rootless_vm_tofu_agent_checkpoint_messages",
    "rootless_vm_tofu_agent_helpers",
    "rootless_vm_tofu_agent_init_validate",
    "rootless_vm_tofu_agent_dispatch_plan",
    "rootless_vm_tofu_agent_turn_step",
    "rootless_vm_runtime_agent_model_routing",
    "rootless_vm_runtime_agent_helpers",
    "rootless_vm_runtime_agent_atif",
    "rootless_vm_runtime_agent_init_validate",
    "rootless_vm_runtime_agent_tool_prep",
    "rootless_vm_runtime_agent_build_metadata",
    "rootless_vm_minimal_tools_schema",
    "rootless_vm_minimal_tools_text",
    "rootless_vm_minimal_bash_cmd",
    "rootless_vm_minimal_editor_op",
    "rootless_vm_opencode_atif",
    "rootless_vm_opencode_init_validate",
    "rootless_vm_opencode_guest_commands",
    "rootless_vm_opencode_build_metadata",
    "rootless_vm_atomic_private_text",
    "rootless_vm_private_directory",
    "rootless_vm_codex_atif",
    "rootless_vm_codex_init_validate",
    "rootless_vm_codex_guest_commands",
    "rootless_vm_codex_build_metadata",
    "rootless_vm_deepseek_init_validate",
    "rootless_vm_deepseek_output_budget",
    "rootless_vm_deepseek_turn_process",
    // Wave D: egress proxy, loopback relay & CLI formatting
    "rootless_vm_egress_is_global_address",
    "rootless_vm_egress_is_ip_literal",
    "rootless_vm_egress_validated_hostname",
    "rootless_vm_egress_doh_plan",
    "rootless_vm_egress_parse_doh",
    "rootless_vm_egress_upstream_connect_plan",
    "rootless_vm_egress_upstream_check_response",
    "rootless_vm_egress_parse_client_request",
    "rootless_vm_egress_format_reply",
    "rootless_vm_egress_proxy_init_plan",
    "rootless_vm_egress_proxy_start_plan",
    "rootless_vm_loopback_init_plan",
    "rootless_vm_loopback_start_plan",
    "rootless_vm_cli_format_output",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        // Wave A
        "rootless_vm_dockerfile_base_image" => dockerfile::op_dockerfile_base_image(payload),
        "rootless_vm_snapshot_tree" => integrity::op_snapshot_tree(payload),
        "rootless_vm_harness_profile" => harness_profiles::op_harness_profile(payload),
        "rootless_vm_harness_profile_ids" => harness_profiles::op_harness_profile_ids(payload),
        "rootless_vm_harness_profiles" => harness_profiles::op_harness_profiles(payload),
        "rootless_vm_profile_for_agent" => harness_profiles::op_profile_for_agent(payload),
        "rootless_vm_network_volume" => host_paths::op_network_volume(payload),
        "rootless_vm_local_storage_opt_in" => host_paths::op_local_storage_opt_in(payload),
        "rootless_vm_local_scratch_base" => host_paths::op_local_scratch_base(payload),
        "rootless_vm_validate_host_path" => host_paths::op_validate_host_path(payload),
        "rootless_vm_private_temporary_root" => host_paths::op_private_temporary_root(payload),
        "rootless_vm_child_storage_environment" => {
            host_paths::op_child_storage_environment(payload)
        }
        "rootless_vm_resolve_image_store_entry" => {
            image_store::op_resolve_image_store_entry(payload)
        }
        "rootless_vm_harbor_argv" => harbor_runner::op_harbor_argv(payload),
        "rootless_vm_trajectory_host_audit_to_atif" => trajectory::op_host_audit_to_atif(payload),
        "rootless_vm_trajectory_persist_host_atif" => trajectory::op_persist_host_atif(payload),
        "rootless_vm_trajectory_sanitize" => trajectory::op_sanitize_collected_trajectory(payload),
        "rootless_vm_trajectory_validate" => trajectory::op_validate_atif(payload),
        "rootless_vm_trajectory_normalize_usage" => trajectory::op_normalize_usage(payload),
        "rootless_vm_trajectory_write_collected" => {
            trajectory::op_write_collected_trajectory(payload)
        }
        "rootless_vm_trajectory_redact_text" => trajectory::op_redact_text(payload),
        // Wave B
        "rootless_vm_qemu_preflight_timeout" => qemu::op_qemu_preflight_timeout(payload),
        "rootless_vm_qemu_resolve_executable" => qemu::op_qemu_resolve_executable(payload),
        "rootless_vm_qemu_parse_version" => qemu::op_qemu_parse_version(payload),
        "rootless_vm_qemu_parse_accelerators" => qemu::op_qemu_parse_accelerators(payload),
        "rootless_vm_qemu_probe_plan" => qemu::op_qemu_probe_plan(payload),
        "rootless_vm_qemu_parse_probe" => qemu::op_qemu_parse_probe(payload),
        "rootless_vm_qemu_read_process_security" => qemu::op_qemu_read_process_security(payload),
        "rootless_vm_qemu_qmp_validate" => qemu::op_qemu_qmp_validate(payload),
        "rootless_vm_qga_build_frames" => guest_agent::op_qga_build_frames(payload),
        "rootless_vm_qga_parse_response" => guest_agent::op_qga_parse_response(payload),
        "rootless_vm_qga_exec_arguments" => guest_agent::op_qga_exec_arguments(payload),
        "rootless_vm_qga_decode_exec_status" => guest_agent::op_qga_decode_exec_status(payload),
        "rootless_vm_qga_validate_upload_start" => {
            guest_agent::op_qga_validate_upload_start(payload)
        }
        "rootless_vm_qga_decode_read_chunk" => guest_agent::op_qga_decode_read_chunk(payload),
        "rootless_vm_project_guest_path" => project_command::op_project_guest_path(payload),
        "rootless_vm_project_launch_arguments" => {
            project_command::op_project_launch_arguments(payload)
        }
        "rootless_vm_base_disk_private_dir" => base_disk::op_base_disk_private_dir(payload),
        "rootless_vm_base_disk_digest" => base_disk::op_base_disk_digest(payload),
        "rootless_vm_base_disk_load_lock" => base_disk::op_base_disk_load_lock(payload),
        "rootless_vm_base_disk_seed_plan" => base_disk::op_base_disk_seed_plan(payload),
        "rootless_vm_base_disk_build_plan" => base_disk::op_base_disk_build_plan(payload),
        "rootless_vm_base_disk_publish_metadata" => {
            base_disk::op_base_disk_publish_metadata(payload)
        }
        "rootless_vm_sha256_file" => image_cache::op_sha256_file(payload),
        "rootless_vm_cache_private_dir" => image_cache::op_cache_private_dir(payload),
        "rootless_vm_cache_build_context_digest" => {
            image_cache::op_cache_build_context_digest(payload)
        }
        "rootless_vm_cache_recipe_identity" => image_cache::op_cache_recipe_identity(payload),
        "rootless_vm_cache_init" => image_cache::op_cache_init(payload),
        "rootless_vm_cache_marker_payload" => image_cache::op_cache_marker_payload(payload),
        "rootless_vm_cache_check_hit" => image_cache::op_cache_check_hit(payload),
        "rootless_vm_cache_prepare_scripts" => image_cache::op_cache_prepare_scripts(payload),
        "rootless_vm_cache_parse_inspect" => image_cache::op_cache_parse_inspect(payload),
        "rootless_vm_cache_rebase_argv" => image_cache::op_cache_rebase_argv(payload),
        "rootless_vm_session_qmp_start_timeout" => session::op_session_qmp_start_timeout(payload),
        "rootless_vm_session_private_state_root" => session::op_session_private_state_root(payload),
        "rootless_vm_session_validate_loopback_forward" => {
            session::op_session_validate_loopback_forward(payload)
        }
        "rootless_vm_session_validate_spec_pre" => session::op_session_validate_spec_pre(payload),
        "rootless_vm_session_validate_spec_post" => session::op_session_validate_spec_post(payload),
        "rootless_vm_session_parse_ldd" => session::op_session_parse_ldd(payload),
        "rootless_vm_session_plan_disk_chain" => session::op_session_plan_disk_chain(payload),
        "rootless_vm_session_plan_overlay" => session::op_session_plan_overlay(payload),
        "rootless_vm_session_command" => session::op_session_command(payload),
        "rootless_vm_session_qmp_qga_ready" => session::op_session_qmp_qga_ready(payload),
        "rootless_vm_session_validate_delete" => session::op_session_validate_delete(payload),
        // Wave C
        "rootless_vm_harbor_env_parse_forwards" => {
            harbor_environment::op_harbor_env_parse_forwards(payload)
        }
        "rootless_vm_harbor_env_verify_sha256" => {
            harbor_environment::op_harbor_env_verify_sha256(payload)
        }
        "rootless_vm_harbor_env_merged_environment" => {
            harbor_environment::op_harbor_env_merged_environment(payload)
        }
        "rootless_vm_harbor_env_container_rootfs_path" => {
            harbor_environment::op_harbor_env_container_rootfs_path(payload)
        }
        "rootless_vm_harbor_env_timed_command" => {
            harbor_environment::op_harbor_env_timed_command(payload)
        }
        "rootless_vm_harbor_env_verifier_timeout" => {
            harbor_environment::op_harbor_env_verifier_timeout(payload)
        }
        "rootless_vm_harbor_env_guest_network_setup" => {
            harbor_environment::op_harbor_env_guest_network_setup(payload)
        }
        "rootless_vm_harbor_env_oci_config" => {
            harbor_environment::op_harbor_env_oci_config(payload)
        }
        "rootless_vm_harbor_env_init_validate" => {
            harbor_environment::op_harbor_env_init_validate(payload)
        }
        "rootless_vm_harbor_env_validate_definition" => {
            harbor_environment::op_harbor_env_validate_definition(payload)
        }
        "rootless_vm_harbor_env_network_env" => {
            harbor_environment::op_harbor_env_network_env(payload)
        }
        "rootless_vm_harbor_env_start_plan" => {
            harbor_environment::op_harbor_env_start_plan(payload)
        }
        "rootless_vm_harbor_env_runc_user_parse" => {
            harbor_environment::op_harbor_env_runc_user_parse(payload)
        }
        "rootless_vm_harbor_env_exec_plan" => harbor_environment::op_harbor_env_exec_plan(payload),
        "rootless_vm_harbor_env_transfer_cmd" => {
            harbor_environment::op_harbor_env_transfer_cmd(payload)
        }
        "rootless_vm_tofu_agent_constants" => harbor_tofu_agent::op_tofu_agent_constants(payload),
        "rootless_vm_tofu_agent_checkpoint_messages" => {
            harbor_tofu_agent::op_tofu_agent_checkpoint_messages(payload)
        }
        "rootless_vm_tofu_agent_helpers" => harbor_tofu_agent::op_tofu_agent_helpers(payload),
        "rootless_vm_tofu_agent_init_validate" => {
            harbor_tofu_agent::op_tofu_agent_init_validate(payload)
        }
        "rootless_vm_tofu_agent_dispatch_plan" => {
            harbor_tofu_agent::op_tofu_agent_dispatch_plan(payload)
        }
        "rootless_vm_tofu_agent_turn_step" => harbor_tofu_agent::op_tofu_agent_turn_step(payload),
        "rootless_vm_runtime_agent_model_routing" => {
            harbor_tofu_runtime_agent::op_runtime_agent_model_routing(payload)
        }
        "rootless_vm_runtime_agent_helpers" => {
            harbor_tofu_runtime_agent::op_runtime_agent_helpers(payload)
        }
        "rootless_vm_runtime_agent_atif" => {
            harbor_tofu_runtime_agent::op_runtime_agent_atif(payload)
        }
        "rootless_vm_runtime_agent_init_validate" => {
            harbor_tofu_runtime_agent::op_runtime_agent_init_validate(payload)
        }
        "rootless_vm_runtime_agent_tool_prep" => {
            harbor_tofu_runtime_agent::op_runtime_agent_tool_prep(payload)
        }
        "rootless_vm_runtime_agent_build_metadata" => {
            harbor_tofu_runtime_agent::op_runtime_agent_build_metadata(payload)
        }
        "rootless_vm_minimal_tools_schema" => {
            deepseek_minimal_tools::op_minimal_tools_schema(payload)
        }
        "rootless_vm_minimal_tools_text" => deepseek_minimal_tools::op_minimal_tools_text(payload),
        "rootless_vm_minimal_bash_cmd" => deepseek_minimal_tools::op_minimal_bash_cmd(payload),
        "rootless_vm_minimal_editor_op" => deepseek_minimal_tools::op_minimal_editor_op(payload),
        "rootless_vm_opencode_atif" => harbor_opencode_agent::op_opencode_atif(payload),
        "rootless_vm_opencode_init_validate" => {
            harbor_opencode_agent::op_opencode_init_validate(payload)
        }
        "rootless_vm_opencode_guest_commands" => {
            harbor_opencode_agent::op_opencode_guest_commands(payload)
        }
        "rootless_vm_opencode_build_metadata" => {
            harbor_opencode_agent::op_opencode_build_metadata(payload)
        }
        "rootless_vm_atomic_private_text" => {
            harbor_codex_kimi_agent::op_atomic_private_text(payload)
        }
        "rootless_vm_private_directory" => harbor_codex_kimi_agent::op_private_directory(payload),
        "rootless_vm_codex_atif" => harbor_codex_kimi_agent::op_codex_atif(payload),
        "rootless_vm_codex_init_validate" => {
            harbor_codex_kimi_agent::op_codex_init_validate(payload)
        }
        "rootless_vm_codex_guest_commands" => {
            harbor_codex_kimi_agent::op_codex_guest_commands(payload)
        }
        "rootless_vm_codex_build_metadata" => {
            harbor_codex_kimi_agent::op_codex_build_metadata(payload)
        }
        "rootless_vm_deepseek_init_validate" => {
            harbor_deepseek_minimal_agent::op_deepseek_init_validate(payload)
        }
        "rootless_vm_deepseek_output_budget" => {
            harbor_deepseek_minimal_agent::op_deepseek_output_budget(payload)
        }
        "rootless_vm_deepseek_turn_process" => {
            harbor_deepseek_minimal_agent::op_deepseek_turn_process(payload)
        }
        // Wave D
        "rootless_vm_egress_is_global_address" => {
            egress_proxy::op_egress_is_global_address(payload)
        }
        "rootless_vm_egress_is_ip_literal" => egress_proxy::op_egress_is_ip_literal(payload),
        "rootless_vm_egress_validated_hostname" => {
            egress_proxy::op_egress_validated_hostname(payload)
        }
        "rootless_vm_egress_doh_plan" => egress_proxy::op_egress_doh_plan(payload),
        "rootless_vm_egress_parse_doh" => egress_proxy::op_egress_parse_doh(payload),
        "rootless_vm_egress_upstream_connect_plan" => {
            egress_proxy::op_egress_upstream_connect_plan(payload)
        }
        "rootless_vm_egress_upstream_check_response" => {
            egress_proxy::op_egress_upstream_check_response(payload)
        }
        "rootless_vm_egress_parse_client_request" => {
            egress_proxy::op_egress_parse_client_request(payload)
        }
        "rootless_vm_egress_format_reply" => egress_proxy::op_egress_format_reply(payload),
        "rootless_vm_egress_proxy_init_plan" => egress_proxy::op_egress_proxy_init_plan(payload),
        "rootless_vm_egress_proxy_start_plan" => egress_proxy::op_egress_proxy_start_plan(payload),
        "rootless_vm_loopback_init_plan" => loopback_service::op_loopback_init_plan(payload),
        "rootless_vm_loopback_start_plan" => loopback_service::op_loopback_start_plan(payload),
        "rootless_vm_cli_format_output" => cli_format::op_cli_format_output(payload),
        _ => Err(OpsError::value_error(format!(
            "unknown rootless_vm op: {op}"
        ))),
    }
}
