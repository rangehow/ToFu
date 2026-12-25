//! Execution arms for conversation lifecycle, compaction archives, and worker admission guards.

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
        TransactionIrStep::CompactionArchiveCreate {
            archive_id,
            conversation_id,
            archive_scope,
            messages_json,
            summary,
            receipt_json,
            trigger,
            task_id,
            round_num,
            model,
            tokens_before,
            tokens_after,
            msgs_before,
            msgs_after,
            reason,
            created_at_ms,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::compaction_archive::create(
                ctx.database,
                ctx.transaction,
                &crate::compaction_archive::CreateRequest {
                    archive_id: archive_id.clone(),
                    conversation_id: conversation_id.clone(),
                    archive_scope: archive_scope.clone(),
                    messages_json: messages_json.clone(),
                    summary: summary.clone(),
                    receipt_json: receipt_json.clone(),
                    trigger: trigger.clone(),
                    task_id: task_id.clone(),
                    round_num: *round_num,
                    model: model.clone(),
                    tokens_before: *tokens_before,
                    tokens_after: *tokens_after,
                    msgs_before: *msgs_before,
                    msgs_after: *msgs_after,
                    reason: reason.clone(),
                    created_at_ms: *created_at_ms,
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::CompactionArchiveList {
            conversation_id,
            archive_scope,
            limit,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::compaction_archive::list(
                ctx.database,
                ctx.transaction,
                &crate::compaction_archive::ListRequest {
                    conversation_id: conversation_id.clone(),
                    archive_scope: archive_scope.clone(),
                    limit: *limit,
                },
            )?));
        }
        TransactionIrStep::CompactionArchiveGet {
            conversation_id,
            archive_id,
            archive_scope,
            include_messages,
            include_post_messages,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::compaction_archive::get(
                ctx.database,
                ctx.transaction,
                &crate::compaction_archive::GetRequest {
                    conversation_id: conversation_id.clone(),
                    archive_id: archive_id.clone(),
                    archive_scope: archive_scope.clone(),
                    include_messages: *include_messages,
                    include_post_messages: *include_post_messages,
                },
            )?);
        }
        TransactionIrStep::CompactionArchiveUpdateSummary {
            archive_id,
            archive_scope,
            summary,
            tokens_after,
            msgs_after,
            receipt_json,
            post_messages_json,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::compaction_archive::update_summary(
                ctx.database,
                ctx.transaction,
                &crate::compaction_archive::UpdateSummaryRequest {
                    archive_id: archive_id.clone(),
                    archive_scope: archive_scope.clone(),
                    summary: summary.clone(),
                    tokens_after: *tokens_after,
                    msgs_after: *msgs_after,
                    receipt_json: receipt_json.clone(),
                    post_messages_json: post_messages_json.clone(),
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::CompactionArchiveDeleteConversation {
            conversation_id,
            archive_scope,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::compaction_archive::delete_conversation(
                ctx.database,
                ctx.transaction,
                conversation_id,
                archive_scope,
            )?));
        }
        TransactionIrStep::CompactionArchivePrune {
            conversation_id,
            archive_scope,
            keep,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::compaction_archive::prune(
                ctx.database,
                ctx.transaction,
                conversation_id,
                archive_scope,
                *keep,
            )?));
        }
        TransactionIrStep::ConversationPortableImport {
            payload,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::portable_import::execute(
                ctx.database,
                ctx.transaction,
                payload,
                *committed_at_ms,
            )?));
        }
        TransactionIrStep::ConversationCreate {
            conversation_id,
            title,
            settings_json,
            created_at_ms,
            updated_at_ms,
            committed_at_ms,
        } => {
            crate::conversation_header::create(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::CreateRequest {
                    conversation_id: conversation_id.clone(),
                    title: title.clone(),
                    settings_json: settings_json.clone(),
                    created_at_ms: *created_at_ms,
                    updated_at_ms: *updated_at_ms,
                    committed_at_ms: *committed_at_ms,
                },
            )?;
        }
        TransactionIrStep::ConversationClone {
            source_conversation_id,
            destination_conversation_id,
            title,
            identity_seed,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::clone_conversation(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::CloneRequest {
                    source_conversation_id: source_conversation_id.clone(),
                    destination_conversation_id: destination_conversation_id.clone(),
                    title: title.clone(),
                    identity_seed: *identity_seed,
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::ConversationDelete {
            conversation_id,
            deleted_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::delete(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::DeleteRequest {
                    conversation_id: conversation_id.clone(),
                    deleted_at_ms: *deleted_at_ms,
                },
            )?));
        }
        TransactionIrStep::ConversationRestore {
            conversation_id,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::restore(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::RestoreRequest {
                    conversation_id: conversation_id.clone(),
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::ConversationPurge {
            conversation_id,
            purged_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::purge(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::PurgeRequest {
                    conversation_id: conversation_id.clone(),
                    purged_at_ms: *purged_at_ms,
                },
            )?));
        }
        TransactionIrStep::ConversationTrashPrune {
            deleted_before_ms,
            maximum_conversations,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::trash_prune(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::TrashPruneRequest {
                    deleted_before_ms: *deleted_before_ms,
                    maximum_conversations: *maximum_conversations,
                },
            )?));
        }
        TransactionIrStep::ConversationCount { slot } => {
            ctx.slots.set_response(
                *slot,
                Some(IrResponse::from_encoded(
                    crate::conversation_header::count_encoded(ctx.database, ctx.transaction)?,
                )),
            );
        }
        TransactionIrStep::ConversationActivityDates {
            updated_at_gte,
            created_at_lt,
            day_boundaries_ms,
            limit,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::activity_dates(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::ActivityDatesRequest {
                    updated_at_gte: *updated_at_gte,
                    created_at_lt: *created_at_lt,
                    day_boundaries_ms: day_boundaries_ms.clone(),
                    limit: *limit,
                },
            )?));
        }
        TransactionIrStep::ConversationTurnUsage {
            conversation_id,
            timestamp_gte,
            timestamp_lt,
            title_fallback_characters,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::conversation_header::turn_usage(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::TurnUsageRequest {
                    conversation_id: conversation_id.clone(),
                    timestamp_gte: *timestamp_gte,
                    timestamp_lt: *timestamp_lt,
                    title_fallback_characters: *title_fallback_characters,
                },
                &mut *ctx.deadline_elapsed,
            )?);
        }
        TransactionIrStep::ConversationDiagnostic { request, slot } => {
            ctx.slots[*slot] = Some(crate::turn::diagnostic::read(
                ctx.database,
                ctx.transaction,
                request,
                &mut *ctx.deadline_elapsed,
            )?);
        }
        TransactionIrStep::ConversationGet {
            conversation_id,
            include_messages,
            message_window,
            before_sequence,
            anchor_turn_id,
            slot,
        } => {
            ctx.slots.set_response(
                *slot,
                crate::conversation_header::get_anchored_encoded(
                    ctx.database,
                    ctx.transaction,
                    conversation_id,
                    *include_messages,
                    *message_window,
                    *before_sequence,
                    anchor_turn_id.as_deref(),
                    &mut *ctx.deadline_elapsed,
                )?
                .map(IrResponse::from_encoded),
            );
        }
        TransactionIrStep::ConversationCatalogPage {
            folder_id,
            before_updated_at_ms,
            before_id,
            limit,
            settings_keys,
            exclude_workers,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::catalog_page(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::CatalogPageRequest {
                    folder_id: folder_id.clone(),
                    before_updated_at_ms: *before_updated_at_ms,
                    before_id: before_id.clone(),
                    limit: *limit,
                    settings_keys: settings_keys.clone(),
                    exclude_workers: *exclude_workers,
                },
                &mut *ctx.deadline_elapsed,
            )?));
        }
        TransactionIrStep::ConversationList {
            project_path,
            title_contains,
            ids,
            updated_at_gte,
            updated_at_gt,
            created_at_lt,
            updated_descending,
            settings_keys,
            include_messages,
            limit,
            slot,
        } => {
            ctx.slots.set_response(
                *slot,
                Some(IrResponse::from_encoded(
                    crate::conversation_header::list_encoded(
                        ctx.database,
                        ctx.transaction,
                        &crate::conversation_header::ListRequest {
                            project_path: project_path.clone(),
                            title_contains: title_contains.clone(),
                            ids: ids.clone(),
                            updated_at_gte: *updated_at_gte,
                            updated_at_gt: *updated_at_gt,
                            created_at_lt: *created_at_lt,
                            order: if *updated_descending {
                                crate::conversation_header::ListOrder::UpdatedDescending
                            } else {
                                crate::conversation_header::ListOrder::IdAscending
                            },
                            settings_keys: settings_keys.clone(),
                            include_messages: *include_messages,
                            limit: *limit,
                        },
                        &mut *ctx.deadline_elapsed,
                    )?,
                )),
            );
        }
        TransactionIrStep::ConversationSettingsUpdate {
            conversation_id,
            updates_json,
            replace,
            expected_settings_json,
            expected_revision,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::update_settings(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::SettingsUpdateRequest {
                    conversation_id: conversation_id.clone(),
                    updates_json: updates_json.clone(),
                    replace: *replace,
                    expected_settings_json: expected_settings_json.clone(),
                    expected_revision: *expected_revision,
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::ConversationMetadataUpdate {
            conversation_id,
            title,
            expected_title,
            updated_at_ms,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::conversation_header::update_metadata(
                ctx.database,
                ctx.transaction,
                &crate::conversation_header::MetadataUpdateRequest {
                    conversation_id: conversation_id.clone(),
                    title: title.clone(),
                    expected_title: expected_title.clone(),
                    updated_at_ms: *updated_at_ms,
                    committed_at_ms: *committed_at_ms,
                },
            )?));
        }
        TransactionIrStep::ScheduledCompactionAdmission {
            key,
            logical_key,
            conversation,
            turn,
            attempt,
            version,
            expected,
            worker,
        } => {
            let task = format!("conversation-attempt:{attempt}");
            crate::worker_job::require_conversation_publication_claim(
                ctx.database,
                ctx.transaction,
                attempt,
                &task,
                Some(worker),
                false,
                false,
            )?;
            if crate::turn::current_main_attempt_config(
                ctx.database,
                ctx.transaction,
                conversation,
                turn,
                attempt,
                &task,
                None,
            )?
            .is_none()
            {
                return Err(crate::semantic_executor::conflict_fence(
                    "Scheduled compaction needs the current running Turn",
                ));
            }
            let current = crate::versioned_document::get(
                ctx.database,
                ctx.transaction,
                key,
                tofu_contracts::scheduled_compaction::NAMESPACE,
                logical_key,
            )?
            .map(|bytes| {
                serde_json::from_slice::<serde_json::Value>(&bytes).map_err(io::Error::other)
            })
            .transpose()?;
            if current.as_ref().is_none_or(|row| {
                row["version"].as_u64() != Some(*version) || row.get("value") != Some(expected)
            }) {
                return Err(crate::semantic_executor::conflict_fence(
                    "Scheduled compaction marker changed",
                ));
            }
            if crate::versioned_document::scheduled_compaction_applying(
                ctx.database,
                ctx.transaction,
                expected,
            )? {
                return Err(crate::semantic_executor::conflict_fence(
                    "Scheduled compaction is already applying",
                ));
            }
        }
        TransactionIrStep::WorkingFactWorkerGuard {
            conversation,
            api_tenant,
            admission,
        } => {
            let task = admission.task_id();
            let claim = crate::worker_job::PublicationClaim::parse(Some(&admission.worker_claim))?;
            crate::worker_job::require_conversation_publication_claim(
                ctx.database,
                ctx.transaction,
                &admission.attempt_id,
                &task,
                claim.as_ref(),
                false,
                false,
            )?;
            let config = crate::turn::current_main_attempt_config(
                ctx.database,
                ctx.transaction,
                conversation,
                &admission.turn_id,
                &admission.attempt_id,
                &task,
                None,
            )?;
            let tenant = config
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|config| {
                    tofu_contracts::working_facts_records::attempt_tenant(
                        config,
                        ctx.transaction.owner_user_id(),
                        conversation,
                    )
                });
            if tenant != Some(api_tenant.as_deref()) {
                return Err(crate::semantic_executor::conflict_fence(
                    "Working facts require the current scope of the running attempt",
                ));
            }
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (conversations)"
            )));
        }
    }
    Ok(())
}
