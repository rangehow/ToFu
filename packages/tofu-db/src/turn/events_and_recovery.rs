//! Turn events and recovery submodule.

use std::io;

use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_RETENTION_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_SYNC_REFERENCE_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_RECOVERY_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_SUPERSEDED_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_AGE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PAGE_BYTES;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PRUNE_ATTEMPTS_PER_TRANSACTION;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PRUNE_MATERIALIZED_BYTES;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PRUNE_ROWS_PER_TRANSACTION;
use crate::generated_tofudb_ir::MAX_CLEANUP_INDEX_SCAN_ROWS_PER_TRANSACTION;
use crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_RECOVERY_INDEX_ROWS_PER_OWNER;
use crate::generated_tofudb_ir::MAX_SYNC_PRUNE_ROWS_PER_TRANSACTION;
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_PERSISTED_BYTES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_HEAD_PATCHES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_INLINE_LIVE_BYTES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_PATCH_BYTES;
use crate::generated_tofudb_ir::TURN_LANE_LIVE_ATTEMPT_NAMESPACE;

use super::attempts::{
    compact_timing_trace, json_truthy, load_attempt_for_update, load_current_turn_for_attempt,
    load_current_turn_header_for_attempt, public_attempt, store_attempt_document,
    store_attempt_document_with_verified_lane,
};
use super::keys_and_indexes::{
    after_key, append_attempt_event, attempt_event_head_key, attempt_event_key,
    attempt_event_prefix, attempt_event_retention_index_key, attempt_event_retention_index_value,
    attempt_is_live, attempt_superseded_index_key, attempt_sync_reference_key,
    attempt_sync_reference_prefix, attempt_turn_count_key, conflict,
    conversation_sync_age_index_key, conversation_sync_event_key, decode_superseded_index_key,
    decode_turn_value, decode_u64, directory_entry_text, encode_updated_index_value,
    index_locator_json_matches, invalid_data, invalid_input, load_attempt_turn_directory,
    projection_patch, put_lane_compaction_index, put_legacy_recovery_index, recovery_index_key,
    recovery_index_value, remove_directory_entry_indexes, store_attempt_turn_directory,
    store_changed_lane_turn, sync_age_index_value, terminal_attempt_settled_at, turn_key,
    turn_logical_key, updated_index_key, AttemptEventAppend, ATTEMPT_EVENT_DOCUMENT_IDENTITY,
    DOCUMENT_IDENTITY, INDEX_PAGE_ROWS, SYNC_DOCUMENT_IDENTITY,
};
use super::mutations::{guidance_receipts, preserve_guidance_answers};
use super::projection::{
    encode_response, fold_projection_initiator, materialize_event_projection, materialize_turn,
    projection_head_from_document, projection_head_id, projection_head_value,
    retire_event_projection_head, retire_projection_head, store_projection_checkpoint,
    store_projection_head_patch, take_reusable_projection, AdjacentEventProjection,
    LoadedAttemptForUpdate, LoadedTurnForAttempt, ProjectionHeadDescriptor,
};
use super::{
    dispatchable_index, effect_interruption, event_retirement, execution_frame, metadata_summary,
    projection_residency, recovery_index, sync_attempt_reference, text_tail, typed_conflict,
    CleanupRequest, EventPruneRequest, EventRecordRequest, RecoverRequest, SyncPruneRequest,
    TurnConflictKind,
};

/// The generic record read joins worker entry's OCC witness, including when
/// the record is absent. A concurrently committed Stop cannot slip past it.
pub(super) fn pending_stop_matches(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation: &str,
    request_started_ms: Option<&Value>,
    now_ms: u64,
) -> io::Result<bool> {
    // Keep the persisted format aligned with tofu-conversation-sync's broker_state.
    const NAMESPACE: &str = "conversation.pending_abort.v1";
    const TTL_SECONDS: f64 = 300.0;
    let Some(request_started_ms) = request_started_ms
        .and_then(Value::as_f64)
        .filter(|started| *started > 0.0)
    else {
        return Ok(false);
    };
    let owner = transaction.owner_user_id();
    let logical_key = format!("{owner}:{:x}", Sha256::digest(conversation.as_bytes()));
    let key = crate::versioned_document::record_key(
        transaction.tenant_id(),
        owner,
        NAMESPACE,
        &logical_key,
    )?;
    let Some(bytes) =
        crate::versioned_document::get_value(database, transaction, &key, NAMESPACE, &logical_key)?
    else {
        return Ok(false);
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid_data("Conversation Stop fence is malformed"))?;
    let stopped_at = value["occurredAt"]
        .as_f64()
        .filter(|_| value["owner"] == owner && value["conversationId"] == conversation)
        .ok_or_else(|| invalid_data("Conversation Stop fence is malformed"))?;
    Ok(stopped_at * 1000.0 >= request_started_ms
        && now_ms as f64 / 1000.0 - stopped_at <= TTL_SECONDS)
}

fn merge_terminal_client_trace(
    projection: &mut Map<String, Value>,
    attempt: &Map<String, Value>,
    task_id: &str,
) -> io::Result<()> {
    let mut merged = projection
        .get("timingTrace")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let receipt_trace = attempt
        .get("_timingTrace")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let receipt_task_id = receipt_trace
        .get("taskId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if receipt_task_id.is_empty() || receipt_task_id == task_id {
        if let Some(observations) = receipt_trace.get("clientObservations") {
            merged.insert(
                "clientObservations".to_owned(),
                observations
                    .as_array()
                    .cloned()
                    .map_or_else(|| Value::Array(Vec::new()), Value::Array),
            );
            match receipt_trace
                .get("clientObservationDroppedCount")
                .and_then(Value::as_u64)
            {
                Some(count) if count > 0 => {
                    merged.insert(
                        "clientObservationDroppedCount".to_owned(),
                        Value::from(count),
                    );
                }
                _ => {
                    merged.remove("clientObservationDroppedCount");
                }
            }
        }
    }
    if merged.is_empty() {
        projection.remove("timingTrace");
    } else {
        merged.insert("version".to_owned(), Value::from(1));
        merged.insert(
            "taskId".to_owned(),
            Value::String(task_id.chars().take(256).collect()),
        );
        projection.insert(
            "timingTrace".to_owned(),
            Value::Object(compact_timing_trace(&merged)?),
        );
    }
    Ok(())
}

// Native subset of _model_continuation.settle_continuation. Validation and
// negative settlement outcomes are unchanged; a valid candidate is handed to
// the durable checkpoint path whose ordinal-frontier CAS is atomic with the
// settlement transaction. A stored value is acknowledged only after the
// frontier admits it.
pub(super) fn terminal_continuation_candidate<'a>(
    status: &str,
    candidate: &'a Value,
    turn_id: &str,
    projection: &Map<String, Value>,
) -> Result<&'a Map<String, Value>, &'a str> {
    if status != "completed" {
        return Err("not_completed");
    }
    let Some(candidate) = candidate.as_object() else {
        return Err("unavailable");
    };
    let Some(value) = candidate.get("projection") else {
        return Err(match candidate.get("status").and_then(Value::as_str) {
            Some("stored") => "unavailable",
            Some(reason) if reason.chars().count() <= 64 => reason,
            _ => "invalid",
        });
    };
    let valid = value.as_object().is_some_and(|value| {
        let messages_valid =
            value
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|messages| {
                    !messages.is_empty()
                        && messages.len() <= 16_384
                        && messages.iter().all(Value::is_object)
                        && messages
                            .last()
                            .and_then(|message| message.get("role"))
                            .and_then(Value::as_str)
                            == Some("assistant")
                });
        let turns_valid = value
            .get("turns")
            .and_then(Value::as_array)
            .is_some_and(|turns| {
                !turns.is_empty()
                    && turns.len() <= 4_096
                    && turns.iter().all(|witness| {
                        witness.as_array().is_some_and(|witness| {
                            witness.len() == 2
                                && witness[0]
                                    .as_str()
                                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
                                && witness[1].as_str().is_some_and(|digest| {
                                    digest.len() == 64
                                        && digest.bytes().all(|byte| {
                                            byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                                        })
                                })
                        })
                    })
            });
        messages_valid && turns_valid
    });
    struct EncodingBudget(usize);
    impl io::Write for EncodingBudget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.0 {
                return Err(io::Error::other("continuation exceeds encoding budget"));
            }
            self.0 -= bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    if !valid || serde_json::to_writer(EncodingBudget(8 * 1024 * 1024), value).is_err() {
        return Err("invalid_or_over_budget");
    }
    // `valid` above proves the shape (non-empty turns of 2-element witness
    // arrays inside one object); keep the lookups non-panicking so a future
    // validation edit fails closed instead of unwinding the commit path.
    let Some(witness) = value["turns"].as_array().and_then(|turns| turns.last()) else {
        return Err("invalid_or_over_budget");
    };
    if witness.get(0).and_then(Value::as_str) != Some(turn_id)
        || candidate.get("content").unwrap_or(&Value::Null)
            != projection.get("content").unwrap_or(&Value::Null)
    {
        return Err("authority_changed");
    }
    value.as_object().ok_or("invalid_or_over_budget")
}

// Compact storage must never hide a live projection which cannot be settled.
// Count the materialized envelope, not the _projectionHead descriptor. Reserve
// one admitted terminal request plus bounded merged trace and scalar growth;
// unusually large restart anchors are measured rather than assumed small.
pub(super) fn validate_settleable_turn_size(
    turn: &Map<String, Value>,
    projection: &Map<String, Value>,
    projection_bytes: usize,
    terminal: bool,
    recovery_bytes: Option<usize>,
) -> io::Result<()> {
    let envelope: std::collections::BTreeMap<&str, &Value> = turn
        .iter()
        .filter(|(key, _)| key.as_str() != "projection" && key.as_str() != "_projectionHead")
        .map(|(key, value)| (key.as_str(), value))
        .collect();
    let envelope_bytes = serde_json::to_vec(&envelope)
        .map_err(|_| invalid_data("Turn envelope cannot be encoded"))?
        .len();
    let materialized_bytes = envelope_bytes
        .saturating_add(b",\"projection\":".len())
        .saturating_add(projection_bytes);
    let limit = crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES;
    let mut reserve = 0;
    if !terminal {
        reserve = MAX_LEGACY_DOCUMENT_BYTES + MAX_TIMING_TRACE_PERSISTED_BYTES + 1024;
        // Avoid rescanning the tool history on normal small streaming revisions.
        // A restart anchor can duplicate part of that history but not more than
        // the projection plus its bounded envelope. Inspect it near the ceiling.
        if materialized_bytes
            .saturating_add(projection_bytes)
            .saturating_add(reserve)
            > limit
        {
            let recovery_bytes = match recovery_bytes {
                Some(bytes) => bytes,
                None => serde_json::to_vec(&restart_settlement(projection))
                    .map_err(|_| invalid_data("Turn recovery settlement cannot be encoded"))?
                    .len(),
            };
            reserve = reserve.max(recovery_bytes.saturating_add(1024));
        }
    }
    if materialized_bytes.saturating_add(reserve) > limit {
        return Err(crate::resource_exhaustion::domain_bound(
            "Turn reconstructed state exceeds its settleable snapshot budget",
        ));
    }
    Ok(())
}

/// Reuse the byte witness of the frozen projection. Only legacy slim frames
/// without a text-head witness use the historical two-field evidence encoding.
pub(super) fn event_projection_evidence_bytes(
    request: &EventRecordRequest,
    text_projection_bytes: Option<usize>,
    counted_projection_bytes: usize,
) -> io::Result<usize> {
    if let Some(bytes) = text_projection_bytes {
        return Ok(bytes);
    }
    if request.slim && !request.terminal && request.projection_patch.is_none() {
        return serde_json::to_vec(&json!({
            "content": request.content,
            "thinking": request.thinking,
        }))
        .map(|bytes| bytes.len())
        .map_err(|_| invalid_data("Turn projection cannot be encoded"));
    }
    Ok(counted_projection_bytes)
}

/// Resolve the owner/current-attempt fence through the same transaction reads.
/// Execution frames reuse this boundary only while their attempt stays running.
#[cfg(test)]
pub(super) fn load_event_record_state(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    materialize_projection: bool,
) -> io::Result<Option<(LoadedAttemptForUpdate, LoadedTurnForAttempt)>> {
    load_event_record_state_with_projection(
        database,
        transaction,
        request,
        materialize_projection,
        &mut None,
    )
}

fn load_event_record_state_with_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    materialize_projection: bool,
    preceding: &mut Option<AdjacentEventProjection>,
) -> io::Result<Option<(LoadedAttemptForUpdate, LoadedTurnForAttempt)>> {
    let Some(loaded_attempt) = load_attempt_for_update(database, transaction, &request.attempt_id)?
    else {
        return Ok(None);
    };
    let attempt_status = loaded_attempt
        .document
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt status is malformed"))?;
    if !matches!(attempt_status, "pending" | "running") {
        return Ok(None);
    }
    match request.event_payload.get("_requireUnboundAttempt") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) if request.terminal && request.status == "failed" => {
            if attempt_status != "pending"
                || loaded_attempt
                    .document
                    .get("taskId")
                    .and_then(Value::as_str)
                    != Some("")
                || loaded_attempt
                    .document
                    .get("_queueState")
                    .or_else(|| loaded_attempt.document.get("queueState"))
                    .is_some_and(|value| value.as_str() != Some(""))
            {
                return Ok(None);
            }
        }
        _ => return Err(invalid_input("Unbound fence requires a startup failure")),
    }
    // Flow-root fence, mirroring the SQL sidecar's `flow_root_attempt_id`
    // check: the declared root is only a hint — the immutable attempt config
    // must prove it, and a declared root must still be a live current
    // attempt in the same conversation. Ordinary chat declares no root and
    // pays no parent read.
    let attempt_flow_root = loaded_attempt
        .document
        .get("_config")
        .and_then(Value::as_object)
        .and_then(|config| config.get("flowRootAttemptId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if attempt_flow_root != request.flow_root_attempt_id {
        return Ok(None);
    }
    let mut starts_effect = false;
    for event in request
        .task_event
        .iter()
        .chain(request.preceding_task_events.iter())
    {
        starts_effect |=
            crate::worker_job::starts_tool_effect(&event.event_type, &event.payload_json)?;
    }
    if !attempt_flow_root.is_empty() {
        let parent_current_and_live =
            match load_attempt_for_update(database, transaction, attempt_flow_root)? {
                Some(parent) => {
                    crate::worker_job::require_conversation_publication_claim(
                        database,
                        transaction,
                        attempt_flow_root,
                        parent
                            .document
                            .get("taskId")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        request.worker_claim.as_ref(),
                        request.terminal && !starts_effect,
                        !starts_effect,
                    )?;
                    attempt_is_live(&parent.document)
                        && parent.conversation_id == loaded_attempt.conversation_id
                        && load_current_turn_for_attempt(
                            database,
                            transaction,
                            attempt_flow_root,
                            &parent.document,
                            &parent.conversation_id,
                        )?
                        .is_some()
                }
                None => false,
            };
        if !parent_current_and_live {
            return Ok(None);
        }
    }
    let Some(mut loaded_turn) = load_current_turn_header_for_attempt(
        database,
        transaction,
        &request.attempt_id,
        &loaded_attempt.document,
        &loaded_attempt.conversation_id,
    )?
    else {
        return Ok(None);
    };
    if materialize_projection {
        materialize_event_projection(database, transaction, &mut loaded_turn, preceding)?;
    }
    let stored_task_id = loaded_attempt
        .document
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt task identity is malformed"))?;
    let starts_attempt = !request.terminal && attempt_status == "pending";
    if starts_attempt && (stored_task_id.is_empty() || stored_task_id != request.task_id) {
        return Ok(None);
    }

    if request.steer_delivery.is_some()
        && (request.worker_claim.is_none()
            || request.terminal
            || request.slim
            || request.status != "running"
            || attempt_status != "running"
            || loaded_turn.document.get("status").and_then(Value::as_str) != Some("running")
            || loaded_turn.document.get("laneId").and_then(Value::as_str) != Some("main")
            || !attempt_flow_root.is_empty()
            || stored_task_id != format!("conversation-attempt:{}", request.attempt_id)
            || stored_task_id != request.task_id
            || request.event_type != "projection_updated"
            || request
                .task_event
                .as_ref()
                .is_none_or(|event| event.event_type != "round_end"))
    {
        return Err(conflict(
            "Steer delivery requires its live main-lane Worker",
        ));
    }
    if attempt_flow_root.is_empty() {
        crate::worker_job::require_conversation_publication_claim(
            database,
            transaction,
            &request.attempt_id,
            stored_task_id,
            request.worker_claim.as_ref(),
            request.terminal && !starts_effect,
            !starts_effect && request.steer_delivery.is_none(),
        )?;
    }

    Ok(Some((loaded_attempt, loaded_turn)))
}

pub(crate) fn event_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
) -> io::Result<Vec<u8>> {
    event_record_mode(database, transaction, request, true)
}

pub(crate) fn event_record_adjacent(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    preceding: &mut Option<AdjacentEventProjection>,
) -> io::Result<Vec<u8>> {
    event_record_with_projection(database, transaction, request, true, Some(preceding))
}

pub(super) fn event_record_mode(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    allow_frame_witness: bool,
) -> io::Result<Vec<u8>> {
    event_record_with_projection(database, transaction, request, allow_frame_witness, None)
}

fn patch_mutates_steer_injects(patch: &Map<String, Value>) -> bool {
    patch
        .get("operations")
        .and_then(Value::as_array)
        .is_some_and(|operations| {
            operations.iter().any(|operation| {
                let Some(path) = operation.get("path").and_then(Value::as_array) else {
                    return false;
                };
                (path.first().and_then(Value::as_str) == Some("_userSteerInjects"))
                    || (path.is_empty()
                        && operation
                            .get("value")
                            .and_then(Value::as_object)
                            .is_some_and(|value| value.contains_key("_userSteerInjects")))
            })
        })
}

/// Returns `true` when `request.projection_patch` has `baseRevision < previous_revision`
/// strictly because concurrent external `turn.steer.commit` updates appended to
/// `_userSteerInjects` on this live Turn while `request`'s task events are fresh
/// (not yet persisted in `indexed_stream`, preserving lost-ACK `TurnProjectionStale`
/// detection).
fn can_rebase_steer_stale_patch(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    patch: &Map<String, Value>,
    previous_revision: u64,
    previous_projection: &Map<String, Value>,
) -> io::Result<bool> {
    let Some(patch_base) = patch.get("baseRevision").and_then(Value::as_u64) else {
        return Ok(false);
    };
    let Some(patch_target) = patch.get("targetRevision").and_then(Value::as_u64) else {
        return Ok(false);
    };
    if patch_base >= previous_revision || patch_base.checked_add(1) != Some(patch_target) {
        return Ok(false);
    }
    if patch_mutates_steer_injects(patch) {
        return Ok(false);
    }
    let steer_count = previous_projection
        .get("_userSteerInjects")
        .and_then(Value::as_array)
        .map_or(0_u64, |records| records.len() as u64);
    if steer_count == 0 || previous_revision.saturating_sub(patch_base) > steer_count {
        return Ok(false);
    }
    let mut has_task_event = false;
    for item in request
        .preceding_task_events
        .iter()
        .chain(request.task_event.iter())
    {
        has_task_event = true;
        if crate::indexed_stream::sequence_exists(
            database,
            transaction,
            &item.task_id,
            item.application_sequence,
        )? {
            return Ok(false);
        }
    }
    Ok(has_task_event)
}

fn event_record_with_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    allow_frame_witness: bool,
    mut adjacent: Option<&mut Option<AdjacentEventProjection>>,
) -> io::Result<Vec<u8>> {
    // An error, refusal or different Turn consumes the old buffer. Only an
    // event that published its complete next projection can supply the next.
    let mut preceding = adjacent.as_mut().and_then(|slot| slot.take());
    if request.slim && request.projection_patch.is_some() {
        return Err(invalid_input(
            "Slim Turn events cannot carry a projection patch",
        ));
    }
    let text_append = if request.steer_delivery.is_some() {
        None
    } else {
        text_tail::classify(request)
    };
    let frame_candidate = allow_frame_witness
        && request.steer_delivery.is_none()
        && text_append.is_none()
        && execution_frame::classify_patch(request);
    let _load_stage =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TURN_EVENT_LOAD);
    let Some((loaded_attempt, mut loaded_turn)) = load_event_record_state_with_projection(
        database,
        transaction,
        request,
        text_append.is_none() && !frame_candidate,
        &mut preceding,
    )?
    else {
        return encode_response(&json!({"applied": false}));
    };
    let attempt_status = loaded_attempt
        .document
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt status is malformed"))?;
    let stored_task_id = loaded_attempt
        .document
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt task identity is malformed"))?;
    let starts_attempt = !request.terminal && attempt_status == "pending";

    let turn = &loaded_turn.document;
    let turn_id = turn
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn identity is malformed"))?
        .to_owned();
    let lane_id = turn
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn lane identity is malformed"))?
        .to_owned();
    let ordinal = turn
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn ordinal is malformed"))?;
    let previous_updated_at_ms = turn
        .get("updatedAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn update timestamp is malformed"))?;
    let previous_revision = turn
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    let next_revision = previous_revision
        .checked_add(1)
        .ok_or_else(|| invalid_data("turn projection revision overflow"))?;
    let patch_behind_live = request
        .projection_patch
        .as_ref()
        .and_then(|patch| patch.get("baseRevision").and_then(Value::as_u64))
        .is_some_and(|base| base < previous_revision);
    // Text and frame candidates defer materialization. Carry an already
    // reconstructed projection through them so their result stays reusable.
    let reused = if text_append.is_some() || frame_candidate {
        take_reusable_projection(database, &loaded_turn, &mut preceding)
    } else {
        None
    };
    let mut text_update = if patch_behind_live {
        None
    } else {
        match &text_append {
            Some(append) => text_tail::append(
                database,
                transaction,
                &loaded_turn,
                append,
                request,
                &loaded_attempt.conversation_id,
                &turn_id,
                reused.as_ref(),
            )?,
            None => None,
        }
    };
    let frame_update = if frame_candidate && !starts_attempt && !patch_behind_live {
        execution_frame::append_from_witness(
            database,
            transaction,
            &loaded_turn,
            request,
            &loaded_attempt.conversation_id,
            &turn_id,
        )?
    } else {
        None
    };
    // A fast path stored only its delta. The reusable projection advances by
    // exactly what that stored delta materializes to; a mismatch drops it.
    let mut fast_path_projection = None;
    let reused_bytes = reused.as_ref().map(|reused| reused.projection_bytes);
    let reconstructed = text_update
        .as_mut()
        .and_then(|update| update.reconstructed.take());
    match reused.map(|reused| reused.projection).or(reconstructed) {
        Some(mut projection) if text_update.is_some() => {
            if text_append
                .as_ref()
                .is_some_and(|append| append.apply_to(&mut projection))
            {
                fast_path_projection = Some(projection);
            }
        }
        Some(projection) if frame_update.is_some() => {
            fast_path_projection = request.projection_patch.as_ref().and_then(|patch| {
                crate::turn_projection_patch::apply_projection_patch_owned(projection, patch).ok()
            });
        }
        // The fast append helpers have finished borrowing the original loaded
        // document. Transfer the private reconstruction buffer instead of
        // copying the complete history into another Turn before one event.
        Some(projection) => {
            loaded_turn
                .document
                .insert("projection".into(), Value::Object(projection));
            loaded_turn.verified_stable_segments = None;
            loaded_turn.projection_bytes = reused_bytes;
        }
        None if (text_append.is_some() || frame_candidate)
            && text_update.is_none()
            && frame_update.is_none() =>
        {
            materialize_event_projection(database, transaction, &mut loaded_turn, &mut preceding)?;
        }
        None => {}
    }
    let mut verified_stable_segments = loaded_turn.verified_stable_segments.take();
    let previous_projection_bytes = loaded_turn.projection_bytes.take();
    // Exact encoded length of `next_projection`, advanced from that trusted
    // length through the repair and patch that produced it.
    let mut patched_projection_bytes = None;
    let mut turn = std::mem::take(&mut loaded_turn.document);
    let mut previous_projection = match turn.remove("projection") {
        Some(Value::Object(projection)) => projection,
        _ => Map::new(),
    };

    drop(_load_stage);
    let _projection_stage =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TURN_EVENT_PROJECTION);
    let (mut next_projection, mut replay_patch) = if text_update.is_some() || frame_update.is_some()
    {
        (
            Map::new(),
            request
                .projection_patch
                .clone()
                .ok_or_else(|| invalid_input("Turn text append requires a patch"))?,
        )
    } else if request.slim && request.projection_patch.is_none() {
        let mut next = previous_projection.clone();
        next.insert("content".to_owned(), Value::String(request.content.clone()));
        next.insert(
            "thinking".to_owned(),
            Value::String(request.thinking.clone()),
        );
        let patch = crate::turn_projection_patch::build_projection_patch(
            &previous_projection,
            &next,
            previous_revision,
            next_revision,
        )
        .map_err(|_| {
            crate::resource_exhaustion::domain_bound("Turn event patch exceeds its bound")
        })?;
        (next, patch)
    } else if let Some(raw_patch) = &request.projection_patch {
        let rebased_patch =
            if raw_patch.get("baseRevision").and_then(Value::as_u64) != Some(previous_revision) {
                if can_rebase_steer_stale_patch(
                    database,
                    transaction,
                    request,
                    raw_patch,
                    previous_revision,
                    &previous_projection,
                )? {
                    let mut cloned = raw_patch.clone();
                    cloned.insert("baseRevision".to_owned(), Value::from(previous_revision));
                    cloned.insert("targetRevision".to_owned(), Value::from(next_revision));
                    Some(cloned)
                } else {
                    return Err(typed_conflict(TurnConflictKind::ProjectionStale));
                }
            } else {
                None
            };
        let patch = rebased_patch.as_ref().unwrap_or(raw_patch);
        if patch.get("targetRevision").and_then(Value::as_u64) != Some(next_revision) {
            return Err(invalid_input(
                "Turn projection patch must advance exactly one revision",
            ));
        }
        // The producer explicitly attests that its patch targets the stable
        // segment view. Normalize under the revision lock, but publish a
        // replay patch from the exact committed wire document. Otherwise the
        // first segments[0] append cannot resolve, or reconnecting clients
        // miss the normalization repair.
        let repair = if request.projection_segments_stable {
            let (repair, proof) = execution_frame::normalization_for_patch(
                &previous_projection,
                previous_revision,
                turn.get("actor")
                    .and_then(Value::as_str)
                    .unwrap_or("assistant"),
                turn.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running"),
                verified_stable_segments.as_ref(),
            )?;
            verified_stable_segments = proof;
            repair
        } else {
            None
        };
        let patch_touches_initiator = patch
            .get("operations")
            .and_then(Value::as_array)
            .is_some_and(|operations| {
                operations.iter().any(|operation| {
                    let Some(path) = operation.get("path").and_then(Value::as_array) else {
                        return false;
                    };
                    (path.len() == 1 && path[0].as_str() == Some("initiator"))
                        || (path.is_empty()
                            && operation
                                .get("value")
                                .and_then(Value::as_object)
                                .is_some_and(|value| value.contains_key("initiator")))
                })
            });
        // The only later readers of the pre-event projection: a normalization
        // repair's replay diff, settlement's replay diff, receipt
        // preservation, legacy initiator folding, and store_event_projection
        // closing a text tail or writing an inline head. Otherwise the patch
        // consumes the stored projection instead of a copy of the whole Turn.
        let previous_needed = request.terminal
            || loaded_turn
                .projection_head
                .as_ref()
                .is_none_or(|head| head.text_tail.is_some())
            || !guidance_receipts(&previous_projection).is_empty()
            || tofu_contracts::turn_steer::has_committed_records(&previous_projection)
            || patch_touches_initiator
            || previous_projection.contains_key("initiator");
        // normalize_for_patch already compared these exact old trees; reuse
        // that result as well as its no-op proof instead of walking them twice.
        let replay_is_patch =
            !request.projection_segments_stable || verified_stable_segments.is_some();
        // An unattested whole-document replacement (the resident engine's
        // full projections carry content/thinking/toolRounds only) destroys
        // the segments the stored document and snapshot clients carry.
        // Field patches preserve them, so only a root replacement needs
        // renormalization below. Keep the exact wire document for its diff;
        // publishing the producer patch verbatim would strand live clients
        // on a segment-less projection that renders no thinking/tool blocks
        // until the next snapshot assembly.
        let replaces_document = patch
            .get("operations")
            .and_then(Value::as_array)
            .is_some_and(|operations| {
                operations.iter().any(|operation| {
                    operation.get("op").and_then(Value::as_str) == Some("set")
                        && operation
                            .get("path")
                            .and_then(Value::as_array)
                            .is_some_and(|path| path.is_empty())
                })
            });
        let wire_previous = if request.projection_segments_stable || !replaces_document {
            Map::new()
        } else {
            previous_projection.clone()
        };
        // The exact length follows the base the patch is applied to: the
        // committed projection, advanced through any normalization repair.
        let mut measured_base_bytes = previous_projection_bytes;
        let patch_base = match repair {
            Some(repair) => {
                let mut base = previous_projection.clone();
                measured_base_bytes = repair.apply_to_measured(&mut base, measured_base_bytes);
                base
            }
            None if previous_needed => previous_projection.clone(),
            None => std::mem::take(&mut previous_projection),
        };
        let next = match measured_base_bytes {
            Some(bytes) => {
                let (next, next_bytes) =
                    crate::turn_projection_patch::apply_projection_patch_owned_measured(
                        patch_base, bytes, patch,
                    )
                    .map_err(|_| invalid_input("Turn projection patch is invalid"))?;
                debug_assert!(next_bytes
                    .is_none_or(|bytes| Some(bytes)
                        == crate::turn_projection_patch::encoded_len(&next).ok()));
                patched_projection_bytes = next_bytes;
                next
            }
            None => crate::turn_projection_patch::apply_projection_patch_owned(patch_base, patch)
                .map_err(|_| invalid_input("Turn projection patch is invalid"))?,
        };
        if request.projection_segments_stable || !replaces_document {
            let replay = if replay_is_patch {
                patch.clone()
            } else {
                crate::turn_projection_patch::build_projection_patch(
                    &previous_projection,
                    &next,
                    previous_revision,
                    next_revision,
                )
                .map_err(|_| {
                    crate::resource_exhaustion::domain_bound("Turn repair patch exceeds its bound")
                })?
            };
            (next, replay)
        } else {
            // Normalize the applied projection through the shared segment
            // authority and publish the diff from the exact wire document,
            // so the stored projection and every replay carry the derived
            // segments (docs/contracts/CONVERSATION_SYNC_V3.md: normalization
            // must remain visible in the revision patch).
            let mut normalized = next;
            fold_projection_initiator(&mut normalized);
            crate::turn_projection_segments::normalize_unattested_projection_fields(
                &normalized,
                turn.get("actor")
                    .and_then(Value::as_str)
                    .unwrap_or("assistant"),
                &request.status,
            )
            .apply_to(&mut normalized);
            // The measured length described the pre-normalization document.
            patched_projection_bytes = None;
            let replay = crate::turn_projection_patch::build_projection_patch(
                &wire_previous,
                &normalized,
                previous_revision,
                next_revision,
            )
            .map_err(|_| {
                crate::resource_exhaustion::domain_bound("Turn normalized patch exceeds its bound")
            })?;
            (normalized, replay)
        }
    } else {
        let mut next = request.projection.as_object().cloned().unwrap_or_default();
        fold_projection_initiator(&mut next);
        let patch = crate::turn_projection_patch::build_projection_patch(
            &previous_projection,
            &next,
            previous_revision,
            next_revision,
        )
        .map_err(|_| {
            crate::resource_exhaustion::domain_bound("Turn event patch exceeds its bound")
        })?;
        (next, patch)
    };

    let folded_initiator = fold_projection_initiator(&mut next_projection);
    let preserved_guidance = preserve_guidance_answers(&previous_projection, &mut next_projection);
    let preserved_steers = tofu_contracts::turn_steer::preserve_omitted_records(
        &previous_projection,
        &mut next_projection,
    );
    if let Some(delivery) = &request.steer_delivery {
        tofu_contracts::turn_steer::confirm_records(
            &previous_projection,
            &mut next_projection,
            delivery,
        )
        .map_err(conflict)?;
    }
    if folded_initiator
        || preserved_guidance
        || preserved_steers
        || request.steer_delivery.is_some()
    {
        patched_projection_bytes = None;
        replay_patch = crate::turn_projection_patch::build_projection_patch(
            &previous_projection,
            &next_projection,
            previous_revision,
            next_revision,
        )
        .map_err(|_| invalid_data("Turn receipt preservation patch exceeds its bound"))?;
    }

    drop(_projection_stage);
    let _store_stage =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TURN_EVENT_STORE);
    let mut attempt = loaded_attempt.document.clone();
    // Measure an eligible materialized head once. The same actual field bytes
    // feed recovery, size admission and its published witness. Inline Turns
    // retain their original path until the physical owner promotes a head.
    let measured_frame = frame_candidate
        && text_update.is_none()
        && frame_update.is_none()
        && loaded_turn.projection_head.is_some();
    let frame_witness = if measured_frame {
        execution_frame::ProjectionWitness::mint_after_patch(
            &next_projection,
            next_revision,
            turn.get("actor")
                .and_then(Value::as_str)
                .unwrap_or("assistant"),
            &request.status,
            verified_stable_segments.as_ref(),
            &replay_patch,
        )?
    } else {
        None
    };
    let mut projection_bytes = 0;
    if !request.terminal {
        let created_at_ms = attempt
            .get("createdAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("attempt recovery timestamp is malformed"))?;
        // Exact encoded size of the complete next projection on every path:
        // the text tail and frame witnesses are verified against it whenever
        // the head is materialized.
        projection_bytes = match text_update
            .as_ref()
            .map(|u| u.projection_bytes)
            .or_else(|| frame_update.as_ref().map(|u| u.projection_bytes))
            .or_else(|| frame_witness.as_ref().map(|witness| witness.bytes()))
            .or(patched_projection_bytes)
        {
            Some(bytes) => bytes,
            None => crate::turn_projection_patch::encoded_len(&next_projection)
                .map_err(|_| invalid_data("turn projection cannot be encoded"))?,
        };
        put_legacy_recovery_index(
            database,
            transaction,
            created_at_ms,
            &attempt,
            projection_bytes,
        )?;
    }
    if starts_attempt {
        attempt.insert("status".to_owned(), Value::String("running".to_owned()));
        if attempt.get("startedAt").is_none_or(Value::is_null) {
            attempt.insert("startedAt".to_owned(), Value::from(request.now_ms));
        }
    }
    if request.terminal {
        merge_terminal_client_trace(&mut next_projection, &attempt, stored_task_id)?;
        // Seal repair: materialize settled tool blocks the segment list does
        // not cover yet, appended after the producer's segments so a
        // stable-attested patch keeps its numbering.
        super::projection::append_missing_tool_segments(&mut next_projection);
        // Resumable terminal states (`failed`, `interrupted`, `truncated`) keep
        // their full provider replay items and segment payloads intact so a
        // follow-up Continue/Resume attempt can replay losslessly; finalized
        // non-resumable states (`completed`, `superseded`, `cancelled`) slim
        // dead replay ciphertext, duplicated segment payloads, and verbose
        // `apiRounds` telemetry at commit time.
        if !matches!(
            request.status.as_str(),
            "failed" | "interrupted" | "truncated"
        ) {
            super::projection_slim::slim_terminal_projection(&mut next_projection);
        }
        replay_patch = match crate::turn_projection_patch::build_projection_patch(
            &previous_projection,
            &next_projection,
            previous_revision,
            next_revision,
        ) {
            Ok(patch) => patch,
            Err(_) => super::projection_slim::build_top_level_projection_patch(
                &previous_projection,
                &next_projection,
                previous_revision,
                next_revision,
            ),
        };
        attempt.insert("status".to_owned(), Value::String(request.status.clone()));
        if request.status == "superseded" {
            attempt.insert("supersededAt".to_owned(), Value::from(request.now_ms));
        }
        attempt.insert("error".to_owned(), Value::Object(request.error.clone()));
        attempt.insert(
            "_timingTrace".to_owned(),
            next_projection
                .get("timingTrace")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        attempt.insert("settledAt".to_owned(), Value::from(request.now_ms));
    }
    if starts_attempt || request.terminal {
        store_attempt_document_with_verified_lane(
            database,
            transaction,
            &request.attempt_id,
            &loaded_attempt,
            &attempt,
            request.now_ms,
            Some(&lane_id),
        )?;
    }
    if request.terminal && request.status == "superseded" {
        database.entity_put(
            transaction,
            attempt_superseded_index_key(
                transaction,
                request.now_ms,
                &loaded_attempt.conversation_id,
                &request.attempt_id,
            )?,
            Vec::new(),
        )?;
    }

    // All terminal trace mutations are complete. Freeze this private tree so
    // its serialized-byte witness remains valid through storage/publication.
    let next_projection = next_projection;
    turn.insert("projectionRevision".to_owned(), Value::from(next_revision));
    turn.insert("status".to_owned(), Value::String(request.status.clone()));
    turn.insert(
        "settlement".to_owned(),
        Value::Object(request.settlement.clone()),
    );
    turn.insert("updatedAt".to_owned(), Value::from(request.now_ms));
    if request.terminal {
        projection_bytes = crate::turn_projection_patch::encoded_len(&next_projection)
            .map_err(|_| invalid_data("Turn projection cannot be encoded"))?;
    }
    validate_settleable_turn_size(
        &turn,
        &next_projection,
        projection_bytes,
        request.terminal,
        frame_update
            .as_ref()
            .and_then(|update| update.recovery_bytes),
    )?;

    let mut next_projection_head = if let Some(update) = &text_update {
        Some(update.head.clone())
    } else if let Some(update) = &frame_update {
        Some(update.head.clone())
    } else {
        store_event_projection(
            database,
            transaction,
            request,
            &loaded_attempt.conversation_id,
            &turn_id,
            previous_revision,
            next_revision,
            loaded_turn.projection_head.as_ref(),
            &previous_projection,
            &next_projection,
            projection_bytes,
            &replay_patch,
        )?
    };
    if frame_candidate && text_update.is_none() && frame_update.is_none() {
        if let Some(head) = &mut next_projection_head {
            head.frame_witness = if measured_frame {
                frame_witness
            } else {
                execution_frame::ProjectionWitness::mint_after_patch(
                    &next_projection,
                    next_revision,
                    turn.get("actor")
                        .and_then(Value::as_str)
                        .unwrap_or("assistant"),
                    &request.status,
                    verified_stable_segments.as_ref(),
                    &replay_patch,
                )?
            };
        }
    }
    // Keep exactly one owned body. Inline/terminal storage takes that body;
    // compact heads retain it for publication and the next adjacent event.
    let mut retained_projection = Some(next_projection);
    if let Some(head) = &next_projection_head {
        turn.insert("projection".to_owned(), json!({}));
        turn.insert("_projectionHead".to_owned(), projection_head_value(head));
    } else {
        turn.insert(
            "projection".to_owned(),
            Value::Object(
                retained_projection
                    .take()
                    .ok_or_else(|| invalid_data("Turn projection ownership is missing"))?,
            ),
        );
        turn.remove("_projectionHead");
    }
    metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: loaded_turn.key.clone(),
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(&loaded_attempt.conversation_id, &turn_id),
            value_json: serde_json::to_vec(&turn)
                .map_err(|_| invalid_data("turn cannot be encoded"))?,
            expected_version: Some(loaded_turn.physical_version),
            updated_at_ms: request.now_ms,
        },
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let staged = database
        .entity_get(transaction, &loaded_turn.key)?
        .ok_or_else(|| invalid_data("staged turn document disappeared"))?;
    store_changed_lane_turn(
        database,
        transaction,
        &loaded_attempt.conversation_id,
        &lane_id,
        ordinal,
        staged,
    )?;
    put_lane_compaction_index(database, transaction, &turn)?;
    database.entity_delete(
        transaction,
        updated_index_key(
            transaction,
            &loaded_attempt.conversation_id,
            previous_updated_at_ms,
            &turn_id,
        )?,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(
            transaction,
            &loaded_attempt.conversation_id,
            request.now_ms,
            &turn_id,
        )?,
        encode_updated_index_value(&turn_id, next_revision)?,
    )?;
    if request.terminal {
        crate::search_dirty::mark_turn(
            database,
            transaction,
            &loaded_attempt.conversation_id,
            &turn_id,
            next_revision,
        )?;
    }

    drop(_store_stage);
    let _publish_stage =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TURN_EVENT_PUBLISH);
    crate::conversation_header::advance_for_turn_with_search_dirty(
        database,
        transaction,
        &loaded_attempt.conversation_id,
        request.now_ms,
        request.now_ms,
        false,
        request.terminal || starts_attempt,
    )?;
    let next_projection_bytes = projection_bytes;
    // Legacy terminal writes always materialize the settled projection and
    // expose that encoded size as durable event evidence.  Live slim frames
    // retain the compact two-text-field measurement.
    let projection_bytes = event_projection_evidence_bytes(
        request,
        text_update.as_ref().map(|update| update.projection_bytes),
        projection_bytes,
    )?;
    let publication_projection = retained_projection
        .as_ref()
        .or_else(|| turn.get("projection").and_then(Value::as_object))
        .ok_or_else(|| invalid_data("Turn publication projection is missing"))?;
    let response = publish_event_record(
        database,
        transaction,
        request,
        EventPublication {
            conversation_id: &loaded_attempt.conversation_id,
            turn: &turn,
            attempt: &attempt,
            projection: publication_projection,
            projection_bytes,
            replay_patch,
            starts_attempt,
        },
    )?;
    // A live head keeps the complete projection this event produced: the next
    // step of the same transaction takes it, otherwise the commit retains it.
    let next_projection = if text_update.is_some() || frame_update.is_some() {
        fast_path_projection
    } else {
        retained_projection
    };
    if let (Some(_), Some(projection)) = (&next_projection_head, next_projection) {
        let reusable = AdjacentEventProjection {
            key: loaded_turn.key,
            resident: projection_residency::ResidentProjection {
                header: turn,
                projection,
                projection_bytes: next_projection_bytes,
            },
        };
        match adjacent {
            Some(slot) => *slot = Some(reusable),
            None => reusable.publish_with(transaction),
        }
    }
    Ok(response)
}

// One physical checkpoint/patch-chain policy for ordinary events and frames.
// The caller supplies the exact materialized before/after states when needed;
// unchanged bounded head chains append their original replay patch only.
#[allow(clippy::too_many_arguments)]
pub(super) fn store_event_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    conversation_id: &str,
    turn_id: &str,
    previous_revision: u64,
    next_revision: u64,
    current_head: Option<&ProjectionHeadDescriptor>,
    previous_projection: &Map<String, Value>,
    next_projection: &Map<String, Value>,
    next_projection_bytes: usize,
    replay_patch: &Map<String, Value>,
) -> io::Result<Option<ProjectionHeadDescriptor>> {
    let replay_patch_bytes = serde_json::to_vec(replay_patch)
        .map_err(|_| invalid_data("Turn projection patch cannot be encoded"))?
        .len();
    Ok(if request.terminal {
        retire_event_projection_head(
            database,
            transaction,
            conversation_id,
            turn_id,
            current_head,
        )?;
        None
    } else if let Some(current) = current_head {
        // An open text tail joins the chain when both fit; otherwise the whole
        // head folds into a new checkpoint below.
        let closed = match &current.text_tail {
            Some(_) => text_tail::close_into_chain(
                database,
                transaction,
                conversation_id,
                turn_id,
                current,
                previous_projection,
                replay_patch_bytes,
                request.now_ms,
            )?,
            None => None,
        };
        let current = closed.as_ref().unwrap_or(current);
        let next_count = current
            .patch_count
            .checked_add(1)
            .ok_or_else(|| invalid_data("Turn projection patch count overflows"))?;
        let next_bytes = current
            .patch_bytes
            .checked_add(replay_patch_bytes)
            .ok_or_else(|| invalid_data("Turn projection patch bytes overflow"))?;
        if current.text_tail.is_none()
            && next_count <= MAX_TURN_PROJECTION_HEAD_PATCHES
            && next_bytes <= MAX_TURN_PROJECTION_PATCH_BYTES
        {
            let next_head = ProjectionHeadDescriptor {
                head_id: current.head_id.clone(),
                attempt_id: current.attempt_id.clone(),
                base_revision: current.base_revision,
                patch_count: next_count,
                patch_bytes: next_bytes,
                text_tail: None,
                frame_witness: None,
            };
            store_projection_head_patch(
                database,
                transaction,
                conversation_id,
                turn_id,
                &next_head,
                replay_patch,
                request.now_ms,
            )?;
            Some(next_head)
        } else {
            retire_event_projection_head(
                database,
                transaction,
                conversation_id,
                turn_id,
                Some(current),
            )?;
            let checkpoint_head = ProjectionHeadDescriptor {
                head_id: projection_head_id(&request.attempt_id, next_revision),
                attempt_id: request.attempt_id.clone(),
                base_revision: next_revision,
                patch_count: 0,
                patch_bytes: 0,
                text_tail: None,
                frame_witness: None,
            };
            store_projection_checkpoint(
                database,
                transaction,
                conversation_id,
                turn_id,
                &checkpoint_head,
                next_projection,
                request.now_ms,
            )?;
            Some(checkpoint_head)
        }
    } else {
        let previous_projection_bytes = serde_json::to_vec(&previous_projection)
            .map_err(|_| invalid_data("Turn projection cannot be encoded"))?
            .len();
        if previous_projection_bytes > MAX_TURN_PROJECTION_INLINE_LIVE_BYTES
            || next_projection_bytes > MAX_TURN_PROJECTION_INLINE_LIVE_BYTES
        {
            // A wire patch may exceed the compact-head chain budget. Fold
            // directly into a checkpoint at the new revision in that case;
            // never publish a head its reader would reject on the next read.
            let fold = replay_patch_bytes > MAX_TURN_PROJECTION_PATCH_BYTES;
            let base_revision = if fold {
                next_revision
            } else {
                previous_revision
            };
            let head = ProjectionHeadDescriptor {
                head_id: projection_head_id(&request.attempt_id, base_revision),
                attempt_id: request.attempt_id.clone(),
                base_revision,
                patch_count: if fold { 0 } else { 1 },
                patch_bytes: if fold { 0 } else { replay_patch_bytes },
                text_tail: None,
                frame_witness: None,
            };
            store_projection_checkpoint(
                database,
                transaction,
                conversation_id,
                turn_id,
                &head,
                if fold {
                    next_projection
                } else {
                    previous_projection
                },
                request.now_ms,
            )?;
            if !fold {
                store_projection_head_patch(
                    database,
                    transaction,
                    conversation_id,
                    turn_id,
                    &head,
                    replay_patch,
                    request.now_ms,
                )?;
            }
            Some(head)
        } else {
            None
        }
    })
}

pub(super) struct EventPublication<'a> {
    pub(super) conversation_id: &'a str,
    pub(super) turn: &'a Map<String, Value>,
    pub(super) attempt: &'a Map<String, Value>,
    pub(super) projection: &'a Map<String, Value>,
    pub(super) projection_bytes: usize,
    pub(super) replay_patch: Map<String, Value>,
    pub(super) starts_attempt: bool,
}

pub(super) fn publish_event_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventRecordRequest,
    publication: EventPublication<'_>,
) -> io::Result<Vec<u8>> {
    let turn_id = publication
        .turn
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn identity is malformed"))?;
    let ordinal = publication
        .turn
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn ordinal is malformed"))?;
    let next_revision = publication
        .turn
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    let mut event_payload = request.event_payload.clone();
    event_payload.remove("_requireUnboundAttempt");
    event_payload.remove("removedQueueIds");
    if let Some(acknowledgement) = &request.background_command_ack {
        if request.slim {
            return Err(invalid_input(
                "background acknowledgement requires full receipt",
            ));
        }
        let removed_ids = crate::queue::acknowledge_background_receipts(
            database,
            transaction,
            publication.conversation_id,
            acknowledgement,
            publication.projection,
        )?;
        event_payload.insert("removedQueueIds".to_owned(), json!(removed_ids));
    }

    let continuation_status = if request.terminal {
        Some(
            match terminal_continuation_candidate(
                &request.status,
                &request.model_continuation,
                turn_id,
                publication.projection,
            ) {
                Ok(candidate_projection) => {
                    let mut settled_turn = publication.turn.clone();
                    settled_turn.insert(
                        "projection".to_owned(),
                        Value::Object(publication.projection.clone()),
                    );
                    crate::model_continuation::settle(
                        database,
                        transaction,
                        publication.conversation_id,
                        ordinal,
                        &settled_turn,
                        candidate_projection,
                        request.now_ms,
                    )?
                }
                Err(reason) => reason,
            },
        )
    } else {
        None
    };
    if request.terminal {
        event_payload.insert(
            "modelContinuationStatus".to_owned(),
            json!(continuation_status),
        );
        // The Turn row's settlement is part of the snapshot, not the event
        // stream. Live clients fold terminal frames from this payload; without
        // it a failed Turn loses its typed error envelope, usage and resume
        // options until a full resync. Publish the authoritative settlement
        // and runtime state with the terminal frame.
        let settlement = Value::Object(request.settlement.clone());
        event_payload.insert("settlement".to_owned(), settlement.clone());
        event_payload.insert(
            "turnState".to_owned(),
            json!({
                "turnId": turn_id,
                "status": request.status.clone(),
                "actor": publication.turn.get("actor").cloned().unwrap_or_else(|| json!("assistant")),
                "kind": publication.turn.get("kind").cloned().unwrap_or_else(|| json!("reply")),
                "currentAttemptId": publication.turn.get("currentAttemptId").cloned().unwrap_or(Value::Null),
                "settlement": settlement,
                "updatedAt": request.now_ms,
            }),
        );
    }
    event_payload.remove("projection");
    event_payload.insert(
        "projectionPatch".to_owned(),
        Value::Object(publication.replay_patch),
    );
    event_payload.insert("status".to_owned(), Value::String(request.status.clone()));
    event_payload.insert(
        "projectionBytes".to_owned(),
        Value::from(publication.projection_bytes),
    );
    if publication.starts_attempt {
        event_payload.insert(
            "attempts".to_owned(),
            Value::Array(vec![public_attempt(publication.attempt)?]),
        );
    }
    append_attempt_event(
        database,
        transaction,
        AttemptEventAppend {
            conversation_id: publication.conversation_id,
            turn_id,
            attempt_id: &request.attempt_id,
            projection_revision: next_revision,
            event_type: if request.terminal {
                "terminal_settlement"
            } else {
                &request.event_type
            },
            payload: Value::Object(event_payload),
            occurred_at_ms: request.now_ms,
            publish_conversation_sync: true,
        },
    )?;
    for item in &request.preceding_task_events {
        crate::indexed_stream::append(
            database,
            transaction,
            &crate::indexed_stream::AppendRequest {
                task_id: item.task_id.clone(),
                application_sequence: item.application_sequence,
                event_type: item.event_type.clone(),
                payload_json: item.payload_json.clone(),
                created_at_ms: item.created_at_ms,
            },
        )?;
    }
    let task_event = request
        .task_event
        .as_ref()
        .map(|item| {
            crate::indexed_stream::append(
                database,
                transaction,
                &crate::indexed_stream::AppendRequest {
                    task_id: item.task_id.clone(),
                    application_sequence: item.application_sequence,
                    event_type: item.event_type.clone(),
                    payload_json: item.payload_json.clone(),
                    created_at_ms: item.created_at_ms,
                },
            )
        })
        .transpose()?
        .map(|bytes| {
            serde_json::from_slice::<Value>(&bytes)
                .map_err(|_| invalid_data("carried task event response is malformed"))
        })
        .transpose()?;
    let mut response = json!({
        "applied": true,
        "status": request.status,
        "projection_revision": next_revision,
        "task_event": task_event,
        "task_event_count": request.preceding_task_events.len() + usize::from(request.task_event.is_some()),
        "model_continuation_status": continuation_status
    });
    if let Some(delivery) = &request.steer_delivery {
        response["steer_delivery"] = json!(delivery);
    }
    encode_response(&response)
}

fn recovery_round_is_superseded(round: &Value) -> bool {
    let Some(round) = round.as_object() else {
        return false;
    };
    if round
        .get("_providerAttemptDiscarded")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    let Some(first_result) = round
        .get("results")
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .and_then(Value::as_object)
    else {
        return false;
    };
    if first_result.get("badge").and_then(Value::as_str) != Some("superseded") {
        return false;
    }
    let fetched_characters = first_result
        .get("fetchedChars")
        .and_then(Value::as_f64)
        .is_some_and(|value| value > 0.0);
    round.get("toolContent").is_none_or(Value::is_null)
        && first_result.get("fetched").and_then(Value::as_bool) != Some(true)
        && !fetched_characters
}

fn recovery_caller_is_valid(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(caller) = value.as_object() else {
        return false;
    };
    let identity = match caller.get("type").and_then(Value::as_str) {
        Some("program") => caller.get("caller_id"),
        Some("multi_agent") => caller.get("agent_name"),
        _ => return false,
    };
    identity
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|identity| !identity.is_empty() && identity.chars().count() <= 512)
}

fn recovery_arguments_are_replayable(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Object(_)) => true,
        // The live sanitizer maps malformed and non-object provider strings
        // to `{}` while preserving their paired error result as the fact.
        Some(Value::String(_)) => true,
        _ => false,
    }
}

struct RecoveryReplayPrefix {
    replayable_rows: usize,
    blocked_position: Option<usize>,
    blocked_reason: &'static str,
    retained_positions: Vec<usize>,
}

fn recovery_replay_prefix(rounds: &[Value]) -> RecoveryReplayPrefix {
    let mut replayable_rows = 0_usize;
    let mut blocked_position = None;
    let mut blocked_reason = "";
    for (position, value) in rounds.iter().enumerate() {
        let Some(round) = value.as_object() else {
            continue;
        };
        if recovery_round_is_superseded(value) || !round.contains_key("toolCallId") {
            continue;
        }
        let tool_call_id = round.get("toolCallId").and_then(Value::as_str);
        let tool_name = round.get("toolName").and_then(Value::as_str);
        if tool_call_id.is_none_or(|value| value.is_empty() || value.chars().count() > 512) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_call_id";
            break;
        }
        if tool_name.is_none_or(|value| value.is_empty() || value.chars().count() > 512) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_name";
            break;
        }
        if !round.get("toolContent").is_some_and(Value::is_string) {
            blocked_position = Some(position);
            blocked_reason = if round.get("toolContent").is_none_or(Value::is_null) {
                "missing_tool_result"
            } else {
                "invalid_tool_result"
            };
            break;
        }
        if !recovery_caller_is_valid(round.get("caller")) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_caller";
            break;
        }
        if !recovery_arguments_are_replayable(round.get("toolArgs")) {
            blocked_position = Some(position);
            blocked_reason = "invalid_tool_arguments";
            break;
        }
        replayable_rows += 1;
    }
    let boundary = blocked_position.unwrap_or(rounds.len());
    let retained_positions = (0..boundary)
        .filter(|position| !recovery_round_is_superseded(&rounds[*position]))
        .collect();
    RecoveryReplayPrefix {
        replayable_rows,
        blocked_position,
        blocked_reason,
        retained_positions,
    }
}

/// Every option rewinds an unfinished prose tail and resends from the last
/// complete message: no provider continues a bare trailing assistant turn
/// (Claude 4.6+ and Gemini 3.6+ reject it; OpenAI-style APIs answer it as a
/// new message). Mirrors `packages/tofu-turn-lifecycle/src`.
pub(super) fn restart_settlement(projection: &Map<String, Value>) -> Value {
    restart_settlement_with(projection, true)
}

/// The settlement before RESTART-DRILL-1, when a restart interruption that
/// produced nothing offered `regenerate` alone. Frame witnesses before
/// version 4 measured this encoding; only their verification uses it.
pub(super) fn restart_settlement_before_unproduced_resume(
    projection: &Map<String, Value>,
) -> Value {
    restart_settlement_with(projection, false)
}

fn restart_settlement_with(projection: &Map<String, Value>, resume_unproduced: bool) -> Value {
    let content = projection
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thinking_is_present = projection.get("thinking").is_some_and(json_truthy);
    let rounds = projection
        .get("toolRounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prefix = recovery_replay_prefix(rounds);
    let mut options = Vec::new();
    // No one stopped a restart's work, so it resumes even before it produced
    // anything; a cut call (the blocked round) keeps its held options because
    // continuing from the input would repeat its unconfirmed side effect.
    let restart_resumable = resume_unproduced && prefix.blocked_position.is_none();
    if content.is_empty()
        && (prefix.replayable_rows > 0 || thinking_is_present || restart_resumable)
    {
        options.push(json!({
            "operation": "continue",
            "anchor": {"type": "replay_only", "contentChars": 0}
        }));
    }
    if prefix.replayable_rows > 0 || !content.is_empty() {
        options.push(json!({
            "operation": "checkpoint_resume",
            "anchor": {
                "type": "tool_checkpoint",
                "keptToolRounds": prefix.blocked_position.unwrap_or(rounds.len()),
                "replayableToolRounds": prefix.replayable_rows,
                "retainedToolRoundPositions": prefix.retained_positions.clone(),
                "content": "", "thinking": "", "segments": []
            }
        }));
    }
    if prefix.blocked_reason == "missing_tool_result" {
        if let Some((position, round)) = prefix
            .blocked_position
            .and_then(|position| rounds.get(position).map(|round| (position, round)))
            .and_then(|(position, round)| round.as_object().map(|round| (position, round)))
            .filter(|(_, round)| {
                round.get("toolName").and_then(Value::as_str) == Some("ask_human")
                    && round.get("status").and_then(Value::as_str) == Some("awaiting_human")
                    && round
                        .get("guidanceId")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty())
            })
        {
            options.push(json!({
                "operation": "answer_guidance",
                "anchor": {
                    "type": "human_guidance",
                    "guidanceId": round.get("guidanceId").and_then(Value::as_str).unwrap_or(""),
                    "toolCallId": round.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
                    "question": round.get("guidanceQuestion").and_then(Value::as_str).unwrap_or(""),
                    "responseType": round.get("guidanceType").and_then(Value::as_str).unwrap_or("free_text"),
                    "roundPosition": position,
                    "keptToolRounds": position,
                    "retainedToolRoundPositions": prefix.retained_positions,
                }
            }));
        }
    }
    options.push(json!({
        "operation": "regenerate",
        "anchor": {"type": "turn_start"}
    }));
    // The attempt died with its server; no person stopped it. The Python
    // verdict maps the same restart to system_recovery evidence.
    json!({
        "outcome": "interrupted",
        "cause": "server_restart",
        "evidence": "system_recovery",
        "streamState": null,
        "providerFinishReason": "interrupted",
        "error": null,
        "resumeOptions": options,
    })
}

pub(crate) fn recover(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &RecoverRequest,
) -> io::Result<Vec<u8>> {
    dispatchable_index::repair(database, transaction, request.created_before_ms)?;
    let (start, namespace_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_RECOVERY_INDEX_NAMESPACE,
        b"",
    )?;
    let end = match request.created_before_ms {
        Some(cutoff) => EntityKey::new(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            ATTEMPT_RECOVERY_INDEX_NAMESPACE,
            &cutoff.to_be_bytes(),
        )?,
        None => namespace_end,
    };
    let mut cursor = start;
    let mut rows = Vec::new();
    while rows.len() <= MAX_RECOVERY_INDEX_ROWS_PER_OWNER {
        let limit = (MAX_RECOVERY_INDEX_ROWS_PER_OWNER + 1 - rows.len())
            .min(crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS);
        let page = database.entity_scan(transaction, &cursor, &end, limit)?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        cursor = after_key(
            &page.last().expect("nonempty recovery page").0,
            transaction,
            ATTEMPT_RECOVERY_INDEX_NAMESPACE,
        )?;
        rows.extend(page);
        if page_len < limit {
            break;
        }
    }
    if rows.len() > MAX_RECOVERY_INDEX_ROWS_PER_OWNER {
        return Err(crate::resource_exhaustion::domain_bound(
            "live Turn recovery index exceeds 10000 rows",
        ));
    }

    let mut recovered = 0_usize;
    let mut remaining = 0_usize;
    let mut projection_bytes = 0_usize;
    for (index_key, encoded_locator) in rows {
        let locator = serde_json::from_slice::<Value>(&encoded_locator)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("attempt recovery index is malformed"))?;
        let text = |field: &str| {
            locator
                .get(field)
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_data("attempt recovery identity is malformed"))
        };
        let attempt_id = text("attemptId")?.to_owned();
        let task_id = text("taskId")?;
        if request.exclude_task_ids.contains(task_id) {
            continue;
        }
        let indexed_projection_bytes = locator
            .get("projectionBytes")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| invalid_data("attempt recovery byte evidence is malformed"))?;
        let created_at_ms = u64::from_be_bytes(
            index_key
                .key_bytes()
                .get(..8)
                .ok_or_else(|| invalid_data("attempt recovery key is malformed"))?
                .try_into()
                .map_err(|_| invalid_data("attempt recovery key is malformed"))?,
        );
        if index_key != recovery_index_key(transaction, created_at_ms, &attempt_id)? {
            return Err(invalid_data("attempt recovery key identity differs"));
        }
        let worker_owned = crate::worker_job::owns_conversation_task(task_id);
        if !worker_owned
            && recovered > 0
            && (recovered >= request.max_rows
                || projection_bytes.saturating_add(indexed_projection_bytes) > request.max_bytes)
        {
            remaining += 1;
            continue;
        }
        let Some(loaded_attempt) = load_attempt_for_update(database, transaction, &attempt_id)?
        else {
            if dispatchable_index::deleted_attempt_witness(
                database,
                transaction,
                text("conversationId")?,
                text("turnId")?,
                &attempt_id,
                created_at_ms,
                None,
            )? {
                database.entity_delete(transaction, index_key)?;
                continue;
            }
            return Err(invalid_data("attempt recovery target is missing"));
        };
        if !attempt_is_live(&loaded_attempt.document)
            || !index_locator_json_matches(
                &recovery_index_value(&loaded_attempt.document, indexed_projection_bytes)?,
                &encoded_locator,
            )
        {
            return Err(invalid_data("attempt recovery index target differs"));
        }
        if worker_owned {
            // Repair an older derived index without settling another process's
            // invocation. The verified canonical attempt remains unchanged.
            database.entity_delete(transaction, index_key)?;
            continue;
        }
        let loaded_turn = load_current_turn_for_attempt(
            database,
            transaction,
            &attempt_id,
            &loaded_attempt.document,
            &loaded_attempt.conversation_id,
        )?
        .ok_or_else(|| invalid_data("attempt recovery Turn is missing"))?;
        let mut projection = loaded_turn
            .document
            .get("projection")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| invalid_data("turn projection is malformed"))?;
        let row_bytes = serde_json::to_vec(&projection)
            .map_err(|_| invalid_data("turn projection cannot be encoded"))?
            .len();
        if row_bytes != indexed_projection_bytes {
            if !recovery_index::witnessed_legacy_steer_suffix(
                database,
                transaction,
                &attempt_id,
                &loaded_turn,
                &projection,
                indexed_projection_bytes,
            )? {
                return Err(invalid_data(&format!(
                    "attempt recovery projection byte evidence differs: attemptId={attempt_id} \
                     indexedBytes={indexed_projection_bytes} actualBytes={row_bytes}"
                )));
            }
            // The old index undercounts the appended suffix. Keep the actual
            // hydration budget and the existing one-oversized-Turn progress rule.
            if recovered > 0 && projection_bytes.saturating_add(row_bytes) > request.max_bytes {
                remaining += 1;
                continue;
            }
            crate::engine_log::warn(
                "integrity_fence",
                &format!(
                    "operation=turn.recover staged_repair=attempt_recovery_bytes \
                 attemptId={attempt_id} reason=verified_steer_suffix \
                 indexedBytes={indexed_projection_bytes} actualBytes={row_bytes}"
                ),
            );
        }

        effect_interruption::record_interrupted_file_effects(
            &mut projection,
            text("conversationId")?,
            text("turnId")?,
            &attempt_id,
            loaded_attempt
                .document
                .get("taskId")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let settlement = restart_settlement(&projection);
        let mut attempt = loaded_attempt.document.clone();
        attempt.insert("status".to_owned(), Value::String("interrupted".to_owned()));
        attempt.insert("settledAt".to_owned(), Value::from(request.now_ms));
        store_attempt_document(
            database,
            transaction,
            &attempt_id,
            &loaded_attempt,
            &attempt,
            request.now_ms,
        )?;

        let mut turn = loaded_turn.document.clone();
        let turn_id = text("turnId")?.to_owned();
        let conversation_id = text("conversationId")?.to_owned();
        let lane_id = turn
            .get("laneId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("turn lane identity is malformed"))?
            .to_owned();
        let ordinal = turn
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("turn ordinal is malformed"))?;
        let previous_updated_at_ms = turn
            .get("updatedAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("turn update timestamp is malformed"))?;
        let previous_revision = turn
            .get("projectionRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
        let next_revision = previous_revision
            .checked_add(1)
            .ok_or_else(|| invalid_data("turn projection revision overflow"))?;
        retire_projection_head(
            database,
            transaction,
            &conversation_id,
            &turn_id,
            loaded_turn.projection_head.as_ref(),
        )?;
        turn.insert("projection".to_owned(), Value::Object(projection.clone()));
        turn.remove("_projectionHead");
        turn.insert("status".to_owned(), Value::String("interrupted".to_owned()));
        turn.insert("settlement".to_owned(), settlement.clone());
        turn.insert("projectionRevision".to_owned(), Value::from(next_revision));
        turn.insert("updatedAt".to_owned(), Value::from(request.now_ms));
        // Recovery folds the projection head into a snapshot, which can exceed
        // the request-literal bound after patch growth. Match the Turn reader's bound.
        metadata_summary::put_document(
            database,
            transaction,
            crate::versioned_document::PutRequest {
                key: loaded_turn.key.clone(),
                namespace: DOCUMENT_IDENTITY.to_owned(),
                logical_key: turn_logical_key(&conversation_id, &turn_id),
                value_json: serde_json::to_vec(&Value::Object(turn.clone()))
                    .map_err(|_| invalid_data("turn cannot be encoded"))?,
                expected_version: Some(loaded_turn.physical_version),
                updated_at_ms: request.now_ms,
            },
            crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
        )?;
        let staged = database
            .entity_get(transaction, &loaded_turn.key)?
            .ok_or_else(|| invalid_data("staged turn document disappeared"))?;
        store_changed_lane_turn(
            database,
            transaction,
            &conversation_id,
            &lane_id,
            ordinal,
            staged,
        )?;
        put_lane_compaction_index(database, transaction, &turn)?;
        database.entity_delete(
            transaction,
            updated_index_key(
                transaction,
                &conversation_id,
                previous_updated_at_ms,
                &turn_id,
            )?,
        )?;
        database.entity_put(
            transaction,
            updated_index_key(transaction, &conversation_id, request.now_ms, &turn_id)?,
            encode_updated_index_value(&turn_id, next_revision)?,
        )?;
        crate::search_dirty::mark_turn(
            database,
            transaction,
            &conversation_id,
            &turn_id,
            next_revision,
        )?;
        crate::conversation_header::advance_for_turn(
            database,
            transaction,
            &conversation_id,
            request.now_ms,
            request.now_ms,
            false,
        )?;
        append_attempt_event(
            database,
            transaction,
            AttemptEventAppend {
                conversation_id: &conversation_id,
                turn_id: &turn_id,
                attempt_id: &attempt_id,
                projection_revision: next_revision,
                event_type: "terminal_settlement",
                payload: json!({
                    "status": "interrupted",
                    "settlement": settlement,
                    "projectionPatch": projection_patch(
                        &projection,
                        &projection,
                        previous_revision,
                    )?,
                }),
                occurred_at_ms: request.now_ms,
                publish_conversation_sync: true,
            },
        )?;
        recovered += 1;
        projection_bytes = projection_bytes.saturating_add(row_bytes);
    }

    // Second pass: recover orphaned worker-owned attempts (`conversation-attempt:*`)
    // that remain live in `TURN_LANE_LIVE_ATTEMPT_NAMESPACE` even though their
    // durable `worker_job` has already reached a terminal state (`succeeded` /
    // `failed` / `cancelled`). Because `worker_job.claim_next` never reclaims a
    // terminal job and legacy `ATTEMPT_RECOVERY_INDEX_NAMESPACE` excludes
    // worker-owned attempts, leaving them live would wedge the lane forever.
    let (live_start, live_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_LIVE_ATTEMPT_NAMESPACE,
        b"",
    )?;
    let mut live_cursor = live_start;
    let mut live_entries = Vec::new();
    while live_entries.len() <= MAX_RECOVERY_INDEX_ROWS_PER_OWNER {
        let limit = (MAX_RECOVERY_INDEX_ROWS_PER_OWNER + 1 - live_entries.len())
            .min(crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS);
        let page = database.entity_scan(transaction, &live_cursor, &live_end, limit)?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        live_cursor = after_key(
            &page.last().expect("nonempty live lane page").0,
            transaction,
            TURN_LANE_LIVE_ATTEMPT_NAMESPACE,
        )?;
        live_entries.extend(page);
        if page_len < limit {
            break;
        }
    }
    for (lane_key, _) in live_entries {
        let Some((_, _, attempt_id)) = decode_lane_live_attempt_key(&lane_key) else {
            continue;
        };
        let Some(loaded_attempt) = load_attempt_for_update(database, transaction, &attempt_id)?
        else {
            continue;
        };
        if !attempt_is_live(&loaded_attempt.document) {
            continue;
        }
        let Some(task_id) = loaded_attempt
            .document
            .get("taskId")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        if request.exclude_task_ids.contains(task_id)
            || !crate::worker_job::conversation_job_is_terminal(database, transaction, task_id)?
        {
            continue;
        }
        if let Some(cutoff) = request.created_before_ms {
            let created_at = loaded_attempt
                .document
                .get("createdAt")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if created_at >= cutoff {
                continue;
            }
        }
        let Some(loaded_turn) = load_current_turn_for_attempt(
            database,
            transaction,
            &attempt_id,
            &loaded_attempt.document,
            &loaded_attempt.conversation_id,
        )?
        else {
            continue;
        };
        let mut projection = loaded_turn
            .document
            .get("projection")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| invalid_data("turn projection is malformed"))?;
        let row_bytes = serde_json::to_vec(&projection)
            .map_err(|_| invalid_data("turn projection cannot be encoded"))?
            .len();
        if recovered > 0
            && (recovered >= request.max_rows
                || projection_bytes.saturating_add(row_bytes) > request.max_bytes)
        {
            remaining += 1;
            continue;
        }
        let conversation_id = loaded_attempt.conversation_id.clone();
        let turn_id = loaded_attempt
            .document
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?
            .to_owned();
        effect_interruption::record_interrupted_file_effects(
            &mut projection,
            &conversation_id,
            &turn_id,
            &attempt_id,
            task_id,
        );
        let settlement = restart_settlement(&projection);
        let mut attempt = loaded_attempt.document.clone();
        attempt.insert("status".to_owned(), Value::String("interrupted".to_owned()));
        attempt.insert("settledAt".to_owned(), Value::from(request.now_ms));
        store_attempt_document(
            database,
            transaction,
            &attempt_id,
            &loaded_attempt,
            &attempt,
            request.now_ms,
        )?;
        let mut turn = loaded_turn.document.clone();
        let lane_id = turn
            .get("laneId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("turn lane identity is malformed"))?
            .to_owned();
        let ordinal = turn
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("turn ordinal is malformed"))?;
        let previous_updated_at_ms = turn
            .get("updatedAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("turn update timestamp is malformed"))?;
        let previous_revision = turn
            .get("projectionRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
        let next_revision = previous_revision
            .checked_add(1)
            .ok_or_else(|| invalid_data("turn projection revision overflow"))?;
        retire_projection_head(
            database,
            transaction,
            &conversation_id,
            &turn_id,
            loaded_turn.projection_head.as_ref(),
        )?;
        turn.insert("projection".to_owned(), Value::Object(projection.clone()));
        turn.remove("_projectionHead");
        turn.insert("status".to_owned(), Value::String("interrupted".to_owned()));
        turn.insert("settlement".to_owned(), settlement.clone());
        turn.insert("projectionRevision".to_owned(), Value::from(next_revision));
        turn.insert("updatedAt".to_owned(), Value::from(request.now_ms));
        metadata_summary::put_document(
            database,
            transaction,
            crate::versioned_document::PutRequest {
                key: loaded_turn.key.clone(),
                namespace: DOCUMENT_IDENTITY.to_owned(),
                logical_key: turn_logical_key(&conversation_id, &turn_id),
                value_json: serde_json::to_vec(&Value::Object(turn.clone()))
                    .map_err(|_| invalid_data("turn cannot be encoded"))?,
                expected_version: Some(loaded_turn.physical_version),
                updated_at_ms: request.now_ms,
            },
            crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
        )?;
        let staged = database
            .entity_get(transaction, &loaded_turn.key)?
            .ok_or_else(|| invalid_data("staged turn document disappeared"))?;
        store_changed_lane_turn(
            database,
            transaction,
            &conversation_id,
            &lane_id,
            ordinal,
            staged,
        )?;
        put_lane_compaction_index(database, transaction, &turn)?;
        database.entity_delete(
            transaction,
            updated_index_key(
                transaction,
                &conversation_id,
                previous_updated_at_ms,
                &turn_id,
            )?,
        )?;
        database.entity_put(
            transaction,
            updated_index_key(transaction, &conversation_id, request.now_ms, &turn_id)?,
            encode_updated_index_value(&turn_id, next_revision)?,
        )?;
        crate::search_dirty::mark_turn(
            database,
            transaction,
            &conversation_id,
            &turn_id,
            next_revision,
        )?;
        crate::conversation_header::advance_for_turn(
            database,
            transaction,
            &conversation_id,
            request.now_ms,
            request.now_ms,
            false,
        )?;
        append_attempt_event(
            database,
            transaction,
            AttemptEventAppend {
                conversation_id: &conversation_id,
                turn_id: &turn_id,
                attempt_id: &attempt_id,
                projection_revision: next_revision,
                event_type: "terminal_settlement",
                payload: json!({
                    "status": "interrupted",
                    "settlement": settlement,
                    "projectionPatch": projection_patch(
                        &projection,
                        &projection,
                        previous_revision,
                    )?,
                }),
                occurred_at_ms: request.now_ms,
                publish_conversation_sync: true,
            },
        )?;
        crate::engine_log::warn(
            "integrity_fence",
            &format!(
                "operation=turn.recover staged_repair=orphaned_terminal_worker_attempt \
                 conversationId={conversation_id} turnId={turn_id} attemptId={attempt_id} taskId={task_id}"
            ),
        );
        recovered += 1;
        projection_bytes = projection_bytes.saturating_add(row_bytes);
    }

    encode_response(&json!({"recovered": recovered, "remaining": remaining}))
}

fn decode_lane_live_attempt_key(key: &EntityKey) -> Option<(String, String, String)> {
    let bytes = key.key_bytes();
    let read_part = |offset: usize| -> Option<(String, usize)> {
        let len_bytes = bytes.get(offset..offset + 2)?;
        let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
        let start = offset + 2;
        let end = start.checked_add(len)?;
        let text = std::str::from_utf8(bytes.get(start..end)?).ok()?;
        Some((text.to_owned(), end))
    };
    let (conv_id, next) = read_part(0)?;
    let (lane_id, next) = read_part(next)?;
    let (attempt_id, end) = read_part(next)?;
    if end != bytes.len() || attempt_id.is_empty() {
        return None;
    }
    Some((conv_id, lane_id, attempt_id))
}

pub(crate) fn events_list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    after: u64,
    limit: usize,
    patch_mode: bool,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    let Some(attempt) = load_attempt_for_update(database, transaction, attempt_id)? else {
        return Ok(None);
    };
    let expected_turn_id = attempt
        .document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?;
    let owner_turn_key = turn_key(transaction, &attempt.conversation_id, expected_turn_id)?;
    let Some(owner_turn_stored) = database.entity_get(transaction, &owner_turn_key)? else {
        return Ok(None);
    };
    let owner_turn = materialize_turn(database, transaction, &owner_turn_stored)?;
    if owner_turn.get("conversationId").and_then(Value::as_str)
        != Some(attempt.conversation_id.as_str())
        || owner_turn.get("turnId").and_then(Value::as_str) != Some(expected_turn_id)
    {
        return Err(invalid_data("attempt owner Turn identity differs"));
    }
    if after == u64::MAX {
        return encode_response(&Value::Array(Vec::new())).map(Some);
    }
    let prefix = attempt_event_prefix(attempt_id)?;
    let (_, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_EVENT_NAMESPACE,
        &prefix,
    )?;
    let mut start = attempt_event_key(transaction, attempt_id, after + 1)?;
    let mut events = Vec::with_capacity(limit.min(INDEX_PAGE_ROWS));
    let mut response_bytes = 2_usize;
    'pages: while events.len() < limit {
        let page_limit = (limit - events.len()).min(INDEX_PAGE_ROWS);
        let rows = database.entity_scan(transaction, &start, &end, page_limit)?;
        if rows.is_empty() {
            break;
        }
        let row_count = rows.len();
        let continuation = after_key(
            &rows.last().expect("nonempty attempt event page").0,
            transaction,
            ATTEMPT_EVENT_NAMESPACE,
        )?;
        for (key, stored) in rows {
            // A full replay can materialize thousands of event documents,
            // each a payload read behind the single authority mutex. Return
            // the contiguous prefix once the caller's deadline is spent so a
            // network-mounted authority is never monopolized past it; with
            // zero progress the honest answer is `deadline_elapsed`, never a
            // silent empty page (which a caller must not read as end-of-list).
            if deadline_elapsed() {
                if events.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "attempt event list deadline elapsed",
                    ));
                }
                break 'pages;
            }
            let key_bytes = key.key_bytes();
            if key_bytes.len() != prefix.len() + 8 || !key_bytes.starts_with(&prefix) {
                return Err(invalid_data("attempt event key identity is malformed"));
            }
            let sequence = u64::from_be_bytes(
                key_bytes[prefix.len()..]
                    .try_into()
                    .expect("attempt event sequence is eight bytes"),
            );
            let (_, document_json) =
                crate::versioned_document::materialize_stored_document_bounded(
                    database,
                    transaction.tenant_id(),
                    transaction.owner_user_id(),
                    &stored,
                    ATTEMPT_EVENT_DOCUMENT_IDENTITY,
                    MAX_ATTEMPT_EVENT_DOCUMENT_BYTES,
                )?;
            let event = serde_json::from_slice::<Value>(&document_json)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .ok_or_else(|| invalid_data("attempt event document is malformed"))?;
            if event.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
                || event.get("seq").and_then(Value::as_u64) != Some(sequence)
                || event.get("conversationId").and_then(Value::as_str)
                    != Some(attempt.conversation_id.as_str())
                || event.get("turnId").and_then(Value::as_str) != Some(expected_turn_id)
            {
                return Err(invalid_data("attempt event document identity differs"));
            }
            let next_bytes = response_bytes
                .checked_add(document_json.len())
                .and_then(|bytes| bytes.checked_add(usize::from(!events.is_empty())))
                .ok_or_else(|| invalid_data("attempt event page byte count overflow"))?;
            if next_bytes > MAX_ATTEMPT_EVENT_PAGE_BYTES {
                break 'pages;
            }
            response_bytes = next_bytes;
            events.push(Value::Object(event));
        }
        if row_count < page_limit {
            break;
        }
        start = continuation;
    }

    if !patch_mode {
        let hydrate_index = events.iter().rposition(|event| {
            matches!(
                event.get("type").and_then(Value::as_str),
                Some("projection_updated" | "interaction_request" | "terminal_settlement")
            ) && event
                .get("payload")
                .and_then(Value::as_object)
                .is_some_and(|payload| !payload.contains_key("projection"))
        });
        if let Some(index) = hydrate_index {
            if owner_turn.get("currentAttemptId").and_then(Value::as_str) == Some(attempt_id) {
                let projection = owner_turn
                    .get("projection")
                    .cloned()
                    .ok_or_else(|| invalid_data("turn projection is missing"))?;
                events[index]
                    .get_mut("payload")
                    .and_then(Value::as_object_mut)
                    .expect("hydration candidate has an object payload")
                    .insert("projection".to_owned(), projection);
            }
        }
    }
    let encoded = serde_json::to_vec(&Value::Array(events))?;
    if encoded.len() > MAX_ATTEMPT_EVENT_PAGE_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "hydrated event response exceeds its page budget",
        ));
    }
    Ok(Some(encoded))
}

pub(crate) fn events_prune(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &EventPruneRequest,
) -> io::Result<Vec<u8>> {
    if request.settled_before_ms == 0
        || !(1..=256).contains(&request.max_attempts)
        || !(1..=MAX_ATTEMPT_EVENT_PRUNE_ROWS_PER_TRANSACTION).contains(&request.max_rows)
    {
        return Err(invalid_input("invalid attempt event prune bounds"));
    }
    if let Some(outcome) = event_retirement::sweep(database, transaction, request)? {
        return Ok(outcome);
    }
    let physical_attempt_limit = request
        .max_attempts
        .min(MAX_ATTEMPT_EVENT_PRUNE_ATTEMPTS_PER_TRANSACTION);
    let start = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_EVENT_RETENTION_INDEX_NAMESPACE,
        &[],
    )?;
    let end = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_EVENT_RETENTION_INDEX_NAMESPACE,
        &request.settled_before_ms.to_be_bytes(),
    )?;
    let mut candidates = database.entity_scan(
        transaction,
        &start,
        &end,
        physical_attempt_limit.saturating_add(1),
    )?;
    let overflow = candidates.len() > physical_attempt_limit;
    candidates.truncate(physical_attempt_limit);

    let mut deleted_rows = 0_usize;
    let mut deleted_attempts = 0_usize;
    let mut completed_candidates = 0_usize;
    let mut materialized_bytes = 0_usize;
    for (index_key, encoded_locator) in &candidates {
        if deleted_rows >= request.max_rows {
            break;
        }
        let locator = serde_json::from_slice::<Value>(encoded_locator)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("attempt retention index is malformed"))?;
        let text = |field: &str| {
            locator
                .get(field)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| invalid_data("attempt retention identity is malformed"))
        };
        let attempt_id = text("attemptId")?.to_owned();
        let conversation_id = text("conversationId")?.to_owned();
        let turn_id = text("turnId")?.to_owned();
        let settled_at_ms = locator
            .get("settledAt")
            .and_then(Value::as_u64)
            .filter(|value| *value < request.settled_before_ms)
            .ok_or_else(|| invalid_data("attempt retention timestamp is malformed"))?;
        let next_sequence = locator
            .get("nextSequence")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or_else(|| invalid_data("attempt retention cursor is malformed"))?;
        if *index_key != attempt_event_retention_index_key(transaction, settled_at_ms, &attempt_id)?
        {
            return Err(invalid_data("attempt retention key identity differs"));
        }
        let loaded = match load_attempt_for_update(database, transaction, &attempt_id)? {
            Some(loaded) => loaded,
            // A retention/GC sweep must never poison the authority on an
            // orphaned index entry (its attempt is already gone): drop just
            // the stale locator and keep sweeping — the same terminal case as
            // `head == 0` below, not a data-integrity violation.
            None => {
                database.entity_delete(transaction, index_key.clone())?;
                completed_candidates += 1;
                continue;
            }
        };
        let attempt_bytes = serde_json::to_vec(&loaded.document)
            .map_err(|_| invalid_data("attempt retention target cannot be encoded"))?
            .len();
        if materialized_bytes.saturating_add(attempt_bytes)
            > MAX_ATTEMPT_EVENT_PRUNE_MATERIALIZED_BYTES
        {
            break;
        }
        materialized_bytes += attempt_bytes;
        if loaded.conversation_id != conversation_id
            || loaded.document.get("turnId").and_then(Value::as_str) != Some(&turn_id)
            || terminal_attempt_settled_at(&loaded.document)? != Some(settled_at_ms)
            || !index_locator_json_matches(
                &attempt_event_retention_index_value(&loaded.document, next_sequence)?,
                encoded_locator,
            )
        {
            return Err(invalid_data("attempt retention index target differs"));
        }

        let reference_prefix = attempt_sync_reference_prefix(&attempt_id)?;
        let (reference_start, reference_end) = EntityKey::prefix_range(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            ATTEMPT_EVENT_SYNC_REFERENCE_NAMESPACE,
            &reference_prefix,
        )?;
        if !database
            .entity_scan(transaction, &reference_start, &reference_end, 1)?
            .is_empty()
        {
            continue;
        }

        let stored_turn = database
            .entity_get(
                transaction,
                &turn_key(transaction, &conversation_id, &turn_id)?,
            )?
            .ok_or_else(|| invalid_data("attempt retention Turn is missing"))?;
        let (_, turn_json) = crate::versioned_document::materialize_stored_document_bounded(
            database,
            transaction.tenant_id(),
            transaction.owner_user_id(),
            &stored_turn,
            DOCUMENT_IDENTITY,
            crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
        )?;
        if materialized_bytes.saturating_add(turn_json.len())
            > MAX_ATTEMPT_EVENT_PRUNE_MATERIALIZED_BYTES
        {
            break;
        }
        materialized_bytes += turn_json.len();
        let physical_turn = decode_turn_value(&turn_json)?;
        if physical_turn.get("conversationId").and_then(Value::as_str) != Some(&conversation_id)
            || physical_turn.get("turnId").and_then(Value::as_str) != Some(&turn_id)
        {
            return Err(invalid_data("attempt retention Turn identity differs"));
        }
        if physical_turn
            .get("currentAttemptId")
            .and_then(Value::as_str)
            == Some(&attempt_id)
            && projection_head_from_document(&physical_turn)?.is_some()
        {
            continue;
        }

        let head_key = attempt_event_head_key(transaction, &attempt_id)?;
        let head = decode_u64(
            database.entity_get(transaction, &head_key)?,
            "attempt event head is malformed",
        )?;
        if head == 0 {
            database.entity_delete(transaction, index_key.clone())?;
            completed_candidates += 1;
            continue;
        }
        if next_sequence > head {
            return Err(invalid_data(
                "attempt retention cursor exceeds its event head",
            ));
        }
        // The completion (head and index deletes) or cursor write that follows
        // and the IR's command receipt must still fit the same overlay delta.
        let cursor_bytes = crate::entity::overlay_write_bytes(
            index_key.encoded().len(),
            Some(attempt_event_retention_index_value(&loaded.document, u64::MAX)?.len()),
        );
        let completion_bytes = crate::entity::overlay_write_bytes(head_key.encoded().len(), None)
            + crate::entity::overlay_write_bytes(index_key.encoded().len(), None);
        let deletion = delete_attempt_event_rows(
            database,
            transaction,
            &attempt_id,
            next_sequence,
            head,
            request.max_rows - deleted_rows,
            cursor_bytes.max(completion_bytes) + max_receipt_write_bytes(transaction)?,
        )?;
        deleted_rows += deletion.deleted;
        if deletion.exhausted {
            database.entity_delete(transaction, head_key)?;
            database.entity_delete(transaction, index_key.clone())?;
            deleted_attempts += 1;
            completed_candidates += 1;
        } else {
            if deletion.deleted != 0 {
                database.entity_put(
                    transaction,
                    index_key.clone(),
                    attempt_event_retention_index_value(&loaded.document, deletion.next_sequence)?,
                )?;
            }
            break;
        }
    }
    let remaining =
        usize::from(overflow).saturating_add(candidates.len().saturating_sub(completed_candidates));
    encode_response(&json!({
        "deleted_rows": deleted_rows,
        "deleted_attempts": deleted_attempts,
        "remaining": remaining,
    }))
}

/// Outcome of point-deleting one Attempt's retained event rows.
pub(super) struct EventRowDeletion {
    pub(super) deleted: usize,
    pub(super) next_sequence: u64,
    /// No retained row remains at or after `next_sequence`.
    pub(super) exhausted: bool,
}

/// Exact point deletes of one Attempt's event rows from `next_sequence`: at
/// most `row_budget` rows, and only as many as the transaction's overlay
/// delta can still carry beside `reserved_bytes` of later writes. Retention
/// therefore commits as an ordinary rebaseable overlay write; a structural
/// range retirement would drain the whole overlay under the writer and could
/// never be prepared outside it. Each deleted row is witnessed by the scan
/// that found it, so a concurrent change refuses a prepared commit.
pub(super) fn delete_attempt_event_rows(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    next_sequence: u64,
    head: u64,
    row_budget: usize,
    reserved_bytes: usize,
) -> io::Result<EventRowDeletion> {
    let prefix = attempt_event_prefix(attempt_id)?;
    let (_, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_EVENT_NAMESPACE,
        &prefix,
    )?;
    let mut start = attempt_event_key(transaction, attempt_id, next_sequence)?;
    // Every row key of one Attempt has the same encoded length.
    let row_bytes = crate::entity::overlay_write_bytes(start.encoded().len(), None);
    let room = database
        .entity_overlay_delta_room(transaction)
        .saturating_sub(reserved_bytes);
    let mut remaining = row_budget.min(room / row_bytes);
    let mut deletion = EventRowDeletion {
        deleted: 0,
        next_sequence,
        exhausted: next_sequence > head,
    };
    while remaining != 0 && !deletion.exhausted {
        let page_limit = remaining.min(crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS);
        let rows = database.entity_scan(transaction, &start, &end, page_limit)?;
        for (key, _) in &rows {
            let key_bytes = key.key_bytes();
            if key_bytes.len() != prefix.len() + 8 || !key_bytes.starts_with(&prefix) {
                return Err(invalid_data("attempt event key identity is malformed"));
            }
            let sequence = u64::from_be_bytes(
                key_bytes[prefix.len()..]
                    .try_into()
                    .expect("attempt event sequence is eight bytes"),
            );
            if sequence > head {
                return Err(invalid_data("attempt event exceeds its event head"));
            }
            database.entity_delete(transaction, key.clone())?;
            deletion.next_sequence = sequence
                .checked_add(1)
                .ok_or_else(|| invalid_data("attempt event sequence overflows"))?;
        }
        deletion.deleted += rows.len();
        remaining -= rows.len();
        deletion.exhausted = rows.len() < page_limit || deletion.next_sequence > head;
        if let Some((last, _)) = rows.last() {
            start = after_key(last, transaction, ATTEMPT_EVENT_NAMESPACE)?;
        }
    }
    Ok(deletion)
}

/// Overlay delta bytes of the largest command receipt the IR may attach after
/// a retention step. Receipt keys hash the command ID, so any ID yields the
/// exact key length.
pub(super) fn max_receipt_write_bytes(transaction: &AuthorityTransaction) -> io::Result<usize> {
    let key = crate::receipt::command_receipt_entity_key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        "retention",
    )?;
    let retention = crate::receipt::receipt_retention_index_key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        u64::MAX,
        &[0; 32],
    )?;
    Ok(crate::entity::overlay_write_bytes(
        key.encoded().len(),
        Some(crate::receipt::MAX_RECEIPT_ENTRY_BYTES),
    ) + crate::entity::overlay_write_bytes(retention.encoded().len(), Some(8)))
}

/// Every Attempt age locator written since history root 91b4c7e205
/// (2026-10-22T09:49:43Z) carries attemptId and attemptSequence. An older
/// locator without them may still belong to an Attempt event, so retention
/// reads such a row before deleting it.
const SYNC_LOCATOR_ATTEMPT_IDENTITY_SINCE_MS: u64 = 1_792_662_583_000;

pub(crate) fn sync_prune(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &SyncPruneRequest,
) -> io::Result<Vec<u8>> {
    if request.created_before_ms == 0 || !(1..=20_000).contains(&request.max_rows) {
        return Err(invalid_input("invalid conversation sync prune bounds"));
    }
    // Reserve one bounded scan row as the continuation witness.  Entity scans
    // accept at most 1,000 rows, so asking for cap + 1 would reject the whole
    // maintenance transaction before it could make progress.
    let physical_limit = request
        .max_rows
        .min(MAX_SYNC_PRUNE_ROWS_PER_TRANSACTION.saturating_sub(1));
    let start = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_SYNC_AGE_INDEX_NAMESPACE,
        &[],
    )?;
    let end = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_SYNC_AGE_INDEX_NAMESPACE,
        &request.created_before_ms.to_be_bytes(),
    )?;
    let mut candidates =
        database.entity_scan(transaction, &start, &end, physical_limit.saturating_add(1))?;
    let overflow = candidates.len() > physical_limit;
    candidates.truncate(physical_limit);
    // Retention deletes only what one rebaseable overlay delta can still carry
    // beside the largest receipt the IR may attach. A full page of Attempt
    // events is three point deletes per entry, past that room, and the
    // structural tree path would first drain the whole overlay under the writer.
    let mut room = database
        .entity_overlay_delta_room(transaction)
        .saturating_sub(max_receipt_write_bytes(transaction)?);
    let delete_bytes =
        |key: &EntityKey| crate::entity::overlay_write_bytes(key.encoded().len(), None);
    let mut deleted_rows = 0_usize;
    let mut processed = 0_usize;
    for (age_key, encoded_locator) in &candidates {
        let locator = serde_json::from_slice::<Value>(encoded_locator)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("conversation sync retention index is malformed"))?;
        let conversation_id = locator
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_data("conversation sync retention identity is malformed"))?
            .to_owned();
        let sync_sequence = locator
            .get("syncSeq")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or_else(|| invalid_data("conversation sync retention sequence is malformed"))?;
        let occurred_at_ms = locator
            .get("occurredAt")
            .and_then(Value::as_u64)
            .filter(|value| *value < request.created_before_ms)
            .ok_or_else(|| invalid_data("conversation sync retention timestamp is malformed"))?;
        if *age_key
            != conversation_sync_age_index_key(
                transaction,
                occurred_at_ms,
                &conversation_id,
                sync_sequence,
            )?
        {
            return Err(invalid_data(
                "conversation sync retention key identity differs",
            ));
        }
        let event_key = conversation_sync_event_key(transaction, &conversation_id, sync_sequence)?;
        let stored = database.entity_get(transaction, &event_key)?;
        // An Attempt locator names the reference either path below releases.
        let reference_bytes = match locator.get("attemptId").and_then(Value::as_str) {
            Some(attempt_id) => delete_bytes(&attempt_sync_reference_key(
                transaction,
                attempt_id,
                &conversation_id,
                sync_sequence,
            )?),
            None => 0,
        };
        let write_bytes = delete_bytes(age_key)
            + stored.as_ref().map_or(0, |_| delete_bytes(&event_key))
            + reference_bytes;
        if write_bytes > room {
            break;
        }
        room -= write_bytes;
        let Some(stored) = stored else {
            // Conversation deletion retires its replay range, while this
            // reconstructible age marker remains owner-global until TTL.  An
            // attempt-event locator carries enough evidence to retire its
            // owner-global protection reference without reopening the event.
            if let Some(attempt_id) = locator.get("attemptId").and_then(Value::as_str) {
                let attempt_sequence = locator
                    .get("attemptSequence")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("attempt sync reference sequence is malformed"))?;
                let reference_key = attempt_sync_reference_key(
                    transaction,
                    attempt_id,
                    &conversation_id,
                    sync_sequence,
                )?;
                if let Some(reference) = database.entity_get(transaction, &reference_key)? {
                    if reference.as_slice() != attempt_sequence.to_le_bytes() {
                        return Err(invalid_data("attempt sync reference target differs"));
                    }
                    database.entity_delete(transaction, reference_key)?;
                }
            } else if locator.get("attemptSequence").is_some() {
                return Err(invalid_data("attempt sync reference identity is malformed"));
            }
            database.entity_delete(transaction, age_key.clone())?;
            processed += 1;
            continue;
        };
        // A full-document row whose locator names no Attempt releases nothing:
        // its header (namespace, logical key) identifies it and its payload, a
        // whole TurnRecord for settled turn.upsert rows, is never read. Every
        // other row is verified from its stored identity before a reference is
        // released: compact Attempt references (small and inline), Attempt
        // events, and rows older than Attempt locators.
        if crate::versioned_document::stored_document_namespace(&stored)? == SYNC_DOCUMENT_IDENTITY
            && locator.get("attemptId").is_none()
            && locator.get("attemptSequence").is_none()
            && occurred_at_ms >= SYNC_LOCATOR_ATTEMPT_IDENTITY_SINCE_MS
        {
            if crate::versioned_document::stored_document_logical_key(
                &stored,
                SYNC_DOCUMENT_IDENTITY,
            )? != format!("{conversation_id}\u{1f}{sync_sequence:020}")
            {
                return Err(invalid_data(
                    "conversation sync retention index target differs",
                ));
            }
        } else {
            let (_, event_json) = sync_attempt_reference::materialize(
                database,
                transaction,
                &event_key,
                &stored,
                usize::MAX,
                false,
            )?;
            let event = serde_json::from_slice::<Value>(&event_json)
                .map_err(|_| invalid_data("conversation sync event is malformed"))?;
            if event.get("conversationId").and_then(Value::as_str) != Some(&conversation_id)
                || event.get("syncSeq").and_then(Value::as_u64) != Some(sync_sequence)
                || event.get("occurredAt").and_then(Value::as_u64) != Some(occurred_at_ms)
                || !index_locator_json_matches(&sync_age_index_value(&event)?, encoded_locator)
            {
                return Err(invalid_data(
                    "conversation sync retention index target differs",
                ));
            }
            if event.get("type").and_then(Value::as_str) == Some("attempt.event") {
                let attempt_id = event
                    .get("attemptId")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| invalid_data("attempt sync reference identity is malformed"))?;
                let attempt_sequence = event
                    .get("payload")
                    .and_then(|payload| payload.get("event"))
                    .and_then(|attempt_event| attempt_event.get("seq"))
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("attempt sync reference sequence is malformed"))?;
                let reference_key = attempt_sync_reference_key(
                    transaction,
                    attempt_id,
                    &conversation_id,
                    sync_sequence,
                )?;
                let reference = database
                    .entity_get(transaction, &reference_key)?
                    .ok_or_else(|| invalid_data("attempt sync reference is missing"))?;
                if reference.as_slice() != attempt_sequence.to_le_bytes() {
                    return Err(invalid_data("attempt sync reference target differs"));
                }
                database.entity_delete(transaction, reference_key)?;
            }
        }
        database.entity_delete(transaction, event_key)?;
        database.entity_delete(transaction, age_key.clone())?;
        deleted_rows += 1;
        processed += 1;
    }
    encode_response(&json!({
        "deletedRows": deleted_rows,
        "remaining": overflow || processed < candidates.len(),
    }))
}

enum CleanupCandidate {
    Delete {
        loaded: LoadedAttemptForUpdate,
        turn_id: String,
        directory_position: usize,
        entries: Vec<Map<String, Value>>,
    },
    Skip,
    Stale,
}

/// Validates one superseded-index entry against current authority. Anything
/// that no longer proves the Attempt is superseded, unreferenced, and intact
/// fails closed: the entry is either pruned as stale (the Attempt or its
/// supersession evidence is gone) or retained while the candidate is skipped.
fn cleanup_candidate(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    attempt_id: &str,
    superseded_at_ms: u64,
) -> io::Result<CleanupCandidate> {
    let Some(loaded) = load_attempt_for_update(database, transaction, attempt_id)? else {
        return Ok(CleanupCandidate::Stale);
    };
    if loaded.conversation_id != conversation_id {
        return Ok(CleanupCandidate::Stale);
    }
    let document = &loaded.document;
    if document.get("status").and_then(Value::as_str) != Some("superseded")
        || document.get("supersededAt").and_then(Value::as_u64) != Some(superseded_at_ms)
    {
        return Ok(CleanupCandidate::Stale);
    }
    let turn_id = document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?
        .to_owned();
    // A live Turn whose current attempt is this Attempt still references it;
    // a missing Turn is an integrity anomaly because Turn deletion removes
    // every owned Attempt. Neither may delete anything.
    let Some(stored_turn) = database.entity_get(
        transaction,
        &turn_key(transaction, conversation_id, &turn_id)?,
    )?
    else {
        return Ok(CleanupCandidate::Skip);
    };
    let turn = materialize_turn(database, transaction, &stored_turn)?;
    if turn.get("currentAttemptId").and_then(Value::as_str) == Some(attempt_id) {
        return Ok(CleanupCandidate::Skip);
    }
    // Retained conversation-sync replay data may still reference the Attempt;
    // only turn.sync.prune may release those fences.
    let reference_prefix = attempt_sync_reference_prefix(attempt_id)?;
    let (reference_start, reference_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_EVENT_SYNC_REFERENCE_NAMESPACE,
        &reference_prefix,
    )?;
    if !database
        .entity_scan(transaction, &reference_start, &reference_end, 1)?
        .is_empty()
    {
        return Ok(CleanupCandidate::Skip);
    }
    let entries = load_attempt_turn_directory(
        database,
        transaction,
        conversation_id,
        &turn_id,
        Some(attempt_id),
    )?;
    let Some(directory_position) = entries
        .iter()
        .position(|entry| directory_entry_text(entry, "attemptId").ok() == Some(attempt_id))
    else {
        return Ok(CleanupCandidate::Skip);
    };
    Ok(CleanupCandidate::Delete {
        loaded,
        turn_id,
        directory_position,
        entries,
    })
}

/// Deletes one validated superseded Attempt with its derived indexes, event
/// range, and exact Turn directory/count repair. The tenant-global Attempt
/// identity claim and creation-command idempotency records are retained so a
/// later create cannot ABA a deleted identity.
#[allow(clippy::too_many_arguments)]
fn delete_superseded_attempt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    attempt_id: &str,
    loaded: LoadedAttemptForUpdate,
    turn_id: &str,
    directory_position: usize,
    mut entries: Vec<Map<String, Value>>,
) -> io::Result<()> {
    let entry = entries.remove(directory_position);
    remove_directory_entry_indexes(database, transaction, conversation_id, &entry)?;
    store_attempt_turn_directory(database, transaction, conversation_id, turn_id, &entries)?;
    let count_key = attempt_turn_count_key(transaction, conversation_id, turn_id)?;
    let count = decode_u64(
        database.entity_get(transaction, &count_key)?,
        "turn attempt count is malformed",
    )?;
    let remaining = count
        .checked_sub(1)
        .ok_or_else(|| invalid_data("turn attempt count underflow"))?;
    if remaining == 0 {
        database.entity_delete(transaction, count_key)?;
    } else {
        database.entity_put(transaction, count_key, remaining.to_le_bytes().to_vec())?;
    }
    database.entity_delete(
        transaction,
        attempt_event_head_key(transaction, attempt_id)?,
    )?;
    let event_prefix = attempt_event_prefix(attempt_id)?;
    let (event_start, event_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_EVENT_NAMESPACE,
        &event_prefix,
    )?;
    database.entity_retire_range(transaction, &event_start, &event_end)?;
    crate::versioned_document::delete(
        database,
        transaction,
        loaded.key,
        "generation_attempts",
        attempt_id,
        Some(loaded.physical_version),
    )?;
    Ok(())
}

/// Bounded owner-scoped superseded-Attempt cleanup. The persistent
/// age-leading superseded index is scanned oldest-first; every candidate is
/// revalidated against the live Attempt, its owning Turn, and retained replay
/// fences before anything is written, and the whole round commits as one
/// authority transaction.
pub(crate) fn cleanup(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CleanupRequest,
) -> io::Result<Vec<u8>> {
    let cutoff_ms = request.now_ms.saturating_sub(request.retention_ms);
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_SUPERSEDED_INDEX_NAMESPACE,
        &[],
    )?;
    let rows = database.entity_scan(
        transaction,
        &start,
        &end,
        MAX_CLEANUP_INDEX_SCAN_ROWS_PER_TRANSACTION,
    )?;
    let mut scanned = 0_usize;
    let mut deleted_attempt_ids = Vec::new();
    let mut skipped = 0_usize;
    let mut pruned = 0_usize;
    let mut removed_archive_bytes = 0_u64;
    let mut limited = false;
    for (key, _) in &rows {
        let (superseded_at_ms, conversation_id, attempt_id) = decode_superseded_index_key(key)?;
        if superseded_at_ms > cutoff_ms {
            break;
        }
        scanned += 1;
        if deleted_attempt_ids.len() >= request.limit {
            limited = true;
            break;
        }
        match cleanup_candidate(
            database,
            transaction,
            &conversation_id,
            &attempt_id,
            superseded_at_ms,
        )? {
            CleanupCandidate::Stale => {
                database.entity_delete(transaction, key.clone())?;
                pruned += 1;
            }
            CleanupCandidate::Skip => {
                skipped += 1;
            }
            CleanupCandidate::Delete {
                loaded,
                turn_id,
                directory_position,
                entries,
            } => {
                // Raw archives are removed with a strict row budget; an
                // over-budget Attempt is left untouched for the next round.
                let Some(archive_bytes) = crate::raw_archive::delete_attempt(
                    database,
                    transaction,
                    &conversation_id,
                    &attempt_id,
                    MAX_CLEANUP_INDEX_SCAN_ROWS_PER_TRANSACTION,
                )?
                else {
                    skipped += 1;
                    continue;
                };
                delete_superseded_attempt(
                    database,
                    transaction,
                    &conversation_id,
                    &attempt_id,
                    loaded,
                    &turn_id,
                    directory_position,
                    entries,
                )?;
                database.entity_delete(transaction, key.clone())?;
                removed_archive_bytes = removed_archive_bytes
                    .checked_add(archive_bytes)
                    .ok_or_else(|| invalid_data("cleanup archive byte total overflow"))?;
                deleted_attempt_ids.push(attempt_id);
            }
        }
    }
    let deleted = deleted_attempt_ids.len();
    encode_response(&json!({
        "deletedAttempts": deleted,
        "deletedAttemptIds": deleted_attempt_ids,
        "skippedAttempts": skipped,
        "prunedIndexEntries": pruned,
        "scannedIndexEntries": scanned,
        "removedRawArchiveBytes": removed_archive_bytes,
        "moreCandidates": limited || rows.len() == MAX_CLEANUP_INDEX_SCAN_ROWS_PER_TRANSACTION,
        "backend": "tofu-db",
    }))
}
