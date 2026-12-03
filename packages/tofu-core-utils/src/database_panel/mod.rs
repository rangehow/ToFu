//! Pure-Rust `database_panel` domain module (`dbp_*` RPC operations).
//!
//! Owns preference normalization, maintenance schedule evaluation, backup target
//! validation/mirroring/ledger pruning, probe status assembly & candidate ranking,
//! and backend switch preflight, migration state transitions, and verification logic.

mod backup;
mod config_store;
mod maintenance;
mod probe;
mod switch;
mod util;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // config_store
    "dbp_config_merge_preferences",
    "dbp_config_patch_preferences",
    "dbp_config_record_last_backup",
    // maintenance
    "dbp_maintenance_should_run_backup",
    // backup
    "dbp_fsync_dir",
    "dbp_backup_copy_durable",
    "dbp_backup_load_ledger",
    "dbp_backup_prune_ledger",
    "dbp_backup_prepare_target",
    "dbp_backup_validate_summary",
    "dbp_backup_mirror_or_plan",
    "dbp_backup_finalize_directory",
    "dbp_backup_failure_receipt",
    // probe
    "dbp_probe_walk_dir_bytes",
    "dbp_probe_status_has_data",
    "dbp_probe_engine_status",
    "dbp_probe_search_projection_state",
    "dbp_probe_sqlite_fastpath_state",
    "dbp_probe_candidate_paths",
    "dbp_probe_is_volatile",
    "dbp_probe_rank_candidates",
    // switch
    "dbp_switch_resolve_authority_path",
    "dbp_switch_is_empty_authority",
    "dbp_switch_describe",
    "dbp_switch_job_snapshot",
    "dbp_switch_plan_cancel",
    "dbp_switch_apply_progress",
    "dbp_switch_cleanup_artifacts",
    "dbp_switch_read_import_progress",
    "dbp_switch_format_import_progress",
    "dbp_switch_uuid_from_checkpoint",
    "dbp_switch_remove_migration_source",
    "dbp_switch_copy_snapshot",
    "dbp_switch_validate_settlement",
    "dbp_switch_resumable_job",
    "dbp_switch_migration_init_plan",
    "dbp_switch_validate_backup_summary",
    "dbp_switch_target_init_plan",
    "dbp_switch_parse_init_output",
    "dbp_switch_init_authority",
    "dbp_switch_build_import_command",
    "dbp_switch_eval_import_exit",
    "dbp_switch_eval_verify_output",
    "dbp_switch_verify_authority",
    "dbp_switch_retire_migration_artifacts",
    "dbp_switch_job_transition",
    "dbp_switch_preflight",
    "dbp_switch_plan_action",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        // config_store
        "dbp_config_merge_preferences" => config_store::op_merge_preferences(payload),
        "dbp_config_patch_preferences" => config_store::op_patch_preferences(payload),
        "dbp_config_record_last_backup" => config_store::op_record_last_backup(payload),
        // maintenance
        "dbp_maintenance_should_run_backup" => maintenance::op_should_run_backup(payload),
        // backup
        "dbp_fsync_dir" => backup::op_fsync_dir(payload),
        "dbp_backup_copy_durable" => backup::op_copy_durable(payload),
        "dbp_backup_load_ledger" => backup::op_load_ledger(payload),
        "dbp_backup_prune_ledger" => backup::op_prune_ledger(payload),
        "dbp_backup_prepare_target" => backup::op_prepare_target(payload),
        "dbp_backup_validate_summary" => backup::op_validate_summary(payload),
        "dbp_backup_mirror_or_plan" => backup::op_mirror_or_plan(payload),
        "dbp_backup_finalize_directory" => backup::op_finalize_directory(payload),
        "dbp_backup_failure_receipt" => backup::op_failure_receipt(payload),
        // probe
        "dbp_probe_walk_dir_bytes" => probe::op_walk_dir_bytes(payload),
        "dbp_probe_status_has_data" => probe::op_status_has_data(payload),
        "dbp_probe_engine_status" => probe::op_engine_status(payload),
        "dbp_probe_search_projection_state" => probe::op_search_projection_state(payload),
        "dbp_probe_sqlite_fastpath_state" => probe::op_sqlite_fastpath_state(payload),
        "dbp_probe_candidate_paths" => probe::op_candidate_paths(payload),
        "dbp_probe_is_volatile" => probe::op_is_volatile(payload),
        "dbp_probe_rank_candidates" => probe::op_rank_candidates(payload),
        // switch
        "dbp_switch_resolve_authority_path" => switch::op_resolve_authority_path(payload),
        "dbp_switch_is_empty_authority" => switch::op_is_empty_authority(payload),
        "dbp_switch_describe" => switch::op_describe(payload),
        "dbp_switch_job_snapshot" => switch::op_job_snapshot(payload),
        "dbp_switch_plan_cancel" => switch::op_plan_cancel(payload),
        "dbp_switch_apply_progress" => switch::op_apply_progress(payload),
        "dbp_switch_cleanup_artifacts" => switch::op_cleanup_artifacts(payload),
        "dbp_switch_read_import_progress" => switch::op_read_import_progress(payload),
        "dbp_switch_format_import_progress" => switch::op_format_import_progress(payload),
        "dbp_switch_uuid_from_checkpoint" => switch::op_uuid_from_checkpoint(payload),
        "dbp_switch_remove_migration_source" => switch::op_remove_migration_source(payload),
        "dbp_switch_copy_snapshot" => switch::op_copy_snapshot(payload),
        "dbp_switch_validate_settlement" => switch::op_validate_settlement(payload),
        "dbp_switch_resumable_job" => switch::op_resumable_job(payload),
        "dbp_switch_migration_init_plan" => switch::op_migration_init_plan(payload),
        "dbp_switch_validate_backup_summary" => switch::op_validate_backup_summary(payload),
        "dbp_switch_target_init_plan" => switch::op_target_init_plan(payload),
        "dbp_switch_parse_init_output" => switch::op_parse_init_output(payload),
        "dbp_switch_init_authority" => switch::op_init_authority(payload),
        "dbp_switch_build_import_command" => switch::op_build_import_command(payload),
        "dbp_switch_eval_import_exit" => switch::op_eval_import_exit(payload),
        "dbp_switch_eval_verify_output" => switch::op_eval_verify_output(payload),
        "dbp_switch_verify_authority" => switch::op_verify_authority(payload),
        "dbp_switch_retire_migration_artifacts" => switch::op_retire_migration_artifacts(payload),
        "dbp_switch_job_transition" => switch::op_job_transition(payload),
        "dbp_switch_preflight" => switch::op_preflight(payload),
        "dbp_switch_plan_action" => switch::op_plan_action(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown database_panel op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;

    #[test]
    fn test_op_names_prefix_and_uniqueness() {
        let mut seen = HashSet::new();
        for op in OP_NAMES {
            assert!(op.starts_with("dbp_"), "op must start with dbp_: {op}");
            assert!(seen.insert(*op), "duplicate op name: {op}");
        }
    }

    #[test]
    fn test_dispatch_unknown_and_roundtrip() {
        let mut state = RpcState::new();
        assert!(dispatch(&mut state, "dbp_nonexistent", &json!({})).is_err());

        let merged = dispatch(
            &mut state,
            "dbp_config_merge_preferences",
            &json!({"raw": {}}),
        )
        .expect("merge preferences");
        assert_eq!(merged["backup"]["enabled"], json!(false));
    }
}
