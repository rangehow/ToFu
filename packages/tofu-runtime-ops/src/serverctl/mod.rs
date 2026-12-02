//! Pure-Rust domain operations for `serverctl_pkg/`.

pub mod common;
pub mod local_placement;
pub mod native_engine;
pub mod oob_alert;
pub mod oob_ops;
pub mod python_bytecode_cache;
pub mod runtime_replica;
pub mod service_ops;
pub mod support_bundle;

use serde_json::Value;

use crate::error::{OpsError, OpsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // support_bundle
    "serverctl_sb_sanitize_text",
    "serverctl_sb_sanitize_value",
    "serverctl_sb_build",
    "serverctl_sb_write",
    // local_placement
    "serverctl_lp_source_timestamp_is_stable",
    "serverctl_lp_classify_filesystem",
    "serverctl_lp_read_mountinfo",
    "serverctl_lp_describe_volume",
    "serverctl_lp_measure_lookup_latency",
    "serverctl_lp_placement_mode",
    "serverctl_lp_candidate_roots",
    "serverctl_lp_workspace_namespace",
    "serverctl_lp_ensure_private_directory",
    "serverctl_lp_reserve_bytes",
    "serverctl_lp_has_free_inodes",
    "serverctl_lp_has_free_space",
    "serverctl_lp_age_cleaned",
    "serverctl_lp_scratch_disk",
    "serverctl_lp_choose_phase1",
    "serverctl_lp_choose_phase2",
    "serverctl_lp_as_status",
    // python_bytecode_cache
    "serverctl_bc_mode",
    "serverctl_bc_resolve_cache_root",
    "serverctl_bc_ensure_private_directory",
    "serverctl_bc_is_private_directory",
    "serverctl_bc_touch_private_marker",
    "serverctl_bc_write_private_json",
    "serverctl_bc_namespace_name",
    "serverctl_bc_record_namespace_identity",
    "serverctl_bc_scan_reclaim",
    "serverctl_bc_sweep_dead_bytecode",
    "serverctl_bc_source_state",
    "serverctl_bc_prepare_plan",
    "serverctl_bc_reacquire_validate",
    "serverctl_bc_sweep_check",
    "serverctl_bc_finalize_namespace",
    // runtime_replica
    "serverctl_rr_manifest",
    "serverctl_rr_replica_origin",
    "serverctl_rr_serves_environment",
    "serverctl_rr_authoritative_interpreter",
    "serverctl_rr_source_package_directories",
    "serverctl_rr_parse_describe_report",
    "serverctl_rr_fingerprint",
    "serverctl_rr_registry_path",
    "serverctl_rr_write_json",
    "serverctl_rr_live_generation",
    "serverctl_rr_reject_generation",
    "serverctl_rr_fresh_generation",
    "serverctl_rr_build_admissible",
    "serverctl_rr_mapped_generations",
    "serverctl_rr_remove_tree",
    "serverctl_rr_scan_gc",
    "serverctl_rr_remove_generation_files",
    "serverctl_rr_scan_idle_registries",
    "serverctl_rr_inventory",
    "serverctl_rr_copy_tree",
    "serverctl_rr_freeze",
    "serverctl_rr_verify_check",
    "serverctl_rr_publish_generation",
    "serverctl_rr_select_status_build",
    "serverctl_rr_clean_env",
    "serverctl_rr_probe_describe",
    "serverctl_rr_probe_verify",
    "serverctl_rr_request_build_prep",
    // native_engine
    "serverctl_ne_parse_override",
    "serverctl_ne_crate_source_paths",
    "serverctl_ne_normalized",
    "serverctl_ne_external_inputs",
    "serverctl_ne_source_layout_plan",
    "serverctl_ne_fingerprint_entries",
    "serverctl_ne_generated_engine_sources",
    "serverctl_ne_failure_output",
    "serverctl_ne_validate_build_info",
    "serverctl_ne_deployment_receipt",
    "serverctl_ne_contract_binding",
    "serverctl_ne_retention_refusal",
    "serverctl_ne_parse_engine_decision",
    "serverctl_ne_uncertified_head_decision",
    "serverctl_ne_inside_live_checkout",
    "serverctl_ne_non_live_work_parent",
    "serverctl_ne_select_certification_fixture",
    "serverctl_ne_verify_library",
    "serverctl_ne_verify_library_source_parse",
    "serverctl_ne_verify_pin",
    "serverctl_ne_reconcile_project_pin",
    "serverctl_ne_prebuilt_plan",
    "serverctl_ne_sync_build_snapshot",
    "serverctl_ne_record_and_retire_build_cache",
    "serverctl_ne_resolve_cargo",
    "serverctl_ne_build_env_plan",
    "serverctl_ne_certification_disabled",
    "serverctl_ne_owner_override",
    "serverctl_ne_check_storage_config",
    "serverctl_ne_managed_destination",
    "serverctl_ne_prepare_isolated_dir",
    "serverctl_ne_record_override",
    "serverctl_ne_classify_run_result",
    "serverctl_ne_resolve_c_compiler",
    "serverctl_ne_sibling_cargo_targets",
    "serverctl_ne_write_cachedir_tag",
    "serverctl_ne_find_cached_candidates",
    "serverctl_ne_prepare_build_context",
    "serverctl_ne_preflight_generation",
    "serverctl_ne_decision_payload",
    "serverctl_ne_source_and_contract_entries",
    "serverctl_ne_manifest_error",
    "serverctl_ne_seed_reflink",
    "serverctl_ne_parse_manifest_output",
    "serverctl_ne_content_digest",
    // oob_alert
    "serverctl_oob_load_config",
    "serverctl_oob_manager_view",
    "serverctl_oob_planned_restart",
    "serverctl_oob_probe_classify",
    "serverctl_oob_tail_signals",
    "serverctl_oob_format_text",
    "serverctl_oob_step",
    "serverctl_oob_incident_records",
    "serverctl_oob_storage_engine_alive",
    "serverctl_oob_read_heartbeats",
    "serverctl_oob_heartbeat_step",
    "serverctl_oob_record_delivery",
    "serverctl_oob_private_dir",
    "serverctl_oob_load_state",
    "serverctl_oob_save_state",
    "serverctl_oob_append_jsonl",
    "serverctl_oob_write_json",
    "serverctl_oob_covered_by_trip",
    "serverctl_oob_injected_probe",
    "serverctl_oob_is_watcher",
    "serverctl_oob_status_report",
    "serverctl_oob_wechat_parse_response",
    "serverctl_oob_iso_and_day",
    "serverctl_oob_source_digest",
    "serverctl_oob_watcher_finalize",
    "serverctl_oob_wechat_prepare_request",
    "serverctl_oob_command_once_format",
    "serverctl_oob_start_extract_error",
    "serverctl_oob_command_notify_record",
    "serverctl_oob_watcher_tick_plan",
    "serverctl_oob_test_message_record",
    // oob_ops
    "serverctl_oob_repair_valid_key",
    "serverctl_oob_repair_minimal_env",
    "serverctl_oob_repair_sandbox_argv",
    "serverctl_oob_repair_alive_group",
    "serverctl_oob_repair_build_prompt",
    "serverctl_oob_repair_write_json",
    "serverctl_oob_repair_lease_until",
    "serverctl_oob_repair_escalations",
    "serverctl_oob_repair_claim",
    "serverctl_oob_repair_read_session",
    "serverctl_oob_repair_read_result",
    "serverctl_oob_repair_format_argv",
    "serverctl_oob_repair_finish_record",
    "serverctl_oob_repair_prepare_session",
    "serverctl_oob_relay_key_hint",
    "serverctl_oob_relay_api_key_from_secret",
    "serverctl_oob_relay_select_credentials",
    "serverctl_oob_relay_prepare_forward",
    "serverctl_oob_relay_rate_limited",
    "serverctl_oob_runtime_routing_envelope",
    "serverctl_oob_runtime_pinned_argv",
    "serverctl_oob_runtime_opencode_argv",
    "serverctl_oob_dispose_validate_proposal",
    "serverctl_oob_dispose_write_outcome",
    // service_ops
    "serverctl_rs_read_record",
    "serverctl_rs_host_cmdline_matches",
    "serverctl_rs_needs_replacement",
    "serverctl_rs_stop_refusal",
    "serverctl_rs_ensure_refusal",
    "serverctl_rs_verify_exit_evidence",
    "serverctl_rs_stop_evaluate",
    "serverctl_rs_ensure_spec",
    "serverctl_nss_serves_web_owner_env",
    "serverctl_nss_sha256_file",
    "serverctl_nss_shared_environment",
    "serverctl_nss_retain_known_good",
    "serverctl_nss_validate_restore",
    "serverctl_nss_lease_parent_matches",
    "serverctl_nsh_plan_identity",
    "serverctl_nsh_published_state",
    "serverctl_ec_is_sha256",
    "serverctl_ec_record_directory",
    "serverctl_ec_sha256_file",
    "serverctl_ec_read_record_precheck",
    "serverctl_ec_record_directories",
    "serverctl_ec_find_binary_candidates",
    "serverctl_ec_summary",
    "serverctl_ep_log",
    "serverctl_ep_write_json",
    "serverctl_ep_now",
    "serverctl_ep_read_identity_cache",
    "serverctl_ep_input_tree_key",
    "serverctl_sf_present",
    "serverctl_sf_engine_features_validate",
    "serverctl_sf_check_readable",
    "serverctl_sf_check_engine",
    "serverctl_es_enabled",
    "serverctl_es_preparation_python",
    "serverctl_es_readiness_error",
    "serverctl_es_recover_plan_check",
    "serverctl_es_recover_record",
    "serverctl_eh_end_verdict",
    "serverctl_eplan_source_only_change",
    "serverctl_eplan_require_plan_match",
    "serverctl_eplan_config_sha256",
    "serverctl_ar_build_command",
    "serverctl_ar_parse_receipt",
    "serverctl_ar_env_diff",
    "serverctl_rl_evaluate",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> OpsResult<Value> {
    if op.starts_with("serverctl_sb_") {
        return support_bundle::dispatch(op, payload);
    }
    if op.starts_with("serverctl_lp_") {
        return local_placement::dispatch(op, payload);
    }
    if op.starts_with("serverctl_bc_") {
        return python_bytecode_cache::dispatch(op, payload);
    }
    if op.starts_with("serverctl_rr_") {
        return runtime_replica::dispatch(op, payload);
    }
    if op.starts_with("serverctl_ne_") {
        return native_engine::dispatch(op, payload);
    }
    if op.starts_with("serverctl_oob_repair_")
        || op.starts_with("serverctl_oob_relay_")
        || op.starts_with("serverctl_oob_runtime_")
        || op.starts_with("serverctl_oob_dispose_")
    {
        return oob_ops::dispatch(op, payload);
    }
    if op.starts_with("serverctl_oob_") {
        return oob_alert::dispatch(op, payload);
    }
    if op.starts_with("serverctl_rs_")
        || op.starts_with("serverctl_nss_")
        || op.starts_with("serverctl_nsh_")
        || op.starts_with("serverctl_ec_")
        || op.starts_with("serverctl_ep_")
        || op.starts_with("serverctl_sf_")
        || op.starts_with("serverctl_es_")
        || op.starts_with("serverctl_eh_")
        || op.starts_with("serverctl_eplan_")
        || op.starts_with("serverctl_ar_")
        || op.starts_with("serverctl_rl_")
    {
        return service_ops::dispatch(op, payload);
    }
    Err(OpsError::value_error(format!("unknown serverctl op: {op}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn op_names_match_all_submodules_without_duplicates() {
        let mut expected: Vec<&str> = Vec::new();
        expected.extend(support_bundle::OP_NAMES);
        expected.extend(local_placement::OP_NAMES);
        expected.extend(python_bytecode_cache::OP_NAMES);
        expected.extend(runtime_replica::OP_NAMES);
        expected.extend(native_engine::OP_NAMES);
        expected.extend(oob_alert::OP_NAMES);
        expected.extend(oob_ops::OP_NAMES);
        expected.extend(service_ops::OP_NAMES);

        assert_eq!(OP_NAMES.len(), expected.len());
        let unique: BTreeSet<&str> = OP_NAMES.iter().copied().collect();
        assert_eq!(unique.len(), OP_NAMES.len());
        let expected_set: BTreeSet<&str> = expected.into_iter().collect();
        assert_eq!(unique, expected_set);
    }
}
