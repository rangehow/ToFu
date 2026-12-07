//! Validation rules for conversation lifecycle, compaction archives, and worker admission guards.

use std::io;
use super::super::helpers::{invalid_input, validate_worker_job_slot};
use super::super::types::TransactionIrStep;
use super::ValidationState;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::ConversationCount { slot }
        | TransactionIrStep::CompactionArchiveList { slot, .. }
        | TransactionIrStep::CompactionArchiveGet { slot, .. }
        | TransactionIrStep::CompactionArchiveDeleteConversation { slot, .. }
        | TransactionIrStep::CompactionArchivePrune { slot, .. }
        => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
        }
        TransactionIrStep::CompactionArchiveCreate {
            archive_id,
            conversation_id,
            archive_scope,
            messages_json,
            summary,
            receipt_json,
            trigger,
            task_id,
            model,
            reason,
            created_at_ms,
            committed_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if archive_id.is_empty()
                || archive_id.chars().count() > 128
                || conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || archive_scope.chars().count() > 1024
                || *created_at_ms >= crate::compaction_archive::MAX_ARCHIVE_CREATED_AT_MS
                || summary.chars().count() > 200_000
                || receipt_json.len() > 32 * 1024
                || trigger.chars().count() > 32
                || task_id.chars().count() > 512
                || model.chars().count() > 256
                || reason.chars().count() > 500
                || *committed_at_ms == 0
                || !serde_json::from_slice::<serde_json::Value>(messages_json).is_ok_and(
                    |value| {
                        value.as_array().is_some_and(|items| {
                            items.iter().all(|item| {
                                item.as_object().is_some_and(|message| {
                                    !message.contains_key("_tofuArchivedMessageCodec")
                                        && !message
                                            .contains_key("_tofuStorageProjectionCodec")
                                })
                            })
                        })
                    },
                )
                || !serde_json::from_slice::<serde_json::Value>(receipt_json)
                    .is_ok_and(|value| value.is_object())
            {
                return Err(invalid_input("invalid compaction archive create step"));
            }
            ctx.archive_document_bytes = ctx.archive_document_bytes
                .checked_add(messages_json.len())
                .filter(|bytes| {
                    *bytes
                        <= crate::generated_tofudb_ir::MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES
                })
                .ok_or_else(|| {
                    invalid_input("compaction archive transaction exceeds its body bound")
                })?;
            ctx.literal_bytes = [
                archive_id.len(),
                conversation_id.len(),
                archive_scope.len(),
                summary.len(),
                receipt_json.len(),
                trigger.len(),
                task_id.len(),
                model.len(),
                reason.len(),
            ]
            .into_iter()
            .try_fold(ctx.literal_bytes, |bytes, value| bytes.checked_add(value))
            .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::CompactionArchiveUpdateSummary {
            archive_id,
            archive_scope,
            summary,
            receipt_json,
            post_messages_json,
            committed_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if archive_id.is_empty()
                || archive_id.chars().count() > 128
                || archive_scope.chars().count() > 1024
                || summary.chars().count() > 200_000
                || *committed_at_ms == 0
                || receipt_json.as_ref().is_some_and(|value| {
                    value.len() > 32 * 1024
                        || !serde_json::from_slice::<serde_json::Value>(value)
                            .is_ok_and(|value| value.is_object())
                })
                || post_messages_json.as_ref().is_some_and(|value| {
                    !serde_json::from_slice::<serde_json::Value>(value).is_ok_and(
                        |document| {
                            document.as_array().is_some_and(|items| {
                                items.iter().all(|item| {
                                    item.as_object().is_some_and(|message| {
                                        !message.contains_key("_tofuArchivedMessageCodec")
                                            && !message
                                                .contains_key("_tofuStorageProjectionCodec")
                                    })
                                })
                            })
                        },
                    )
                })
            {
                return Err(invalid_input("invalid compaction archive summary step"));
            }
            ctx.archive_document_bytes = ctx.archive_document_bytes
                .checked_add(post_messages_json.as_ref().map_or(0, Vec::len))
                .filter(|bytes| {
                    *bytes
                        <= crate::generated_tofudb_ir::MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES
                })
                .ok_or_else(|| {
                    invalid_input("compaction archive transaction exceeds its body bound")
                })?;
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(archive_id.len())
                .and_then(|bytes| bytes.checked_add(summary.len()))
                .and_then(|bytes| {
                    bytes.checked_add(receipt_json.as_ref().map_or(0, Vec::len))
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationPortableImport {
            payload,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized || *committed_at_ms == 0 {
                return Err(invalid_input("invalid passive import step"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx.literal_bytes.checked_add(payload.len()).ok_or_else(|| {
                invalid_input("Transaction IR literal byte count overflow")
            })?;
        }
        TransactionIrStep::ConversationCreate {
            conversation_id,
            title,
            settings_json,
            committed_at_ms,
            ..
        } => {
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || title.chars().count() > 500
                || *committed_at_ms == 0
                || !serde_json::from_slice::<serde_json::Value>(settings_json)
                    .is_ok_and(|value| value.is_object())
            {
                return Err(invalid_input("invalid conversation create step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(title.len()))
                .and_then(|bytes| bytes.checked_add(settings_json.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationDelete {
            conversation_id,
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
                || *deleted_at_ms == 0
            {
                return Err(invalid_input("invalid conversation delete step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationRestore {
            conversation_id,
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
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid conversation restore step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationPurge {
            conversation_id,
            purged_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || *purged_at_ms == 0
            {
                return Err(invalid_input("invalid conversation purge step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationTrashPrune {
            deleted_before_ms,
            maximum_conversations,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if *deleted_before_ms == 0
                || *maximum_conversations == 0
                || *maximum_conversations > 64
            {
                return Err(invalid_input("invalid conversation trash prune step"));
            }
        }
        TransactionIrStep::ConversationDiagnostic { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate()?;
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(request.conversation_id.len())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationGet {
            conversation_id,
            include_messages,
            message_window,
            before_sequence,
            anchor_turn_id,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || *message_window > 500
                || before_sequence.is_some() && *message_window == 0
                || !include_messages && (*message_window != 0 || before_sequence.is_some())
                || anchor_turn_id.as_ref().is_some_and(|anchor| {
                    !(1..=128).contains(&anchor.chars().count())
                        || *message_window == 0
                        || before_sequence.is_some()
                })
            {
                return Err(invalid_input("invalid conversation get step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(anchor_turn_id.as_ref().map_or(0, String::len))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationSettingsUpdate {
            conversation_id,
            updates_json,
            replace,
            expected_settings_json,
            committed_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            let updates_are_object =
                serde_json::from_slice::<serde_json::Value>(updates_json)
                    .is_ok_and(|value| value.is_object());
            let expected_is_object = expected_settings_json.as_ref().is_some_and(|value| {
                serde_json::from_slice::<serde_json::Value>(value)
                    .is_ok_and(|value| value.is_object())
            });
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || !updates_are_object
                || (*replace && !expected_is_object)
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid conversation settings update step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(updates_json.len()))
                .and_then(|bytes| {
                    bytes.checked_add(expected_settings_json.as_ref().map_or(0, Vec::len))
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationMetadataUpdate {
            conversation_id,
            title,
            expected_title,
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
                || title.is_none() && (updated_at_ms.is_none() || expected_title.is_some())
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid conversation metadata update step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .and_then(|bytes| bytes.checked_add(title.as_ref().map_or(0, String::len)))
                .and_then(|bytes| bytes.checked_add(expected_title.as_ref().map_or(0, String::len)))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ScheduledCompactionAdmission { worker, .. } => {
            if ctx.ir.operation != "record.put" {
                return Err(invalid_input("Invalid scheduled compaction admission"));
            }
            worker.validate()?;
        }
        TransactionIrStep::WorkingFactWorkerGuard { conversation, admission, .. } => {
            if ctx.ir.operation != "record.put"
                || conversation.is_empty()
                || conversation.chars().count() > 128
                || !admission.valid()
            {
                return Err(invalid_input("Invalid working-fact Worker admission"));
            }
        }
        TransactionIrStep::ConversationClone {
            source_conversation_id,
            destination_conversation_id,
            title,
            committed_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if source_conversation_id.is_empty()
                || source_conversation_id.chars().count() > 256
                || destination_conversation_id.is_empty()
                || destination_conversation_id.chars().count() > 256
                || source_conversation_id == destination_conversation_id
                || title.as_ref().is_some_and(|value| {
                    value.trim().is_empty() || value.chars().count() > 500
                })
                || *committed_at_ms == 0
            {
                return Err(invalid_input("invalid conversation clone step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(source_conversation_id.len())
                .and_then(|bytes| bytes.checked_add(destination_conversation_id.len()))
                .and_then(|bytes| bytes.checked_add(title.as_ref().map_or(0, String::len)))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationCatalogPage {
            folder_id,
            before_updated_at_ms,
            before_id,
            limit,
            settings_keys,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if *limit == 0
                || *limit > 1_000
                || folder_id
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.chars().count() > 512)
                || before_id.chars().count() > 256
                || before_updated_at_ms.is_none() && !before_id.is_empty()
                || settings_keys.as_ref().is_some_and(|keys| {
                    keys.len() > 64 || keys.iter().any(String::is_empty)
                })
            {
                return Err(invalid_input("invalid conversation catalog page step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(folder_id.as_ref().map_or(0, String::len))
                .and_then(|bytes| bytes.checked_add(before_id.len()))
                .and_then(|bytes| {
                    bytes.checked_add(
                        settings_keys
                            .as_ref()
                            .map_or(0, |keys| keys.iter().map(String::len).sum()),
                    )
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationList {
            project_path,
            title_contains,
            ids,
            settings_keys,
            limit,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if *limit > 10_000
                || project_path
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.chars().count() > 4_096)
                || title_contains
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.chars().count() > 512)
                || ids
                    .as_ref()
                    .is_some_and(|ids| ids.iter().any(String::is_empty))
                || settings_keys.as_ref().is_some_and(|keys| {
                    keys.len() > 64 || keys.iter().any(String::is_empty)
                })
            {
                return Err(invalid_input("invalid conversation list step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(project_path.as_ref().map_or(0, String::len))
                .and_then(|bytes| {
                    bytes.checked_add(title_contains.as_ref().map_or(0, String::len))
                })
                .and_then(|bytes| {
                    bytes.checked_add(
                        ids.as_ref()
                            .map_or(0, |ids| ids.iter().map(String::len).sum()),
                    )
                })
                .and_then(|bytes| {
                    bytes.checked_add(
                        settings_keys
                            .as_ref()
                            .map_or(0, |keys| keys.iter().map(String::len).sum()),
                    )
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationActivityDates {
            day_boundaries_ms,
            limit,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if !(2..=367).contains(&day_boundaries_ms.len())
                || day_boundaries_ms.windows(2).any(|pair| pair[0] >= pair[1])
                || !(1..=10_000).contains(limit)
            {
                return Err(invalid_input("invalid conversation activity-dates step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(day_boundaries_ms.len() * std::mem::size_of::<i64>())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ConversationTurnUsage {
            conversation_id,
            timestamp_gte,
            timestamp_lt,
            title_fallback_characters,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || timestamp_gte >= timestamp_lt
                || *title_fallback_characters > 256
            {
                return Err(invalid_input("invalid conversation turn-usage step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(conversation_id.len())
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        _ => unreachable!("step {step:?} dispatched to wrong validate domain (conversations)"),
    }
    let identity_bytes = match step {
        TransactionIrStep::ScheduledCompactionAdmission {
            logical_key, conversation, turn, attempt, expected, worker, ..
        } => {
            logical_key.len() + conversation.len() + turn.len() + attempt.len()
                + serde_json::to_vec(expected).map_err(io::Error::other)?.len()
                + worker.worker_id.len()
        }
        TransactionIrStep::WorkingFactWorkerGuard { conversation, api_tenant, admission } => {
            conversation.len()
                + api_tenant.as_ref().map_or(0, String::len)
                + serde_json::to_vec(admission).map_err(io::Error::other)?.len()
        }
        TransactionIrStep::CompactionArchiveList {
            conversation_id,
            archive_scope,
            limit,
            ..
        } => {
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || archive_scope.chars().count() > 1024
                || !(1..=1_000).contains(limit)
            {
                return Err(invalid_input("invalid compaction archive list step"));
            }
            conversation_id.len() + archive_scope.len()
        }
        TransactionIrStep::CompactionArchiveGet {
            conversation_id,
            archive_id,
            archive_scope,
            ..
        } => {
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || archive_id.is_empty()
                || archive_id.chars().count() > 128
                || archive_scope.chars().count() > 1024
            {
                return Err(invalid_input("invalid compaction archive get step"));
            }
            conversation_id.len() + archive_id.len() + archive_scope.len()
        }
        TransactionIrStep::CompactionArchiveDeleteConversation {
            conversation_id,
            archive_scope,
            ..
        } => {
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || archive_scope.chars().count() > 1024
            {
                return Err(invalid_input("invalid compaction archive delete step"));
            }
            conversation_id.len() + archive_scope.len()
        }
        TransactionIrStep::CompactionArchivePrune {
            conversation_id,
            archive_scope,
            keep,
            ..
        } => {
            if conversation_id.is_empty()
                || conversation_id.chars().count() > 256
                || archive_scope.chars().count() > 1024
                || !(1..=1_000).contains(keep)
            {
                return Err(invalid_input("invalid compaction archive prune step"));
            }
            conversation_id.len() + archive_scope.len()
        }
        _ => 0,
    };
    ctx.literal_bytes = ctx
        .literal_bytes
        .checked_add(identity_bytes)
        .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
    Ok(())
}
