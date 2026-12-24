//! Execution arms for turn crud, reads, branches, compaction, and projection update steps.

use super::super::helpers::invalid_input;
use super::super::response::IrResponse;
use super::super::types::TransactionIrStep;
use super::PrepareContext;
use serde_json::Value;
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::TurnAppendSettled {
            conversation_id,
            actor,
            status,
            projection_json,
            projection_timestamp,
            settlement_json,
            lane_id,
            command_id,
            kind,
            run_id,
            turn_id,
            attempt_id,
            created_at_ms,
            committed_at_ms,
            allow_create,
            default_title,
            default_settings_json,
            default_created_at_ms,
            slot,
        } => {
            ctx.slots.set_settled_append_response(
                *slot,
                crate::turn::append_settled_with_receipt_proof(
                    ctx.database,
                    ctx.transaction,
                    &crate::turn::AppendSettledRequest {
                        conversation_id: conversation_id.clone(),
                        actor: actor.clone(),
                        status: status.clone(),
                        projection_json: projection_json.clone(),
                        projection_timestamp: projection_timestamp.clone(),
                        settlement_json: settlement_json.clone(),
                        lane_id: lane_id.clone(),
                        command_id: command_id.clone(),
                        kind: kind.clone(),
                        run_id: run_id.clone(),
                        turn_id: turn_id.clone(),
                        attempt_id: attempt_id.clone(),
                        created_at_ms: *created_at_ms,
                        committed_at_ms: *committed_at_ms,
                        defaults: crate::conversation_header::TurnDefaults {
                            allow_create: *allow_create,
                            title: default_title.clone(),
                            settings_json: default_settings_json.clone(),
                            created_at_ms: *default_created_at_ms,
                        },
                    },
                )?,
            );
        }
        TransactionIrStep::TurnCreatePair { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::create_pair(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnQueueActivate { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::queue_activate(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnQueueCancel { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::queue_cancel(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnSteerCommit { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::steer_commit(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnRelatedAnnounce { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::related_announce(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnVisibleSync { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::visible_sync(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnExists {
            conversation_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::exists(
                ctx.database,
                ctx.transaction,
                conversation_id,
            )?));
        }
        TransactionIrStep::TurnGet {
            conversation_id,
            turn_id,
            include_projection,
            content_preview_chars,
            expected,
            slot,
        } => {
            let result = crate::turn::get_with_projection(
                ctx.database,
                ctx.transaction,
                conversation_id,
                turn_id,
                *include_projection,
                *content_preview_chars,
            )?;
            if let Some((revision, attempt, status)) = expected {
                let matched = result.as_ref().is_some_and(|bytes| {
                    serde_json::from_slice::<Value>(bytes).is_ok_and(|row| {
                        row.get("projectionRevision").and_then(Value::as_u64) == Some(*revision)
                            && row
                                .get("currentAttemptId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                == attempt
                            && row.get("status").and_then(Value::as_str) == Some(status.as_str())
                    })
                });
                if !matched {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "Dispatch Turn witness changed",
                    ));
                }
                ctx.slots[*slot] = Some(None);
            } else {
                ctx.slots[*slot] = Some(result);
            }
        }
        TransactionIrStep::TurnResumePlanRead {
            conversation_id,
            turn_id,
            attempt_id,
            projection_revision,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::resume_plan_read(
                ctx.database,
                ctx.transaction,
                conversation_id,
                turn_id,
                attempt_id,
                *projection_revision,
            )?));
        }
        TransactionIrStep::TurnImageGet {
            conversation_id,
            turn_id,
            projection_revision,
            image_index,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::turn::image_get(
                ctx.database,
                ctx.transaction,
                conversation_id,
                turn_id,
                *projection_revision,
                *image_index,
            )?);
        }
        TransactionIrStep::TurnProjectionPage {
            conversation_id,
            turn_id,
            projection_revision,
            page,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::turn::projection_page::read(
                ctx.database,
                ctx.transaction,
                conversation_id,
                turn_id,
                *projection_revision,
                *page,
            )?);
        }
        TransactionIrStep::TurnContextRead {
            conversation_id,
            turn_id,
            replay,
            after_turn_id,
            continue_plan,
            slot,
        } => {
            ctx.slots.set_response(
                *slot,
                crate::turn::model_context::read(
                    ctx.database,
                    ctx.transaction,
                    conversation_id,
                    turn_id,
                    *replay,
                    after_turn_id.as_deref(),
                    continue_plan.as_ref(),
                )?
                .map(IrResponse::from_encoded),
            );
        }
        TransactionIrStep::TurnLedger {
            operation,
            payload,
            slot,
        } => {
            use crate::turn::ledger_ops::TofuDbLedgerOpExt as _;
            let request = crate::turn::ledger_ops::parse(
                operation,
                payload,
                ctx.transaction.owner_user_id(),
            )?
            .ok_or_else(|| invalid_input("unknown ledger operation"))?;
            let value = request.execute(ctx.database, ctx.transaction)?;
            let encoded = serde_json::to_vec(&value)
                .map_err(|_| invalid_input("ledger response cannot be encoded"))?;
            ctx.slots[*slot] = Some(Some(encoded));
        }
        TransactionIrStep::TurnList {
            conversation_id,
            lane_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::list(
                ctx.database,
                ctx.transaction,
                conversation_id,
                lane_id.as_deref(),
                &mut *ctx.deadline_elapsed,
            )?));
        }
        TransactionIrStep::TurnListDelta {
            conversation_id,
            since_ms,
            known_revisions,
            server_now_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::list_delta(
                ctx.database,
                ctx.transaction,
                conversation_id,
                *since_ms,
                known_revisions,
                *server_now_ms,
            )?));
        }
        TransactionIrStep::TurnRevision {
            conversation_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::revision(
                ctx.database,
                ctx.transaction,
                conversation_id,
            )?));
        }
        TransactionIrStep::TurnDelete {
            conversation_id,
            turn_ids,
            deleted_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::delete(
                ctx.database,
                ctx.transaction,
                conversation_id,
                turn_ids,
                *deleted_at_ms,
            )?));
        }
        TransactionIrStep::TurnCompact { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::turn::compact(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TurnBranchCreate {
            conversation_id,
            parent_turn_id,
            lane_id,
            title,
            kind,
            anchor_text,
            parent_selection,
            expected_projection_revision,
            updated_at_ms,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::branch_create(
                ctx.database,
                ctx.transaction,
                &crate::turn::BranchCreateRequest {
                    conversation_id: conversation_id.clone(),
                    parent_turn_id: parent_turn_id.clone(),
                    lane_id: lane_id.clone(),
                    title: title.clone(),
                    kind: kind.clone(),
                    anchor_text: anchor_text.clone(),
                    parent_selection: parent_selection.clone(),
                    expected_projection_revision: *expected_projection_revision,
                    updated_at_ms: *updated_at_ms,
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::TurnBranchDelete {
            conversation_id,
            parent_turn_id,
            lane_id,
            deleted_at_ms,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::branch_delete(
                ctx.database,
                ctx.transaction,
                &crate::turn::BranchDeleteRequest {
                    conversation_id: conversation_id.clone(),
                    parent_turn_id: parent_turn_id.clone(),
                    lane_id: lane_id.clone(),
                    deleted_at_ms: *deleted_at_ms,
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::TurnProjectionUpdate {
            preserve_activity,
            human_guidance_answer_json,
            background_command_retirement_json,
            conversation_id,
            turn_id,
            projection_json,
            expected_projection_revision,
            updated_at_ms,
            committed_at_ms,
            slot,
        } => {
            if let Some(answer_json) = human_guidance_answer_json {
                ctx.slots[*slot] = Some(Some(crate::turn::answer_guidance(
                    ctx.database,
                    ctx.transaction,
                    conversation_id,
                    turn_id,
                    answer_json,
                    *committed_at_ms,
                )?));
                return Ok(());
            }
            let retirement = background_command_retirement_json
                .as_deref()
                .map(serde_json::from_slice::<Value>)
                .transpose()
                .map_err(|_| invalid_input("invalid background receipt retirement"))?;
            ctx.slots[*slot] = Some(Some(crate::turn::update_projection(
                ctx.database,
                ctx.transaction,
                &crate::turn::ProjectionUpdateRequest {
                    preserve_activity: *preserve_activity,
                    conversation_id: conversation_id.clone(),
                    turn_id: turn_id.clone(),
                    projection_json: projection_json.clone(),
                    expected_projection_revision: *expected_projection_revision,
                    updated_at_ms: *updated_at_ms,
                    committed_at_ms: *committed_at_ms,
                },
                retirement.as_ref(),
            )?));
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (turns)"
            )));
        }
    }
    Ok(())
}
