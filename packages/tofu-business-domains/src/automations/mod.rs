//! Pure-Rust Automations domain (`lib/automations/**`).
//!
//! Embeds the 4 canonical automation contracts directly (`automation_v1.schema.json`,
//! `automation_storage_v1.schema.json`, `automation_actions_v1.json`,
//! `automation_management_v1.schema.json`) and executes schema validation,
//! JSON bounds/pointers/conditions, DAG compilation, publication & event delivery,
//! IANA DST-aware presentation formatting, approval proofs, and run transitions.

pub mod contract_and_conditions;
pub mod definitions_and_events;
pub mod transitions_and_approval;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct AutomationsState;

pub const OPS: &[&str] = &[
    // Contract, management schema, JSON bounds, sources, conditions
    "auto_definition_schema",
    "auto_storage_schema",
    "auto_management_schema",
    "auto_validate_storage_input",
    "auto_task_started_context_is_valid",
    "auto_supports_small_context_schema",
    "auto_matches_small_context_schema",
    "auto_validate_management",
    "auto_check_json_bounds",
    "auto_resolve_source",
    "auto_resolve_arguments",
    "auto_evaluate_condition",
    // Registry, definitions, publication, events, presentation, projects
    "auto_action_contract_validate_doc",
    "auto_action_contract_validate_value",
    "auto_builtin_actions",
    "auto_prepare_definition",
    "auto_publication_validate",
    "auto_publication_request_digest",
    "auto_subscription_key",
    "auto_clock_job_id",
    "auto_subscription_prefixes",
    "auto_task_started_job",
    "auto_validate_event_job",
    "auto_validate_delivery_advance",
    "auto_show_task_start_time",
    "auto_presentation_prefix",
    "auto_presentation_validate_target",
    "auto_completed_presentations",
    "auto_project_id",
    "auto_project_payload",
    "auto_project_digest",
    "auto_project_record",
    "auto_project_validate_binding",
    // Approval, transitions, repository & management views
    "auto_canonical_digest",
    "auto_approval_request_digest",
    "auto_validate_approved_dispatch",
    "auto_prepare_approval",
    "auto_validate_approval_progress",
    "auto_validate_trigger",
    "auto_occurrence_id",
    "auto_trigger_digest",
    "auto_new_run",
    "auto_bind_fence",
    "auto_prepare_step",
    "auto_record_output",
    "auto_record_failure",
    "auto_request_cancel",
    "auto_repo_prefix",
    "auto_repo_key",
    "auto_repo_decode",
    "auto_repo_prepare_put",
    "auto_definition_view",
    "auto_run_view",
];

pub fn dispatch(_state: &mut AutomationsState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "auto_definition_schema" => contract_and_conditions::definition_schema_op(payload),
        "auto_storage_schema" => contract_and_conditions::storage_schema_op(payload),
        "auto_management_schema" => contract_and_conditions::management_schema_op(payload),
        "auto_validate_storage_input" => {
            contract_and_conditions::validate_storage_input_op(payload)
        }
        "auto_task_started_context_is_valid" => {
            contract_and_conditions::task_started_context_is_valid_op(payload)
        }
        "auto_supports_small_context_schema" => {
            contract_and_conditions::supports_small_context_schema_op(payload)
        }
        "auto_matches_small_context_schema" => {
            contract_and_conditions::matches_small_context_schema_op(payload)
        }
        "auto_validate_management" => contract_and_conditions::validate_management_op(payload),
        "auto_check_json_bounds" => contract_and_conditions::check_json_bounds_op(payload),
        "auto_resolve_source" => contract_and_conditions::resolve_source_op(payload),
        "auto_resolve_arguments" => contract_and_conditions::resolve_arguments_op(payload),
        "auto_evaluate_condition" => contract_and_conditions::evaluate_condition_op(payload),

        "auto_action_contract_validate_doc" => {
            definitions_and_events::action_contract_validate_doc_op(payload)
        }
        "auto_action_contract_validate_value" => {
            definitions_and_events::action_contract_validate_value_op(payload)
        }
        "auto_builtin_actions" => definitions_and_events::builtin_actions_op(payload),
        "auto_prepare_definition" => definitions_and_events::prepare_definition_op(payload),
        "auto_publication_validate" => definitions_and_events::publication_validate_op(payload),
        "auto_publication_request_digest" => {
            definitions_and_events::publication_request_digest_op(payload)
        }
        "auto_subscription_key" => definitions_and_events::subscription_key_op(payload),
        "auto_clock_job_id" => definitions_and_events::clock_job_id_op(payload),
        "auto_subscription_prefixes" => definitions_and_events::subscription_prefixes_op(payload),
        "auto_task_started_job" => definitions_and_events::task_started_job_op(payload),
        "auto_validate_event_job" => definitions_and_events::validate_event_job_op(payload),
        "auto_validate_delivery_advance" => {
            definitions_and_events::validate_delivery_advance_op(payload)
        }
        "auto_show_task_start_time" => definitions_and_events::show_task_start_time_op(payload),
        "auto_presentation_prefix" => definitions_and_events::presentation_prefix_op(payload),
        "auto_presentation_validate_target" => {
            definitions_and_events::presentation_validate_target_op(payload)
        }
        "auto_completed_presentations" => {
            definitions_and_events::completed_presentations_op(payload)
        }
        "auto_project_id" => definitions_and_events::project_id_op(payload),
        "auto_project_payload" => definitions_and_events::project_payload_op(payload),
        "auto_project_digest" => definitions_and_events::project_digest_op(payload),
        "auto_project_record" => definitions_and_events::project_record_op(payload),
        "auto_project_validate_binding" => {
            definitions_and_events::project_validate_binding_op(payload)
        }

        "auto_canonical_digest" => transitions_and_approval::canonical_digest_op(payload),
        "auto_approval_request_digest" => {
            transitions_and_approval::approval_request_digest_op(payload)
        }
        "auto_validate_approved_dispatch" => {
            transitions_and_approval::validate_approved_dispatch_op(payload)
        }
        "auto_prepare_approval" => transitions_and_approval::prepare_approval_op(payload),
        "auto_validate_approval_progress" => {
            transitions_and_approval::validate_approval_progress_op(payload)
        }
        "auto_validate_trigger" => transitions_and_approval::validate_trigger_op(payload),
        "auto_occurrence_id" => transitions_and_approval::occurrence_id_op(payload),
        "auto_trigger_digest" => transitions_and_approval::trigger_digest_op(payload),
        "auto_new_run" => transitions_and_approval::new_run_op(payload),
        "auto_bind_fence" => transitions_and_approval::bind_fence_op(payload),
        "auto_prepare_step" => transitions_and_approval::prepare_step_op(payload),
        "auto_record_output" => transitions_and_approval::record_output_op(payload),
        "auto_record_failure" => transitions_and_approval::record_failure_op(payload),
        "auto_request_cancel" => transitions_and_approval::request_cancel_op(payload),
        "auto_repo_prefix" => transitions_and_approval::repo_prefix_op(payload),
        "auto_repo_key" => transitions_and_approval::repo_key_op(payload),
        "auto_repo_decode" => transitions_and_approval::repo_decode_op(payload),
        "auto_repo_prepare_put" => transitions_and_approval::repo_prepare_put_op(payload),
        "auto_definition_view" => transitions_and_approval::definition_view_op(payload),
        "auto_run_view" => transitions_and_approval::run_view_op(payload),

        _ => Err(RpcError::value_error(format!(
            "unknown automations operation: {op}"
        ))),
    }
}
