//! Execution arms for low-level entities, versioned documents, artifacts, and event streams.

use super::super::helpers::{condition_matches, execute_fenced_indexed_append, invalid_input};
use super::super::types::{IndexedStreamRetentionClass, TransactionIrStep};
use super::PrepareContext;
use serde_json::{json, Value};
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::ArtifactCreate { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::artifact::create(
                ctx.database,
                ctx.transaction,
                request.clone(),
            )?));
        }
        TransactionIrStep::ArtifactGet {
            artifact_id,
            include_content,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::artifact::get(
                ctx.database,
                ctx.transaction,
                artifact_id,
                *include_content,
            )?);
        }
        TransactionIrStep::ArtifactList {
            conversation_id,
            include_deleted,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::artifact::list(
                ctx.database,
                ctx.transaction,
                conversation_id,
                *include_deleted,
            )?));
        }
        TransactionIrStep::ArtifactDelete {
            artifact_id,
            deleted_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::artifact::delete(
                ctx.database,
                ctx.transaction,
                artifact_id,
                *deleted_at_ms,
            )?));
        }
        TransactionIrStep::ArtifactVersions { artifact_id, slot } => {
            ctx.slots[*slot] = Some(Some(crate::artifact::versions(
                ctx.database,
                ctx.transaction,
                artifact_id,
            )?));
        }
        TransactionIrStep::ArtifactLibrary { limit, slot } => {
            ctx.slots[*slot] = Some(Some(crate::artifact::library(
                ctx.database,
                ctx.transaction,
                *limit,
            )?));
        }
        TransactionIrStep::ArtifactPin {
            artifact_id,
            pinned,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::artifact::pin(
                ctx.database,
                ctx.transaction,
                artifact_id,
                *pinned,
            )?));
        }
        TransactionIrStep::ToolResultArtifactPut {
            content,
            media_type,
            created_at_ms,
            expires_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::artifact::tool_put(
                ctx.database,
                ctx.transaction,
                content,
                media_type,
                *created_at_ms,
                *expires_at_ms,
            )?));
        }
        TransactionIrStep::ToolResultArtifactRead {
            artifact_ref,
            now_ms,
            offset,
            selector,
            limit,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::artifact::tool_read(
                ctx.database,
                ctx.transaction,
                artifact_ref,
                *now_ms,
                offset,
                *limit,
                selector,
            )?);
        }
        TransactionIrStep::ToolResultArtifactSearch {
            artifact_ref,
            query,
            now_ms,
            cursor,
            selector,
            limit,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::artifact::tool_search(
                ctx.database,
                ctx.transaction,
                artifact_ref,
                query,
                *now_ms,
                cursor,
                *limit,
                selector,
            )?);
        }
        TransactionIrStep::ToolResultArtifactPrune {
            now_ms,
            limit,
            slot,
        } => {
            let progress =
                crate::artifact::tool_prune(ctx.database, ctx.transaction, *now_ms, *limit)?;
            ctx.slots[*slot] = Some(Some(
                serde_json::to_vec(&serde_json::json!({
                    "deleted": progress.deleted,
                    "hasMore": progress.has_more,
                }))
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "tool-result prune response cannot be encoded",
                    )
                })?,
            ));
        }
        TransactionIrStep::EntityRead { key, slot } => {
            ctx.slots[*slot] = Some(ctx.database.entity_get(ctx.transaction, key)?);
        }
        TransactionIrStep::EntityRequireAbsent { key } => {
            if ctx.database.entity_get(ctx.transaction, key)?.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Expected entity to be absent",
                ));
            }
        }
        TransactionIrStep::EntityPut {
            key,
            value,
            condition,
        } => {
            if condition_matches(*condition, ctx.slots)? {
                ctx.database
                    .entity_put(ctx.transaction, key.clone(), value.clone())?;
            }
        }
        TransactionIrStep::EntityDelete { key, condition } => {
            if condition_matches(*condition, ctx.slots)? {
                ctx.database.entity_delete(ctx.transaction, key.clone())?;
            }
        }
        TransactionIrStep::VersionedDocumentRequireVersion {
            key,
            namespace,
            logical_key,
            version,
        } => {
            let observed = ctx
                .database
                .entity_get(ctx.transaction, key)?
                .map(|stored| {
                    crate::versioned_document::stored_document_version(
                        &stored,
                        namespace,
                        logical_key,
                    )
                })
                .transpose()?;
            if observed != Some(*version) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Dispatch coordination binding changed",
                ));
            }
        }
        TransactionIrStep::VersionedDocumentGet {
            key,
            namespace,
            logical_key,
            slot,
        } => {
            ctx.slots.set_projection(
                *slot,
                crate::versioned_document::get_with_response_proof(
                    ctx.database,
                    ctx.transaction,
                    key,
                    namespace,
                    logical_key,
                )?,
            );
        }
        TransactionIrStep::VersionedDocumentList {
            start,
            include_value,
            end,
            namespace,
            limit,
            reverse,
            updated_at_gte,
            updated_at_lt,
            slot,
        } => {
            let projection = if *include_value {
                crate::versioned_document::list_direction_with_response_proof_in_updated_at_range(
                    ctx.database,
                    ctx.transaction,
                    start,
                    end,
                    namespace,
                    *limit,
                    *reverse,
                    *updated_at_gte,
                    *updated_at_lt,
                )?
            } else {
                crate::versioned_document::list_headers_direction_with_response_proof_in_updated_at_range(
                    ctx.database,
                    ctx.transaction,
                    start,
                    end,
                    namespace,
                    *limit,
                    *reverse,
                    *updated_at_gte,
                    *updated_at_lt,
                )?
            };
            ctx.slots.set_projection(*slot, Some(projection));
        }
        TransactionIrStep::VersionedDocumentPut {
            key,
            namespace,
            logical_key,
            value_json,
            expected_version,
            updated_at_ms,
            slot,
        } => {
            crate::swarm::guard_run_result_write(
                ctx.database,
                ctx.transaction,
                namespace,
                logical_key,
                Some(value_json),
            )?;
            if namespace == tofu_contracts::coordinator_report::head_namespace() {
                crate::coordinator_report_publication::note_read_acknowledgement(
                    ctx.database,
                    ctx.transaction,
                    key,
                    logical_key,
                    value_json,
                    *expected_version,
                )?;
            }
            let put_result = crate::versioned_document::put(
                ctx.database,
                ctx.transaction,
                crate::versioned_document::PutRequest {
                    key: key.clone(),
                    namespace: namespace.clone(),
                    logical_key: logical_key.clone(),
                    value_json: value_json.clone(),
                    expected_version: *expected_version,
                    updated_at_ms: *updated_at_ms,
                },
            )?;
            if namespace == crate::hybrid_index::OWNER_MEMORY_NAMESPACE {
                crate::hybrid_index::sync_owner_memory_put(
                    ctx.database,
                    ctx.transaction,
                    ctx.transaction.owner_user_id(),
                    logical_key,
                    value_json,
                    *updated_at_ms,
                )?;
            }
            ctx.slots[*slot] = Some(Some(put_result));
        }
        TransactionIrStep::VersionedDocumentDelete {
            key,
            namespace,
            logical_key,
            expected_version,
            expected_value_json,
            slot,
        } => {
            crate::swarm::guard_run_result_write(
                ctx.database,
                ctx.transaction,
                namespace,
                logical_key,
                None,
            )?;
            let delete_result = crate::versioned_document::delete_matching(
                ctx.database,
                ctx.transaction,
                key.clone(),
                namespace,
                logical_key,
                *expected_version,
                expected_value_json.as_deref(),
            )?;
            if namespace == crate::hybrid_index::OWNER_MEMORY_NAMESPACE {
                crate::hybrid_index::sync_owner_memory_delete(
                    ctx.database,
                    ctx.transaction,
                    ctx.transaction.owner_user_id(),
                    logical_key,
                )?;
            }
            ctx.slots[*slot] = Some(Some(delete_result));
        }
        TransactionIrStep::HybridIndexSearch { request, slot } => {
            let response = crate::hybrid_index::execute_search_rpc(
                ctx.database,
                ctx.transaction,
                ctx.transaction.owner_user_id(),
                request,
            )?;
            ctx.slots[*slot] = Some(Some(response));
        }
        TransactionIrStep::StreamAppend {
            key,
            expected_next_sequence,
            events,
        } => {
            ctx.database.stream_append(
                ctx.transaction,
                key.clone(),
                *expected_next_sequence,
                events.clone(),
            )?;
        }
        TransactionIrStep::IndexedStreamAppend {
            task_id,
            application_sequence,
            event_type,
            payload_json,
            created_at_ms,
            require_attempts_live,
            worker_claim,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(execute_fenced_indexed_append(
                ctx.database,
                ctx.transaction,
                &crate::indexed_stream::AppendRequest {
                    task_id: task_id.clone(),
                    application_sequence: *application_sequence,
                    event_type: event_type.clone(),
                    payload_json: payload_json.clone(),
                    created_at_ms: *created_at_ms,
                },
                require_attempts_live,
                worker_claim.as_ref(),
            )?));
        }
        TransactionIrStep::IndexedStreamAppendBatch { items, slot } => {
            let mut fenced = items.iter().any(|item| {
                !item.require_attempts_live.is_empty()
                    || item.task_id.starts_with("conversation-attempt:")
                    || crate::orchestration::text_role::is_task_id(&item.task_id)
                    || item.worker_claim.is_some()
            });
            if !fenced {
                for item in items {
                    if crate::task_result::worker_root_for_task(
                        ctx.database,
                        ctx.transaction,
                        &item.task_id,
                    )?
                    .is_some()
                    {
                        fenced = true;
                        break;
                    }
                }
            }
            if fenced {
                // Fenced items need a per-row verdict, so run the same
                // single-append path per item and rebuild the aggregate
                // response shape of `indexed_stream::append_batch`.
                let mut results = Vec::with_capacity(items.len());
                let mut inserted = 0_usize;
                let mut rejected = 0_usize;
                for item in items {
                    let encoded = execute_fenced_indexed_append(
                        ctx.database,
                        ctx.transaction,
                        &crate::indexed_stream::AppendRequest {
                            task_id: item.task_id.clone(),
                            application_sequence: item.application_sequence,
                            event_type: item.event_type.clone(),
                            payload_json: item.payload_json.clone(),
                            created_at_ms: item.created_at_ms,
                        },
                        &item.require_attempts_live,
                        item.worker_claim.as_ref(),
                    )?;
                    let result: Value = serde_json::from_slice(&encoded)
                        .map_err(|_| invalid_input("indexed event append result is invalid"))?;
                    inserted += usize::from(result["inserted"] == true);
                    rejected += usize::from(result.get("rejected").is_some());
                    results.push(result);
                }
                ctx.slots[*slot] = Some(Some(
                    serde_json::to_vec(&json!({
                        "results": results,
                        "inserted": inserted,
                        "deduplicated": items.len() - inserted - rejected,
                        "rejected": rejected,
                    }))
                    .map_err(|_| invalid_input("indexed event batch projection failed"))?,
                ));
            } else {
                let requests = items
                    .iter()
                    .map(|item| crate::indexed_stream::AppendRequest {
                        task_id: item.task_id.clone(),
                        application_sequence: item.application_sequence,
                        event_type: item.event_type.clone(),
                        payload_json: item.payload_json.clone(),
                        created_at_ms: item.created_at_ms,
                    })
                    .collect::<Vec<_>>();
                ctx.slots[*slot] = Some(Some(crate::indexed_stream::append_batch(
                    ctx.database,
                    ctx.transaction,
                    &requests,
                )?));
            }
        }
        TransactionIrStep::IndexedStreamList {
            task_id,
            after_sequence,
            limit,
            types,
            type_prefixes,
            payload_types,
            inspector_projection,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::indexed_stream::list(
                ctx.database,
                ctx.transaction,
                &crate::indexed_stream::ListRequest {
                    task_id: task_id.clone(),
                    after_sequence: *after_sequence,
                    limit: *limit,
                    types: types.clone(),
                    type_prefixes: type_prefixes.clone(),
                    payload_types: payload_types.clone(),
                    inspector_projection: *inspector_projection,
                },
            )?));
        }
        TransactionIrStep::IndexedStreamBounds {
            task_id,
            include_read_guard,
            types,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::indexed_stream::bounds(
                ctx.database,
                ctx.transaction,
                task_id,
                *include_read_guard,
                types.as_deref(),
            )?));
        }
        TransactionIrStep::IndexedStreamInspectorSummary {
            root_task_ids,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::indexed_stream::inspector_summary(
                ctx.database,
                ctx.transaction,
                root_task_ids,
            )?));
        }
        TransactionIrStep::IndexedStreamPrune {
            created_before_ms,
            limit,
            retention_class,
            slot,
        } => {
            let retention_class = match retention_class {
                IndexedStreamRetentionClass::Streaming => {
                    crate::indexed_stream::RetentionClass::Streaming
                }
                IndexedStreamRetentionClass::Structural => {
                    crate::indexed_stream::RetentionClass::Structural
                }
            };
            let _retention =
                crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_RETENTION_PRUNE);
            ctx.slots[*slot] = Some(Some(crate::indexed_stream::prune(
                ctx.database,
                ctx.transaction,
                &crate::indexed_stream::PruneRequest {
                    created_before_ms: *created_before_ms,
                    limit: *limit,
                    retention_class,
                    // A mutating IR always carries command effects
                    // (`TransactionIr::validate` rejects every other
                    // shape), so `committed_at_ms` is the compiling
                    // request's wall-clock now and the sweep ceiling can
                    // never run ahead of the retained entries. The
                    // fallback only preserves the pre-watermark behavior
                    // for an effect-free execution (defense in depth).
                    now_unix_ms: ctx
                        .ir
                        .command_effects
                        .as_ref()
                        .map(|effects| effects.committed_at_ms)
                        .unwrap_or(*created_before_ms as u64),
                },
                &*ctx.deadline_elapsed,
            )?));
        }
        TransactionIrStep::IndexedStreamLatest {
            task_id,
            metadata_only,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::indexed_stream::latest(
                ctx.database,
                ctx.transaction,
                task_id,
                *metadata_only,
            )?);
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (entities_streams)"
            )));
        }
    }
    Ok(())
}
