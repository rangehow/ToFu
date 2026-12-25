//! Execution arms for queue, orchestration, swarm, coordinator, worker-job, and task-result steps.

use super::super::helpers::{execute_fenced_indexed_append, invalid_input};
use super::super::types::TransactionIrStep;
use super::PrepareContext;
use serde_json::Value;
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::Queue { request, slot } => {
            ctx.slots[*slot] = Some(crate::queue::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::ModelContinuation { request, slot } => {
            ctx.slots[*slot] = Some(crate::model_continuation::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::Invocation { request, slot } => {
            ctx.slots[*slot] = Some(crate::invocation::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::Orchestration { request, slot } => {
            ctx.slots[*slot] = Some(crate::orchestration::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::Swarm { request, slot } => {
            ctx.slots[*slot] = Some(crate::swarm::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::Scheduler { request, slot } => {
            ctx.slots[*slot] = Some(crate::scheduler::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::Timer { request, slot } => {
            ctx.slots[*slot] = Some(crate::timer::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::CoordinatorDeadline {
            delivery,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::coordinator_deadline::deliver(
                ctx.database,
                ctx.transaction,
                delivery,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::RecoverCoordinatorDeadline {
            request,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::coordinator_deadline::recover(
                ctx.database,
                ctx.transaction,
                request,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::CoordinatorBoard {
            write,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::coordinator_board::commit(
                ctx.database,
                ctx.transaction,
                write,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::CoordinatorReport {
            report,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::coordinator_report_publication::publish(
                ctx.database,
                ctx.transaction,
                report,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::RouterReportNotice {
            delivery,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::router_report_delivery::deliver(
                ctx.database,
                ctx.transaction,
                delivery,
                *updated_at_ms,
            )?));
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
            ctx.slots[*slot] = Some(Some(crate::worker_job::enqueue(
                ctx.database,
                ctx.transaction,
                crate::worker_job::EnqueueRequest {
                    task_id: task_id.clone(),
                    user_id: *user_id,
                    tenant_id: tenant_label.clone(),
                    task_kind: task_kind.clone(),
                    payload: serde_json::from_slice(payload_json)
                        .map_err(|_| invalid_input("worker job payload is not JSON"))?,
                    idempotency_key: idempotency_key.clone(),
                    request_digest: request_digest.clone(),
                    priority: *priority,
                    available_at_ms: *available_at_ms,
                    now_ms: *now_ms,
                },
            )?));
        }
        TransactionIrStep::WorkerJobGet {
            task_id,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::worker_job::get(
                ctx.database,
                ctx.transaction,
                task_id,
                *user_id,
            )?);
        }
        TransactionIrStep::WorkerJobClaimNext {
            worker_id,
            now_ms,
            lease_ms,
            task_kinds,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::worker_job::claim_next_for_owner(
                ctx.database,
                ctx.transaction,
                worker_id,
                *now_ms,
                *lease_ms,
                task_kinds,
                *user_id,
            )?);
        }
        TransactionIrStep::WorkerJobClaimHorizon {
            task_kinds,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::worker_job::claim_horizon_for_owner(
                ctx.database,
                ctx.transaction,
                task_kinds,
                *user_id,
            )?));
        }
        TransactionIrStep::WorkerJobActiveList {
            task_kinds,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::worker_job::active_list(
                ctx.database,
                ctx.transaction,
                task_kinds,
                *user_id,
            )?));
        }
        TransactionIrStep::WorkerJobDefer {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            available_at_ms,
            automation_clock,
            replay_cursor,
            observed_cancel_sequence,
            observed_wake_sequence,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::worker_job::defer_for_owner(
                ctx.database,
                ctx.transaction,
                crate::worker_job::DeferRequest {
                    task_id,
                    worker_id,
                    fence: *fencing_token,
                    now_ms: *now_ms,
                    available_at_ms: *available_at_ms,
                    automation_clock: *automation_clock,
                    replay_cursor: *replay_cursor,
                    observed_cancel_sequence: *observed_cancel_sequence,
                    observed_wake_sequence: *observed_wake_sequence,
                },
                *user_id,
            )?));
        }
        TransactionIrStep::WorkerJobHeartbeat {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            lease_ms,
            replay_cursor,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::worker_job::heartbeat_for_owner(
                ctx.database,
                ctx.transaction,
                crate::worker_job::HeartbeatRequest {
                    task_id,
                    worker_id,
                    fence: *fencing_token,
                    now_ms: *now_ms,
                    lease_ms: *lease_ms,
                    replay_cursor: *replay_cursor,
                },
                *user_id,
            )?));
        }
        TransactionIrStep::WorkerJobClaimState {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::worker_job::claim_state_for_owner(
                ctx.database,
                ctx.transaction,
                task_id,
                worker_id,
                *fencing_token,
                *now_ms,
                *user_id,
            )?));
        }
        TransactionIrStep::WorkerJobRequestCancel {
            task_id,
            user_id,
            now_ms,
            reason,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::worker_job::request_cancel(
                ctx.database,
                ctx.transaction,
                task_id,
                *user_id,
                *now_ms,
                reason,
            )?);
        }
        TransactionIrStep::WorkerJobComplete {
            task_id,
            worker_id,
            fencing_token,
            now_ms,
            terminal_status,
            result_ref,
            replay_cursor,
            error_json,
            user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::worker_job::complete_for_owner(
                ctx.database,
                ctx.transaction,
                crate::worker_job::CompleteRequest {
                    task_id,
                    worker_id,
                    fence: *fencing_token,
                    now_ms: *now_ms,
                    terminal_status,
                    result_ref,
                    replay_cursor: *replay_cursor,
                    error: serde_json::from_slice(error_json)
                        .map_err(|_| invalid_input("worker job error is not JSON"))?,
                },
                *user_id,
            )?));
        }
        TransactionIrStep::VerifyCoordinatorDueWitness {
            proposal,
            observed_at_ms,
        } => {
            crate::coordinator_deadline::require_due_witness(
                ctx.database,
                ctx.transaction,
                proposal,
                *observed_at_ms,
            )?;
        }
        TransactionIrStep::TaskResultCheckpoint {
            worker_claim,
            tool_effect_intent,
            task_id,
            headless_event,
            value_json,
            expected_version,
            updated_at_ms,
            guarded,
            require_parent,
            cache_prefix_hwm,
            last_turn_cache_read,
            cache_baseline,
            slot,
        } => {
            let guard = guarded.then_some(crate::task_result::CheckpointGuard {
                tool_effect_intent: tool_effect_intent.clone(),
                require_parent: *require_parent,
                cache_prefix_hwm: *cache_prefix_hwm,
                last_turn_cache_read: *last_turn_cache_read,
                cache_baseline: cache_baseline.clone(),
            });
            let checkpoint = crate::task_result::checkpoint(
                ctx.database,
                ctx.transaction,
                task_id,
                value_json.clone(),
                *expected_version,
                *updated_at_ms,
                guard.as_ref(),
                worker_claim.as_ref(),
            )?;
            if let Some(event) = headless_event {
                let result: Value = serde_json::from_slice(&checkpoint).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid task checkpoint receipt",
                    )
                })?;
                if result["owned"] == true {
                    let append = crate::indexed_stream::AppendRequest {
                        task_id: event.task_id.clone(),
                        application_sequence: event.application_sequence,
                        event_type: event.event_type.clone(),
                        payload_json: event.payload_json.clone(),
                        created_at_ms: event.created_at_ms,
                    };
                    let appended = if crate::orchestration::text_role::is_task_id(task_id) {
                        // The guarded checkpoint already checked this exact worker lease and
                        // terminal task binding in the same ctx.transaction.
                        crate::indexed_stream::append(ctx.database, ctx.transaction, &append)?
                    } else {
                        execute_fenced_indexed_append(
                            ctx.database,
                            ctx.transaction,
                            &append,
                            &[],
                            None,
                        )?
                    };
                    let appended: Value = serde_json::from_slice(&appended).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid task event receipt")
                    })?;
                    if appended.get("rejected").is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "task event was fenced",
                        ));
                    }
                }
            }
            ctx.slots[*slot] = Some(Some(checkpoint));
        }
        TransactionIrStep::TaskResultRecordGet {
            task_id,
            requested_user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::task_result::record_get(
                ctx.database,
                ctx.transaction,
                task_id,
                *requested_user_id,
            )?);
        }
        TransactionIrStep::TaskResultReplayGet {
            task_id,
            requested_user_id,
            include_terminal_payload,
            include_metadata,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::task_result::replay_get(
                ctx.database,
                ctx.transaction,
                task_id,
                *requested_user_id,
                *include_terminal_payload,
                *include_metadata,
            )?);
        }
        TransactionIrStep::HeadlessTaskReplayPage { request, slot } => {
            ctx.slots[*slot] = Some(crate::task_result::headless_replay_page(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::TaskResultSummaryList {
            requested_user_id,
            status,
            conversation_id,
            completed_before_ms,
            limit,
            scan_limit,
            order_by,
            after_key,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::task_result::summary_list(
                ctx.database,
                ctx.transaction,
                &crate::task_result::SummaryListRequest {
                    status: status.clone(),
                    requested_user_id: *requested_user_id,
                    conversation_id: conversation_id.clone(),
                    completed_before_ms: *completed_before_ms,
                    limit: *limit,
                    scan_limit: *scan_limit,
                    order_by: order_by.clone(),
                    after_key: after_key.clone(),
                },
            )?));
        }
        TransactionIrStep::TaskResultAbort {
            task_id,
            requested_user_id,
            source,
            requested_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::task_result::abort(
                ctx.database,
                ctx.transaction,
                task_id,
                *requested_user_id,
                source,
                *requested_at_ms,
            )?));
        }
        TransactionIrStep::TaskResultAbortRequested {
            task_id,
            requested_user_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::task_result::abort_requested(
                ctx.database,
                ctx.transaction,
                task_id,
                *requested_user_id,
            )?));
        }
        TransactionIrStep::TaskResultRecoverRunning {
            interrupted_reason,
            maximum_rows,
            scan_limit,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::task_result::recover_running(
                ctx.database,
                ctx.transaction,
                &crate::task_result::RecoverRunningRequest {
                    interrupted_reason: interrupted_reason.clone(),
                    maximum_rows: *maximum_rows,
                    scan_limit: *scan_limit,
                    updated_at_ms: *updated_at_ms,
                },
            )?));
        }
        TransactionIrStep::TaskResultRecoveryPending { slot } => {
            ctx.slots[*slot] = Some(Some(crate::task_result::recovery_pending(
                ctx.database,
                ctx.transaction,
            )?));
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
            ctx.slots[*slot] = Some(Some(crate::task_result::cost_experiment_scan(
                ctx.database,
                ctx.transaction,
                &crate::task_result::CostExperimentScanRequest {
                    requested_user_id: *requested_user_id,
                    experiment_id: experiment_id.clone(),
                    completed_at_gte: *completed_at_gte,
                    limit: *limit,
                    scan_limit: *scan_limit,
                    after_key: after_key.clone(),
                },
            )?));
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (orchestration_workers)"
            )));
        }
    }
    Ok(())
}
