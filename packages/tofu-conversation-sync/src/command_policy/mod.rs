//! Pure command-service, runtime file-change outcome, and task-start policy
//! helpers for conversation turn creation, plan execution, live steering,
//! file-change settlement, guidance/resume, and attempt start planning.

use serde_json::Value;

mod attempt_start;
mod file_changes;
mod guidance_resume;
mod live_delivery;
mod plan_policy;
mod turn_creation;

#[cfg(test)]
mod recovery_mutation_tests;
#[cfg(test)]
mod turn_plan_tests;

pub use attempt_start::{
    assemble_restored_attempt_config, build_attempt_start_error_spec,
    parse_dispatchable_attempt_row, plan_attempt_start, plan_create_attempt_setup,
    plan_restore_accepted_attempt, plan_task_start_context, plan_task_start_preparation,
    resolve_task_start_policy, validate_create_attempt_request,
};
pub use file_changes::{
    classify_file_mutation_outcome, is_host_file_change, local_undo_available,
    merge_file_changes_settlement, plan_file_changes_command, plan_file_changes_transition,
};
pub use guidance_resume::{
    answer_guidance_anchor, build_answered_guidance_round, extract_resume_model_switch_from,
    normalize_journal_resume_floor, resume_checkpoint_carry_fields, resume_checkpoint_file_fields,
    resume_checkpoint_note_fields, resume_checkpoint_progress_fields,
    validate_answer_guidance_gap_round, validate_answer_guidance_turn,
};
pub use live_delivery::{
    build_queue_binding_payload, build_steer_response, plan_queued_delivery,
    prepare_deliver_while_running, steer_text_with_reply_quotes, turn_holds_steer,
};
pub use plan_policy::{
    extract_preserved_plan_fields, plan_execute_plan_turn_args, prepare_execute_plan_config,
    validate_execute_plan_request, validate_execute_plan_source, validate_update_turn_request,
    without_client_plan_authority,
};
pub use turn_creation::{
    durable_dispatch_config, model_routing_error_envelope_spec, normalize_append_settled_turn,
    owes_input_translation_text, owner_discard_acknowledgement, plan_create_turn_pair_args,
    plan_create_turn_phase2, prepare_create_turn_defaults, scrub_create_turn_config,
    validate_create_lane_request, validate_create_turn_guards, validate_create_turn_input,
};

pub const ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY: &str = "_dispatchRequestStartedAtMs";
pub const DEFERRED_INPUT_TRANSLATION_CONFIG_KEY: &str = "_deferredInputTranslation";
pub const RESUME_MODEL_SWITCH_FROM_CONFIG_KEY: &str = "_resumeModelSwitchFrom";

pub(super) const INTERNAL_GOAL_KEYS: &[&str] = &[
    "_goalObjective",
    "_goalRunId",
    "_goalRunStatus",
    "_goalRunReason",
    "_goalRunPolicy",
    "_goalContinuationCommand",
    "_goalRecoverySourceRunId",
    "_goalRecoveryAbortAfterTs",
];

pub(super) fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}
