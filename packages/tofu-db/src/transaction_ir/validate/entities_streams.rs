//! Validation rules for low-level entities, versioned documents, artifacts, and event streams.

use super::super::helpers::{invalid_input, referenced_slot, validate_attempt_fence};
use super::super::types::TransactionIrStep;
use super::ValidationState;
use crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;
use std::io;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::ArtifactCreate { slot, .. }
        | TransactionIrStep::ArtifactGet { slot, .. }
        | TransactionIrStep::ArtifactList { slot, .. }
        | TransactionIrStep::ArtifactDelete { slot, .. }
        | TransactionIrStep::ArtifactVersions { slot, .. }
        | TransactionIrStep::ArtifactLibrary { slot, .. }
        | TransactionIrStep::ArtifactPin { slot, .. }
        | TransactionIrStep::ToolResultArtifactPut { slot, .. }
        | TransactionIrStep::ToolResultArtifactRead { slot, .. }
        | TransactionIrStep::ToolResultArtifactSearch { slot, .. }
        | TransactionIrStep::ToolResultArtifactPrune { slot, .. }
        | TransactionIrStep::EntityRead { slot, .. }
        | TransactionIrStep::VersionedDocumentGet { slot, .. }
        | TransactionIrStep::HybridIndexSearch { slot, .. }
        | TransactionIrStep::VersionedDocumentList { slot, .. }
        | TransactionIrStep::VersionedDocumentDelete { slot, .. }
        | TransactionIrStep::IndexedStreamList { slot, .. }
        | TransactionIrStep::IndexedStreamInspectorSummary { slot, .. }
        | TransactionIrStep::IndexedStreamPrune { slot, .. }
        | TransactionIrStep::IndexedStreamBounds { slot, .. }
        | TransactionIrStep::IndexedStreamLatest { slot, .. } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
        }
        TransactionIrStep::VersionedDocumentPut {
            namespace,
            logical_key,
            value_json,
            updated_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(namespace.len())
                .and_then(|bytes| bytes.checked_add(logical_key.len()))
                .and_then(|bytes| bytes.checked_add(value_json.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            if *updated_at_ms == 0 {
                return Err(invalid_input("Transaction IR document timestamp is zero"));
            }
        }
        TransactionIrStep::VersionedDocumentRequireVersion { version, .. } => {
            if *version == 0 {
                return Err(invalid_input("Invalid document witness version"));
            }
        }
        TransactionIrStep::EntityPut {
            value, condition, ..
        } => {
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(value.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            if let Some(slot) = referenced_slot(*condition) {
                if !ctx.initialized_slots.get(slot).copied().unwrap_or(false) {
                    return Err(invalid_input(
                        "Transaction IR condition references an unread slot",
                    ));
                }
            }
        }
        TransactionIrStep::EntityRequireAbsent { .. } => {}
        TransactionIrStep::EntityDelete { condition, .. } => {
            if let Some(slot) = referenced_slot(*condition) {
                if !ctx.initialized_slots.get(slot).copied().unwrap_or(false) {
                    return Err(invalid_input(
                        "Transaction IR condition references an unread slot",
                    ));
                }
            }
        }
        TransactionIrStep::StreamAppend {
            expected_next_sequence,
            events,
            ..
        } => {
            if *expected_next_sequence == 0 || events.is_empty() {
                return Err(invalid_input("Transaction IR stream append is empty"));
            }
            ctx.literal_bytes = events.iter().try_fold(ctx.literal_bytes, |bytes, event| {
                bytes
                    .checked_add(event.encoded_len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))
            })?;
        }
        TransactionIrStep::IndexedStreamAppend {
            task_id,
            payload_json,
            created_at_ms,
            require_attempts_live,
            worker_claim,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if task_id.is_empty() || *created_at_ms <= 0 {
                return Err(invalid_input("invalid indexed stream append"));
            }
            validate_attempt_fence(require_attempts_live)?;
            if let Some(claim) = worker_claim {
                claim.validate()?;
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(claim.worker_id.len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(task_id.len())
                .and_then(|bytes| bytes.checked_add(payload_json.len()))
                .and_then(|bytes| {
                    require_attempts_live
                        .iter()
                        .try_fold(bytes, |total, id| total.checked_add(id.len()))
                })
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::IndexedStreamAppendBatch { items, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if items.is_empty() {
                return Err(invalid_input("Transaction IR event batch is invalid"));
            }
            for item in items {
                if item.task_id.is_empty() || item.created_at_ms <= 0 {
                    return Err(invalid_input("invalid indexed stream batch item"));
                }
                validate_attempt_fence(&item.require_attempts_live)?;
                if let Some(claim) = &item.worker_claim {
                    claim.validate()?;
                    ctx.literal_bytes = ctx
                        .literal_bytes
                        .checked_add(claim.worker_id.len())
                        .ok_or_else(|| {
                            invalid_input("Transaction IR literal byte count overflow")
                        })?;
                }
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(item.task_id.len())
                    .and_then(|bytes| bytes.checked_add(item.payload_json.len()))
                    .and_then(|bytes| {
                        item.require_attempts_live
                            .iter()
                            .try_fold(bytes, |total, id| total.checked_add(id.len()))
                    })
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong validate domain (entities_streams)"
            )));
        }
    }
    let identity_bytes = match step {
        TransactionIrStep::EntityRequireAbsent { key } => key.encoded().len(),
        TransactionIrStep::ArtifactCreate { request, .. } => {
            if request.artifact_id.is_empty()
                || request.artifact_id.chars().count() > 256
                || request.conv_id.is_empty()
                || request.conv_id.chars().count() > 512
                || request.task_id.chars().count() > 512
                || request.msg_id.chars().count() > 512
                || request.source.is_empty()
                || request.source.chars().count() > 256
                || !matches!(request.format.as_str(), "markdown" | "html" | "svg")
                || request.title.chars().count() > 300
                || request.parent_id.chars().count() > 256
                || !request.source_ref.is_object()
                || !request.meta.is_object()
            {
                return Err(invalid_input("invalid artifact create step"));
            }
            request.artifact_id.len()
                + request.conv_id.len()
                + request.task_id.len()
                + request.msg_id.len()
                + request.source.len()
                + request.format.len()
                + request.title.len()
                + request.parent_id.len()
        }
        TransactionIrStep::ArtifactGet { artifact_id, .. }
        | TransactionIrStep::ArtifactDelete { artifact_id, .. }
        | TransactionIrStep::ArtifactVersions { artifact_id, .. }
        | TransactionIrStep::ArtifactPin { artifact_id, .. } => {
            if artifact_id.is_empty() || artifact_id.chars().count() > 256 {
                return Err(invalid_input("invalid artifact identity step"));
            }
            artifact_id.len()
        }
        TransactionIrStep::ArtifactList {
            conversation_id, ..
        } => {
            if conversation_id.is_empty() || conversation_id.chars().count() > 512 {
                return Err(invalid_input("invalid artifact conversation step"));
            }
            conversation_id.len()
        }
        TransactionIrStep::ArtifactLibrary { limit, .. } => {
            if !(1..=200).contains(limit) {
                return Err(invalid_input("invalid artifact library step"));
            }
            0
        }
        TransactionIrStep::ToolResultArtifactPut {
            content,
            media_type,
            created_at_ms,
            expires_at_ms,
            ..
        } => {
            if content.len() > crate::generated_tofudb_ir::MAX_TOOL_RESULT_ARTIFACT_BYTES
                || media_type.chars().count() > 128
                || *created_at_ms == 0
                || *expires_at_ms <= *created_at_ms
                || expires_at_ms - created_at_ms
                    > crate::generated_tofudb_ir::MAX_TOOL_RESULT_TTL_MILLISECONDS
            {
                return Err(invalid_input("invalid tool-result put step"));
            }
            // Content is a separately bounded blob input rather than an
            // inline Transaction IR literal.
            media_type.len()
        }
        TransactionIrStep::ToolResultArtifactRead {
            artifact_ref,
            now_ms,
            offset,
            selector,
            limit,
            ..
        } => {
            crate::artifact::query::validate_input(offset, selector)?;
            if artifact_ref.is_empty()
                || artifact_ref.chars().count() > 96
                || *now_ms == 0
                || !(1..=crate::generated_tofudb_ir::MAX_TOOL_RESULT_RANGE_BYTES).contains(limit)
            {
                return Err(invalid_input("invalid tool-result read step"));
            }
            offset.to_string().len() + selector.len() + artifact_ref.len()
        }
        TransactionIrStep::ToolResultArtifactSearch {
            artifact_ref,
            query,
            now_ms,
            cursor,
            selector,
            limit,
            ..
        } => {
            crate::artifact::query::validate_input(cursor, selector)?;
            if artifact_ref.is_empty()
                || artifact_ref.chars().count() > 96
                || query.is_empty()
                || query.chars().count() > 200
                || *now_ms == 0
                || !(1..=20).contains(limit)
            {
                return Err(invalid_input("invalid tool-result search step"));
            }
            cursor.to_string().len() + selector.len() + artifact_ref.len() + query.len()
        }
        TransactionIrStep::ToolResultArtifactPrune { now_ms, limit, .. } => {
            if *now_ms == 0
                || !(1..=crate::generated_tofudb_ir::MAX_TOOL_RESULT_PRUNE_ROWS).contains(limit)
            {
                return Err(invalid_input("invalid tool-result prune step"));
            }
            0
        }
        TransactionIrStep::VersionedDocumentGet {
            namespace,
            logical_key,
            ..
        }
        | TransactionIrStep::VersionedDocumentRequireVersion {
            namespace,
            logical_key,
            ..
        } => namespace.len() + logical_key.len(),
        TransactionIrStep::HybridIndexSearch { request, .. } => request.validate()?,
        TransactionIrStep::VersionedDocumentDelete {
            namespace,
            logical_key,
            expected_value_json,
            ..
        } => namespace.len() + logical_key.len() + expected_value_json.as_ref().map_or(0, Vec::len),
        TransactionIrStep::VersionedDocumentList {
            namespace, limit, ..
        } => {
            if *limit == 0 || *limit > MAX_ENTITY_RANGE_ROWS {
                return Err(invalid_input("Transaction IR document page is unbounded"));
            }
            namespace.len()
        }
        TransactionIrStep::IndexedStreamList {
            task_id,
            limit,
            types,
            type_prefixes,
            payload_types,
            ..
        } => {
            if payload_types.as_ref().is_some_and(|values| {
                values.len() > 64
                    || values
                        .iter()
                        .any(|value| value.is_empty() || value.chars().count() > 128)
            }) {
                return Err(invalid_input(
                    "Transaction IR event payload selection is unbounded",
                ));
            }
            if *limit == 0
                || *limit > MAX_ENTITY_RANGE_ROWS
                || types.len() > 64
                || type_prefixes.len() > 16
                || types
                    .iter()
                    .any(|value| value.is_empty() || value.chars().count() > 128)
                || type_prefixes.iter().any(|value| {
                    value.is_empty()
                        || value.len() > 64
                        || !value.bytes().enumerate().all(|(index, byte)| {
                            byte.is_ascii_alphanumeric()
                                || byte == b'_'
                                || (index > 0 && matches!(byte, b'.' | b':' | b'-'))
                        })
                })
            {
                return Err(invalid_input("Transaction IR event page is unbounded"));
            }
            task_id.len()
                + types.iter().map(String::len).sum::<usize>()
                + type_prefixes.iter().map(String::len).sum::<usize>()
        }
        TransactionIrStep::IndexedStreamBounds { task_id, .. }
        | TransactionIrStep::IndexedStreamLatest { task_id, .. } => task_id.len(),
        TransactionIrStep::IndexedStreamInspectorSummary { root_task_ids, .. } => {
            if root_task_ids.is_empty()
                || root_task_ids
                    .iter()
                    .any(|task_id| task_id.is_empty() || task_id.chars().count() > 512)
            {
                return Err(invalid_input(
                    "Transaction IR inspector task roots are invalid",
                ));
            }
            root_task_ids.iter().map(String::len).sum()
        }
        TransactionIrStep::IndexedStreamPrune {
            created_before_ms,
            limit,
            ..
        } => {
            if *created_before_ms < 0 || *limit == 0 || *limit > 1_000 {
                return Err(invalid_input("Transaction IR event prune is unbounded"));
            }
            0
        }
        _ => 0,
    };
    ctx.literal_bytes = ctx
        .literal_bytes
        .checked_add(identity_bytes)
        .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
    Ok(())
}
