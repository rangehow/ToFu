//! Pure-Rust Goal Runs domain (`lib/goal_runs/**`).
//!
//! Covers GoalRun lifecycle contract, objective extraction, chunked journal codec,
//! launch schema validation, fee account validation, closeout record merging,
//! run-pin resolvers, worker context validation, continuation config shaping,
//! account frontier sequence verification, prepared consumption join, and
//! native pending-actor claim request/receipt verification.

pub mod contract_and_codec;
pub mod recovery_and_state;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct GoalRunsState;

pub const OPS: &[&str] = &[
    "goal_execution_launch_contract",
    "goal_run_policy",
    "goal_run_contract",
    "goal_is_valid_transition",
    "goal_orchestration_id",
    "goal_run_id_for_task",
    "goal_storage_status",
    "goal_status_from_storage",
    "goal_terminal_transition",
    "goal_projection_text",
    "goal_is_real_human_projection",
    "goal_objective_from_task",
    "goal_journal_encode_event",
    "goal_journal_decode_events",
    "goal_validate_launch_metadata",
    "goal_validate_run_binding",
    "goal_fee_account_from_task",
    "goal_fee_account_validate_reservation",
    "goal_continuation_strip_config",
    "goal_closeout_merge_record",
    "goal_run_pins_snapshot_pinned",
    "goal_run_pins_latest_stamped",
    "goal_run_pins_has_unloaded_prefix",
    "goal_run_pins_anchor_from_messages",
    "goal_run_pins_clear_mut",
    "goal_run_pins_update_objective_mut",
    "goal_worker_context_validate_snapshot",
    "goal_worker_context_hydrate_fields",
    "goal_control_arm_classify",
    "goal_control_format_report",
    "goal_recovery_command_id",
    "goal_recovery_validate_source_run",
    "goal_recovery_prepare_config",
    "goal_account_journal_validate_sequence",
    "goal_account_journal_validate_settled",
    "goal_pending_journal_positions",
    "goal_pending_validate_completed_receipts",
    "goal_prepared_join_consumed",
    "goal_pending_claim_seed_digest",
    "goal_pending_claim_build_request",
    "goal_pending_claim_verify_receipt",
    "goal_journal_publisher_validate_handoff",
    "goal_native_recovery_validate_config",
    "goal_native_recovery_compute_bounds",
];

pub fn dispatch(_state: &mut GoalRunsState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "goal_execution_launch_contract" => contract_and_codec::launch_contract_op(payload),
        "goal_run_policy" => contract_and_codec::run_policy_op(payload),
        "goal_run_contract" => contract_and_codec::run_contract_op(payload),
        "goal_is_valid_transition" => contract_and_codec::is_valid_transition_op(payload),
        "goal_orchestration_id" => contract_and_codec::orchestration_id_op(payload),
        "goal_run_id_for_task" => contract_and_codec::run_id_for_task_op(payload),
        "goal_storage_status" => contract_and_codec::storage_status_op(payload),
        "goal_status_from_storage" => contract_and_codec::status_from_storage_op(payload),
        "goal_terminal_transition" => contract_and_codec::terminal_transition_op(payload),
        "goal_projection_text" => contract_and_codec::projection_text_op(payload),
        "goal_is_real_human_projection" => contract_and_codec::is_real_human_projection_op(payload),
        "goal_objective_from_task" => contract_and_codec::objective_from_task_op(payload),
        "goal_journal_encode_event" => contract_and_codec::journal_encode_event_op(payload),
        "goal_journal_decode_events" => contract_and_codec::journal_decode_events_op(payload),
        "goal_validate_launch_metadata" => contract_and_codec::validate_launch_metadata_op(payload),
        "goal_validate_run_binding" => contract_and_codec::validate_run_binding_op(payload),
        "goal_fee_account_from_task" => contract_and_codec::fee_account_from_task_op(payload),
        "goal_fee_account_validate_reservation" => {
            contract_and_codec::fee_account_validate_reservation_op(payload)
        }
        "goal_continuation_strip_config" => {
            contract_and_codec::continuation_strip_config_op(payload)
        }
        "goal_closeout_merge_record" => contract_and_codec::closeout_merge_record_op(payload),
        "goal_run_pins_snapshot_pinned" => contract_and_codec::run_pins_snapshot_pinned_op(payload),
        "goal_run_pins_latest_stamped" => contract_and_codec::run_pins_latest_stamped_op(payload),
        "goal_run_pins_has_unloaded_prefix" => {
            contract_and_codec::run_pins_has_unloaded_prefix_op(payload)
        }
        "goal_run_pins_anchor_from_messages" => {
            contract_and_codec::run_pins_anchor_from_messages_op(payload)
        }
        "goal_run_pins_clear_mut" => contract_and_codec::run_pins_clear_mut_op(payload),
        "goal_run_pins_update_objective_mut" => {
            contract_and_codec::run_pins_update_objective_mut_op(payload)
        }
        "goal_worker_context_validate_snapshot" => {
            contract_and_codec::worker_context_validate_snapshot_op(payload)
        }
        "goal_worker_context_hydrate_fields" => {
            contract_and_codec::worker_context_hydrate_fields_op(payload)
        }
        "goal_control_arm_classify" => contract_and_codec::control_arm_classify_op(payload),
        "goal_control_format_report" => contract_and_codec::control_format_report_op(payload),

        "goal_recovery_command_id" => recovery_and_state::recovery_command_id_op(payload),
        "goal_recovery_validate_source_run" => {
            recovery_and_state::recovery_validate_source_run_op(payload)
        }
        "goal_recovery_prepare_config" => recovery_and_state::recovery_prepare_config_op(payload),
        "goal_account_journal_validate_sequence" => {
            recovery_and_state::account_journal_validate_sequence_op(payload)
        }
        "goal_account_journal_validate_settled" => {
            recovery_and_state::account_journal_validate_settled_op(payload)
        }
        "goal_pending_journal_positions" => {
            recovery_and_state::pending_journal_positions_op(payload)
        }
        "goal_pending_validate_completed_receipts" => {
            recovery_and_state::pending_validate_completed_receipts_op(payload)
        }
        "goal_prepared_join_consumed" => recovery_and_state::prepared_join_consumed_op(payload),
        "goal_pending_claim_seed_digest" => {
            recovery_and_state::pending_claim_seed_digest_op(payload)
        }
        "goal_pending_claim_build_request" => {
            recovery_and_state::pending_claim_build_request_op(payload)
        }
        "goal_pending_claim_verify_receipt" => {
            recovery_and_state::pending_claim_verify_receipt_op(payload)
        }
        "goal_journal_publisher_validate_handoff" => {
            recovery_and_state::journal_publisher_validate_handoff_op(payload)
        }
        "goal_native_recovery_validate_config" => {
            recovery_and_state::native_recovery_validate_config_op(payload)
        }
        "goal_native_recovery_compute_bounds" => {
            recovery_and_state::native_recovery_compute_bounds_op(payload)
        }

        _ => Err(RpcError::value_error(format!(
            "unknown goal_runs operation: {op}"
        ))),
    }
}
