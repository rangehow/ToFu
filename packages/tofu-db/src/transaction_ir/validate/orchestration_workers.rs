//! Validation rules for queue, orchestration, swarm, coordinator, worker-job, and task-result steps.

use super::super::helpers::{invalid_input, valid_worker_job_text, validate_worker_job_slot};
use super::super::types::TransactionIrStep;
use super::ValidationState;
use crate::generated_tofudb_ir::{
    MAX_TASK_RESULT_CACHE_FACT, MAX_TASK_RESULT_COST_EXPERIMENT_ROWS,
    MAX_TASK_RESULT_COST_EXPERIMENT_SCAN_ROWS, MAX_TASK_RESULT_DOCUMENT_BYTES,
    MAX_TASK_RESULT_RECOVERY_ROWS, MAX_TASK_RESULT_RECOVERY_SCAN_ROWS,
    MAX_TASK_RESULT_SUMMARY_ROWS, MAX_TASK_RESULT_SUMMARY_SCAN_ROWS, MAX_WORKER_JOB_CLAIM_KINDS,
    MAX_WORKER_JOB_CLOCK_MILLISECONDS, MAX_WORKER_JOB_ERROR_BYTES, MAX_WORKER_JOB_PAYLOAD_BYTES,
    MAX_WORKER_JOB_PRIORITY,
};
use std::io;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::TaskResultCheckpoint {
            worker_claim,
            tool_effect_intent,
            headless_event,
            task_id,
            value_json,
            updated_at_ms,
            guarded,
            require_parent,
            cache_prefix_hwm,
            last_turn_cache_read,
            cache_baseline,
            slot,
            ..
        } => {
            if let Some(event) = headless_event {
                let role = crate::orchestration::text_role::is_task_id(task_id);
                if !*guarded
                    || *require_parent
                    || worker_claim.is_some() != role
                    || event.task_id != *task_id
                    || !event.require_attempts_live.is_empty()
                    || event.worker_claim.is_some()
                    || !matches!(
                        event.event_type.as_str(),
                        "start" | "done" | "error" | "aborted"
                    )
                {
                    return Err(invalid_input("invalid task checkpoint event"));
                }
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(event.payload_json.len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            if let Some(intent) = tool_effect_intent {
                if intent.is_empty() || !*guarded || !*require_parent {
                    return Err(invalid_input("invalid child tool effect admission"));
                }
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(intent.len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            if let Some(claim) = worker_claim {
                claim.validate()?;
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(claim.worker_id.len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            ctx.task_result_bytes = ctx
                .task_result_bytes
                .checked_add(value_json.len())
                .filter(|bytes| *bytes <= MAX_TASK_RESULT_DOCUMENT_BYTES)
                .ok_or_else(|| invalid_input("task result transaction exceeds its 64 MiB bound"))?;
            if task_id.is_empty()
                || task_id.chars().count() > 512
                || *updated_at_ms == 0
                || value_json.len() > MAX_TASK_RESULT_DOCUMENT_BYTES
                || (!*guarded
                    && (*require_parent
                        || cache_prefix_hwm.is_some()
                        || last_turn_cache_read.is_some()))
                || (cache_prefix_hwm.is_some() || last_turn_cache_read.is_some())
                    && (!*guarded || !*require_parent)
                || cache_prefix_hwm
                    .is_some_and(|value| !(1..=MAX_TASK_RESULT_CACHE_FACT).contains(&value))
                || last_turn_cache_read.is_some_and(|value| value > MAX_TASK_RESULT_CACHE_FACT)
                || (cache_baseline.is_some() && last_turn_cache_read.is_none())
                || cache_baseline
                    .as_ref()
                    .is_some_and(|baseline| !baseline.is_object())
                || !serde_json::from_slice::<serde_json::Value>(value_json)
                    .is_ok_and(|value| value.is_object())
            {
                return Err(invalid_input("invalid task result checkpoint step"));
            }
        }
        TransactionIrStep::TaskResultRecordGet {
            task_id,
            requested_user_id,
            slot,
            ..
        }
        | TransactionIrStep::TaskResultReplayGet {
            task_id,
            requested_user_id,
            slot,
            ..
        }
        | TransactionIrStep::TaskResultAbortRequested {
            task_id,
            requested_user_id,
            slot,
            ..
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if task_id.is_empty() || task_id.chars().count() > 512 || *requested_user_id == 0 {
                return Err(invalid_input("invalid task result identity step"));
            }
        }
        TransactionIrStep::HeadlessTaskReplayPage { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !request.valid_for(ctx.ir.owner_user_id) {
                return Err(invalid_input("invalid headless task replay page step"));
            }
        }
        TransactionIrStep::TaskResultAbort {
            task_id,
            requested_user_id,
            source,
            requested_at_ms,
            slot,
            ..
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if task_id.is_empty()
                || task_id.chars().count() > 512
                || source.is_empty()
                || source.chars().count() > 128
                || *requested_at_ms == 0
                || *requested_user_id == 0
            {
                return Err(invalid_input("invalid task result abort step"));
            }
        }
        TransactionIrStep::TaskResultSummaryList {
            status,
            requested_user_id,
            conversation_id,
            completed_before_ms,
            limit,
            scan_limit,
            order_by,
            after_key,
            slot,
            ..
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if requested_user_id.is_some_and(|value| value == 0)
                || status
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.chars().count() > 64)
                || conversation_id
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.chars().count() > 512)
                || completed_before_ms.is_some_and(|value| value < 0)
                || !(1..=MAX_TASK_RESULT_SUMMARY_ROWS).contains(limit)
                || !(1..=MAX_TASK_RESULT_SUMMARY_SCAN_ROWS).contains(scan_limit)
                || !matches!(
                    order_by.as_str(),
                    "created_at_desc" | "completed_at_asc" | "updated_at_asc"
                )
                || after_key.chars().count() > 512
            {
                return Err(invalid_input("invalid task result summary step"));
            }
        }
        TransactionIrStep::TaskResultRecoverRunning {
            interrupted_reason,
            maximum_rows,
            scan_limit,
            updated_at_ms,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !matches!(
                interrupted_reason.as_str(),
                "server_restart" | "process_killed" | "manual_restart"
            ) || !(1..=MAX_TASK_RESULT_RECOVERY_ROWS).contains(maximum_rows)
                || !(1..=MAX_TASK_RESULT_RECOVERY_SCAN_ROWS).contains(scan_limit)
                || *updated_at_ms == 0
            {
                return Err(invalid_input("invalid task result recovery step"));
            }
        }
        TransactionIrStep::TaskResultRecoveryPending { slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
        }
        TransactionIrStep::TaskResultCostExperimentScan {
            requested_user_id,
            experiment_id,
            completed_at_gte,
            limit,
            scan_limit,
            after_key,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if *requested_user_id == 0
                || experiment_id.is_empty()
                || experiment_id.chars().count() > 128
                || *completed_at_gte < 0
                || !(1..=MAX_TASK_RESULT_COST_EXPERIMENT_ROWS).contains(limit)
                || !(1..=MAX_TASK_RESULT_COST_EXPERIMENT_SCAN_ROWS).contains(scan_limit)
                || after_key.chars().count() > 1024
            {
                return Err(invalid_input(
                    "invalid task result cost-experiment scan step",
                ));
            }
        }
        TransactionIrStep::VerifyCoordinatorDueWitness {
            proposal,
            observed_at_ms,
        } => {
            if !proposal.witness.valid()
                || proposal.witness.scope.owner != ctx.ir.owner_user_id
                || *observed_at_ms == 0
                || !ctx.ir.operation_kind.mutates_state()
            {
                return Err(invalid_input(
                    "Invalid Coordinator continuation due witness",
                ));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(serde_json::to_vec(proposal)?.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::Queue { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ModelContinuation { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::Invocation { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::Orchestration { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::Swarm { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            // Blob-capable checkpoints have their own aggregate budget,
            // like task results; do not charge their bodies to inline IR.
            ctx.swarm_document_bytes = ctx
                .swarm_document_bytes
                .checked_add(request.validate()?)
                .filter(|bytes| *bytes <= crate::generated_tofudb_ir::MAX_SWARM_RESPONSE_BYTES)
                .ok_or_else(|| {
                    invalid_input("swarm documents exceed their aggregate transaction bound")
                })?;
        }
        TransactionIrStep::Scheduler { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate(ctx.ir.owner_user_id)?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::Timer { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate(ctx.ir.owner_user_id)?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::CoordinatorDeadline {
            delivery,
            updated_at_ms,
            slot,
        } => {
            if !delivery.valid()
                || delivery.user_id != ctx.ir.owner_user_id
                || *updated_at_ms == 0
                || *ctx.initialized_slots.get_or_insert(*slot)
            {
                return Err(invalid_input("Invalid Coordinator deadline Transaction IR"));
            }
            *ctx.initialized_slots.get_or_insert(*slot) = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(serde_json::to_vec(delivery)?.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::RecoverCoordinatorDeadline {
            request,
            updated_at_ms,
            slot,
        } => {
            if !request.valid()
                || request.user_id != ctx.ir.owner_user_id
                || *updated_at_ms == 0
                || *ctx.initialized_slots.get_or_insert(*slot)
            {
                return Err(invalid_input(
                    "Invalid retained Coordinator deadline Transaction IR",
                ));
            }
            *ctx.initialized_slots.get_or_insert(*slot) = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(serde_json::to_vec(request)?.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::CoordinatorBoard {
            write,
            updated_at_ms,
            slot,
        } => {
            if !write.valid()
                || write.scope.owner != ctx.ir.owner_user_id
                || *updated_at_ms == 0
                || *ctx.initialized_slots.get_or_insert(*slot)
            {
                return Err(invalid_input("Invalid Coordinator board Transaction IR"));
            }
            *ctx.initialized_slots.get_or_insert(*slot) = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(serde_json::to_vec(write)?.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::CoordinatorReport {
            report,
            updated_at_ms,
            slot,
        } => {
            if !report.valid()
                || report.scope.owner != ctx.ir.owner_user_id
                || *updated_at_ms == 0
                || *ctx.initialized_slots.get_or_insert(*slot)
            {
                return Err(invalid_input("Invalid Coordinator report Transaction IR"));
            }
            *ctx.initialized_slots.get_or_insert(*slot) = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(serde_json::to_vec(report)?.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::RouterReportNotice {
            delivery,
            updated_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if !delivery.valid()
                || delivery.user_id != ctx.ir.owner_user_id
                || *updated_at_ms == 0
                || *initialized
            {
                return Err(invalid_input("Invalid Router report delivery IR"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(serde_json::to_vec(delivery)?.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobEnqueue {
            task_id,
            user_id,
            tenant_label,
            task_kind,
            payload_json,
            idempotency_key,
            request_digest,
            priority,
            available_at_ms,
            now_ms,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if ctx.ir.operation == "worker_job.enqueue"
                && (crate::generated_tofudb_ir::AUTOMATION_RESERVED_WORKER_TASK_KINDS
                    .contains(&task_kind.as_str())
                    || task_kind == tofu_contracts::integration_execution::JOB_KIND
                    || task_kind == tofu_contracts::assignment_publication::JOB_KIND
                    || task_kind == tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND
                    || task_id
                        .starts_with(tofu_contracts::swarm_native_dispatch::WORKER_TASK_PREFIX)
                    || task_kind == tofu_contracts::router_report_notice::JOB_KIND
                    || task_id.starts_with(tofu_contracts::router_report_notice::RELAY_PREFIX)
                    || task_kind == crate::orchestration::text_role::TASK_KIND
                    || crate::orchestration::text_role::is_task_id(task_id))
            {
                return Err(invalid_input("automation jobs require their atomic owner"));
            }
            if !valid_worker_job_text(task_id, 256, false)
                || *user_id == 0
                || !valid_worker_job_text(tenant_label, 256, true)
                || !valid_worker_job_text(task_kind, 128, false)
                || !valid_worker_job_text(idempotency_key, 256, false)
                || request_digest.len() != 64
                || !request_digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                || usize::from(*priority) > MAX_WORKER_JOB_PRIORITY
                || *available_at_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || *now_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || payload_json.len() > MAX_WORKER_JOB_PAYLOAD_BYTES
                || serde_json::from_slice::<serde_json::Value>(payload_json)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .is_none()
            {
                return Err(invalid_input("invalid worker job enqueue step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .and_then(|bytes| bytes.checked_add(tenant_label.len()))
                .and_then(|bytes| bytes.checked_add(task_kind.len()))
                .and_then(|bytes| bytes.checked_add(payload_json.len()))
                .and_then(|bytes| bytes.checked_add(idempotency_key.len()))
                .and_then(|bytes| bytes.checked_add(request_digest.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobGet {
            task_id,
            user_id,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !valid_worker_job_text(task_id, 256, false) || *user_id == 0 {
                return Err(invalid_input("invalid worker job get step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobClaimNext {
            worker_id,
            now_ms,
            lease_ms,
            task_kinds,
            user_id,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            let unique: std::collections::BTreeSet<_> = task_kinds.iter().collect();
            if !valid_worker_job_text(worker_id, 256, false)
                || *user_id == Some(0)
                || *now_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || !(10_000..=300_000).contains(lease_ms)
                || task_kinds.is_empty()
                || task_kinds.len() > MAX_WORKER_JOB_CLAIM_KINDS
                || unique.len() != task_kinds.len()
                || task_kinds
                    .iter()
                    .any(|kind| !valid_worker_job_text(kind, 128, false))
            {
                return Err(invalid_input("invalid worker job claim step"));
            }
            ctx.literal_bytes = task_kinds
                .iter()
                .try_fold(ctx.literal_bytes + worker_id.len(), |bytes, kind| {
                    bytes.checked_add(kind.len())
                })
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobActiveList {
            user_id: Some(0), ..
        }
        | TransactionIrStep::WorkerJobClaimHorizon {
            user_id: Some(0), ..
        } => {
            return Err(invalid_input("invalid worker activity owner"));
        }
        TransactionIrStep::WorkerJobClaimHorizon {
            task_kinds, slot, ..
        }
        | TransactionIrStep::WorkerJobActiveList {
            task_kinds, slot, ..
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            let unique: std::collections::BTreeSet<_> = task_kinds.iter().collect();
            if task_kinds.is_empty()
                || task_kinds.len() > MAX_WORKER_JOB_CLAIM_KINDS
                || unique.len() != task_kinds.len()
                || task_kinds
                    .iter()
                    .any(|kind| !valid_worker_job_text(kind, 128, false))
            {
                return Err(invalid_input("invalid worker job claim horizon step"));
            }
            ctx.literal_bytes = task_kinds
                .iter()
                .try_fold(ctx.literal_bytes, |bytes, kind| {
                    bytes.checked_add(kind.len())
                })
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobDefer {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            available_at_ms,
            automation_clock,
            user_id,
            slot,
            ..
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !valid_worker_job_text(task_id, 256, false)
                || !valid_worker_job_text(worker_id, 256, false)
                || *user_id == Some(0)
                || *fencing_token == 0
                || *now_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || *available_at_ms < *now_ms
                || *available_at_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || (!*automation_clock
                    && available_at_ms.saturating_sub(*now_ms)
                        > crate::generated_tofudb_ir::MAX_WORKER_JOB_FUTURE_CLOCK_SKEW_MILLISECONDS)
            {
                return Err(invalid_input("invalid worker suspension step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .and_then(|b| b.checked_add(worker_id.len()))
                .ok_or_else(|| invalid_input("worker suspension literal bytes exceed bound"))?;
        }
        TransactionIrStep::WorkerJobHeartbeat {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            lease_ms,
            user_id,
            slot,
            ..
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !valid_worker_job_text(task_id, 256, false)
                || !valid_worker_job_text(worker_id, 256, false)
                || *user_id == Some(0)
                || *fencing_token == 0
                || *now_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || !(10_000..=300_000).contains(lease_ms)
            {
                return Err(invalid_input("invalid worker job heartbeat step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .and_then(|bytes| bytes.checked_add(worker_id.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobClaimState {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            user_id,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !valid_worker_job_text(task_id, 256, false)
                || !valid_worker_job_text(worker_id, 256, false)
                || *user_id == Some(0)
                || *fencing_token == 0
                || *now_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
            {
                return Err(invalid_input("invalid worker job claim-state step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .and_then(|bytes| bytes.checked_add(worker_id.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobRequestCancel {
            task_id,
            user_id,
            now_ms,
            reason,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !valid_worker_job_text(task_id, 256, false)
                || *user_id == 0
                || *now_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || !valid_worker_job_text(reason, 1000, true)
            {
                return Err(invalid_input("invalid worker job cancellation step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .and_then(|bytes| bytes.checked_add(reason.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::WorkerJobComplete {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            terminal_status,
            result_ref,
            error_json,
            user_id,
            slot,
            ..
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if !valid_worker_job_text(task_id, 256, false)
                || !valid_worker_job_text(worker_id, 256, false)
                || *user_id == Some(0)
                || *fencing_token == 0
                || *now_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || !matches!(
                    terminal_status.as_str(),
                    "succeeded" | "failed" | "cancelled"
                )
                || !valid_worker_job_text(result_ref, 1024, true)
                || error_json.len() > MAX_WORKER_JOB_ERROR_BYTES
                || serde_json::from_slice::<serde_json::Value>(error_json)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .is_none()
            {
                return Err(invalid_input("invalid worker job completion step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .and_then(|bytes| bytes.checked_add(worker_id.len()))
                .and_then(|bytes| bytes.checked_add(terminal_status.len()))
                .and_then(|bytes| bytes.checked_add(result_ref.len()))
                .and_then(|bytes| bytes.checked_add(error_json.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong validate domain (orchestration_workers)"
            )));
        }
    }
    Ok(())
}
