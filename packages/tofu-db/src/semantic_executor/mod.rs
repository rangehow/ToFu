//! Default-deny compilation of admitted storage operations into Transaction IR.
//!
//! This first executable domain preserves the three desktop egress-preference
//! operations from storage.v1. Payload validation, owner binding, canonical
//! response projection, receipts, and logical replay capture happen above the
//! physical authority; all database effects flow through `TransactionIr`.

use crate::authority::AuthorityDatabase;
use crate::authority_gc::AuthorityGarbageCollectionBudget;
use crate::entity::EntityKey;
#[cfg(test)]
use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
use crate::generated_tofudb_ir::EXECUTABLE_STORAGE_OPERATIONS;
#[cfg(test)]
#[cfg(test)]
use crate::generated_tofudb_ir::MAX_RECENT_PROJECT_PATH_CHARACTERS;
#[cfg(test)]
use crate::generated_tofudb_ir::MAX_TASK_RESULT_CACHE_BASELINE_BYTES;
#[cfg(test)]
#[cfg(test)]
use crate::generated_tofudb_ir::MAX_WORKER_JOB_CLAIM_KINDS;
#[cfg(test)]
use crate::generated_tofudb_ir::MAX_WORKER_JOB_PAYLOAD_BYTES;
use crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE;
#[cfg(test)]
use crate::generated_tofudb_ir::TASK_RESULT_CACHE_SETTINGS_CONTRACT;
#[cfg(test)]
use crate::generated_tofudb_ir::TASK_RESULT_CHECKPOINT_GUARD_CONTRACT;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
#[cfg(test)]
use base64::Engine as _;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
#[cfg(test)]
use std::io;
use std::time::Duration;

#[path = "../semantic_project_dispatch.rs"]
mod project_dispatch;
#[path = "../semantic_search_backfill.rs"]
pub(crate) mod search_backfill;
#[path = "../semantic_search_backfill_global.rs"]
pub(crate) mod search_backfill_global;

mod compile_conversation;
mod compile_domains;
mod compile_turn;
mod error;
mod search;
mod validate;

#[cfg(test)]
use compile_conversation::stamp_event_format_envelope;
use compile_conversation::{
    compile_compaction_archive, compile_conversation, compile_desktop, compile_event,
    compile_event_item,
};
use compile_domains::{
    compile_artifact, compile_automation_run, compile_billing, compile_browser_site_observation,
    compile_coordinator_report, compile_credential, compile_daily_cost,
    compile_hybrid_index_search, compile_integration_workspace, compile_invocation,
    compile_knowledge, compile_log_aggregate, compile_model_continuation, compile_model_routing,
    compile_orchestration, compile_paper, compile_paper_artifact, compile_paper_build_artifact,
    compile_paper_document, compile_paper_library, compile_paper_podcast, compile_plugin,
    compile_project_brain, compile_project_relink, compile_provider, compile_queue,
    compile_rate_limit, compile_raw_archive, compile_receipt_prune, compile_recent_project,
    compile_record, compile_research, compile_router_report_notice, compile_scheduler,
    compile_swarm, compile_system, compile_task_result, compile_tenant_user, compile_timer,
    compile_worker_job, record_composite_key, record_key, validate_desktop_response,
    worker_job_now,
};
pub(crate) use compile_domains::{
    scheduler_create_document, timer_poll_document, worker_job_request_digest,
};
use compile_turn::compile_turn;
pub use error::SemanticExecutionError;
pub(crate) use error::{
    conflict_fence, integrity_failure, map_storage_error, validation_fence, version_conflict,
    VersionConflict, COMMAND_ID_REUSED, VERSION_CONFLICT,
};
pub(crate) use search::execute_search_admitted_on_database;
pub use search::execute_search_admitted_request;
#[cfg(test)]
use validate::canonical_request;
use validate::{
    agent_id, canonical_json, canonical_request_raw, command_effects,
    command_effects_from_canonical, command_effects_with_outbox, conversation_clone_identity_seed,
    deterministic_attempt_id, deterministic_branch_lane_id, is_python_falsy_json,
    legacy_text_field, lossy_nonnegative_integer, missing_preference, normalized_turn_projection,
    normalized_turn_projection_raw, optional_nonnegative_integer, owner_user_id, payload_object,
    positive_identity, preference_key, present_preference, python_truthy, request_digest,
    required_text, split_append_settled_payload, AppendSettledRawFields,
};

fn system_reclaim_integer(
    payload: &Map<String, Value>,
    field: &str,
    default: u64,
    minimum: u64,
    maximum: u64,
) -> Result<u64, SemanticExecutionError> {
    let value = optional_nonnegative_integer(payload, field, default)?;
    if !(minimum..=maximum).contains(&value) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    Ok(value)
}

// The online RPC is an observation + doorbell boundary, never a physical
// lane: it asks the daemon's online collector for an expedited epoch and
// reports cumulative progress (docs/TOFUDB_ONLINE_GC.md). It performs no
// physical I/O itself, so request latency stays bounded regardless of graph
// size. The offline `collect-garbage` CLI remains the exclusive heavy hammer.
fn execute_system_reclaim(
    database: &mut AuthorityDatabase,
    admitted: AdmittedRequest<'_>,
    _budget: AuthorityGarbageCollectionBudget,
) -> Result<Vec<u8>, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    system_reclaim_integer(&payload, "max_pages", 8_192, 1, 1_048_576)?;
    system_reclaim_integer(&payload, "min_free_pages", 1_024, 0, u64::MAX)?;
    let budget_ms = system_reclaim_integer(&payload, "budget_ms", 250, 10, 60_000)?;
    let handle = database.online_garbage_collection();
    if let Some(handle) = &handle {
        handle.request_expedited_epoch();
    }
    let metrics = handle.as_ref().map(|handle| handle.metrics());
    // Report why no epoch will run instead of success-shaped zeros: a
    // collector held by the owner's storage-reclaim task refuses
    // doorbells, and without a running collector only the offline CLI
    // reclaims. Cumulative totals stay process-lifetime either way.
    let (offline_required, reason_code, more_candidates, held) = match &metrics {
        None => (true, json!("collector_not_running"), false, false),
        Some(metrics) if metrics.held => (false, json!("held_by_scheduler_task"), true, true),
        Some(metrics) => (false, Value::Null, metrics.epoch_in_progress, false),
    };
    let metrics = metrics.unwrap_or_default();
    canonical_json(&json!({
        "reclaimed": metrics.total_reclaimed_blocks,
        "reclaimed_bytes": metrics.total_reclaimed_bytes,
        "backend": "tofu-db",
        "more_candidates": more_candidates,
        "budget_ms": budget_ms,
        "offline_required": offline_required,
        "reason_code": reason_code,
        "held": held,
        "statistics_complete": metrics.epochs_completed > 0,
        "epochs_completed": metrics.epochs_completed,
        "epoch_in_progress": metrics.epoch_in_progress,
    }))
}

pub fn execute_admitted_request_with_gc_budget(
    database: &mut AuthorityDatabase,
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
    authority_gc_budget: AuthorityGarbageCollectionBudget,
) -> Result<Vec<u8>, SemanticExecutionError> {
    execute_admitted_request_with_notices(
        database,
        admitted,
        now_unix_ms,
        authority_gc_budget,
        &mut Vec::new(),
    )
    .map(crate::transaction_ir::IrResponse::into_bytes)
}

pub(crate) fn execute_admitted_request_with_notices(
    database: &mut AuthorityDatabase,
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
    authority_gc_budget: AuthorityGarbageCollectionBudget,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
) -> Result<crate::transaction_ir::IrResponse, SemanticExecutionError> {
    if now_unix_ms >= admitted.request.deadline_unix_ms {
        return Err(SemanticExecutionError::DeadlineElapsed);
    }
    if EXECUTABLE_STORAGE_OPERATIONS
        .binary_search(&admitted.operation.name)
        .is_err()
        && !crate::semantic::is_plugin_row_operation(admitted.operation.name)
    {
        return Err(SemanticExecutionError::UnsupportedOperation);
    }
    if admitted.operation.name == "system.reclaim" {
        let operation = admitted.operation.name;
        return execute_system_reclaim(database, admitted, authority_gc_budget)
            .map(crate::transaction_ir::IrResponse::unverified)
            .map_err(|error| error.with_operation_context(operation));
    }
    execute_admitted_request_inner(database, admitted, now_unix_ms, notices)
}

pub fn execute_admitted_request(
    database: &mut AuthorityDatabase,
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<Vec<u8>, SemanticExecutionError> {
    execute_admitted_request_with_gc_budget(
        database,
        admitted,
        now_unix_ms,
        AuthorityGarbageCollectionBudget::conservative(),
    )
}

fn execute_admitted_request_inner(
    database: &mut AuthorityDatabase,
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
) -> Result<crate::transaction_ir::IrResponse, SemanticExecutionError> {
    if now_unix_ms >= admitted.request.deadline_unix_ms {
        return Err(SemanticExecutionError::DeadlineElapsed);
    }
    if EXECUTABLE_STORAGE_OPERATIONS
        .binary_search(&admitted.operation.name)
        .is_err()
        && !crate::semantic::is_plugin_row_operation(admitted.operation.name)
    {
        return Err(SemanticExecutionError::UnsupportedOperation);
    }
    // Remaining wall-clock budget shared by every long read loop inside the
    // IR execution (sync/event replay): the admission-time check above only
    // proves the deadline was fresh on entry; loops truncate mid-operation
    // against this budget so one replay cannot monopolize the authority
    // mutex past the caller's deadline (2026-09-18 incident).
    let deadline_budget = Duration::from_millis(
        admitted
            .request
            .deadline_unix_ms
            .saturating_sub(now_unix_ms),
    );
    if admitted.operation.name == "conversation.diagnostic" {
        let operation = admitted.operation.name;
        let ir = crate::turn::diagnostic::compile(admitted)
            .map_err(|error| error.with_operation_context(operation))?;
        return crate::transaction_ir::execute_transaction_ir_with_deadline(
            database,
            &ir,
            notices,
            deadline_budget,
        )
        .map_err(crate::turn::diagnostic::map_error)
        .map_err(|error| error.with_operation_context(operation))
        .map(crate::transaction_ir::IrResponse::unverified);
    }
    let operation = admitted.operation.name;
    let ir = compile_admitted_transaction(admitted, now_unix_ms)
        .map_err(|error| error.with_operation_context(operation))?;
    execute_compiled_ir_inner(database, admitted, &ir, deadline_budget, notices)
}

pub(crate) fn execute_compiled_ir_with_notices(
    database: &mut AuthorityDatabase,
    admitted: AdmittedRequest<'_>,
    ir: &TransactionIr,
    now_unix_ms: u64,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
) -> Result<crate::transaction_ir::IrResponse, SemanticExecutionError> {
    if now_unix_ms >= admitted.request.deadline_unix_ms {
        return Err(SemanticExecutionError::DeadlineElapsed);
    }
    let deadline_budget = Duration::from_millis(
        admitted
            .request
            .deadline_unix_ms
            .saturating_sub(now_unix_ms),
    );
    execute_compiled_ir_inner(database, admitted, ir, deadline_budget, notices)
}

fn execute_compiled_ir_inner(
    database: &mut AuthorityDatabase,
    admitted: AdmittedRequest<'_>,
    ir: &TransactionIr,
    deadline_budget: Duration,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
) -> Result<crate::transaction_ir::IrResponse, SemanticExecutionError> {
    let operation = admitted.operation.name;
    let mut effective_ir = None;
    let mut response = match execute_compiled_ir_once(database, ir, deadline_budget, notices) {
        Ok(response) => response,
        Err(error) if matches!(error, SemanticExecutionError::TurnProjectionStale) => {
            let Some(rebased) = rebase_stale_turn_event_ir(database, ir) else {
                return Err(error);
            };
            let response = execute_compiled_ir_once(database, &rebased, deadline_budget, notices)?;
            effective_ir = Some(rebased);
            response
        }
        Err(error) => return Err(error),
    };
    if admitted.operation.name.starts_with("desktop.egress_agent.") {
        validate_desktop_response(&response)
            .map_err(|error| error.with_operation_context(operation))?;
    } else if response.json_proven() {
        crate::request_profile::work(crate::request_profile::Work::JsonResponseProofReuse, 1);
        crate::request_profile::work(
            crate::request_profile::Work::JsonResponseProofBytes,
            response.len() as u64,
        );
    } else {
        let _validate = crate::fsync_stats::StageTimer::diagnostic(
            crate::fsync_stats::STAGE_SEMANTIC_RESPONSE_VALIDATE,
        );
        crate::response_json::validate(&response)
            .map_err(|_| integrity_failure("transaction response is not valid JSON"))?;
    }
    response.certify_snapshot_stable(effective_ir.as_ref().unwrap_or(ir));
    Ok(response)
}

fn execute_compiled_ir_once(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
    deadline_budget: Duration,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
) -> Result<crate::transaction_ir::IrResponse, SemanticExecutionError> {
    let operation = ir.operation.as_str();
    crate::transaction_ir::execute_transaction_ir_with_json_proof(
        database,
        ir,
        notices,
        deadline_budget,
    )
    .map_err(|error| {
        if operation == "record.put"
            && error
                .get_ref()
                .is_some_and(|inner| inner.downcast_ref::<VersionConflict>().is_some())
        {
            conflict_fence(VERSION_CONFLICT)
        } else {
            error
        }
    })
    .map_err(map_storage_error)
    .map_err(|error| error.with_operation_context(operation))
}

/// Rebase one stale `turn.event.record`/batch projection patch onto the live
/// Turn revision. Only contiguous +1 patches for the Turn's current live
/// attempt are eligible; any other stale shape still surfaces its conflict.
fn rebase_stale_turn_event_ir(
    database: &AuthorityDatabase,
    ir: &TransactionIr,
) -> Option<TransactionIr> {
    if !matches!(
        ir.operation.as_str(),
        "turn.event.record" | "turn.event.record_batch"
    ) {
        return None;
    }
    let mut attempt_id: Option<&str> = None;
    let mut first_base: Option<u64> = None;
    let mut count = 0_u64;
    for step in &ir.steps {
        let TransactionIrStep::TurnEventRecord { request, .. } = step else {
            return None;
        };
        if let Some(existing) = attempt_id {
            if existing != request.attempt_id {
                return None;
            }
        } else {
            attempt_id = Some(&request.attempt_id);
        }
        let patch = request.projection_patch.as_ref()?;
        let base = patch.get("baseRevision")?.as_u64()?;
        let target = patch.get("targetRevision")?.as_u64()?;
        let expected_base = match first_base {
            Some(first) => first.checked_add(count)?,
            None => {
                first_base = Some(base);
                base
            }
        };
        if base != expected_base || target != base.checked_add(1)? {
            return None;
        }
        count = count.checked_add(1)?;
    }
    let attempt_id = attempt_id?;
    let first_base = first_base?;
    let mut transaction = database
        .begin_with_identity_claim_scopes(ir.tenant_id, ir.owner_user_id)
        .ok()?;
    let mut has_task_event = false;
    for step in &ir.steps {
        let TransactionIrStep::TurnEventRecord { request, .. } = step else {
            return None;
        };
        for item in request
            .preceding_task_events
            .iter()
            .chain(request.task_event.iter())
        {
            has_task_event = true;
            if crate::indexed_stream::sequence_exists(
                database,
                &mut transaction,
                &item.task_id,
                item.application_sequence,
            )
            .ok()?
            {
                return None;
            }
        }
    }
    drop(transaction);
    if !has_task_event {
        return None;
    }
    let live_revision = crate::turn::live_turn_projection_revision(
        database,
        ir.tenant_id,
        ir.owner_user_id,
        attempt_id,
    )
    .ok()
    .flatten()?;
    if live_revision <= first_base {
        return None;
    }
    let mut rebased = ir.clone();
    for (index, step) in rebased.steps.iter_mut().enumerate() {
        let TransactionIrStep::TurnEventRecord { request, .. } = step else {
            return None;
        };
        let patch = request.projection_patch.as_mut()?;
        let base = live_revision.checked_add(index as u64)?;
        patch.insert("baseRevision".to_owned(), Value::from(base));
        patch.insert(
            "targetRevision".to_owned(),
            Value::from(base.checked_add(1)?),
        );
    }
    Some(rebased)
}

fn compile_admitted_transaction(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let _compile = crate::fsync_stats::StageTimer::diagnostic(
        crate::fsync_stats::STAGE_SEMANTIC_TRANSACTION_COMPILE,
    );
    let ir = if admitted.operation.name == "rate_limit.record_and_check" {
        compile_rate_limit(admitted, now_unix_ms)?
    } else if admitted.operation.name == "command.receipt.prune" {
        compile_receipt_prune(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("integration.") {
        compile_integration_workspace(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("swarm.") {
        compile_swarm(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("system.") {
        compile_system(admitted)?
    } else if admitted.operation.name.starts_with("artifact.")
        || admitted.operation.name.starts_with("tool_result_artifact.")
    {
        compile_artifact(admitted, now_unix_ms)?
    } else if admitted
        .operation
        .name
        .starts_with("browser.site_observation.")
    {
        compile_browser_site_observation(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("compaction_archive.") {
        compile_compaction_archive(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("conversation.") {
        compile_conversation(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("turn.") {
        compile_turn(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("model_continuation.") {
        compile_model_continuation(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("invocation.") {
        compile_invocation(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("model_routing.") {
        compile_model_routing(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("provider.") {
        compile_provider(admitted, now_unix_ms)?
    } else if admitted.operation.name == tofu_contracts::coordinator_report::PUBLISH_OPERATION {
        compile_coordinator_report(admitted, now_unix_ms)?
    } else if admitted.operation.name == tofu_contracts::router_report_notice::DELIVER_OPERATION {
        compile_router_report_notice(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("project.dispatch.") {
        project_dispatch::compile(admitted, now_unix_ms)?
    } else if admitted.operation.name == "hybrid_index.search" {
        compile_hybrid_index_search(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("record.") {
        compile_record(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("orchestration.")
        || admitted.operation.name.starts_with("goal.")
    {
        compile_orchestration(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("queue.") {
        compile_queue(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("scheduler.") {
        compile_scheduler(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("timer.") {
        compile_timer(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("event.") {
        compile_event(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("project_brain.") {
        compile_project_brain(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("daily_cost.") {
        compile_daily_cost(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("log_aggregate.") {
        compile_log_aggregate(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("plugin.") {
        compile_plugin(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("knowledge.") {
        compile_knowledge(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("paper.podcast.") {
        compile_paper_podcast(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("paper.document.") {
        compile_paper_document(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("paper.artifact.") {
        compile_paper_build_artifact(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("paper.report.")
        || admitted.operation.name.starts_with("paper.translation.")
    {
        compile_paper_artifact(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("paper.library.") {
        compile_paper_library(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("paper.") {
        compile_paper(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("raw_archive.") {
        compile_raw_archive(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("research.") {
        compile_research(admitted, now_unix_ms)?
    } else if admitted.operation.name == "project.relink" {
        compile_project_relink(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("project.recent.") {
        compile_recent_project(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("automation.") {
        compile_automation_run(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("worker_job.") {
        compile_worker_job(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("task_results.") {
        compile_task_result(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("tenant.user.") {
        compile_tenant_user(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("billing.") {
        compile_billing(admitted, now_unix_ms)?
    } else if admitted.operation.name.starts_with("credential.") {
        compile_credential(admitted, now_unix_ms)?
    } else {
        compile_desktop(admitted, now_unix_ms)?
    };
    Ok(ir)
}

/// Only explicitly certified transactional steps enter optimistic preparation.
/// Point-delete retention (sync replay, Attempt events, task events) prepares
/// its cold scans outside the writer and commits through ordinary OCC; a
/// refused commit falls back to exclusive execution. Raw-archive puts and
/// log-aggregate flushes do the same for their parent proof, identity, quota
/// and index reads and their private blob staging. Worker-job claims prepare
/// their queue/index witnesses on the shared-clock replica; a changed queue
/// head falls back through ordinary OCC. Range-retiring
/// maintenance is structural: any concurrent commit refuses it after the
/// commit-time overlay merge, so it and future IR variants stay exclusive.
/// Compile an admitted command once off the authority lock together with
/// whether all of its steps are certified for optimistic parallel preparation.
/// Returns `Ok(None)` for queries and special operations handled directly by
/// `execute_admitted_request_with_notices` (`system.reclaim`,
/// `conversation.diagnostic`).
pub(crate) fn compile_admitted_command_once(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<Option<(TransactionIr, bool)>, SemanticExecutionError> {
    if now_unix_ms >= admitted.request.deadline_unix_ms {
        return Err(SemanticExecutionError::DeadlineElapsed);
    }
    if admitted.operation.name == "system.reclaim"
        || admitted.operation.name == "conversation.diagnostic"
        || admitted.operation.kind
            == crate::generated_storage_operations::StorageOperationKind::Query
    {
        return Ok(None);
    }
    if EXECUTABLE_STORAGE_OPERATIONS
        .binary_search(&admitted.operation.name)
        .is_err()
        && !crate::semantic::is_plugin_row_operation(admitted.operation.name)
    {
        return Ok(None);
    }
    let operation = admitted.operation.name;
    let ir = compile_admitted_transaction(admitted, now_unix_ms)
        .map_err(|error| error.with_operation_context(operation))?;
    let safe = is_parallel_safe(&ir);
    Ok(Some((ir, safe)))
}

fn is_parallel_safe(ir: &TransactionIr) -> bool {
    ir.steps.iter().all(|step| {
        matches!(
            step,
            TransactionIrStep::EntityRead { .. }
                | TransactionIrStep::EntityPut { .. }
                | TransactionIrStep::EntityDelete { .. }
                | TransactionIrStep::VersionedDocumentGet { .. }
                | TransactionIrStep::HybridIndexSearch { .. }
                | TransactionIrStep::VersionedDocumentList { .. }
                | TransactionIrStep::DeviceNodeWitness { .. }
                | TransactionIrStep::VersionedDocumentPut { .. }
                | TransactionIrStep::VersionedDocumentDelete { .. }
                | TransactionIrStep::ConversationPortableImport { .. }
                | TransactionIrStep::ConversationCreate { .. }
                | TransactionIrStep::ConversationGet { .. }
                | TransactionIrStep::ConversationSettingsUpdate { .. }
                | TransactionIrStep::ConversationMetadataUpdate { .. }
                | TransactionIrStep::TurnAppendSettled { .. }
                | TransactionIrStep::TurnCreatePair { .. }
                | TransactionIrStep::TurnEventRecord { .. }
                | TransactionIrStep::TurnAttemptCreate { .. }
                | TransactionIrStep::TurnAttemptClaim { .. }
                | TransactionIrStep::TurnAttemptBind { .. }
                | TransactionIrStep::TurnAttemptStart { .. }
                | TransactionIrStep::TurnProjectionUpdate { .. }
                | TransactionIrStep::TurnSteerCommit { .. }
                | TransactionIrStep::TurnLedger { .. }
                | TransactionIrStep::CompactionArchiveCreate { .. }
                | TransactionIrStep::CompactionArchiveUpdateSummary { .. }
                | TransactionIrStep::CompactionArchivePrune { .. }
                | TransactionIrStep::CompactionArchiveDeleteConversation { .. }
                | TransactionIrStep::ModelContinuation { .. }
                | TransactionIrStep::CoordinatorBoard { .. }
                | TransactionIrStep::CoordinatorDeadline { .. }
                | TransactionIrStep::RecoverCoordinatorDeadline { .. }
                | TransactionIrStep::CoordinatorReport { .. }
                | TransactionIrStep::RouterReportNotice { .. }
                | TransactionIrStep::TurnSyncPrune { .. }
                | TransactionIrStep::CommandReceiptPrune { .. }
                | TransactionIrStep::TurnEventsPrune { .. }
                | TransactionIrStep::WorkerJobEnqueue { .. }
                | TransactionIrStep::WorkerJobDefer { .. }
                | TransactionIrStep::WorkerJobRequestCancel { .. }
                | TransactionIrStep::WorkerJobClaimNext { .. }
                | TransactionIrStep::WorkerJobHeartbeat { .. }
                | TransactionIrStep::WorkerJobComplete { .. }
                | TransactionIrStep::StreamAppend { .. }
                | TransactionIrStep::IndexedStreamAppend { .. }
                | TransactionIrStep::IndexedStreamAppendBatch { .. }
                | TransactionIrStep::IndexedStreamPrune { .. }
                | TransactionIrStep::LogAggregateFlush { .. }
                | TransactionIrStep::RawArchive {
                    request: crate::raw_archive::Request::Put { .. },
                    ..
                }
        ) || matches!(step, TransactionIrStep::IntegrationWorkspace { request, .. }
            if request.operation == "integration.workspace.set_meta")
    })
}

#[cfg(test)]
pub(crate) fn compile_parallel_transaction(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<Option<TransactionIr>, SemanticExecutionError> {
    Ok(compile_admitted_command_once(admitted, now_unix_ms)?
        .and_then(|(ir, safe)| safe.then_some(ir)))
}

#[cfg(test)]
mod tests {
    include!("../legacy_receipt_semantic_tests.rs");
    include!("../paper_build_artifact_tests.rs");
    include!("../paper_document_tests.rs");
    include!("../semantic_executor_tests.rs");
    include!("../semantic_request_inspector_projection_tests.rs");

    #[test]
    fn response_proof_keeps_semantic_integrity_errors_at_envelope_depth_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let key = crate::versioned_document::record_key(7, 11, "proof", "row").unwrap();
        let bodies = [
            (
                format!("{}null{}", "[".repeat(125), "]".repeat(125)),
                true,
                true,
            ),
            (
                format!("{}null{}", "[".repeat(126), "]".repeat(126)),
                true,
                false,
            ),
            (
                format!("{}null{}", "[".repeat(127), "]".repeat(127)),
                false,
                false,
            ),
            ("-0".to_owned(), true, true),
            (
                r#"{"first":0,"$serde_json::private::RawValue":"not json"}"#.to_owned(),
                false,
                false,
            ),
        ];
        for (body, get_valid, list_valid) in bodies {
            // Raw-body seeding exercises historical/imported representations
            // that a normal record.put canonicalizes before storing.
            let mut transaction = database.begin(7, 11).unwrap();
            crate::versioned_document::put(
                &database,
                &mut transaction,
                crate::versioned_document::PutRequest {
                    key: key.clone(),
                    namespace: "proof".into(),
                    logical_key: "row".into(),
                    value_json: body.into_bytes(),
                    expected_version: None,
                    updated_at_ms: 1,
                },
            )
            .unwrap();
            database.commit(transaction).unwrap();
            for (operation, valid) in [("record.get", get_valid), ("record.list", list_valid)] {
                let query = request(
                    operation,
                    11,
                    json!({"namespace":"proof", "key":"row", "prefix":"row", "limit":1}),
                    None,
                );
                let result = execute(&mut database, &query, 2_000);
                if valid {
                    assert!(result.is_ok(), "{operation}: {result:?}");
                } else {
                    assert_eq!(
                        result.unwrap_err(),
                        integrity_failure("transaction response is not valid JSON")
                    );
                }
            }
        }
    }

    include!("../turn_settlement_regression_tests.rs");
    include!("../turn_dispatchable_index_tests.rs");
    include!("../turn_recovery_bytes_tests.rs");
    include!("../semantic_event_batch_composition_tests.rs");
    include!("../semantic_turn_event_batch_tests.rs");
    include!("../turn_structural_commit_tests.rs");
}
