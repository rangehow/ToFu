//! Execution arms for turn attempts, events, sync replay, timing traces, recovery, and pruning steps.

use super::super::response::IrResponse;
use super::super::types::TransactionIrStep;
use super::PrepareContext;
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::TurnAttemptCreate { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::attempt_create(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnAttemptDispatchableList {
            created_before_ms,
            limit,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::attempt_dispatchable_list(
                ctx.database,
                ctx.transaction,
                *created_before_ms,
                *limit,
            )?));
        }
        TransactionIrStep::TurnAttemptDispatchWorker { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::attempt_dispatch_worker(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnAttemptGet {
            attempt_id,
            command_lookup,
            slot,
            include_execution_config,
        } => {
            let response = match command_lookup {
                Some((conversation_id, command_id)) => {
                    crate::turn::attempt_get_by_command_with_config(
                        ctx.database,
                        ctx.transaction,
                        conversation_id,
                        command_id,
                        *include_execution_config,
                    )?
                }
                None => crate::turn::attempt_get_with_config(
                    ctx.database,
                    ctx.transaction,
                    attempt_id,
                    *include_execution_config,
                )?,
            };
            ctx.slots[*slot] = Some(response);
        }
        TransactionIrStep::TurnTimingTraceGet { task_id, slot } => {
            ctx.slots[*slot] = Some(crate::turn::timing_trace_get(
                ctx.database,
                ctx.transaction,
                task_id,
            )?);
        }
        TransactionIrStep::TurnTimingTraceList {
            conversation_id,
            before_created_at,
            limit,
            include_request_counts,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::timing_trace_list(
                ctx.database,
                ctx.transaction,
                conversation_id,
                *before_created_at,
                *limit,
                *include_request_counts,
            )?));
        }
        TransactionIrStep::TurnPerceptionRecord { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::perception_record(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnRecover { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::recover(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnEventRecord { request, slot } => {
            let carried_before = match ctx.turn_events.carried_after_previous_step {
                Some(bytes) => bytes,
                None if ctx.turn_events.batched_turn_events => {
                    ctx.database.carried_payload_bytes(ctx.transaction)?
                }
                None => 0,
            };
            let response = if ctx.turn_events.batched_turn_events {
                crate::turn::event_record_adjacent(
                    ctx.database,
                    ctx.transaction,
                    request,
                    &mut ctx.turn_events.adjacent_turn_projection,
                )?
            } else {
                crate::turn::event_record(ctx.database, ctx.transaction, request)?
            };
            if ctx.turn_events.batched_turn_events {
                let applied = serde_json::from_slice::<serde_json::Value>(&response)
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Turn event record response is malformed",
                        )
                    })?
                    .get("applied")
                    == Some(&serde_json::Value::Bool(true));
                if *ctx.turn_events.turn_event_applied.get_or_insert(applied) != applied {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "Turn event batch entries diverged inside one transaction",
                    ));
                }
                // Composed records must not turn into a commit that drains
                // every conversation's overlay or synchronizes each loose
                // block under the authority; the producer splits instead.
                // One record is never refused for its own size, so the
                // largest record's carried payload is set aside: splitting
                // it off would only repeat its work while the rest fits.
                if applied {
                    let carried = ctx.database.carried_payload_bytes(ctx.transaction)?;
                    ctx.turn_events.largest_turn_event_carried = ctx
                        .turn_events
                        .largest_turn_event_carried
                        .max(carried.saturating_sub(carried_before));
                    if !ctx.database.commits_as_one_ordinary_delta(
                        ctx.transaction,
                        carried.saturating_sub(ctx.turn_events.largest_turn_event_carried),
                    ) {
                        return Err(crate::resource_exhaustion::domain_bound(
                            "Turn event batch exceeds one ordinary commit; record fewer entries per batch",
                        ));
                    }
                    ctx.turn_events.carried_after_turn_event = Some(carried);
                }
            }
            ctx.slots[*slot] = Some(Some(response));
        }
        TransactionIrStep::TurnAttemptClaim {
            attempt_id,
            dispatch_owner_id,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::attempt_claim(
                ctx.database,
                ctx.transaction,
                attempt_id,
                dispatch_owner_id,
                *committed_at_ms,
            )?));
        }
        TransactionIrStep::TurnAttemptBind {
            attempt_id,
            task_id,
            dispatch_owner_id,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::attempt_bind(
                ctx.database,
                ctx.transaction,
                attempt_id,
                task_id,
                dispatch_owner_id,
                *committed_at_ms,
            )?));
        }
        TransactionIrStep::TurnAttemptStart {
            attempt_id,
            task_id,
            automation_context,
            native_automation_event,
            worker_claim,
            worker_process,
            project_segmented_grants,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::attempt_start_with_automation(
                ctx.database,
                ctx.transaction,
                attempt_id,
                task_id,
                *committed_at_ms,
                automation_context.as_ref(),
                *native_automation_event,
                worker_claim.as_ref(),
                worker_process.as_ref(),
                *project_segmented_grants,
            )?));
        }
        TransactionIrStep::TurnEventsList {
            attempt_id,
            after,
            limit,
            patch_mode,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::turn::events_list(
                ctx.database,
                ctx.transaction,
                attempt_id,
                *after,
                *limit,
                *patch_mode,
                &mut *ctx.deadline_elapsed,
            )?);
        }
        TransactionIrStep::TurnEventsPrune { request, slot } => {
            let _retention =
                crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_RETENTION_PRUNE);
            ctx.slots[*slot] = Some(Some(crate::turn::events_prune(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnSyncSnapshot {
            conversation_id,
            turn_limit,
            max_projection_bytes,
            include_artifact_hint,
            slot,
        } => {
            let mut deadline_seen = false;
            ctx.slots.set_response(
                *slot,
                crate::turn::sync_snapshot_with_proof(
                    ctx.database,
                    ctx.transaction,
                    conversation_id,
                    *turn_limit,
                    *max_projection_bytes,
                    *include_artifact_hint,
                    &mut || {
                        let elapsed = (ctx.deadline_elapsed)();
                        deadline_seen |= elapsed;
                        elapsed
                    },
                )?
                .map(IrResponse::from_encoded),
            );
            *ctx.snapshot_read_complete = !deadline_seen;
        }
        TransactionIrStep::TurnSyncRoundDirectory {
            conversation_id,
            lane_id,
            offset,
            limit,
            sync_sequence,
            anchor_turn_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::turn::sync_round_directory(
                ctx.database,
                ctx.transaction,
                conversation_id,
                lane_id,
                *offset,
                *limit,
                *sync_sequence,
                anchor_turn_id,
                &mut *ctx.deadline_elapsed,
            )?);
        }
        TransactionIrStep::TurnSyncPage {
            conversation_id,
            lane_id,
            before_ordinal,
            limit,
            sync_sequence,
            anchor_sequence,
            max_projection_bytes,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::turn::sync_page(
                ctx.database,
                ctx.transaction,
                conversation_id,
                lane_id,
                *before_ordinal,
                *limit,
                *sync_sequence,
                *anchor_sequence,
                *max_projection_bytes,
                &mut *ctx.deadline_elapsed,
            )?);
        }
        TransactionIrStep::TurnSyncChanges {
            conversation_id,
            after,
            limit,
            max_bytes,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::turn::sync_change_page(
                ctx.database,
                ctx.transaction,
                conversation_id,
                *after,
                *limit,
                *max_bytes,
                &mut *ctx.deadline_elapsed,
            )?);
        }
        TransactionIrStep::TurnSyncPrune { request, slot } => {
            let _retention =
                crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_RETENTION_PRUNE);
            ctx.slots[*slot] = Some(Some(crate::turn::sync_prune(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::CommandReceiptPrune {
            committed_before_ms,
            max_rows,
            slot,
        } => {
            let _retention =
                crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_RETENTION_PRUNE);
            ctx.slots[*slot] = Some(Some(crate::receipt_retention::prune(
                ctx.database,
                ctx.transaction,
                *committed_before_ms,
                *max_rows,
            )?));
        }
        TransactionIrStep::TurnCleanup { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::cleanup(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnSearchBackfillGlobal { request, slot } => {
            ctx.slots[*slot] = Some(Some(
                crate::semantic_executor::search_backfill_global::execute(
                    ctx.database,
                    ctx.transaction,
                    request,
                )?,
            ));
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (turn_runtime)"
            )));
        }
    }
    Ok(())
}
