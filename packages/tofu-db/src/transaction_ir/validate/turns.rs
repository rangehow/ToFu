//! Validation rules for turn crud, reads, branches, compaction, and projection update steps.

use std::io;
use serde_json::json;
use super::super::helpers::{invalid_input};
use super::super::types::TransactionIrStep;
use super::ValidationState;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::TurnCreatePair { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            let encoded = serde_json::to_vec(&json!({
                "conversationId": request.conversation_id,
                "commandId": request.command_id,
                "projection": request.input_projection,
                "config": request.config,
            }))
            .map_err(|_| invalid_input("invalid Turn pair step"))?;
            if request.conversation_id.is_empty()
                || request.conversation_id.chars().count() > 256
                || request.command_id.is_empty()
                || request.command_id.chars().count() > 256
                || request.lane_id.is_empty()
                || request.lane_id.chars().count() > 256
                || request.input_turn_id.is_empty()
                || request.output_turn_id.is_empty()
                || request.output_attempt_id.is_empty()
                || (request.dispatch_worker
                    && (request.dispatch_mode != "conversation_executor"
                        || request.queue_binding.is_some()))
                || request.committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn pair step"));
            }
            ctx.literal_bytes = ctx.literal_bytes.checked_add(encoded.len()).ok_or_else(|| {
                invalid_input("Transaction IR literal byte count overflow")
            })?;
        }
        TransactionIrStep::TurnQueueActivate { request, slot }
        | TransactionIrStep::TurnQueueCancel { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.conversation_id.is_empty()
                || request.conversation_id.chars().count() > 256
                || request.queue_id.is_empty()
                || request.queue_id.chars().count() > 256
                || request.committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn queue transition step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(request.conversation_id.len())
                .and_then(|bytes| bytes.checked_add(request.queue_id.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnSteerCommit { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.conversation_id.is_empty()
                || request.conversation_id.chars().count() > 256
                || request.attempt_id.is_empty()
                || request.attempt_id.chars().count() > 128
                || request.command_id.is_empty()
                || request.command_id.chars().count() > 256
                || request.text.is_empty()
                || request.text.chars().count() > 1024 * 1024
                || request.updated_at_ms == 0
                || request.committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn steer commit step"));
            }
            let image_bytes = serde_json::to_vec(&request.images)
                .map_err(|_| invalid_input("Turn steer images are not JSON"))?
                .len();
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(request.conversation_id.len())
                .and_then(|bytes| bytes.checked_add(request.attempt_id.len()))
                .and_then(|bytes| bytes.checked_add(request.command_id.len()))
                .and_then(|bytes| bytes.checked_add(request.text.len()))
                .and_then(|bytes| bytes.checked_add(image_bytes))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnRelatedAnnounce { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.attempt_id.is_empty()
                || request.attempt_id.chars().count() > 128
                || request.turn_ids.len() > crate::turn::MAX_RELATED_TURNS_PER_ANNOUNCEMENT
                || request
                    .turn_ids
                    .iter()
                    .any(|turn_id| turn_id.is_empty() || turn_id.chars().count() > 128)
                || request.updated_at_ms == 0
                || request.committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn related announce step"));
            }
            ctx.literal_bytes = request.turn_ids.iter().try_fold(
                ctx.literal_bytes
                    .checked_add(request.attempt_id.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?,
                |bytes, turn_id| {
                    bytes.checked_add(turn_id.len()).ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })
                },
            )?;
        }
        TransactionIrStep::TurnVisibleSync { request, slot } => {
            if let Some(claim) = &request.worker_claim {
                claim.validate()?;
                ctx.literal_bytes = ctx.literal_bytes
                    .checked_add(claim.worker_id.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
            }
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.conversation_id.is_empty()
                || request.conversation_id.chars().count() > 256
                || request.attempt_id.is_empty()
                || request.attempt_id.chars().count() > 128
                || request.root_turn_id.is_empty()
                || request.root_turn_id.chars().count() > 128
                || request.default_kind.chars().count() > 128
                || request.run_id.chars().count() > 256
                || request.messages.len()
                    > crate::turn::MAX_VISIBLE_TURNS_PER_SYNCHRONIZATION
                || request.updated_at_ms == 0
                || request.committed_at_ms == 0
            {
                return Err(invalid_input("invalid visible Turn synchronization step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(request.conversation_id.len())
                .and_then(|bytes| bytes.checked_add(request.attempt_id.len()))
                .and_then(|bytes| bytes.checked_add(request.root_turn_id.len()))
                .and_then(|bytes| bytes.checked_add(request.default_kind.len()))
                .and_then(|bytes| bytes.checked_add(request.run_id.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
            for message in &request.messages {
                ctx.literal_bytes = ctx.literal_bytes
                    .checked_add(
                        serde_json::to_vec(message)
                            .map_err(|_| {
                                invalid_input("visible Turn message cannot be encoded")
                            })?
                            .len(),
                    )
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
            }
        }
        TransactionIrStep::TurnAppendSettled {
            conversation_id,
            actor,
            status,
            projection_json,
            settlement_json,
            lane_id,
            command_id,
            kind,
            run_id,
            turn_id,
            attempt_id,
            created_at_ms: _,
            committed_at_ms,
            default_title,
            default_settings_json,
            default_created_at_ms,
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
                || actor.is_empty()
                || status.is_empty()
                || lane_id.is_empty()
                || lane_id.chars().count() > 256
                || command_id.is_empty()
                || command_id.chars().count() > 256
                || kind.chars().count() > 128
                || run_id.chars().count() > 256
                || turn_id.is_empty()
                || turn_id.chars().count() > 128
                || attempt_id
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.chars().count() > 128)
                || *committed_at_ms == 0
                || *default_created_at_ms == 0
            {
                return Err(invalid_input("invalid settled Turn append step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(actor.len()))
                .and_then(|bytes| bytes.checked_add(status.len()))
                .and_then(|bytes| bytes.checked_add(projection_json.len()))
                .and_then(|bytes| bytes.checked_add(settlement_json.len()))
                .and_then(|bytes| bytes.checked_add(lane_id.len()))
                .and_then(|bytes| bytes.checked_add(command_id.len()))
                .and_then(|bytes| bytes.checked_add(kind.len()))
                .and_then(|bytes| bytes.checked_add(run_id.len()))
                .and_then(|bytes| bytes.checked_add(turn_id.len()))
                .and_then(|bytes| {
                    bytes.checked_add(attempt_id.as_ref().map_or(0, String::len))
                })
                .and_then(|bytes| bytes.checked_add(default_title.len()))
                .and_then(|bytes| bytes.checked_add(default_settings_json.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnExists {
            conversation_id,
            slot,
        }
        | TransactionIrStep::TurnRevision {
            conversation_id,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty() || conversation_id.chars().count() > 256 {
                return Err(invalid_input("invalid Turn conversation identity"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnGet {
            conversation_id,
            turn_id,
            slot,
            ..
        }
        | TransactionIrStep::TurnResumePlanRead {
            conversation_id,
            turn_id,
            slot,
            ..
        }
        | TransactionIrStep::TurnImageGet {
            conversation_id,
            turn_id,
            slot,
            ..
        }
        | TransactionIrStep::TurnProjectionPage {
            conversation_id,
            turn_id,
            slot,
            ..
        }
        | TransactionIrStep::TurnContextRead {
            conversation_id,
            turn_id,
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
                || turn_id.is_empty()
                || turn_id.chars().count() > 128
            {
                return Err(invalid_input("invalid Turn identity"));
            }
            if let TransactionIrStep::TurnResumePlanRead {
                attempt_id,
                projection_revision,
                ..
            } = step
            {
                if attempt_id.is_empty()
                    || attempt_id.chars().count() > 128
                    || *projection_revision > i64::MAX as u64
                {
                    return Err(invalid_input("invalid Turn resume source pin"));
                }
                ctx.literal_bytes =
                    ctx.literal_bytes.checked_add(attempt_id.len()).ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
            }
            if let TransactionIrStep::TurnImageGet {
                projection_revision,
                image_index,
                ..
            } = step
            {
                if *projection_revision == 0
                    || *projection_revision > i64::MAX as u64
                    || *image_index >= crate::generated_tofudb_ir::MAX_LEGACY_TURN_IMAGES
                {
                    return Err(invalid_input("invalid legacy Turn image identity"));
                }
            }
            if let TransactionIrStep::TurnProjectionPage {
                projection_revision,
                page,
                ..
            } = step
            {
                if projection_revision
                    .is_some_and(|revision| revision == 0 || revision > i64::MAX as u64)
                    || *page > i64::MAX as u64
                {
                    return Err(invalid_input("invalid Turn projection page identity"));
                }
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(turn_id.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnLedger { slot, .. } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
        }
        TransactionIrStep::TurnList {
            conversation_id,
            lane_id,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || lane_id
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.chars().count() > 256)
            {
                return Err(invalid_input("invalid Turn list identity"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| {
                    bytes.checked_add(lane_id.as_ref().map_or(0, String::len))
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnListDelta {
            conversation_id,
            known_revisions,
            server_now_ms,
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
                || known_revisions.len() > 2_000
                || known_revisions
                    .keys()
                    .any(|turn_id| turn_id.is_empty() || turn_id.chars().count() > 128)
                || *server_now_ms == 0
            {
                return Err(invalid_input("invalid Turn delta list"));
            }
            ctx.literal_bytes = known_revisions.iter().try_fold(
                ctx.literal_bytes
                    .checked_add(conversation_id.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?,
                |bytes, (turn_id, _)| {
                    bytes.checked_add(turn_id.len()).ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })
                },
            )?;
        }
        TransactionIrStep::TurnDelete {
            conversation_id,
            turn_ids,
            deleted_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || turn_ids.is_empty()
                || turn_ids.len() > 256
                || turn_ids
                    .iter()
                    .any(|turn_id| turn_id.is_empty() || turn_id.chars().count() > 128)
                || *deleted_at_ms == 0
            {
                return Err(invalid_input("invalid Turn delete step"));
            }
            ctx.literal_bytes = turn_ids.iter().try_fold(
                ctx.literal_bytes
                    .checked_add(conversation_id.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?,
                |bytes, turn_id| {
                    bytes.checked_add(turn_id.len()).ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })
                },
            )?;
        }
        TransactionIrStep::TurnCompact { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if request.conversation_id.is_empty()
                || request.conversation_id.chars().count() > 256
                || request.summary_turn_id.is_empty()
                || request.summary_turn_id.chars().count() > 128
                || request.delete_turn_ids.len() > 256
                || request.projection_updates.len()
                    > crate::generated_tofudb_ir::MAX_TURN_COMPACTION_PROJECTION_UPDATES
                || request.insert_after_turn_id.is_none()
                    && request.insert_before_turn_id.is_none()
                || request.now_ms == 0
            {
                return Err(invalid_input("invalid Turn compaction step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(request.conversation_id.len())
                .and_then(|bytes| bytes.checked_add(request.summary_turn_id.len()))
                .and_then(|bytes| bytes.checked_add(request.summary_projection_json.len()))
                .and_then(|bytes| {
                    bytes.checked_add(
                        request.manual_archive_json.as_ref().map_or(0, Vec::len),
                    )
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
            for turn_id in &request.delete_turn_ids {
                if turn_id.is_empty() || turn_id.chars().count() > 128 {
                    return Err(invalid_input("invalid Turn compaction step"));
                }
                ctx.literal_bytes =
                    ctx.literal_bytes.checked_add(turn_id.len()).ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
            }
            for update in &request.projection_updates {
                if update.turn_id.is_empty() || update.turn_id.chars().count() > 128 {
                    return Err(invalid_input("invalid Turn compaction step"));
                }
                ctx.literal_bytes = ctx.literal_bytes
                    .checked_add(update.turn_id.len())
                    .and_then(|bytes| bytes.checked_add(update.projection_json.len()))
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
            }
            for anchor in [
                request.insert_after_turn_id.as_deref(),
                request.insert_before_turn_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if anchor.is_empty() || anchor.chars().count() > 128 {
                    return Err(invalid_input("invalid Turn compaction step"));
                }
                ctx.literal_bytes =
                    ctx.literal_bytes.checked_add(anchor.len()).ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
            }
        }
        TransactionIrStep::TurnBranchCreate {
            conversation_id,
            parent_turn_id,
            lane_id,
            title,
            kind,
            anchor_text,
            parent_selection,
            expected_projection_revision: _,
            updated_at_ms,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || parent_turn_id.is_empty()
                || parent_turn_id.chars().count() > 128
                || lane_id.is_empty()
                || lane_id.chars().count() > 128
                || title.chars().count() > 200
                || kind.chars().count() > 80
                || anchor_text.chars().count() > 1_000
                || parent_selection.chars().count() > 10_000
                || *updated_at_ms == 0
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn branch create step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(parent_turn_id.len()))
                .and_then(|bytes| bytes.checked_add(lane_id.len()))
                .and_then(|bytes| bytes.checked_add(title.len()))
                .and_then(|bytes| bytes.checked_add(kind.len()))
                .and_then(|bytes| bytes.checked_add(anchor_text.len()))
                .and_then(|bytes| bytes.checked_add(parent_selection.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnBranchDelete {
            conversation_id,
            parent_turn_id,
            lane_id,
            deleted_at_ms,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || parent_turn_id.is_empty()
                || parent_turn_id.chars().count() > 128
                || lane_id.is_empty()
                || lane_id.chars().count() > 128
                || *deleted_at_ms == 0
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid Turn branch delete step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(parent_turn_id.len()))
                .and_then(|bytes| bytes.checked_add(lane_id.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::TurnProjectionUpdate {
            preserve_activity: _,
            human_guidance_answer_json,
            background_command_retirement_json,
            conversation_id,
            turn_id,
            projection_json,
            expected_projection_revision: _,
            updated_at_ms,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || turn_id.is_empty()
                || turn_id.chars().count() > 128
                || *updated_at_ms == 0
                || *committed_at_ms == 0
                || human_guidance_answer_json.as_ref().is_some_and(|bytes| {
                    bytes.len()
                        > crate::generated_tofudb_ir::MAX_HUMAN_GUIDANCE_PAYLOAD_BYTES
                        || serde_json::from_slice::<serde_json::Value>(bytes)
                            .ok()
                            .is_none_or(|value| !value.is_object())
                })
                || background_command_retirement_json
                    .as_ref()
                    .is_some_and(|bytes| {
                        human_guidance_answer_json.is_some()
                            || serde_json::from_slice::<serde_json::Value>(bytes)
                                .ok()
                                .is_none_or(|value| !value.is_object())
                    })
                || serde_json::from_slice::<serde_json::Value>(projection_json)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .is_none()
            {
                return Err(invalid_input("invalid Turn projection update step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(turn_id.len()))
                .and_then(|bytes| bytes.checked_add(projection_json.len()))
                .and_then(|bytes| {
                    bytes.checked_add(
                        human_guidance_answer_json.as_ref().map_or(0, Vec::len),
                    )
                })
                .and_then(|bytes| {
                    bytes.checked_add(
                        background_command_retirement_json
                            .as_ref()
                            .map_or(0, Vec::len),
                    )
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        _ => unreachable!("step {step:?} dispatched to wrong validate domain (turns)"),
    }
    Ok(())
}
