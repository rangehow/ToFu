//! Validation rules for turn attempts, events, sync replay, timing traces, recovery, and pruning steps.

use super::super::helpers::{invalid_input, validate_worker_job_slot};
use super::super::types::TransactionIrStep;
use super::ValidationState;
use std::io;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::TurnTimingTraceGet { task_id, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if task_id.is_empty() || task_id.chars().count() > 256 {
                return Err(invalid_input("invalid timing trace task identity"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnTimingTraceList {
            conversation_id,
            before_created_at,
            limit,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || before_created_at.is_some_and(|value| value > i64::MAX as u64)
                || !(1..=crate::generated_tofudb_ir::MAX_TIMING_TRACE_ROWS_PER_QUERY)
                    .contains(limit)
            {
                return Err(invalid_input("invalid timing trace list"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnPerceptionRecord { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.conversation_id.is_empty()
                || request.conversation_id.chars().count() > 256
                || request.turn_id.is_empty()
                || request.turn_id.chars().count() > 128
                || request.attempt_id.is_empty()
                || request.attempt_id.chars().count() > 128
                || request.recorded_at_ms == 0
                || !crate::turn::perception_observation_is_valid(
                    &request.observation,
                    &request.attempt_id,
                )
            {
                return Err(invalid_input("invalid Turn perception record"));
            }
            let observation_bytes = serde_json::to_vec(&request.observation)
                .map_err(|_| invalid_input("invalid perception observation"))?
                .len();
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.conversation_id.len())
                .and_then(|bytes| bytes.checked_add(request.turn_id.len()))
                .and_then(|bytes| bytes.checked_add(request.attempt_id.len()))
                .and_then(|bytes| bytes.checked_add(observation_bytes))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnRecover { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if !(1..=crate::generated_tofudb_ir::MAX_RECOVERY_ROWS_PER_TRANSACTION)
                .contains(&request.max_rows)
                || !(1..=crate::generated_tofudb_ir::MAX_RECOVERY_PROJECTION_BYTES_PER_TRANSACTION)
                    .contains(&request.max_bytes)
                || request.now_ms == 0
                || request
                    .exclude_task_ids
                    .iter()
                    .any(|task_id| task_id.chars().count() > 256)
            {
                return Err(invalid_input("invalid Turn recovery step"));
            }
            ctx.literal_bytes =
                request
                    .exclude_task_ids
                    .iter()
                    .try_fold(ctx.literal_bytes, |bytes, task_id| {
                        bytes.checked_add(task_id.len()).ok_or_else(|| {
                            invalid_input("Transaction IR literal byte count overflow")
                        })
                    })?;
        }
        TransactionIrStep::TurnEventRecord { request, slot } => {
            if let Some(claim) = &request.worker_claim {
                claim.validate()?;
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(claim.worker_id.len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            for item in request
                .task_event
                .iter()
                .chain(request.preceding_task_events.iter())
            {
                if let Some(claim) = &item.worker_claim {
                    claim.validate()?;
                    ctx.literal_bytes = ctx
                        .literal_bytes
                        .checked_add(claim.worker_id.len())
                        .ok_or_else(|| {
                            invalid_input("Transaction IR literal byte count overflow")
                        })?;
                }
            }
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.attempt_id.is_empty()
                || request.attempt_id.chars().count() > 128
                || request.task_id.chars().count() > 256
                || request.status.is_empty()
                || request.status.chars().count() > 128
                || request.event_type.is_empty()
                || request.event_type.chars().count() > 128
                || request.now_ms == 0
                || (request.slim && request.projection_patch.is_some())
            {
                return Err(invalid_input("invalid Turn event record"));
            }
            if let Some(item) = &request.task_event {
                if item.task_id.is_empty()
                    || item.task_id.chars().count() > 512
                    || item.event_type.is_empty()
                    || item.event_type.chars().count() > 128
                {
                    return Err(invalid_input("invalid carried Turn task event"));
                }
            }
            if !request.preceding_task_events.is_empty() {
                let last = request
                    .task_event
                    .as_ref()
                    .ok_or_else(|| invalid_input("progress event batch needs a final carrier"))?;
                if request.terminal
                    || request.preceding_task_events.len()
                        >= crate::generated_task_event_delivery::PROGRESS_BATCH_MAX_FRAMES
                    || last.task_id != request.task_id
                {
                    return Err(invalid_input("invalid progress event batch scope"));
                }
                let wire_bytes = request
                    .preceding_task_events
                    .iter()
                    .chain(std::iter::once(last))
                    .try_fold(0usize, |total, item| {
                        total
                            .checked_add(item.payload_json.len())
                            .ok_or_else(|| invalid_input("progress event batch wire byte overflow"))
                    })?;
                if wire_bytes > crate::generated_task_event_delivery::PROGRESS_BATCH_MAX_WIRE_BYTES
                {
                    return Err(invalid_input("progress event batch exceeds wire budget"));
                }
                let mut expected = last
                    .application_sequence
                    .checked_sub(request.preceding_task_events.len() as u64)
                    .ok_or_else(|| invalid_input("invalid progress event batch sequence"))?;
                for item in request
                    .preceding_task_events
                    .iter()
                    .chain(std::iter::once(last))
                {
                    if item.task_id != last.task_id
                        || item.application_sequence != expected
                        || !matches!(
                            item.event_type.as_str(),
                            "delta" | "program_output" | "tool_progress"
                        )
                    {
                        return Err(invalid_input("invalid progress event batch scope/order"));
                    }
                    expected = expected
                        .checked_add(1)
                        .ok_or_else(|| invalid_input("progress event batch sequence overflow"))?;
                }
            }
            let request_bytes = serde_json::to_vec(&serde_json::json!({
                "projection": request.projection,
                "projectionPatch": request.projection_patch,
                "settlement": request.settlement,
                "error": request.error,
                "eventPayload": request.event_payload,
                "content": request.content,
                "thinking": request.thinking,
            }))
            .map_err(|_| invalid_input("invalid Turn event record payload"))?
            .len();
            let preceding_bytes =
                request
                    .preceding_task_events
                    .iter()
                    .try_fold(0usize, |total, item| {
                        total
                            .checked_add(item.payload_json.len())
                            .and_then(|bytes| bytes.checked_add(item.task_id.len()))
                            .and_then(|bytes| bytes.checked_add(item.event_type.len()))
                            .ok_or_else(|| {
                                invalid_input("progress event batch byte count overflow")
                            })
                    })?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(preceding_bytes)
                .and_then(|bytes| bytes.checked_add(request.attempt_id.len()))
                .and_then(|bytes| bytes.checked_add(request.task_id.len()))
                .and_then(|bytes| bytes.checked_add(request.status.len()))
                .and_then(|bytes| bytes.checked_add(request.event_type.len()))
                .and_then(|bytes| bytes.checked_add(request_bytes))
                .and_then(|bytes| {
                    bytes.checked_add(
                        request
                            .task_event
                            .as_ref()
                            .map_or(0, |item| item.payload_json.len()),
                    )
                })
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnAttemptCreate { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            let valid_target = if request.operation == "regenerate" {
                matches!(
                    request.target_actor.as_deref(),
                    Some("assistant" | "planner")
                ) && matches!(
                    request.target_kind.as_deref(),
                    Some("reply" | "plan" | "flow_node")
                ) && (request.target_actor.as_deref() == Some("planner"))
                    == (request.target_kind.as_deref() == Some("plan"))
            } else {
                request.target_actor.is_none() && request.target_kind.is_none()
            };
            let answer = request
                .config
                .as_object()
                .and_then(|config| config.get("_humanGuidanceAnswer"));
            let valid_answer = if request.operation == "answer_guidance" {
                answer
                    .and_then(|answer| {
                        tofu_contracts::pending_guidance::requested_answer(
                            answer,
                            request.attended_dispatch.is_some(),
                        )
                    })
                    .is_some()
            } else {
                answer.is_none()
            };
            if request.conversation_id.is_empty()
                || request.conversation_id.chars().count() > 256
                || request.turn_id.is_empty()
                || request.turn_id.chars().count() > 128
                || request.attempt_id.is_empty()
                || request.attempt_id.chars().count() > 128
                || request.command_id.is_empty()
                || request.command_id.chars().count() > 256
                || !matches!(
                    request.operation.as_str(),
                    "continue" | "checkpoint_resume" | "regenerate" | "answer_guidance"
                )
                || !matches!(request.dispatch_mode.as_str(), "" | "conversation_executor")
                || request.created_at_ms == 0
                || request.committed_at_ms == 0
                || !valid_target
                || !valid_answer
                || request.discard_later_turn_ids.as_ref().is_some_and(|ids| {
                    ids.iter()
                        .any(|id| id.is_empty() || id.chars().count() > 128)
                })
                || (request.operation == "regenerate"
                    && request.input_update.is_some()
                        != request.expected_input_projection_revision.is_some())
                || (request.operation != "regenerate"
                    && request
                        .input_update
                        .as_ref()
                        .is_some_and(|update| !crate::turn::valid_resume_input_update(update)))
            {
                return Err(invalid_input("invalid Turn attempt create"));
            }
            let config_bytes = serde_json::to_vec(&request.config)
                .map_err(|_| invalid_input("invalid Turn attempt config"))?
                .len();
            let anchor_bytes = request
                .resume_anchor
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()
                .map_err(|_| invalid_input("invalid Turn attempt anchor"))?
                .map_or(0, |value| value.len());
            let update_bytes = request
                .input_update
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()
                .map_err(|_| invalid_input("invalid Turn input update"))?
                .map_or(0, |value| value.len());
            ctx.literal_bytes = [
                request.conversation_id.len(),
                request.turn_id.len(),
                request.attempt_id.len(),
                request.command_id.len(),
                request.operation.len(),
                request.dispatch_mode.len(),
                request.target_actor.as_ref().map_or(0, String::len),
                request.target_kind.as_ref().map_or(0, String::len),
                config_bytes,
                anchor_bytes,
                update_bytes,
            ]
            .into_iter()
            .try_fold(ctx.literal_bytes, |total, bytes| total.checked_add(bytes))
            .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnAttemptDispatchableList {
            created_before_ms,
            limit,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            if *created_before_ms > crate::generated_tofudb_ir::MAX_WORKER_JOB_CLOCK_MILLISECONDS
                || !(1..=crate::generated_tofudb_ir::MAX_DISPATCHABLE_ATTEMPTS_PER_QUERY)
                    .contains(limit)
            {
                return Err(invalid_input("invalid Turn dispatchable list"));
            }
        }
        TransactionIrStep::TurnAttemptDispatchWorker { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            let principal_bytes = serde_json::to_vec(&request.principal)
                .map_err(|_| invalid_input("invalid dispatch principal"))?
                .len();
            if request.attempt_id.is_empty()
                || request.attempt_id.chars().count() > 128
                || request.user_id == 0
                || !request.principal.is_object()
                || request
                    .project_scope_change_id
                    .as_deref()
                    .is_some_and(|id| {
                        request.project_assignment.is_some()
                            || id.trim().is_empty()
                            || id.chars().count() > 128
                    })
                || request.tenant_label.chars().count() > 256
                || usize::from(request.priority)
                    > crate::generated_tofudb_ir::MAX_WORKER_JOB_PRIORITY
                || request.now_ms > crate::generated_tofudb_ir::MAX_WORKER_JOB_CLOCK_MILLISECONDS
            {
                return Err(invalid_input("invalid Turn worker dispatch"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.attempt_id.len())
                .and_then(|bytes| {
                    bytes.checked_add(
                        request
                            .project_scope_change_id
                            .as_deref()
                            .map_or(0, str::len),
                    )
                })
                .and_then(|bytes| bytes.checked_add(request.tenant_label.len()))
                .and_then(|bytes| bytes.checked_add(principal_bytes))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnAttemptGet {
            attempt_id,
            command_lookup,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            match command_lookup {
                Some((conversation_id, command_id)) => {
                    if !attempt_id.is_empty()
                        || conversation_id.is_empty()
                        || conversation_id.chars().count() > 256
                        || command_id.is_empty()
                        || command_id.chars().count() > 256
                    {
                        return Err(invalid_input("invalid Turn attempt command lookup"));
                    }
                    ctx.literal_bytes = ctx
                        .literal_bytes
                        .checked_add(conversation_id.len())
                        .and_then(|bytes| bytes.checked_add(command_id.len()))
                        .ok_or_else(|| {
                            invalid_input("Transaction IR literal byte count overflow")
                        })?;
                }
                None => {
                    if attempt_id.is_empty() || attempt_id.chars().count() > 128 {
                        return Err(invalid_input("invalid Turn attempt identity"));
                    }
                    ctx.literal_bytes = ctx
                        .literal_bytes
                        .checked_add(attempt_id.len())
                        .ok_or_else(|| {
                            invalid_input("Transaction IR literal byte count overflow")
                        })?;
                }
            }
        }
        TransactionIrStep::TurnAttemptClaim {
            attempt_id,
            dispatch_owner_id,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if attempt_id.is_empty()
                || attempt_id.chars().count() > 128
                || dispatch_owner_id.chars().count() > 64
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn attempt claim"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(attempt_id.len())
                .and_then(|bytes| bytes.checked_add(dispatch_owner_id.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnAttemptBind {
            attempt_id,
            task_id,
            dispatch_owner_id,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if attempt_id.is_empty()
                || attempt_id.chars().count() > 128
                || task_id.is_empty()
                || task_id.chars().count() > 256
                || dispatch_owner_id.chars().count() > 64
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn attempt binding"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(attempt_id.len())
                .and_then(|bytes| bytes.checked_add(task_id.len()))
                .and_then(|bytes| bytes.checked_add(dispatch_owner_id.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnAttemptStart {
            attempt_id,
            task_id,
            automation_context,
            worker_claim,
            worker_process,
            committed_at_ms,
            slot,
            ..
        } => {
            if let Some(context) = automation_context {
                context.validate()?;
            }
            if let Some(process) = worker_process {
                let witness = crate::worker_job::execution_witness(process, worker_claim.as_ref())?;
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(
                        serde_json::to_vec(&witness)
                            .map_err(|_| {
                                invalid_input("worker execution witness cannot be encoded")
                            })?
                            .len(),
                    )
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            if let Some(claim) = worker_claim {
                claim.validate()?;
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(claim.worker_id.len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if attempt_id.is_empty()
                || attempt_id.chars().count() > 128
                || task_id.is_empty()
                || task_id.chars().count() > 256
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn attempt start"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(attempt_id.len())
                .and_then(|bytes| bytes.checked_add(task_id.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnEventsList {
            attempt_id,
            limit,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if attempt_id.is_empty()
                || attempt_id.chars().count() > 128
                || !(1..=5_000).contains(limit)
            {
                return Err(invalid_input("invalid Turn event list"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(attempt_id.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnEventsPrune { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.settled_before_ms == 0
                || !(1..=256).contains(&request.max_attempts)
                || !(1..=crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PRUNE_ROWS_PER_TRANSACTION)
                    .contains(&request.max_rows)
            {
                return Err(invalid_input("invalid Turn event prune"));
            }
        }
        TransactionIrStep::TurnSyncSnapshot {
            conversation_id,
            turn_limit,
            max_projection_bytes,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || *turn_limit > 256
                || (*max_projection_bytes != 0
                    && !(65536..=16777216).contains(max_projection_bytes))
            {
                return Err(invalid_input("invalid Turn sync snapshot"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnSyncRoundDirectory {
            conversation_id,
            lane_id,
            anchor_turn_id,
            limit,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || lane_id.is_empty()
                || lane_id.chars().count() > 128
                || anchor_turn_id.chars().count() > 128
                || !(1..=100).contains(limit)
            {
                return Err(invalid_input("invalid Turn round directory"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|n| n.checked_add(lane_id.len()))
                .and_then(|n| n.checked_add(anchor_turn_id.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnSyncPage {
            conversation_id,
            lane_id,
            limit,
            max_projection_bytes,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || lane_id.is_empty()
                || lane_id.chars().count() > 128
                || !(1..=256).contains(limit)
                || (*max_projection_bytes != 0
                    && !(65536..=16777216).contains(max_projection_bytes))
            {
                return Err(invalid_input("invalid Turn sync page"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(lane_id.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnSyncChanges {
            conversation_id,
            limit,
            max_bytes,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            use crate::generated_conversation_change_page::{
                CHANGE_PAGE_MAX_BYTES, CHANGE_PAGE_MIN_BYTES,
            };
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || !(1..=2_000).contains(limit)
                || max_bytes.is_some_and(|bytes| {
                    !(CHANGE_PAGE_MIN_BYTES..=CHANGE_PAGE_MAX_BYTES).contains(&bytes)
                })
            {
                return Err(invalid_input("invalid Turn sync changes page"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::TurnSyncPrune { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.created_before_ms == 0 || !(1..=20_000).contains(&request.max_rows) {
                return Err(invalid_input("invalid conversation sync prune"));
            }
        }
        TransactionIrStep::CommandReceiptPrune {
            committed_before_ms,
            max_rows,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if *committed_before_ms == 0 || !(1..=20_000).contains(max_rows) {
                return Err(invalid_input("invalid command receipt prune"));
            }
        }
        TransactionIrStep::TurnCleanup { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.now_ms == 0
                || !(1..=crate::generated_tofudb_ir::MAX_CLEANUP_ATTEMPTS_PER_TRANSACTION)
                    .contains(&request.limit)
            {
                return Err(invalid_input("invalid Turn cleanup"));
            }
        }
        TransactionIrStep::TurnSearchBackfillGlobal { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            use crate::semantic_executor::search_backfill_global as global_backfill;
            if !(1..=global_backfill::MAX_GLOBAL_BACKFILL_CLAIM_ROWS_PER_TRANSACTION)
                .contains(&request.max_rows)
                || !(1..=global_backfill::MAX_GLOBAL_BACKFILL_SOURCE_BYTES_PER_TRANSACTION)
                    .contains(&request.max_bytes)
                || request.cursor.len() > global_backfill::MAX_GLOBAL_BACKFILL_CURSOR_BYTES
            {
                return Err(invalid_input("invalid global search backfill page"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.cursor.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong validate domain (turn_runtime)"
            )));
        }
    }
    Ok(())
}
