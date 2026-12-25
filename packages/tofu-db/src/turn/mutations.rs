//! Turn mutations submodule.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;

use serde_json::json;
use serde_json::value::RawValue;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use uuid::Uuid;

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_ID_CLAIM_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_EVENT_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::MAX_TURN_COMPACTION_MATERIALIZED_BYTES;
use crate::generated_tofudb_ir::MAX_TURN_COMPACTION_PROJECTION_UPDATES;
use crate::generated_tofudb_ir::MAX_TURN_COMPACTION_REPARENTED_TURNS;
use crate::generated_tofudb_ir::TURN_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_SEARCH_DIRTY_NAMESPACE;
use crate::generated_tofudb_ir::TURN_TOMBSTONE_AGE_INDEX_NAMESPACE;

use super::attempts::{
    attempt_dispatch_worker, attempt_get, bind_accepted_capabilities, json_truthy,
    load_attempt_for_update, load_current_turn_for_attempt, public_attempt, store_attempt_document,
    update_attempt_turn_lifecycle,
};
use super::events_and_recovery::{event_record, pending_stop_matches};
use super::keys_and_indexes::{
    activity_index_key, after_key, append_attempt_event, append_attempt_turn_directory,
    append_settled_response_bytes, attempt_command_key, attempt_event_head_key,
    attempt_event_prefix, attempt_event_retention_index_key, attempt_event_retention_index_value,
    attempt_is_live, attempt_key, attempt_superseded_index_key, attempt_turn_count_key,
    attempt_turn_directory_key, conflict, conversation_prefix, conversation_sync_event,
    decode_age_index_identity, decode_attempt_locator, decode_tombstone_attempt_ids,
    decode_turn_value, decode_u64, directory_entry_text, dispatchable_index_key,
    dispatchable_index_value, effective_activity_timestamp, encode_activity_index_value,
    encode_attempt_locator, encode_lane_state, encode_response_raw, encode_tombstone_attempt_ids,
    encode_updated_index_value, entity_key, global_identity_claim_key, invalid_data, invalid_input,
    lane_compaction_index_key, lane_count_of, lane_has_live_attempt, lane_index_key,
    lane_last_turn_id, lane_prefix, lane_state_key, legacy_attempt_key,
    load_attempt_turn_directory, model_context_revision, not_found, projection_patch,
    put_attempt_timing_indexes, put_lane_compaction_index, put_legacy_recovery_index,
    read_lane_state, recovery_index_key, remove_directory_entry_indexes,
    scan_conversation_identity_namespace, scan_lane_compaction_metadata,
    serialize_document_with_raw_projection, set_lane_live_attempt, store_changed_lane_turn,
    store_delete_sync_event, store_projection_sync_event, store_sync_event,
    store_sync_retention_indexes, store_turn_upsert_sync_event, terminal_attempt_settled_at,
    tombstone_age_index_key, tombstone_index_key, turn_key, turn_logical_key, updated_index_key,
    validate_lane_compaction_metadata_target, AttemptEventAppend, AttemptLocator, CloneTurnSummary,
    CreatePairResponse, DeleteTurnRow, LaneState, QueueResumeResponse, DOCUMENT_IDENTITY,
    INDEX_PAGE_ROWS, MAX_CLONE_ROWS, MAX_DELETE_BRANCH_LANES, MAX_DELETE_ROWS,
    MAX_TOMBSTONE_PRUNE_ROWS, SYNC_DOCUMENT_IDENTITY, TOMBSTONE_RETENTION_MS,
};
use super::projection::{
    encode_response, fold_projection_initiator, materialize_projection_head, materialize_turn,
    projection_head_from_document, public_turn, py_string, retire_projection_head,
    retire_updated_projection_head, terminalize_restored_projection, visible_flow_kind,
    visible_shape, LoadedTurnForAttempt, ProjectionUpdateMode, StagedProjectionUpdate,
};
use super::reads::get;
use super::{
    event_retirement, metadata_summary, project_birth, recovery_index, typed_conflict,
    AppendSettledRequest, AttemptCreateRequest, AttemptDispatchWorkerRequest,
    AttendedAttemptDispatch, BranchCreateRequest, BranchDeleteRequest, CompactRequest,
    CreatePairRequest, EventRecordRequest, ProjectionUpdateRequest, QueueTransitionRequest,
    RelatedAnnounceRequest, SteerCommitRequest, TurnConflictKind, VisibleSyncRequest,
};

/// Refuse to discard later history nobody acknowledged by exact identity.
///
/// Regenerating a non-tail Turn supersedes its later lane tail and the branch
/// lanes rooted there, which can hold the owner's own later messages. The
/// discard needs an acknowledgement naming exactly the current closure; a
/// closure that changed since (a Turn arrived, or one was deleted) refuses
/// too. A lane tail, and every resume operation, discards nothing: their
/// closure is empty and needs none. Mirrors the SQL authority's
/// `_require_acknowledged_later_turn_discard`.
pub(super) fn require_acknowledged_later_turn_discard(
    acknowledged: Option<&BTreeSet<String>>,
    closure: &BTreeMap<String, DeleteTurnRow>,
) -> io::Result<()> {
    match acknowledged {
        None if closure.is_empty() => Ok(()),
        None => Err(typed_conflict(TurnConflictKind::LaterTurnsUnacknowledged)),
        Some(ids)
            if ids.len() == closure.len() && ids.iter().all(|id| closure.contains_key(id)) =>
        {
            Ok(())
        }
        Some(_) => Err(typed_conflict(TurnConflictKind::LaterTurnsChanged)),
    }
}

pub(super) fn attended_discard_review(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AttemptCreateRequest,
    target: &Value,
    rows: &BTreeMap<String, DeleteTurnRow>,
    dispatch: &AttendedAttemptDispatch,
) -> io::Result<Option<Value>> {
    let acknowledged = request.discard_later_turn_ids.as_ref();
    if rows.is_empty() && acknowledged.is_none_or(BTreeSet::is_empty) {
        return Ok(None);
    }
    if json_truthy(&target["projection"]["_branchLanes"])
        || rows
            .values()
            .any(|row| target["laneId"].as_str() != Some(row.lane_id.as_str()))
    {
        return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
    }
    let mut later = Vec::with_capacity(rows.len());
    for (id, row) in rows {
        let bytes = get(database, transaction, &request.conversation_id, id)?
            .ok_or_else(|| invalid_data("Later Turn for regeneration is missing"))?;
        let turn: Value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid_data("Later Turn for regeneration cannot be decoded"))?;
        if json_truthy(&turn["projection"]["_branchLanes"]) {
            return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
        }
        let content = turn["projection"]["content"].as_str().unwrap_or_default();
        let preview: String = content
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .chars()
            .take(160)
            .collect();
        later.push((
            row.ordinal,
            json!({
                "turnId":id,"laneId":row.lane_id,"actor":turn["actor"],"kind":turn["kind"],
                "status":turn["status"],"createdAt":turn["createdAt"],"preview":preview,
            }),
        ));
    }
    if acknowledged
        .is_some_and(|ids| ids.len() == rows.len() && ids.iter().all(|id| rows.contains_key(id)))
        && dispatch.reviewed_conversation_revision == Some(dispatch.conversation_revision)
    {
        return Ok(None);
    }
    later.sort_by_key(|(ordinal, _)| *ordinal);
    let turns: Vec<Value> = later.into_iter().map(|(_, turn)| turn).collect();
    let turn_ids: Vec<&Value> = turns.iter().map(|turn| &turn["turnId"]).collect();
    let (kind, message) = if acknowledged.is_none() {
        (
            "later_turns_unacknowledged",
            "Review the later Turns before discarding them.",
        )
    } else {
        (
            "later_turns_changed",
            "The conversation changed since those Turns were reviewed.",
        )
    };
    Ok(Some(json!({
        "ok":false,"error":{"kind":kind,"message":message},
        "laterTurns":{"count":turn_ids.len(),"turnIds":turn_ids,"turns":turns},
        "laterTurnsReviewRevision":dispatch.conversation_revision,
    })))
}

/// Resume may refresh only bounded display context, never submitted content.
/// Shared by semantic admission and direct transaction-IR validation.
pub(crate) fn valid_resume_input_update(update: &Map<String, Value>) -> bool {
    update.len() == 1
        && match update.get("contextSnapshot") {
            Some(Value::Null) => true,
            Some(Value::Object(context)) => context
                .get("snapshot")
                .and_then(Value::as_object)
                .is_some_and(|snapshot| {
                    serde_json::to_vec(snapshot)
                        .map(|bytes| bytes.len() <= 16 * 1024)
                        .unwrap_or(false)
                }),
            _ => false,
        }
}

pub(crate) fn valid_attended_input_edit(update: &Map<String, Value>) -> bool {
    use tofu_contracts::document_attachments::submitted_document_ids;
    use tofu_contracts::image_attachments::submitted_image_ids;
    use tofu_contracts::video_attachments::submitted_video_ids;

    let attachments = submitted_document_ids(update.get("attachments").unwrap_or(&Value::Null));
    let images = submitted_image_ids(update.get("images").unwrap_or(&Value::Null));
    let videos = submitted_video_ids(update.get("videos").unwrap_or(&Value::Null));
    update.keys().all(|key| {
        matches!(
            key.as_str(),
            "content"
                | "contextSnapshot"
                | "replyQuotes"
                | "convRefs"
                | "attachments"
                | "images"
                | "videos"
        )
    }) && attachments.is_ok()
        && update.get("images").is_none_or(Value::is_array)
        && images.is_ok()
        && update.get("videos").is_none_or(Value::is_array)
        && videos.is_ok()
        && update.get("replyQuotes").is_none_or(valid_reply_quotes)
        && update
            .get("convRefs")
            .is_none_or(valid_conversation_references)
        && update
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|text| {
                !text.trim().is_empty()
                    || update
                        .get("convRefs")
                        .is_some_and(has_conversation_references)
                    || attachments.is_ok_and(|ids| !ids.is_empty())
                    || images.is_ok_and(|ids| !ids.is_empty())
                    || videos.is_ok_and(|ids| !ids.is_empty())
            })
        && update.get("contextSnapshot").is_none_or(|context| {
            valid_resume_input_update(&Map::from_iter([(
                "contextSnapshot".into(),
                context.clone(),
            )]))
        })
}

pub(super) fn valid_reply_quotes(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|quotes| quotes.iter().all(Value::is_string))
}

pub(super) fn valid_conversation_references(value: &Value) -> bool {
    value.as_array().is_some_and(|refs| {
        refs.iter().all(|reference| {
            reference["id"].as_str().is_some_and(|id| !id.is_empty())
                && reference["title"].is_string()
        })
    })
}

pub(super) fn has_conversation_references(value: &Value) -> bool {
    value.as_array().is_some_and(|refs| !refs.is_empty())
}

pub(super) fn apply_attended_input_edit(
    parent: &Map<String, Value>,
    update: &Map<String, Value>,
) -> io::Result<Map<String, Value>> {
    let mut projection = parent
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("submitted turn projection is malformed"))?;
    let changed_text = projection.get("content") != update.get("content");
    if let Some(context) = update.get("contextSnapshot") {
        projection.remove("_ctx");
        if context.is_null() {
            projection.remove("contextSnapshot");
        } else {
            projection.insert(
                "contextSnapshot".into(),
                json!({
                    "blockId": "turn-context", "snapshot": context["snapshot"],
                }),
            );
        }
    }
    if let Some(quotes) = update.get("replyQuotes") {
        projection.insert("replyQuotes".into(), quotes.clone());
    }
    if let Some(references) = update.get("convRefs") {
        projection.insert("convRefs".into(), references.clone());
    }
    if !changed_text {
        return Ok(projection);
    }
    for key in tofu_contracts::turn_segments::ATTENDED_INPUT_TRANSLATION_KEYS {
        projection.remove(key);
    }
    projection.insert("content".into(), update["content"].clone());
    projection.insert("segments".into(), Value::Array(Vec::new()));
    crate::turn_projection_segments::stabilize_for_patch(&projection, "human", "completed")
}

pub(crate) fn stable_clone_identity(seed: &[u8; 32], domain: &[u8], source: &str) -> Uuid {
    let mut hasher = blake3::Hasher::new_keyed(seed);
    hasher.update(b"tofu-db.conversation-clone.v1\0");
    hasher.update(domain);
    hasher.update(&[0]);
    hasher.update(source.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn clone_projection_value(
    value: &Value,
    identity_seed: &[u8; 32],
    turn_ids: &BTreeMap<String, String>,
) -> Value {
    const RUNTIME_KEYS: &[&str] = &[
        "_activeAttemptId",
        "_attemptId",
        "_authoritativeActiveTaskIds",
        "_commandPending",
        "_flowRunId",
        "_msgId",
        "_needsStart",
        "_runId",
        "_streamCursor",
        "_streaming",
        "activeTaskId",
        "approvalRequired",
        "attemptId",
        "isStreaming",
        "runId",
    ];
    const TASK_ID_KEYS: &[&str] = &["_proactiveTaskId", "_taskId", "_translateTaskId", "taskId"];
    match value {
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| clone_projection_value(value, identity_seed, turn_ids))
                .collect(),
        ),
        Value::Object(source) => {
            let mut cloned = Map::new();
            for (key, value) in source {
                if RUNTIME_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if matches!(key.as_str(), "_turnId" | "turnId") {
                    if let Some(source_id) = value.as_str() {
                        if let Some(destination_id) = turn_ids.get(source_id) {
                            cloned.insert(key.clone(), Value::String(destination_id.clone()));
                        }
                    }
                    continue;
                }
                if TASK_ID_KEYS.contains(&key.as_str()) {
                    if let Some(source_id) = value.as_str().filter(|value| !value.is_empty()) {
                        cloned.insert(
                            key.clone(),
                            Value::String(format!(
                                "clone-task-{}",
                                stable_clone_identity(identity_seed, b"task", source_id)
                            )),
                        );
                    }
                    continue;
                }
                if matches!(key.as_str(), "archiveId" | "_compactionArchiveId") {
                    if let Some(source_id) = value.as_str().filter(|value| !value.is_empty()) {
                        cloned.insert(
                            key.clone(),
                            Value::String(format!(
                                "clone-archive-{}",
                                stable_clone_identity(identity_seed, b"archive", source_id)
                            )),
                        );
                    }
                    continue;
                }
                cloned.insert(
                    key.clone(),
                    clone_projection_value(value, identity_seed, turn_ids),
                );
            }
            Value::Object(cloned)
        }
        _ => value.clone(),
    }
}

pub(crate) fn clone_conversation_turns(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    source_conversation_id: &str,
    destination_conversation_id: &str,
    identity_seed: [u8; 32],
    cloned_at_ms: u64,
) -> io::Result<CloneTurnSummary> {
    // The destination's message stream is rewritten by the clone: archive
    // reads there fall back to the exact lane read until appends rebuild.
    crate::transcript_archive::invalidate(database, transaction, destination_conversation_id)?;
    let prefix = conversation_prefix(source_conversation_id)?;
    let rows = scan_conversation_identity_namespace(
        database,
        transaction,
        TURN_DOCUMENT_NAMESPACE,
        &prefix,
        MAX_CLONE_ROWS,
    )?;
    let source_epoch =
        crate::conversation_header::execution_epoch(database, transaction, source_conversation_id)?;
    // Identity remapping must be complete before any projection is rewritten,
    // yet a long agent conversation is far larger than one authority document.
    // Pass one therefore retains only Turn identities; pass two materializes,
    // rewrites and stores one Turn at a time, so peak memory is one Turn rather
    // than the whole transcript (2026-10-22: cloning a 26 MB conversation could
    // never succeed, every attempt exhausted the 8 MiB aggregate projection
    // ceiling and surfaced as an unavailable storage service).
    let mut turn_ids = BTreeMap::new();
    for (_, stored) in &rows {
        let turn = public_turn(
            materialize_turn(database, transaction, stored)?,
            source_epoch,
        )?;
        let source_turn_id = turn
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("source Turn identity is malformed"))?;
        let destination_turn_id =
            stable_clone_identity(&identity_seed, b"turn", source_turn_id).to_string();
        if turn_ids
            .insert(source_turn_id.to_owned(), destination_turn_id)
            .is_some()
        {
            return Err(invalid_data("source Turn identity is duplicated"));
        }
    }
    for destination_turn_id in turn_ids.values() {
        let claim_key =
            global_identity_claim_key(transaction, TURN_ID_CLAIM_NAMESPACE, destination_turn_id)?;
        if database.entity_get(transaction, &claim_key)?.is_some() {
            return Err(conflict("cloned Turn identity already exists"));
        }
    }

    let mut lane_counts = BTreeMap::<String, u64>::new();
    let mut lane_heads = BTreeMap::<String, u64>::new();
    let mut lane_ordinals = BTreeSet::<(String, u64)>::new();
    let claim_owner = transaction.owner_user_id().to_be_bytes().to_vec();
    for (_, stored) in &rows {
        let source_turn = public_turn(
            materialize_turn(database, transaction, stored)?,
            source_epoch,
        )?;
        let source = source_turn
            .as_object()
            .ok_or_else(|| invalid_data("source Turn is malformed"))?;
        let source_turn_id = source
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("source Turn identity is malformed"))?;
        let destination_turn_id = turn_ids
            .get(source_turn_id)
            .ok_or_else(|| invalid_data("cloned Turn identity is missing"))?
            .clone();
        let lane_id = source
            .get("laneId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("source Turn lane is malformed"))?
            .to_owned();
        let ordinal = source
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("source Turn ordinal is malformed"))?;
        if !lane_ordinals.insert((lane_id.clone(), ordinal)) {
            return Err(invalid_data("source Turn lane ordinal is duplicated"));
        }
        let actor = source
            .get("actor")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("source Turn actor is malformed"))?;
        let kind = source
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("source Turn kind is malformed"))?;
        let source_status = source
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("source Turn status is malformed"))?;
        let is_live = matches!(source_status, "pending" | "running");
        let status = if is_live {
            "interrupted"
        } else {
            source_status
        };
        let created_at_ms = source
            .get("createdAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("source Turn creation timestamp is malformed"))?;
        let source_updated_at_ms = source
            .get("updatedAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("source Turn update timestamp is malformed"))?;
        let updated_at_ms = if is_live {
            cloned_at_ms
        } else {
            source_updated_at_ms
        };
        let parent_turn_id = match source.get("parentTurnId") {
            None | Some(Value::Null) => Value::Null,
            Some(Value::String(parent)) => Value::String(
                turn_ids
                    .get(parent)
                    .ok_or_else(|| invalid_data("source Turn parent is missing"))?
                    .clone(),
            ),
            Some(_) => return Err(invalid_data("source Turn parent is malformed")),
        };
        let mut projection = clone_projection_value(
            source
                .get("projection")
                .ok_or_else(|| invalid_data("source Turn projection is missing"))?,
            &identity_seed,
            &turn_ids,
        );
        if is_live {
            terminalize_restored_projection(&mut projection);
        }
        // The bound is the per-document one the versioned write enforces: the
        // transcript's total size is not a document and must never be capped by
        // one. Large projections stage as shared-storage blobs, so an arbitrary
        // amount of aggregate text stays inside the transaction envelope bound.
        if serde_json::to_vec(&projection)
            .map_err(|_| invalid_data("cloned Turn projection cannot be encoded"))?
            .len()
            > crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES
        {
            return Err(crate::resource_exhaustion::domain_bound(
                "cloned Turn exceeds its document bound",
            ));
        }
        let settlement = if is_live {
            json!({
                "outcome": "interrupted",
                "cause": "conversation_cloned_snapshot",
                "resumeOptions": []
            })
        } else {
            source
                .get("settlement")
                .cloned()
                .ok_or_else(|| invalid_data("source Turn settlement is missing"))?
        };
        let activity_timestamp =
            effective_activity_timestamp(projection.get("timestamp"), created_at_ms);
        let document = json!({
            "turnId": destination_turn_id,
            "presentationId": destination_turn_id,
            "conversationId": destination_conversation_id,
            "laneId": lane_id,
            "parentTurnId": parent_turn_id,
            "ordinal": ordinal,
            "actor": actor,
            "kind": kind,
            "runId": "",
            "status": status,
            "currentAttemptId": null,
            "projection": projection,
            "projectionRevision": 1,
            "settlement": settlement,
            "createdAt": created_at_ms,
            "updatedAt": updated_at_ms,
            "_executionEpoch": 0
        });
        let document_key = turn_key(
            transaction,
            destination_conversation_id,
            &destination_turn_id,
        )?;
        let (_, stored) = metadata_summary::put_document(
            database,
            transaction,
            crate::versioned_document::PutRequest {
                key: document_key,
                namespace: DOCUMENT_IDENTITY.to_owned(),
                logical_key: turn_logical_key(destination_conversation_id, &destination_turn_id),
                value_json: serde_json::to_vec(&document)
                    .map_err(|_| invalid_data("cloned Turn cannot be encoded"))?,
                expected_version: Some(0),
                updated_at_ms: cloned_at_ms,
            },
            crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
        )?;
        database.entity_put(
            transaction,
            global_identity_claim_key(transaction, TURN_ID_CLAIM_NAMESPACE, &destination_turn_id)?,
            claim_owner.clone(),
        )?;
        database.entity_put(
            transaction,
            lane_index_key(transaction, destination_conversation_id, &lane_id, ordinal)?,
            stored,
        )?;
        put_lane_compaction_index(
            database,
            transaction,
            document
                .as_object()
                .ok_or_else(|| invalid_data("cloned Turn cannot be indexed"))?,
        )?;
        if lane_id == "main" {
            database.entity_put(
                transaction,
                activity_index_key(transaction, destination_conversation_id, ordinal)?,
                encode_activity_index_value(activity_timestamp),
            )?;
        }
        database.entity_put(
            transaction,
            updated_index_key(
                transaction,
                destination_conversation_id,
                updated_at_ms,
                &destination_turn_id,
            )?,
            encode_updated_index_value(&destination_turn_id, 1)?,
        )?;
        *lane_counts.entry(lane_id.clone()).or_default() += 1;
        lane_heads
            .entry(lane_id)
            .and_modify(|head| *head = (*head).max(ordinal))
            .or_insert(ordinal);
    }
    for (lane_id, count) in &lane_counts {
        database.entity_put(
            transaction,
            lane_state_key(transaction, destination_conversation_id, lane_id)?,
            encode_lane_state(&LaneState {
                head: lane_heads[lane_id],
                count: Some(*count),
                // The clone path does not track the destination tail: the
                // next append's one legacy rescan re-seeds it.
                last_turn_id: None,
            }),
        )?;
    }
    crate::search_dirty::mark(
        database,
        transaction,
        TURN_SEARCH_DIRTY_NAMESPACE,
        destination_conversation_id,
    )?;
    Ok(CloneTurnSummary {
        turn_count: turn_ids.len(),
        main_count: lane_counts.get("main").copied().unwrap_or(0),
    })
}

/// Immutable bytes minted only by this module's settled-append producer.
/// The outer response has exactly attempt/conversationRevision/turn, no `ok`
/// or root Serde marker. Source document staging validates the raw projection
/// before it is spliced here. This proves receipt eligibility only; semantic
/// response integrity/depth validation remains mandatory.
pub(crate) struct SettledAppendResponse {
    pub(super) bytes: Vec<u8>,
}
impl SettledAppendResponse {
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

#[cfg(test)]
pub(crate) fn append_settled(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AppendSettledRequest,
) -> io::Result<Vec<u8>> {
    append_settled_with_receipt_proof(database, transaction, request)
        .map(SettledAppendResponse::into_bytes)
}

pub(crate) fn append_settled_with_receipt_proof(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AppendSettledRequest,
) -> io::Result<SettledAppendResponse> {
    append_settled_with_config(database, transaction, request, None)
}

pub(crate) fn append_settled_with_config(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AppendSettledRequest,
    execution_config: Option<Value>,
) -> io::Result<SettledAppendResponse> {
    let _semantic_timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_SEMANTIC);
    let _ta_claims = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_CLAIMS);
    let turn_claim_key =
        global_identity_claim_key(transaction, TURN_ID_CLAIM_NAMESPACE, &request.turn_id)?;
    if database.entity_get(transaction, &turn_claim_key)?.is_some() {
        return Err(conflict("turn identity already exists"));
    }
    let attempt_claim_key = request
        .attempt_id
        .as_deref()
        .map(|attempt_id| {
            global_identity_claim_key(transaction, ATTEMPT_ID_CLAIM_NAMESPACE, attempt_id)
        })
        .transpose()?;
    if let Some(claim_key) = &attempt_claim_key {
        if database.entity_get(transaction, claim_key)?.is_some() {
            return Err(conflict("attempt identity already exists"));
        }
    }
    let claim_owner = transaction.owner_user_id().to_be_bytes().to_vec();
    // Fused ensure + epoch + advance: one header load/store per append on the
    // hot path (see conversation_header::advance_for_turn_append). The
    // revision is consumed by the sync event and response below; the
    // transaction aborts atomically if any later step fails, so performing
    // the advance here is equivalent to the legacy end-of-function call.
    drop(_ta_claims);
    let _ta_header = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_HEADER);
    let (execution_epoch, revision) = crate::conversation_header::advance_for_turn_append(
        database,
        transaction,
        &request.conversation_id,
        &request.defaults,
        request.created_at_ms,
        request.committed_at_ms,
        request.lane_id == "main",
    )?;
    drop(_ta_header);
    let _ta_lane = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_LANE_READS);
    let _head_key = entity_key(
        transaction,
        TURN_LANE_HEAD_NAMESPACE,
        &lane_prefix(&request.conversation_id, &request.lane_id)?,
    )?;
    // Fused lane bookkeeping (2026-09-20): one witness-verified read carries
    // head ordinal, exact lane count, and the predecessor identity; the
    // legacy head/count/scan triple-descent survives only for legacy rows.
    let head_key = lane_state_key(transaction, &request.conversation_id, &request.lane_id)?;
    let lane_state = read_lane_state(
        database,
        transaction,
        &request.conversation_id,
        &request.lane_id,
    )?;
    let ordinal = lane_state
        .as_ref()
        .map(|state| {
            state
                .head
                .checked_add(1)
                .ok_or_else(|| invalid_data("turn lane ordinal overflow"))
        })
        .transpose()?
        .unwrap_or(0);
    let lane_count = lane_count_of(
        database,
        transaction,
        &request.conversation_id,
        &request.lane_id,
        lane_state.as_ref(),
    )?
    .checked_add(1)
    .ok_or_else(|| invalid_data("turn lane count overflow"))?;
    let parent_turn_id = match lane_last_turn_id(
        database,
        transaction,
        &request.conversation_id,
        &request.lane_id,
        lane_state.as_ref(),
    )? {
        None => Value::Null,
        Some(turn_id) => Value::String(turn_id),
    };
    let next_lane_state = LaneState {
        head: ordinal,
        count: Some(lane_count),
        last_turn_id: Some(request.turn_id.clone()),
    };
    drop(_ta_lane);
    let _ta_projection =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_PROJECTION);
    let settlement = match serde_json::from_slice::<Value>(&request.settlement_json) {
        Ok(Value::Object(map)) => map,
        _ => return Err(invalid_input("turn settlement must be an object")),
    };
    let activity_timestamp =
        effective_activity_timestamp(request.projection_timestamp.as_ref(), request.created_at_ms);
    // The compiler's canonical RawValue escape IS the stored projection
    // form: its bytes splice into the document, the sync event and the
    // response verbatim — no second typed parse/escape of the content on
    // this path. For compact producers this is byte-identical to the former
    // typed re-escape; non-canonical spellings stay self-consistent under
    // replay, exactly like the receipt canonical layer.
    let projection_bytes = &request.projection_json;
    let projection_json_len = projection_bytes.len();
    drop(_ta_projection);
    let _ta_document = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_DOCUMENT);
    let mut document = json!({
        "turnId": request.turn_id,
        "presentationId": request.turn_id,
        "conversationId": request.conversation_id,
        "laneId": request.lane_id,
        "parentTurnId": parent_turn_id,
        "ordinal": ordinal,
        "actor": request.actor,
        "kind": request.kind,
        "runId": request.run_id,
        "status": request.status,
        "currentAttemptId": request.attempt_id,
        "projectionRevision": 1,
        "createdAt": request.created_at_ms,
        "updatedAt": request.created_at_ms,
        "_executionEpoch": execution_epoch
    });
    // The in-memory placeholder never reaches the stored bytes: both
    // serialization points splice `projection_bytes` over the entry, and
    // the terminalize path (restored-document epoch mismatch) parses the
    // projection lazily on demand instead.
    document
        .as_object_mut()
        .expect("turn document literal is an object")
        .insert("projection".to_owned(), Value::Object(Map::new()));
    document
        .as_object_mut()
        .expect("turn document literal is an object")
        .insert("settlement".to_owned(), Value::Object(settlement));
    // The stored document serializes canonically except that the projection
    // field reuses the exact bytes escaped above, never a second escape.
    let document_json = serialize_document_with_raw_projection(
        document
            .as_object()
            .ok_or_else(|| invalid_data("turn document is not an object"))?,
        projection_bytes,
    )?;
    let document_key = turn_key(transaction, &request.conversation_id, &request.turn_id)?;
    let (_, stored) = metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: document_key.clone(),
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(&request.conversation_id, &request.turn_id),
            value_json: document_json,
            expected_version: Some(0),
            updated_at_ms: request.committed_at_ms,
        },
        usize::MAX,
    )?;
    drop(_ta_document);
    let _ta_indexes = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_INDEXES);
    database.entity_put(transaction, turn_claim_key, claim_owner.clone())?;
    database.entity_put(
        transaction,
        updated_index_key(
            transaction,
            &request.conversation_id,
            request.created_at_ms,
            &request.turn_id,
        )?,
        encode_updated_index_value(&request.turn_id, 1)?,
    )?;
    database.entity_put(
        transaction,
        lane_index_key(
            transaction,
            &request.conversation_id,
            &request.lane_id,
            ordinal,
        )?,
        stored,
    )?;
    put_lane_compaction_index(
        database,
        transaction,
        document
            .as_object()
            .ok_or_else(|| invalid_data("Turn cannot be indexed"))?,
    )?;
    if request.lane_id == "main" {
        database.entity_put(
            transaction,
            activity_index_key(transaction, &request.conversation_id, ordinal)?,
            encode_activity_index_value(activity_timestamp),
        )?;
    }
    database.entity_put(transaction, head_key, encode_lane_state(&next_lane_state))?;
    drop(_ta_indexes);
    let _ta_dirty = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_DIRTY);
    let settled_revision = document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    crate::search_dirty::mark_turn(
        database,
        transaction,
        &request.conversation_id,
        &request.turn_id,
        settled_revision,
    )?;
    drop(_ta_dirty);
    // Move the document map into the public projection instead of a
    // serialize + re-parse round trip.
    let _ta_sync = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_SYNC);
    let document_map = match document {
        Value::Object(map) => map,
        _ => return Err(invalid_data("turn document is not an object")),
    };
    let turn = public_turn(document_map, execution_epoch)?;
    let attempt = request.attempt_id.as_ref().map(|attempt_id| {
        let mut document = json!({
            "attemptId": attempt_id,
            "conversationId": request.conversation_id,
            "turnId": request.turn_id,
            "commandId": request.command_id,
            "taskId": "",
            "operation": "ingest",
            "status": request.status,
            "baseProjectionRevision": 0,
            "resumeAnchor": {},
            "createdAt": request.created_at_ms,
            "startedAt": request.created_at_ms,
            "settledAt": request.created_at_ms
        });
        if request.status == "superseded" {
            document
                .as_object_mut()
                .expect("attempt literal is an object")
                .insert(
                    "supersededAt".to_owned(),
                    Value::from(request.created_at_ms),
                );
        }
        if let Some(config) = execution_config {
            document["_config"] = config;
        }
        document
    });
    if let (Some(attempt_id), Some(attempt)) = (&request.attempt_id, &attempt) {
        let command_key =
            attempt_command_key(transaction, &request.conversation_id, &request.command_id)?;
        if database.entity_get(transaction, &command_key)?.is_some() {
            return Err(conflict("attempt command identity already exists"));
        }
        crate::versioned_document::put(
            database,
            transaction,
            crate::versioned_document::PutRequest {
                key: attempt_key(transaction, &request.conversation_id, attempt_id)?,
                namespace: "generation_attempts".to_owned(),
                logical_key: attempt_id.clone(),
                value_json: serde_json::to_vec(attempt)
                    .map_err(|_| invalid_data("attempt cannot be encoded"))?,
                expected_version: Some(0),
                updated_at_ms: request.committed_at_ms,
            },
        )?;
        if let Some(attempt_document) = attempt.as_object() {
            if let Some(settled_at_ms) = terminal_attempt_settled_at(attempt_document)? {
                database.entity_put(
                    transaction,
                    attempt_event_retention_index_key(transaction, settled_at_ms, attempt_id)?,
                    attempt_event_retention_index_value(attempt_document, 1)?,
                )?;
            }
        }
        if request.status == "superseded" {
            database.entity_put(
                transaction,
                attempt_superseded_index_key(
                    transaction,
                    request.created_at_ms,
                    &request.conversation_id,
                    attempt_id,
                )?,
                Vec::new(),
            )?;
        }
        append_attempt_turn_directory(
            database,
            transaction,
            &request.conversation_id,
            &request.turn_id,
            None,
            attempt
                .as_object()
                .ok_or_else(|| invalid_data("attempt cannot be indexed"))?,
        )?;
        database.entity_put(
            transaction,
            attempt_claim_key
                .clone()
                .ok_or_else(|| invalid_data("attempt claim key is missing"))?,
            encode_attempt_locator(transaction.owner_user_id(), &request.conversation_id)?,
        )?;
        let attempt_document = attempt
            .as_object()
            .ok_or_else(|| invalid_data("attempt cannot be indexed"))?;
        if attempt_is_live(attempt_document) {
            put_legacy_recovery_index(
                database,
                transaction,
                request.created_at_ms,
                attempt_document,
                projection_json_len,
            )?;
            set_lane_live_attempt(
                database,
                transaction,
                &request.conversation_id,
                &request.lane_id,
                &request.turn_id,
                attempt_id,
                true,
            )?;
        }
        database.entity_put(transaction, command_key, attempt_id.as_bytes().to_vec())?;
        database.entity_put(
            transaction,
            attempt_turn_count_key(transaction, &request.conversation_id, &request.turn_id)?,
            1_u64.to_le_bytes().to_vec(),
        )?;
    }
    // Serialize the public turn exactly once, splicing the same projection
    // bytes: the sync event and the response embed those bytes verbatim
    // instead of re-escaping or re-validating the content (byte-identical,
    // pinned by the raw-encoding tests).
    // Maintain the compact transcript archive in the same transaction:
    // hydration then reads a handful of page documents instead of
    // materializing every turn document. Only this append path maintains
    // the archive; every other lane mutation invalidates it.
    let turn_map = match turn {
        Value::Object(map) => map,
        _ => return Err(invalid_data("public turn is not an object")),
    };
    let turn_bytes = serialize_document_with_raw_projection(&turn_map, projection_bytes)?;
    store_sync_event(
        database,
        transaction,
        request,
        &turn_bytes,
        attempt.as_ref(),
        revision,
    )?;
    append_settled_response_bytes(&attempt, revision, &turn_bytes)
        .map(|bytes| SettledAppendResponse { bytes })
}

fn stage_created_turn(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &Map<String, Value>,
    committed_at_ms: u64,
) -> io::Result<Value> {
    let text = |field: &str| {
        document
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("new Turn identity is malformed"))
    };
    let conversation_id = text("conversationId")?;
    let turn_id = text("turnId")?;
    let lane_id = text("laneId")?;
    let ordinal = document
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("new Turn ordinal is malformed"))?;
    let created_at_ms = document
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("new Turn timestamp is malformed"))?;
    let claim = global_identity_claim_key(transaction, TURN_ID_CLAIM_NAMESPACE, turn_id)?;
    if database.entity_get(transaction, &claim)?.is_some() {
        return Err(conflict("turn identity already exists"));
    }
    let key = turn_key(transaction, conversation_id, turn_id)?;
    let (_, stored) = metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: key.clone(),
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(conversation_id, turn_id),
            value_json: serde_json::to_vec(&Value::Object(document.clone()))
                .map_err(|_| invalid_data("new Turn cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: committed_at_ms,
        },
        usize::MAX,
    )?;
    database.entity_put(
        transaction,
        claim,
        transaction.owner_user_id().to_be_bytes().to_vec(),
    )?;
    database.entity_put(
        transaction,
        lane_index_key(transaction, conversation_id, lane_id, ordinal)?,
        stored,
    )?;
    put_lane_compaction_index(database, transaction, document)?;
    database.entity_put(
        transaction,
        updated_index_key(transaction, conversation_id, created_at_ms, turn_id)?,
        encode_updated_index_value(turn_id, 1)?,
    )?;
    if lane_id == "main" {
        let activity = effective_activity_timestamp(
            document
                .get("projection")
                .and_then(Value::as_object)
                .and_then(|p| p.get("timestamp")),
            created_at_ms,
        );
        database.entity_put(
            transaction,
            activity_index_key(transaction, conversation_id, ordinal)?,
            encode_activity_index_value(activity),
        )?;
    }
    let execution_epoch = document
        .get("_executionEpoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("new Turn execution epoch is malformed"))?;
    public_turn(document.clone(), execution_epoch)
}

fn stage_created_attempt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &Map<String, Value>,
    projection_bytes: usize,
    committed_at_ms: u64,
) -> io::Result<()> {
    let text = |field: &str| {
        document
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("new attempt identity is malformed"))
    };
    let attempt_id = text("attemptId")?;
    let conversation_id = text("conversationId")?;
    let turn_id = text("turnId")?;
    let command_id = text("commandId")?;
    let count_key = attempt_turn_count_key(transaction, conversation_id, turn_id)?;
    let next_count = decode_u64(
        database.entity_get(transaction, &count_key)?,
        "attempt Turn count is malformed",
    )?
    .checked_add(1)
    .ok_or_else(|| invalid_data("attempt Turn count overflow"))?;
    let created_at_ms = document
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("new attempt timestamp is malformed"))?;
    let claim = global_identity_claim_key(transaction, ATTEMPT_ID_CLAIM_NAMESPACE, attempt_id)?;
    if database.entity_get(transaction, &claim)?.is_some() {
        return Err(conflict("attempt identity already exists"));
    }
    let command = attempt_command_key(transaction, conversation_id, command_id)?;
    if database.entity_get(transaction, &command)?.is_some() {
        return Err(conflict("attempt command identity already exists"));
    }
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: attempt_key(transaction, conversation_id, attempt_id)?,
            namespace: "generation_attempts".to_owned(),
            logical_key: attempt_id.to_owned(),
            value_json: serde_json::to_vec(&Value::Object(document.clone()))
                .map_err(|_| invalid_data("new attempt cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: committed_at_ms,
        },
    )?;
    append_attempt_turn_directory(
        database,
        transaction,
        conversation_id,
        turn_id,
        None,
        document,
    )?;
    database.entity_put(
        transaction,
        claim,
        encode_attempt_locator(transaction.owner_user_id(), conversation_id)?,
    )?;
    database.entity_put(transaction, command, attempt_id.as_bytes().to_vec())?;
    database.entity_put(transaction, count_key, next_count.to_le_bytes().to_vec())?;
    put_attempt_timing_indexes(database, transaction, document)?;
    if attempt_is_live(document) {
        put_legacy_recovery_index(
            database,
            transaction,
            created_at_ms,
            document,
            projection_bytes,
        )?;
    } else if let Some(settled_at_ms) = terminal_attempt_settled_at(document)? {
        database.entity_put(
            transaction,
            attempt_event_retention_index_key(transaction, settled_at_ms, attempt_id)?,
            attempt_event_retention_index_value(document, 1)?,
        )?;
    }
    Ok(())
}

fn create_pair_replay_attempt_id(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CreatePairRequest,
) -> io::Result<Option<String>> {
    let command_key =
        attempt_command_key(transaction, &request.conversation_id, &request.command_id)?;
    if let Some(existing_id) = database.entity_get(transaction, &command_key)? {
        return std::str::from_utf8(&existing_id)
            .map(|attempt_id| Some(attempt_id.to_owned()))
            .map_err(|_| invalid_data("attempt command identity is malformed"));
    }
    // The lane may already point at the accepted attempt for this command even
    // when its command-key row is missing (pre-index/legacy state). Match the
    // stored command identity before reporting an in-progress conflict.
    let Some((attempt_id, _)) = crate::turn::dispatchable_index::single_live_attempt(
        database,
        transaction,
        &request.conversation_id,
        &request.lane_id,
    )?
    else {
        return Ok(None);
    };
    let loaded = load_attempt_for_update(database, transaction, &attempt_id)?
        .ok_or_else(|| invalid_data("lane live attempt target is missing"))?;
    if loaded.conversation_id != request.conversation_id
        || loaded.document.get("attemptId").and_then(Value::as_str) != Some(attempt_id.as_str())
    {
        return Err(invalid_data("lane live attempt target differs"));
    }
    if loaded.document.get("commandId").and_then(Value::as_str) == Some(request.command_id.as_str())
    {
        Ok(Some(attempt_id))
    } else {
        Ok(None)
    }
}

fn encode_create_pair_replay(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CreatePairRequest,
    existing_id: &str,
) -> io::Result<Vec<u8>> {
    let loaded = load_attempt_for_update(database, transaction, existing_id)?
        .ok_or_else(|| invalid_data("attempt command target is missing"))?;
    let output_turn_id = loaded
        .document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?;
    let output = get(
        database,
        transaction,
        &request.conversation_id,
        output_turn_id,
    )?
    .ok_or_else(|| invalid_data("attempt Turn is missing"))?;
    let output: Value =
        serde_json::from_slice(&output).map_err(|_| invalid_data("Turn response is malformed"))?;
    let submitted = match output.get("parentTurnId").and_then(Value::as_str) {
        Some(turn_id) => get(database, transaction, &request.conversation_id, turn_id)?
            .map(|bytes| {
                serde_json::from_slice::<Value>(&bytes)
                    .map_err(|_| invalid_data("Turn response is malformed"))
            })
            .transpose()?,
        None => None,
    };
    let attempt = public_attempt(&loaded.document)?;
    let queue_id = loaded
        .document
        .get("_queueId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let queue_pending =
        loaded.document.get("_queueState").and_then(Value::as_str) == Some("pending");
    let mut result = json!({
        "submittedTurn": submitted,
        "turn": output,
        "attempt": attempt,
        "conversationRevision": crate::conversation_header::revision(database, transaction, &request.conversation_id)?,
        "streamCursor": 1,
        "idempotentReplay": true,
        "_needsStart": attempt.get("status").and_then(Value::as_str) == Some("pending")
            && attempt.get("taskId").and_then(Value::as_str) == Some("") && !queue_pending
    });
    if queue_pending {
        if let Some(mut item) = crate::queue::item_by_id(database, transaction, queue_id)? {
            if let Some(map) = item.as_object_mut() {
                map.remove("deduped");
            }
            result["queued"] = Value::Bool(true);
            result["queueId"] = Value::String(queue_id.to_owned());
            result["position"] = item.get("position").cloned().unwrap_or(Value::Null);
            result["queueItem"] = item;
        }
    }
    encode_response(&result)
}

pub(crate) fn create_pair(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CreatePairRequest,
) -> io::Result<Vec<u8>> {
    if let Some(birth) = &request.project_birth {
        return project_birth::create_pair(database, transaction, request, birth);
    }
    if let Some(existing_id) = create_pair_replay_attempt_id(database, transaction, request)? {
        return encode_create_pair_replay(database, transaction, request, &existing_id);
    }

    if let Some(scope) = request
        .config
        .get(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
    {
        let scope: tofu_contracts::coordinator_report::ReportScope =
            serde_json::from_value(scope.clone()).map_err(|_| {
                crate::semantic_executor::validation_fence("Invalid Coordinator Turn scope")
            })?;
        if scope.owner != transaction.owner_user_id()
            || scope.coordinator_id != request.conversation_id
            || request.lane_id != "main"
            || request.input_actor != "human"
            || request.output_actor != "assistant"
            || request.dispatch_principal.is_none()
            || request.require_new_conversation
        {
            return Err(crate::semantic_executor::validation_fence(
                "Coordinator scope requires an attended reply in its current conversation",
            ));
        }
        crate::coordinator_report_publication::require_scope(database, transaction, &scope)?;
    }
    if pending_stop_matches(
        database,
        transaction,
        &request.conversation_id,
        request.config.get("_dispatchRequestStartedAtMs"),
        request.created_at_ms,
    )? {
        return encode_response(&json!({"aborted": true}));
    }
    if request.require_new_conversation
        && crate::conversation_header::active_exists(
            database,
            transaction,
            &request.conversation_id,
        )?
    {
        return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
    }
    crate::conversation_header::ensure_for_turn(
        database,
        transaction,
        &request.conversation_id,
        &request.defaults,
        request.created_at_ms,
        request.committed_at_ms,
    )?;
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    if let Some(parent_id) = &request.parent_turn_id {
        if get(database, transaction, &request.conversation_id, parent_id)?.is_none() {
            return Err(typed_conflict(TurnConflictKind::ParentInvalid));
        }
    }
    if let Some(expected) = request.expected_conversation_revision {
        let revision =
            crate::conversation_header::revision(database, transaction, &request.conversation_id)?;
        if revision != expected {
            return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
        }
    }
    if let Some(expected) = request.expected_parent_projection_revision {
        let parent_id = request
            .parent_turn_id
            .as_ref()
            .ok_or_else(|| typed_conflict(TurnConflictKind::ParentInvalid))?;
        let encoded = get(database, transaction, &request.conversation_id, parent_id)?
            .ok_or_else(|| typed_conflict(TurnConflictKind::ParentInvalid))?;
        let parent: Value = serde_json::from_slice(&encoded)
            .map_err(|error| invalid_data(&format!("invalid recovery parent: {error}")))?;
        if parent.get("projectionRevision").and_then(Value::as_u64) != Some(expected) {
            return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
        }
    }
    if ((request.input_actor == "human" && request.queue_binding.is_none())
        || request.require_lane_idle)
        && lane_has_live_attempt(
            database,
            transaction,
            &request.conversation_id,
            &request.lane_id,
        )?
    {
        return Err(typed_conflict(TurnConflictKind::InProgress));
    }
    let head_key = entity_key(
        transaction,
        TURN_LANE_HEAD_NAMESPACE,
        &lane_prefix(&request.conversation_id, &request.lane_id)?,
    )?;
    let lane_state = read_lane_state(
        database,
        transaction,
        &request.conversation_id,
        &request.lane_id,
    )?;
    let previous_ordinal = lane_state.as_ref().map(|state| state.head);
    let input_ordinal = previous_ordinal
        .map(|value| {
            value
                .checked_add(1)
                .ok_or_else(|| invalid_data("turn lane ordinal overflow"))
        })
        .transpose()?
        .unwrap_or(0);
    let previous_tail = lane_last_turn_id(
        database,
        transaction,
        &request.conversation_id,
        &request.lane_id,
        lane_state.as_ref(),
    )?;
    if (request.require_parent_is_lane_tail || request.require_parent_not_stopped)
        && previous_tail.as_ref() != request.parent_turn_id.as_ref()
    {
        return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
    }
    if request.require_parent_not_stopped {
        let parent_id = previous_tail
            .as_ref()
            .ok_or_else(|| typed_conflict(TurnConflictKind::LaneAdvanced))?;
        let encoded = get(database, transaction, &request.conversation_id, parent_id)?
            .ok_or_else(|| typed_conflict(TurnConflictKind::LaneAdvanced))?;
        let parent: Value = serde_json::from_slice(&encoded)
            .map_err(|error| invalid_data(&format!("invalid continuation parent: {error}")))?;
        let status = parent.get("status").and_then(Value::as_str).unwrap_or("");
        let restarted = status == "interrupted"
            && parent
                .get("settlement")
                .and_then(|value| value.get("cause"))
                .and_then(Value::as_str)
                == Some("server_restart");
        if !matches!(status, "completed" | "failed") && !restarted {
            return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
        }
    }
    if request.reject_if_human_queued
        && crate::queue::contains_kind(database, transaction, &request.conversation_id, "real")?
    {
        return Err(typed_conflict(TurnConflictKind::SupersededByHuman));
    }
    if request.input_actor == "human" {
        let _ = crate::queue::execute(
            database,
            transaction,
            &crate::queue::Request::KindClear {
                conversation_id: request.conversation_id.clone(),
                kind: "goal_continuation".to_owned(),
            },
        )?;
    }
    let mut input_projection = request.input_projection.clone();
    fold_projection_initiator(&mut input_projection);
    if request.dispatch_principal.is_some() {
        use tofu_contracts::turn_attachments::TurnAttachmentKind;
        for (field, kind) in [
            ("attachments", TurnAttachmentKind::Document),
            ("images", TurnAttachmentKind::Image),
            ("videos", TurnAttachmentKind::Video),
        ] {
            if let Some(attachments) = input_projection
                .get(field)
                .filter(|input| kind.requires_retention(input))
            {
                let retained = crate::knowledge::retain_turn_attachments(
                    database,
                    transaction,
                    kind,
                    attachments,
                    request.committed_at_ms,
                )?;
                input_projection.insert(field.into(), Value::Array(retained));
            }
        }
    }
    let output_ordinal = input_ordinal
        .checked_add(1)
        .ok_or_else(|| invalid_data("turn lane ordinal overflow"))?;
    let lane_count = lane_count_of(
        database,
        transaction,
        &request.conversation_id,
        &request.lane_id,
        lane_state.as_ref(),
    )?
    .checked_add(2)
    .ok_or_else(|| invalid_data("turn lane count overflow"))?;
    let submitted_settlement = json!({
        "outcome": "completed",
        "cause": if request.input_actor == "human" { "submitted" } else { "orchestration_generated" },
        "resumeOptions": []
    });
    let input_attempt_value = request.input_attempt_id.as_ref().map(|attempt_id| json!({
        "attemptId": attempt_id, "conversationId": request.conversation_id, "turnId": request.input_turn_id,
        "commandId": format!("{}:input", request.command_id), "taskId": "", "operation": "generate",
        "status": "completed", "baseProjectionRevision": 0, "resumeAnchor": {},
        "createdAt": request.created_at_ms, "startedAt": request.created_at_ms, "settledAt": request.created_at_ms,
        "_dispatchMode": "", "_queueId": "", "_queueState": "", "_config": {"runId": request.run_id}, "_error": {}
    }));
    // When the caller omits `parent_turn_id` on an already-populated lane,
    // chain the new input Turn onto the lane's current tail — matching
    // `turn.append_settled` — so every pair preserves an unbroken
    // `parentTurnId` lineage across `regenerate`, `checkpoint_resume`,
    // `WorkingView`, and history reads.
    let effective_parent_turn_id = request.parent_turn_id.clone().or(previous_tail);
    let input_document = Map::from_iter([
        ("turnId".into(), json!(request.input_turn_id)),
        (
            "presentationId".into(),
            json!(request.input_presentation_id),
        ),
        ("conversationId".into(), json!(request.conversation_id)),
        ("laneId".into(), json!(request.lane_id)),
        (
            "parentTurnId".into(),
            effective_parent_turn_id
                .map(Value::String)
                .unwrap_or(Value::Null),
        ),
        ("ordinal".into(), json!(input_ordinal)),
        ("actor".into(), json!(request.input_actor)),
        ("kind".into(), json!(request.input_kind)),
        ("runId".into(), json!(request.run_id)),
        ("status".into(), json!("completed")),
        (
            "currentAttemptId".into(),
            request
                .input_attempt_id
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        ),
        ("projection".into(), Value::Object(input_projection.clone())),
        ("projectionRevision".into(), json!(1)),
        ("settlement".into(), submitted_settlement.clone()),
        ("createdAt".into(), json!(request.created_at_ms)),
        ("updatedAt".into(), json!(request.created_at_ms)),
        ("_executionEpoch".into(), json!(execution_epoch)),
    ]);
    let output_projection = json!({"content":"", "thinking":"", "segments":[], "toolRounds":[]});
    let output_document = Map::from_iter([
        ("turnId".into(), json!(request.output_turn_id)),
        (
            "presentationId".into(),
            json!(request.output_presentation_id),
        ),
        ("conversationId".into(), json!(request.conversation_id)),
        ("laneId".into(), json!(request.lane_id)),
        ("parentTurnId".into(), json!(request.input_turn_id)),
        ("ordinal".into(), json!(output_ordinal)),
        ("actor".into(), json!(request.output_actor)),
        ("kind".into(), json!(request.output_kind)),
        ("runId".into(), json!(request.run_id)),
        ("status".into(), json!("pending")),
        ("currentAttemptId".into(), json!(request.output_attempt_id)),
        ("projection".into(), output_projection.clone()),
        ("projectionRevision".into(), json!(1)),
        ("settlement".into(), json!({})),
        ("createdAt".into(), json!(request.created_at_ms)),
        ("updatedAt".into(), json!(request.created_at_ms)),
        ("_executionEpoch".into(), json!(execution_epoch)),
    ]);
    let queue_id = request
        .queue_binding
        .as_ref()
        .map(|value| value.queue_id.as_str())
        .unwrap_or("");
    let mut accepted_config = request.config.clone();
    bind_accepted_capabilities(
        &mut accepted_config,
        &request.conversation_id,
        &request.output_turn_id,
        &request.output_attempt_id,
    );
    let output_attempt = json!({
        "attemptId": request.output_attempt_id, "conversationId": request.conversation_id, "turnId": request.output_turn_id,
        "commandId": request.command_id, "taskId": "", "operation": "generate", "status": "pending",
        "baseProjectionRevision": 0, "resumeAnchor": {}, "createdAt": request.created_at_ms,
        "startedAt": null, "settledAt": null, "_dispatchMode": request.dispatch_mode,
        "_queueId": queue_id, "_queueState": if queue_id.is_empty() { "" } else { "pending" },
        "_config": accepted_config, "_error": {}
    });
    let output_attempt_document = output_attempt
        .as_object()
        .cloned()
        .ok_or_else(|| invalid_data("attempt cannot be encoded"))?;
    let submitted = stage_created_turn(
        database,
        transaction,
        &input_document,
        request.committed_at_ms,
    )?;
    let output = stage_created_turn(
        database,
        transaction,
        &output_document,
        request.committed_at_ms,
    )?;
    if let (Some(input_attempt_id), Some(input_attempt)) = (
        request.input_attempt_id.as_deref(),
        input_attempt_value.as_ref().and_then(Value::as_object),
    ) {
        stage_created_attempt(
            database,
            transaction,
            input_attempt,
            // Byte counting only: a serialization failure must not panic the
            // commit path; a failed count records zero for the metric.
            serde_json::to_vec(&input_projection).map_or(0, |bytes| bytes.len()),
            request.committed_at_ms,
        )?;
        append_attempt_event(
            database,
            transaction,
            AttemptEventAppend {
                conversation_id: &request.conversation_id,
                turn_id: &request.input_turn_id,
                attempt_id: input_attempt_id,
                projection_revision: 1,
                event_type: "terminal_settlement",
                payload: json!({"status":"completed", "settlement":submitted_settlement, "projection":input_projection}),
                occurred_at_ms: request.created_at_ms,
                publish_conversation_sync: false,
            },
        )?;
    }
    stage_created_attempt(
        database,
        transaction,
        &output_attempt_document,
        // Byte counting only; see the input-projection site above.
        serde_json::to_vec(&output_projection).map_or(0, |bytes| bytes.len()),
        request.committed_at_ms,
    )?;
    if queue_id.is_empty() {
        set_lane_live_attempt(
            database,
            transaction,
            &request.conversation_id,
            &request.lane_id,
            &request.output_turn_id,
            &request.output_attempt_id,
            true,
        )?;
        if request.dispatch_mode == "conversation_executor" {
            database.entity_put(
                transaction,
                dispatchable_index_key(
                    transaction,
                    request.created_at_ms,
                    &request.output_attempt_id,
                )?,
                dispatchable_index_value(
                    transaction.owner_user_id(),
                    &request.conversation_id,
                    &request.output_turn_id,
                    &request.output_attempt_id,
                )?,
            )?;
        }
    } else {
        database.entity_delete(
            transaction,
            recovery_index_key(
                transaction,
                request.created_at_ms,
                &request.output_attempt_id,
            )?,
        )?;
    }
    let mut queue_item = None;
    if let Some(binding) = &request.queue_binding {
        let mut value = crate::queue::enqueue_item(
            database,
            transaction,
            &crate::queue::EnqueueItemRequest {
                conversation_id: request.conversation_id.clone(),
                queue_id: binding.queue_id.clone(),
                kind: binding.kind.clone(),
                priority: binding.priority,
                message: binding.message.clone(),
                config: accepted_config,
                created_at_ms: binding.created_at_ms,
                input_turn_id: request.input_turn_id.clone(),
                output_turn_id: request.output_turn_id.clone(),
                attempt_id: request.output_attempt_id.clone(),
                dedupe_by_kind: false,
                include_documents: true,
            },
        )?;
        if let Some(map) = value.as_object_mut() {
            map.remove("deduped");
        }
        queue_item = Some(value);
    }
    append_attempt_event(
        database,
        transaction,
        AttemptEventAppend {
            conversation_id: &request.conversation_id,
            turn_id: &request.output_turn_id,
            attempt_id: &request.output_attempt_id,
            projection_revision: 1,
            event_type: "status_changed",
            payload: json!({"status":"pending"}),
            occurred_at_ms: request.created_at_ms,
            publish_conversation_sync: false,
        },
    )?;
    database.entity_put(
        transaction,
        head_key,
        encode_lane_state(&LaneState {
            head: output_ordinal,
            count: Some(lane_count),
            last_turn_id: Some(request.output_turn_id.clone()),
        }),
    )?;
    crate::search_dirty::mark_turn(
        database,
        transaction,
        &request.conversation_id,
        &request.input_turn_id,
        1,
    )?;
    crate::search_dirty::mark_turn(
        database,
        transaction,
        &request.conversation_id,
        &request.output_turn_id,
        0,
    )?;
    let revision = crate::conversation_header::advance_for_turns(
        database,
        transaction,
        &request.conversation_id,
        request.created_at_ms,
        request.committed_at_ms,
        if request.lane_id == "main" { 2 } else { 0 },
    )?;
    let public_output_attempt = public_attempt(&output_attempt_document)?;
    // Serialize each public turn exactly once; the sync event and the
    // response embed the same bytes (see AppendSettledResponse note above).
    let submitted_raw = RawValue::from_string(
        serde_json::to_string(&submitted)
            .map_err(|_| invalid_data("submitted Turn cannot be encoded"))?,
    )
    .map_err(|_| invalid_data("submitted Turn encoding is not valid JSON"))?;
    let output_raw = RawValue::from_string(
        serde_json::to_string(&output)
            .map_err(|_| invalid_data("output Turn cannot be encoded"))?,
    )
    .map_err(|_| invalid_data("output Turn encoding is not valid JSON"))?;
    store_turn_upsert_sync_event(
        database,
        transaction,
        &request.conversation_id,
        vec![&submitted_raw, &output_raw],
        vec![public_output_attempt.clone()],
        queue_item.clone().into_iter().collect(),
        Vec::new(),
        revision,
        request.created_at_ms,
        request.committed_at_ms,
        Some(&request.output_turn_id),
        Some(&request.output_attempt_id),
    )?;
    let (public_output_attempt, output_raw, revision) = if request.dispatch_worker {
        let owner = transaction.owner_user_id();
        let (principal, tenant_label) = request.dispatch_principal.clone().unwrap_or_else(|| {
            (
                json!({"kind": "user", "subject_id": format!("user:{owner}"),
                "owner_user_id": owner, "tenant_id": null, "scopes": []}),
                String::new(),
            )
        });
        let dispatched = attempt_dispatch_worker(
            database,
            transaction,
            &AttemptDispatchWorkerRequest {
                attempt_id: request.output_attempt_id.clone(),
                automation_agent: request.automation_agent.clone(),
                user_id: owner,
                project_assignment: None,
                project_scope_change_id: None,
                cancel_staged_project_assignment: false,
                principal,
                tenant_label,
                priority: 100,
                now_ms: request.committed_at_ms,
            },
        )?;
        let result: Value = serde_json::from_slice(&dispatched)
            .map_err(|_| invalid_data("Worker dispatch response cannot be decoded"))?;
        let attempt = result
            .get("attempt")
            .filter(|attempt| attempt.is_object())
            .cloned()
            .ok_or_else(|| invalid_data("Created attempt was not dispatched"))?;
        let output = get(
            database,
            transaction,
            &request.conversation_id,
            &request.output_turn_id,
        )?
        .ok_or_else(|| invalid_data("Dispatched Turn is missing"))?;
        let output = RawValue::from_string(
            String::from_utf8(output).map_err(|_| invalid_data("Dispatched Turn is not UTF-8"))?,
        )
        .map_err(|_| invalid_data("Dispatched Turn is not JSON"))?;
        let revision =
            crate::conversation_header::revision(database, transaction, &request.conversation_id)?;
        (attempt, output, revision)
    } else {
        (public_output_attempt, output_raw, revision)
    };
    let queued = queue_item.is_some();
    let response = CreatePairResponse {
        needs_start: queue_id.is_empty() && !request.dispatch_worker,
        attempt: &public_output_attempt,
        conversation_revision: revision,
        idempotent_replay: false,
        position: queue_item
            .as_ref()
            .map(|item| item.get("position").cloned().unwrap_or(Value::Null)),
        queue_id: queue_item.as_ref().map(|_| queue_id.to_owned()),
        queue_item,
        queued,
        stream_cursor: 1,
        submitted_turn: &submitted_raw,
        turn: &output_raw,
    };
    encode_response_raw(&response)
}

fn queued_turn_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<Map<String, Value>> {
    let stored = database
        .entity_get(
            transaction,
            &turn_key(transaction, conversation_id, turn_id)?,
        )?
        .ok_or_else(|| invalid_data("queued Turn pair is incomplete"))?;
    let document = materialize_turn(database, transaction, &stored)?;
    if document.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || document.get("turnId").and_then(Value::as_str) != Some(turn_id)
    {
        return Err(invalid_data("queued Turn identity differs"));
    }
    Ok(document)
}

fn queued_delete_row(document: &Map<String, Value>) -> io::Result<DeleteTurnRow> {
    Ok(DeleteTurnRow {
        lane_id: document
            .get("laneId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("queued Turn lane identity is malformed"))?
            .to_owned(),
        ordinal: document
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("queued Turn ordinal is malformed"))?,
        updated_at_ms: document
            .get("updatedAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("queued Turn timestamp is malformed"))?,
        attempt_id: document
            .get("currentAttemptId")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

pub(crate) fn queue_activate(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &QueueTransitionRequest,
) -> io::Result<Vec<u8>> {
    let binding = crate::queue::remove_turn_item(
        database,
        transaction,
        &request.conversation_id,
        &request.queue_id,
    )?
    .filter(|binding| !binding.attempt_id.is_empty())
    .ok_or_else(|| not_found("queued Turn not found"))?;
    let loaded = load_attempt_for_update(database, transaction, &binding.attempt_id)?
        .ok_or_else(|| conflict("queued attempt is no longer pending"))?;
    if loaded.conversation_id != request.conversation_id
        || loaded.document.get("attemptId").and_then(Value::as_str)
            != Some(binding.attempt_id.as_str())
        || loaded.document.get("turnId").and_then(Value::as_str)
            != Some(binding.output_turn_id.as_str())
        || loaded.document.get("_queueId").and_then(Value::as_str)
            != Some(request.queue_id.as_str())
        || loaded.document.get("_queueState").and_then(Value::as_str) != Some("pending")
        || loaded.document.get("status").and_then(Value::as_str) != Some("pending")
        || loaded.document.get("taskId").and_then(Value::as_str) != Some("")
    {
        return Err(conflict("queued attempt is no longer pending"));
    }
    if binding.input_turn_id.is_empty() || binding.output_turn_id.is_empty() {
        return Err(invalid_data("queued Turn pair is incomplete"));
    }
    let input_document = queued_turn_document(
        database,
        transaction,
        &request.conversation_id,
        &binding.input_turn_id,
    )?;
    let output_document = queued_turn_document(
        database,
        transaction,
        &request.conversation_id,
        &binding.output_turn_id,
    )?;
    if output_document
        .get("currentAttemptId")
        .and_then(Value::as_str)
        != Some(binding.attempt_id.as_str())
    {
        return Err(invalid_data("queued Turn pair differs from its attempt"));
    }
    let lane_id = output_document
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("queued Turn lane identity is malformed"))?;
    if lane_has_live_attempt(database, transaction, &request.conversation_id, lane_id)? {
        return Err(typed_conflict(TurnConflictKind::InProgress));
    }
    let projection_bytes = serde_json::to_vec(
        output_document
            .get("projection")
            .ok_or_else(|| invalid_data("queued Turn projection is missing"))?,
    )
    .map_err(|_| invalid_data("queued Turn projection cannot be encoded"))?
    .len();
    let mut attempt = loaded.document.clone();
    attempt.insert("_queueId".to_owned(), Value::String(String::new()));
    attempt.insert("_queueState".to_owned(), Value::String(String::new()));
    let created_at_ms = attempt
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("queued attempt timestamp is malformed"))?;
    put_legacy_recovery_index(
        database,
        transaction,
        created_at_ms,
        &attempt,
        projection_bytes,
    )?;
    store_attempt_document(
        database,
        transaction,
        &binding.attempt_id,
        &loaded,
        &attempt,
        request.committed_at_ms,
    )?;
    set_lane_live_attempt(
        database,
        transaction,
        &request.conversation_id,
        lane_id,
        &binding.output_turn_id,
        &binding.attempt_id,
        true,
    )?;
    let revision = crate::conversation_header::advance_for_turn(
        database,
        transaction,
        &request.conversation_id,
        request.committed_at_ms,
        request.committed_at_ms,
        false,
    )?;
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let submitted = public_turn(input_document, execution_epoch)?;
    let output = public_turn(output_document, execution_epoch)?;
    let public_attempt = public_attempt(&attempt)?;
    let submitted_raw = RawValue::from_string(
        serde_json::to_string(&submitted)
            .map_err(|_| invalid_data("submitted Turn cannot be encoded"))?,
    )
    .map_err(|_| invalid_data("submitted Turn encoding is not valid JSON"))?;
    let output_raw = RawValue::from_string(
        serde_json::to_string(&output)
            .map_err(|_| invalid_data("output Turn cannot be encoded"))?,
    )
    .map_err(|_| invalid_data("output Turn encoding is not valid JSON"))?;
    store_turn_upsert_sync_event(
        database,
        transaction,
        &request.conversation_id,
        vec![&submitted_raw, &output_raw],
        vec![public_attempt.clone()],
        Vec::new(),
        vec![request.queue_id.clone()],
        revision,
        request.committed_at_ms,
        request.committed_at_ms,
        Some(&binding.output_turn_id),
        Some(&binding.attempt_id),
    )?;
    encode_response_raw(&QueueResumeResponse {
        needs_start: true,
        attempt: &public_attempt,
        conversation_revision: revision,
        idempotent_replay: false,
        queue_id: &request.queue_id,
        queued: false,
        stream_cursor: 1,
        submitted_turn: &submitted_raw,
        turn: &output_raw,
    })
}

pub(crate) fn queue_cancel(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &QueueTransitionRequest,
) -> io::Result<Vec<u8>> {
    if !crate::conversation_header::active_exists(database, transaction, &request.conversation_id)?
    {
        return Err(not_found("conversation not found"));
    }
    let previous_revision =
        crate::conversation_header::revision(database, transaction, &request.conversation_id)?;
    if let Some((row_instance_id, attempt_id)) = crate::queue::row_instance_and_attempt(
        database,
        transaction,
        &request.conversation_id,
        &request.queue_id,
    )? {
        if let Some(expected) = request
            .expected_row_instance_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            if row_instance_id != expected {
                return Err(conflict("queue row identity changed"));
            }
        }
        if let Some(expected) = request
            .expected_attempt_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            if attempt_id != expected {
                return Err(conflict("queue row attempt changed"));
            }
        }
    }
    if crate::queue::cancel_background_receipt(
        database,
        transaction,
        &request.conversation_id,
        &request.queue_id,
        request.committed_at_ms,
    )? {
        let revision = crate::conversation_header::advance_for_turn(
            database,
            transaction,
            &request.conversation_id,
            request.committed_at_ms,
            request.committed_at_ms,
            false,
        )?;
        store_delete_sync_event(
            database,
            transaction,
            &request.conversation_id,
            &[],
            std::slice::from_ref(&request.queue_id),
            revision,
            request.committed_at_ms,
        )?;
        return encode_response(&json!({
            "conversationId": request.conversation_id,
            "conversationRevision": revision,
            "queueId": request.queue_id,
            "cancelled": true,
            "inputTurn": Value::Null,
            "deletedTurnIds": []
        }));
    }
    let Some(binding) = crate::queue::remove_turn_item(
        database,
        transaction,
        &request.conversation_id,
        &request.queue_id,
    )?
    else {
        return encode_response(&json!({
            "conversationId": request.conversation_id,
            "conversationRevision": previous_revision,
            "queueId": request.queue_id,
            "cancelled": false,
            "inputTurn": Value::Null,
            "deletedTurnIds": []
        }));
    };
    if binding.input_turn_id.is_empty()
        || binding.output_turn_id.is_empty()
        || binding.attempt_id.is_empty()
    {
        return Err(conflict("legacy queue row is not cancellable"));
    }
    let loaded = load_attempt_for_update(database, transaction, &binding.attempt_id)?
        .ok_or_else(|| conflict("queued attempt is no longer cancellable"))?;
    if loaded.conversation_id != request.conversation_id
        || loaded.document.get("turnId").and_then(Value::as_str)
            != Some(binding.output_turn_id.as_str())
        || loaded.document.get("_queueId").and_then(Value::as_str)
            != Some(request.queue_id.as_str())
        || loaded.document.get("_queueState").and_then(Value::as_str) != Some("pending")
        || loaded.document.get("status").and_then(Value::as_str) != Some("pending")
        || loaded.document.get("taskId").and_then(Value::as_str) != Some("")
    {
        return Err(conflict("queued attempt is no longer cancellable"));
    }
    let input_document = queued_turn_document(
        database,
        transaction,
        &request.conversation_id,
        &binding.input_turn_id,
    )?;
    let output_document = queued_turn_document(
        database,
        transaction,
        &request.conversation_id,
        &binding.output_turn_id,
    )?;
    if output_document
        .get("currentAttemptId")
        .and_then(Value::as_str)
        != Some(binding.attempt_id.as_str())
    {
        return Err(invalid_data("queued Turn pair differs from its attempt"));
    }
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let input_turn = public_turn(input_document.clone(), execution_epoch)?;
    let mut rows = BTreeMap::new();
    rows.insert(
        binding.input_turn_id.clone(),
        queued_delete_row(&input_document)?,
    );
    rows.insert(
        binding.output_turn_id.clone(),
        queued_delete_row(&output_document)?,
    );
    let (deleted_turn_ids, deleted_main_turns) = apply_deletion_rows(
        database,
        transaction,
        &request.conversation_id,
        &rows,
        request.committed_at_ms,
    )?;
    let revision = crate::conversation_header::advance_for_turn_delete(
        database,
        transaction,
        &request.conversation_id,
        deleted_main_turns,
        request.committed_at_ms,
        request.committed_at_ms,
    )?;
    store_delete_sync_event(
        database,
        transaction,
        &request.conversation_id,
        &deleted_turn_ids,
        std::slice::from_ref(&request.queue_id),
        revision,
        request.committed_at_ms,
    )?;
    encode_response(&json!({
        "conversationId": request.conversation_id,
        "conversationRevision": revision,
        "queueId": request.queue_id,
        "cancelled": true,
        "inputTurn": input_turn,
        "deletedTurnIds": deleted_turn_ids
    }))
}

/// A settled-Turn edit. `background_retirement` retires the queue rows of a
/// round-0 late background receipt the next projection holds, in this same
/// transaction (`crate::queue::retire_background_receipts`); the change and
/// the response then name them in `removedQueueIds`, as an ACK's event does.
pub(crate) fn update_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ProjectionUpdateRequest,
    background_retirement: Option<&Value>,
) -> io::Result<Vec<u8>> {
    update_projection_mode(
        database,
        transaction,
        request,
        ProjectionUpdateMode::TypedSettledEdit,
        background_retirement,
    )
}

fn update_projection_mode(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ProjectionUpdateRequest,
    mode: ProjectionUpdateMode,
    background_retirement: Option<&Value>,
) -> io::Result<Vec<u8>> {
    let staged = stage_projection_update(database, transaction, request, mode)?;
    let removed_queue_ids = match background_retirement {
        Some(retirement) => Some(crate::queue::retire_background_receipts(
            database,
            transaction,
            &request.conversation_id,
            retirement,
            &staged.after,
        )?),
        None => None,
    };
    let activity_at_ms = if request.preserve_activity {
        crate::conversation_header::activity_timestamp(
            database,
            transaction,
            &request.conversation_id,
        )?
    } else {
        request.updated_at_ms
    };
    let conversation_revision = crate::conversation_header::advance_for_turn(
        database,
        transaction,
        &request.conversation_id,
        activity_at_ms,
        request.committed_at_ms,
        false,
    )?;
    store_projection_sync_event(
        database,
        transaction,
        request,
        &staged.before,
        &staged.after,
        conversation_revision,
        &[],
        removed_queue_ids.as_deref().unwrap_or(&[]),
    )?;
    let mut response = json!({
        "turn": staged.turn,
        "conversationRevision": conversation_revision
    });
    if let Some(removed) = removed_queue_ids {
        response["removedQueueIds"] = json!(removed);
    }
    encode_response(&response)
}

/// Scoped command acceptance uses the owned Turn transaction and its sync publication.
/// A process-local waiter is only a notification consumer of this receipt.
pub(crate) fn answer_guidance(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    answer_json: &[u8],
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let answer: Value = serde_json::from_slice(answer_json)
        .map_err(|_| invalid_input("Invalid human guidance answer"))?;
    let text = |key: &str, limit: usize| -> io::Result<&str> {
        answer
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= limit)
            .ok_or_else(|| invalid_input("Invalid human guidance answer"))
    };
    let guidance_id = text(
        "guidanceId",
        crate::generated_tofudb_ir::MAX_HUMAN_GUIDANCE_IDENTITY_CHARACTERS,
    )?;
    let response = text(
        "response",
        crate::generated_tofudb_ir::MAX_HUMAN_GUIDANCE_RESPONSE_CHARACTERS,
    )?;
    let command_id = text(
        "commandId",
        crate::generated_tofudb_ir::MAX_HUMAN_GUIDANCE_IDENTITY_CHARACTERS,
    )?;
    let scope = match (
        answer.get("expectedAttemptId"),
        answer.get("expectedProjectionRevision"),
    ) {
        (None, None) => None,
        (Some(_), Some(revision)) => Some((
            text("expectedAttemptId", 128)?,
            revision
                .as_u64()
                .ok_or_else(|| invalid_input("Invalid guidance projection revision"))?,
        )),
        _ => {
            return Err(invalid_input(
                "Guidance scope requires the Attempt and projection revision",
            ))
        }
    };
    let encoded_turn = get(database, transaction, conversation_id, turn_id)?
        .ok_or_else(|| not_found("Human guidance not ready"))?;
    let turn: Value = serde_json::from_slice(&encoded_turn)
        .map_err(|_| invalid_data("Malformed guidance Turn"))?;
    if scope.is_some_and(|(attempt, _)| turn["currentAttemptId"] != attempt) {
        return Err(typed_conflict(TurnConflictKind::ProjectionStale));
    }
    let mut projection = turn
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("Malformed guidance projection"))?;
    let rounds = projection
        .get_mut("toolRounds")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| not_found("Human guidance not ready"))?;
    let matches: Vec<usize> = rounds
        .iter()
        .enumerate()
        .filter(|(_, r)| r.get("guidanceId").and_then(Value::as_str) == Some(guidance_id))
        .map(|(index, _)| index)
        .collect();
    if matches.len() != 1 {
        return Err(not_found("Human guidance not ready"));
    }
    if rounds.iter().any(|r| {
        r.get("guidanceAnswerCommandId").and_then(Value::as_str) == Some(command_id)
            && (r.get("guidanceId").and_then(Value::as_str) != Some(guidance_id)
                || r.get("guidanceResponse").and_then(Value::as_str) != Some(response))
    }) {
        return Err(conflict(
            "Human guidance command already accepted differently",
        ));
    }
    let question = rounds[matches[0]]
        .as_object_mut()
        .ok_or_else(|| not_found("Human guidance not ready"))?;
    if question.get("toolName").and_then(Value::as_str) != Some("ask_human") {
        return Err(not_found("Human guidance not ready"));
    }
    if question.get("guidanceAnswerCommandId").is_some() {
        if question.get("guidanceResponse").and_then(Value::as_str) != Some(response)
            || scope.is_some_and(|(attempt, _)| {
                question
                    .get("guidanceAnswerAttemptId")
                    .and_then(Value::as_str)
                    != Some(attempt)
                    || question
                        .get("guidanceAnswerCommandId")
                        .and_then(Value::as_str)
                        != Some(command_id)
            })
        {
            return Err(conflict("Human guidance already answered differently"));
        }
        let revision =
            crate::conversation_header::revision(database, transaction, conversation_id)?;
        return encode_response(&json!({"turn": turn, "conversationRevision": revision,
                                      "idempotentReplay": true}));
    }
    if scope.is_some_and(|(_, revision)| turn["projectionRevision"] != revision) {
        return Err(typed_conflict(TurnConflictKind::ProjectionStale));
    }
    if (scope.is_some() && turn["status"] != "running")
        || !matches!(
            turn.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        )
        || !matches!(
            question.get("status").and_then(Value::as_str),
            Some("pending" | "awaiting_human")
        )
    {
        return Err(not_found("Human guidance not ready"));
    }
    if question.get("guidanceType").and_then(Value::as_str) == Some("choice") {
        let options = question
            .get("guidanceOptions")
            .and_then(Value::as_array)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| invalid_input("No valid declared choices"))?;
        // A declared label (optionally with a note) or the owner's own answer
        // when no option fits; only the stored options must be well formed.
        for option in options {
            option
                .as_str()
                .or_else(|| option.get("label").and_then(Value::as_str))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| invalid_input("No valid declared choices"))?;
        }
        if response.trim().is_empty() {
            return Err(invalid_input("Human guidance response is empty"));
        }
    }
    complete_guidance_round(question, response, command_id);
    if let Some((attempt, _)) = scope {
        question.insert("guidanceAnswerAttemptId".into(), json!(attempt));
    }
    let request = ProjectionUpdateRequest {
        preserve_activity: false,
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        projection_json: serde_json::to_vec(&projection)
            .map_err(|_| invalid_data("Guidance projection encoding failed"))?,
        expected_projection_revision: turn["projectionRevision"]
            .as_u64()
            .ok_or_else(|| invalid_data("Malformed guidance revision"))?,
        updated_at_ms: now_ms,
        committed_at_ms: now_ms,
    };
    update_projection_mode(
        database,
        transaction,
        &request,
        ProjectionUpdateMode::FencedLiveSteer,
        None,
    )
}

pub(super) fn complete_guidance_round(
    question: &mut Map<String, Value>,
    response: &str,
    command_id: &str,
) {
    let guidance_id = question.get("guidanceId").cloned();
    question.insert("guidanceResponse".to_owned(), json!(response));
    question.insert("guidanceAnswerCommandId".to_owned(), json!(command_id));
    question.insert("status".to_owned(), json!("completed"));
    question.insert("resultSummary".to_owned(), json!(response));
    question.insert(
        "resultText".to_owned(),
        json!(format!("Human response: {response}")),
    );
    question.insert(
        "toolContent".to_owned(),
        json!(format!("Human response: {response}")),
    );
    for key in ["results", "toolMeta"] {
        if let Some(entries) = question.get_mut(key).and_then(Value::as_array_mut) {
            for entry in entries {
                if let Some(entry) = entry.as_object_mut() {
                    if entry.get("guidanceId") == guidance_id.as_ref() {
                        entry.insert("userResponse".to_owned(), json!(response));
                        entry.insert("waiting".to_owned(), json!(false));
                        entry.insert("received".to_owned(), json!(true));
                    }
                }
            }
        }
    }
}

pub(super) fn guidance_receipts(previous: &Map<String, Value>) -> Vec<&Value> {
    previous
        .get("toolRounds")
        .and_then(Value::as_array)
        .map(|rounds| {
            rounds
                .iter()
                .filter(|r| r.get("guidanceAnswerCommandId").is_some())
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn preserve_guidance_answers(
    previous: &Map<String, Value>,
    candidate: &mut Map<String, Value>,
) -> bool {
    let accepted = guidance_receipts(previous);
    if accepted.is_empty() {
        return false;
    }
    let rounds = candidate
        .entry("toolRounds".to_owned())
        .or_insert_with(|| json!([]));
    if !rounds.is_array() {
        *rounds = json!([]);
    }
    let Some(rounds) = rounds.as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for receipt in accepted {
        if let Some(question) = rounds
            .iter_mut()
            .find(|r| r.get("guidanceId") == receipt.get("guidanceId"))
        {
            let before = question.clone();
            if let (Some(question), Some(response), Some(command_id)) = (
                question.as_object_mut(),
                receipt.get("guidanceResponse").and_then(Value::as_str),
                receipt
                    .get("guidanceAnswerCommandId")
                    .and_then(Value::as_str),
            ) {
                complete_guidance_round(question, response, command_id);
                if let Some(attempt) = receipt.get("guidanceAnswerAttemptId") {
                    question.insert("guidanceAnswerAttemptId".into(), attempt.clone());
                }
            }
            changed |= before != *question;
        } else {
            rounds.push(receipt.clone());
            changed = true;
        }
    }
    changed
}

pub(crate) fn steer_commit(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &SteerCommitRequest,
) -> io::Result<Vec<u8>> {
    let closed = || conflict("The steer execution window is already closed");
    let Some(attempt) = load_attempt_for_update(database, transaction, &request.attempt_id)? else {
        return Err(closed());
    };
    if attempt.conversation_id != request.conversation_id
        || !matches!(
            attempt.document.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        )
        || attempt.document.get("_queueState").and_then(Value::as_str) != Some("")
        || attempt
            .document
            .get("taskId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err(closed());
    }
    let Some(turn) = load_current_turn_for_attempt(
        database,
        transaction,
        &request.attempt_id,
        &attempt.document,
        &request.conversation_id,
    )?
    else {
        return Err(closed());
    };
    if !matches!(
        turn.document.get("status").and_then(Value::as_str),
        Some("pending" | "running")
    ) {
        return Err(closed());
    }
    let turn_id = turn
        .document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn identity is malformed"))?
        .to_owned();
    let base_revision = turn
        .document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    let previous_projection = turn
        .document
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut next_projection = previous_projection.clone();
    let mut records = next_projection
        .get("_userSteerInjects")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let block_prefix = if request.router_report_notice.is_some() {
        tofu_contracts::turn_steer::REPORT_BLOCK_PREFIX
    } else {
        tofu_contracts::turn_steer::BLOCK_PREFIX
    };
    let block_id = format!("{block_prefix}{}", request.command_id);
    if !records
        .iter()
        .any(|record| record.get("blockId").and_then(Value::as_str) == Some(block_id.as_str()))
    {
        let mut record = recovery_index::pending_steer_record(
            &request.command_id,
            &request.text,
            &request.images,
            request.author.as_ref(),
        );
        if let Some(witness) = &request.router_report_notice {
            record["blockId"] = json!(&block_id);
            record[tofu_contracts::router_report_notice::STEER_WITNESS_FIELD] =
                serde_json::to_value(witness)?;
        }
        records.push(record);
    }
    next_projection.insert("_userSteerInjects".to_owned(), Value::Array(records));
    let projection_request = ProjectionUpdateRequest {
        preserve_activity: false,
        conversation_id: request.conversation_id.clone(),
        turn_id,
        projection_json: serde_json::to_vec(&next_projection)
            .map_err(|_| invalid_data("turn projection cannot be encoded"))?,
        expected_projection_revision: base_revision,
        updated_at_ms: request.updated_at_ms,
        committed_at_ms: request.committed_at_ms,
    };
    stage_projection_update(
        database,
        transaction,
        &projection_request,
        ProjectionUpdateMode::FencedLiveSteer,
    )?;
    let conversation_revision = crate::conversation_header::advance_for_turn(
        database,
        transaction,
        &request.conversation_id,
        request.updated_at_ms,
        request.committed_at_ms,
        false,
    )?;
    // Both the public Turn and the injection-array patch grow with history;
    // peers hydrate the post-commit snapshot from one tiny invalidation.
    store_activity_sync_event(
        database,
        transaction,
        &request.conversation_id,
        &projection_request.turn_id,
        conversation_revision,
        request.committed_at_ms,
    )?;
    encode_response(&json!({
        "steered": true,
        "injectionId": request.command_id,
        "blockId": block_id,
        "conversationId": request.conversation_id,
        "turnId": projection_request.turn_id,
        "conversationRevision": conversation_revision
    }))
}

struct VisibleRootReplacement<'a> {
    actor: &'a str,
    kind: &'a str,
    run_id: &'a str,
    projection: &'a Map<String, Value>,
    updated_at_ms: u64,
    committed_at_ms: u64,
}

fn replace_visible_root(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    loaded: &LoadedTurnForAttempt,
    replacement: VisibleRootReplacement<'_>,
) -> io::Result<(Value, u64)> {
    let mut document = loaded.document.clone();
    let turn_id = document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("visible root Turn identity is malformed"))?
        .to_owned();
    let conversation_id = document
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("visible root conversation identity is malformed"))?
        .to_owned();
    let lane_id = document
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("visible root lane identity is malformed"))?
        .to_owned();
    let ordinal = document
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("visible root ordinal is malformed"))?;
    let created_at_ms = document
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("visible root creation time is malformed"))?;
    let previous_updated_at_ms = document
        .get("updatedAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("visible root update time is malformed"))?;
    let next_revision = document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .and_then(|revision| revision.checked_add(1))
        .ok_or_else(|| invalid_data("visible root revision overflows"))?;
    retire_projection_head(
        database,
        transaction,
        &conversation_id,
        &turn_id,
        loaded.projection_head.as_ref(),
    )?;
    document.insert("actor".to_owned(), json!(replacement.actor));
    document.insert("kind".to_owned(), json!(replacement.kind));
    document.insert("runId".to_owned(), json!(replacement.run_id));
    document.insert(
        "projection".to_owned(),
        Value::Object(replacement.projection.clone()),
    );
    document.insert("projectionRevision".to_owned(), json!(next_revision));
    document.insert("updatedAt".to_owned(), json!(replacement.updated_at_ms));
    document.remove("_projectionHead");
    metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: loaded.key.clone(),
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(&conversation_id, &turn_id),
            value_json: serde_json::to_vec(&Value::Object(document.clone()))
                .map_err(|_| invalid_data("visible root Turn cannot be encoded"))?,
            expected_version: Some(loaded.physical_version),
            updated_at_ms: replacement.committed_at_ms,
        },
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let stored = database
        .entity_get(transaction, &loaded.key)?
        .ok_or_else(|| invalid_data("visible root Turn disappeared"))?;
    store_changed_lane_turn(
        database,
        transaction,
        &conversation_id,
        &lane_id,
        ordinal,
        stored,
    )?;
    put_lane_compaction_index(database, transaction, &document)?;
    if lane_id == "main" {
        database.entity_put(
            transaction,
            activity_index_key(transaction, &conversation_id, ordinal)?,
            encode_activity_index_value(effective_activity_timestamp(
                replacement.projection.get("timestamp"),
                created_at_ms,
            )),
        )?;
    }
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
        updated_index_key(
            transaction,
            &conversation_id,
            replacement.updated_at_ms,
            &turn_id,
        )?,
        encode_updated_index_value(&turn_id, next_revision)?,
    )?;
    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, &conversation_id)?;
    Ok((public_turn(document, execution_epoch)?, next_revision))
}

/// Stable visible-phase Turn identity, mirroring the executor's
/// `visible_phase_identity`: index 0 is the root Turn itself, later phases
/// derive deterministically from the root attempt.
pub(super) fn visible_turn_identity(root_turn_id: &str, attempt_id: &str, index: u64) -> String {
    if index == 0 {
        root_turn_id.to_owned()
    } else {
        Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("turn-attempt:{attempt_id}:visible:{index}").as_bytes(),
        )
        .to_string()
    }
}

/// Stable visible-phase attempt identity (phases 1..; the root phase reuses
/// the root attempt and never derives one).
pub(super) fn visible_attempt_identity(attempt_id: &str, index: u64) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("turn-attempt:{attempt_id}:visible-attempt:{index}").as_bytes(),
    )
    .to_string()
}

/// Mirror SQL `_visible_settlement`, including its historical import seam.
/// Evidence lives in the existing message contract; no wire verdict is added.
pub(super) fn visible_settlement(
    message: &Map<String, Value>,
    live: bool,
) -> (&'static str, Value) {
    if live {
        return ("running", json!({}));
    }
    let error = message.get("error").cloned().unwrap_or(Value::Null);
    let has_error = json_truthy(&error);
    let finish = message
        .get("finishReason")
        .filter(|value| !value.is_null())
        .or_else(|| message.get("finish_reason"))
        .filter(|value| json_truthy(value))
        .map(py_string)
        .unwrap_or_default();
    let raw_stream = message
        .get("streamState")
        .filter(|value| !value.is_null())
        .or_else(|| message.get("stream_state"));
    let stream = match raw_stream {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(value)) => Some(value.as_str()),
        _ => Some("unknown"),
    };
    let task_status = message.get("status").and_then(Value::as_str).unwrap_or("");
    let internal_abort = message
        .get("_abort_reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| {
            matches!(
                reason,
                "storage_authority_integrity"
                    | "storage_frame_overflow"
                    | "turn_attempt_stale_fence"
                    | "conversation_attempt_stale_fence"
            )
        });
    let (status, cause) = if !message.contains_key("finishReason")
        && !message.contains_key("streamState")
    {
        // SQL retains completion-only imports that predate terminal evidence.
        if has_error {
            ("failed", "generation_error")
        } else {
            ("completed", "phase_completed")
        }
    } else if internal_abort {
        ("failed", "internal_fence_abort")
    } else if message.get("aborted").is_some_and(json_truthy)
        || task_status == "aborted"
        || stream == Some("client_aborted")
        || matches!(finish.as_str(), "aborted" | "interrupted")
    {
        ("interrupted", "user_abort")
    } else if matches!(
        stream,
        Some(
            "premature_close"
                | "malformed_stream"
                | "semantic_progress_timeout"
                | "no_actionable_output"
                | "empty_response"
                | "tool_payload_missing"
                | "gateway_limit_response"
        )
    ) || matches!(finish.as_str(), "premature_close" | "abnormal_stop")
    {
        ("failed", "provider_stream_error")
    } else if has_error || task_status == "error" || matches!(finish.as_str(), "error" | "timeout")
    {
        ("failed", "generation_error")
    } else if matches!(
        finish.as_str(),
        "length"
            | "max_tokens"
            | "context_length"
            | "content_filter"
            | "budget_exceeded"
            | "incomplete"
            | "max_turns"
    ) {
        ("truncated", finish.as_str())
    } else if matches!(stream, None | Some("provider_finished"))
        && matches!(
            finish.as_str(),
            "stop"
                | "done"
                | "completed"
                | "end_turn"
                | "tool_calls"
                | "tool_use"
                | "function_call"
        )
    {
        ("completed", "provider_finished")
    } else {
        ("failed", "completion_evidence_missing")
    };
    (
        status,
        json!({
            "outcome": status, "cause": cause,
            "providerFinishReason": message.get("finishReason"),
            "error": error, "resumeOptions": []
        }),
    )
}

pub(crate) fn visible_sync(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &VisibleSyncRequest,
) -> io::Result<Vec<u8>> {
    if request.messages.is_empty() {
        return encode_response(&Value::Null);
    }
    let Some(attempt) = load_attempt_for_update(database, transaction, &request.attempt_id)? else {
        return encode_response(&Value::Null);
    };
    if attempt.conversation_id != request.conversation_id {
        return encode_response(&Value::Null);
    }
    // SQL sidecar parity: a settled attempt owns no further visible phases.
    if !attempt_is_live(&attempt.document) {
        return encode_response(&Value::Null);
    }
    let Some(root) = load_current_turn_for_attempt(
        database,
        transaction,
        &request.attempt_id,
        &attempt.document,
        &request.conversation_id,
    )?
    else {
        return encode_response(&Value::Null);
    };
    if root.document.get("turnId").and_then(Value::as_str) != Some(request.root_turn_id.as_str()) {
        return encode_response(&Value::Null);
    }
    crate::worker_job::require_conversation_publication_claim(
        database,
        transaction,
        &request.attempt_id,
        attempt
            .document
            .get("taskId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        request.worker_claim.as_ref(),
        !request.live,
        true,
    )?;
    let root_base_revision = root
        .document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("visible root revision is malformed"))?;
    let root_projection_before = root
        .document
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let run_id = root
        .document
        .get("runId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or({
            if request.run_id.is_empty() {
                request.attempt_id.as_str()
            } else {
                request.run_id.as_str()
            }
        })
        .to_owned();
    let lane_id = root
        .document
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("visible root lane identity is malformed"))?
        .to_owned();
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    // Offset-window parity with the SQL sidecar: phases before `start_index`
    // are already committed; this window's first child links after them and
    // the returned identity list covers the whole committed prefix.
    let mut previous_id = if request.start_index == 0 {
        root.document
            .get("parentTurnId")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        Some(visible_turn_identity(
            &request.root_turn_id,
            &request.attempt_id,
            request.start_index - 1,
        ))
    };
    let mut visible_ids: Vec<String> = (0..request.start_index)
        .map(|index| visible_turn_identity(&request.root_turn_id, &request.attempt_id, index))
        .collect();
    visible_ids.reserve(request.messages.len());
    let empty_live_projection = Map::new();
    let mut root_public = public_turn(root.document.clone(), execution_epoch)?;
    let mut related = if request.start_index > 0 {
        vec![root_public.clone()]
    } else {
        Vec::with_capacity(request.messages.len())
    };
    let mut changed = false;
    let mut root_after = root_projection_before.clone();
    let mut root_revision = root_base_revision;
    for (window_position, message) in request.messages.iter().enumerate() {
        let index = request.start_index + window_position as u64;
        // The root (index 0) seals its own live projection against the
        // completion facts; child phases shape from the root's live state
        // through the legacy field-inheritance seam. A live admission shapes
        // its shell only — never sealed, never inheriting completion fields.
        let (phase_status, settlement) = visible_settlement(message, request.live);
        let (actor, kind, mut projection) = visible_shape(
            message,
            &request.default_kind,
            if request.live {
                &empty_live_projection
            } else {
                &root_projection_before
            },
            index == 0 && !request.live,
        );
        if index == 0 {
            visible_ids.push(request.root_turn_id.clone());
            previous_id = Some(request.root_turn_id.clone());
            let root_kind = root
                .document
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !visible_flow_kind(root_kind) {
                (root_public, root_revision) = replace_visible_root(
                    database,
                    transaction,
                    &root,
                    VisibleRootReplacement {
                        actor: &actor,
                        kind: &kind,
                        run_id: &run_id,
                        projection: &projection,
                        updated_at_ms: request.updated_at_ms,
                        committed_at_ms: request.committed_at_ms,
                    },
                )?;
                // Root conversion changes the projection before any token is
                // delivered. Keep the bounded restart sweep's byte witness in
                // this transaction, just like ordinary turn.event.record.
                let created_at_ms = attempt
                    .document
                    .get("createdAt")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("attempt recovery timestamp is malformed"))?;
                let projection_bytes = serde_json::to_vec(&projection)
                    .map_err(|_| invalid_data("visible projection cannot be encoded"))?
                    .len();
                put_legacy_recovery_index(
                    database,
                    transaction,
                    created_at_ms,
                    &attempt.document,
                    projection_bytes,
                )?;
                root_after = projection;
                changed = true;
            }
            related.push(root_public.clone());
            continue;
        }
        let turn_id = visible_turn_identity(&request.root_turn_id, &request.attempt_id, index);
        let child_attempt_id = visible_attempt_identity(&request.attempt_id, index);
        projection = crate::turn_projection_segments::stabilize_for_patch(
            &projection,
            &actor,
            phase_status,
        )?;
        visible_ids.push(turn_id.clone());
        let key = turn_key(transaction, &request.conversation_id, &turn_id)?;
        let public = if let Some(stored) = database.entity_get(transaction, &key)? {
            let document = materialize_turn(database, transaction, &stored)?;
            if document.get("turnId").and_then(Value::as_str) != Some(turn_id.as_str())
                || document.get("conversationId").and_then(Value::as_str)
                    != Some(request.conversation_id.as_str())
            {
                return Err(invalid_data("visible child Turn identity differs"));
            }
            let child_attempt = load_attempt_for_update(database, transaction, &child_attempt_id)?
                .ok_or_else(|| conflict("visible phase attempt is missing"))?;
            if document.get("currentAttemptId").and_then(Value::as_str)
                != Some(child_attempt_id.as_str())
                || document.get("laneId").and_then(Value::as_str) != Some(lane_id.as_str())
                || document.get("parentTurnId").and_then(Value::as_str) != previous_id.as_deref()
                || child_attempt.conversation_id != request.conversation_id
                || child_attempt.document.get("turnId").and_then(Value::as_str)
                    != Some(turn_id.as_str())
                || child_attempt
                    .document
                    .get("_config")
                    .and_then(|config| config.get("flowRootAttemptId"))
                    .and_then(Value::as_str)
                    != Some(request.attempt_id.as_str())
            {
                return Err(conflict(
                    "visible phase attempt was superseded or belongs to another parent",
                ));
            }
            let status = document.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "pending" | "running") && request.live {
                if !attempt_is_live(&child_attempt.document) {
                    return Err(conflict("visible phase attempt lost authority"));
                }
                public_turn(document, execution_epoch)?
            } else {
                let previous = document
                    .get("projection")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                // Refresh cumulative live mirrors before the first seal only.
                // A terminal replay must compare the already-sealed evidence,
                // not generate additional placeholder blocks on that evidence.
                let live_baseline = if matches!(status, "pending" | "running") {
                    crate::turn_projection_segments::stabilize_for_patch(
                        &previous, &actor, "running",
                    )
                    .unwrap_or_else(|_| previous.clone())
                } else {
                    previous.clone()
                };
                let (_, _, sealed) =
                    visible_shape(message, &request.default_kind, &live_baseline, true);
                let sealed = crate::turn_projection_segments::stabilize_for_patch(
                    &sealed,
                    &actor,
                    phase_status,
                )?;
                if !matches!(status, "pending" | "running") {
                    if request.live
                        || status != phase_status
                        || sealed != previous
                        || document
                            .get("settlement")
                            .and_then(|value| value.get("cause"))
                            != settlement.get("cause")
                        || child_attempt.document.get("status").and_then(Value::as_str)
                            != Some(status)
                    {
                        return Err(conflict("visible phase already settled differently"));
                    }
                    public_turn(document, execution_epoch)?
                } else {
                    // Keep the normal terminal authority path: attempt fence,
                    // projection head retirement, indexes, timing, and sync event
                    // commit atomically with the rest of this visible batch.
                    let result: Value = serde_json::from_slice(&event_record(
                        database,
                        transaction,
                        &EventRecordRequest {
                            worker_claim: request.worker_claim.clone(),
                            steer_delivery: None,
                            model_continuation: Value::Null,
                            attempt_id: child_attempt_id.clone(),
                            task_id: String::new(),
                            terminal: true,
                            status: phase_status.to_owned(),
                            slim: false,
                            content: String::new(),
                            thinking: String::new(),
                            projection: Value::Object(sealed),
                            projection_patch: None,
                            projection_segments_stable: true,
                            settlement: settlement.as_object().cloned().unwrap_or_default(),
                            error: Map::new(),
                            event_type: "terminal_settlement".to_owned(),
                            event_payload: Map::new(),
                            background_command_ack: None,
                            task_event: None,
                            preceding_task_events: Vec::new(),
                            flow_root_attempt_id: request.attempt_id.clone(),
                            now_ms: request.updated_at_ms,
                        },
                    )?)
                    .map_err(|_| invalid_data("visible settlement response is malformed"))?;
                    if result.get("applied") != Some(&Value::Bool(true)) {
                        return Err(conflict("visible phase settlement lost authority"));
                    }
                    let stored = database
                        .entity_get(transaction, &key)?
                        .ok_or_else(|| invalid_data("settled visible child disappeared"))?;
                    public_turn(
                        materialize_turn(database, transaction, &stored)?,
                        execution_epoch,
                    )?
                }
            }
        } else {
            let head_key = lane_state_key(transaction, &request.conversation_id, &lane_id)?;
            let lane_state =
                read_lane_state(database, transaction, &request.conversation_id, &lane_id)?;
            let ordinal = lane_state
                .as_ref()
                .map(|state| state.head)
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| invalid_data("visible lane ordinal overflows"))?;
            let count = lane_count_of(
                database,
                transaction,
                &request.conversation_id,
                &lane_id,
                lane_state.as_ref(),
            )?
            .checked_add(1)
            .ok_or_else(|| invalid_data("visible lane count overflows"))?;
            let (settled_at, event_type) = if request.live {
                (Value::Null, "status_changed")
            } else {
                (json!(request.updated_at_ms), "terminal_settlement")
            };
            let parent_task_id = attempt
                .document
                .get("taskId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let document = Map::from_iter([
                ("turnId".to_owned(), json!(turn_id)),
                ("presentationId".to_owned(), json!(turn_id)),
                ("conversationId".to_owned(), json!(request.conversation_id)),
                ("laneId".to_owned(), json!(lane_id)),
                (
                    "parentTurnId".to_owned(),
                    previous_id
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                ),
                ("ordinal".to_owned(), json!(ordinal)),
                ("actor".to_owned(), json!(actor)),
                ("kind".to_owned(), json!(kind)),
                ("runId".to_owned(), json!(run_id)),
                ("status".to_owned(), json!(phase_status)),
                ("currentAttemptId".to_owned(), json!(child_attempt_id)),
                ("projection".to_owned(), Value::Object(projection.clone())),
                ("projectionRevision".to_owned(), json!(1)),
                ("settlement".to_owned(), settlement.clone()),
                ("createdAt".to_owned(), json!(request.updated_at_ms)),
                ("updatedAt".to_owned(), json!(request.updated_at_ms)),
                ("_executionEpoch".to_owned(), json!(execution_epoch)),
            ]);
            let public =
                stage_created_turn(database, transaction, &document, request.committed_at_ms)?;
            database.entity_put(
                transaction,
                head_key,
                encode_lane_state(&LaneState {
                    head: ordinal,
                    count: Some(count),
                    last_turn_id: Some(turn_id.clone()),
                }),
            )?;
            let child_attempt = Map::from_iter([
                ("attemptId".to_owned(), json!(child_attempt_id)),
                ("conversationId".to_owned(), json!(request.conversation_id)),
                ("turnId".to_owned(), json!(turn_id)),
                (
                    "commandId".to_owned(),
                    json!(format!("run:{}:visible:{index}", request.attempt_id)),
                ),
                ("taskId".to_owned(), json!(parent_task_id)),
                ("operation".to_owned(), json!("generate")),
                ("status".to_owned(), json!(phase_status)),
                ("baseProjectionRevision".to_owned(), json!(0)),
                ("resumeAnchor".to_owned(), json!({})),
                ("createdAt".to_owned(), json!(request.updated_at_ms)),
                ("startedAt".to_owned(), json!(request.updated_at_ms)),
                ("settledAt".to_owned(), settled_at),
                ("_dispatchMode".to_owned(), json!("")),
                ("_queueId".to_owned(), json!("")),
                ("_queueState".to_owned(), json!("")),
                (
                    "_config".to_owned(),
                    json!({"runId":run_id, "flowRootAttemptId":request.attempt_id}),
                ),
                ("_error".to_owned(), json!({})),
            ]);
            stage_created_attempt(
                database,
                transaction,
                &child_attempt,
                serde_json::to_vec(&projection)
                    .map_err(|_| invalid_data("visible projection cannot be encoded"))?
                    .len(),
                request.committed_at_ms,
            )?;
            append_attempt_event(
                database,
                transaction,
                AttemptEventAppend {
                    conversation_id: &request.conversation_id,
                    turn_id: &turn_id,
                    attempt_id: &child_attempt_id,
                    projection_revision: 1,
                    event_type,
                    payload: json!({"status":phase_status, "settlement":settlement}),
                    occurred_at_ms: request.updated_at_ms,
                    publish_conversation_sync: false,
                },
            )?;
            changed = true;
            public
        };
        related.push(public);
        previous_id = Some(turn_id);
    }
    if changed {
        if root_revision == root_base_revision {
            let (turn_id, projection, _, revision) = update_attempt_turn_lifecycle(
                database,
                transaction,
                &root,
                &request.conversation_id,
                None,
                request.updated_at_ms,
                request.committed_at_ms,
            )?;
            root_revision = revision;
            root_after = projection;
            root_public["projectionRevision"] = json!(revision);
            root_public["updatedAt"] = json!(request.updated_at_ms);
            related[0] = root_public;
            debug_assert_eq!(turn_id, request.root_turn_id);
        }
        let related_turns: Vec<Value> = related
            .into_iter()
            .filter(|turn| {
                turn.get("turnId").and_then(Value::as_str) != Some(request.root_turn_id.as_str())
            })
            .collect();
        let payload = json!({
            "projectionPatch": projection_patch(
                &root_projection_before,
                &root_after,
                root_base_revision,
            )?,
            "turns": related_turns,
            "updateKind": "visible_turns_committed"
        });
        append_attempt_event(
            database,
            transaction,
            AttemptEventAppend {
                conversation_id: &request.conversation_id,
                turn_id: &request.root_turn_id,
                attempt_id: &request.attempt_id,
                projection_revision: root_revision,
                event_type: "projection_updated",
                payload,
                occurred_at_ms: request.updated_at_ms,
                publish_conversation_sync: true,
            },
        )?;
        crate::search_dirty::mark(
            database,
            transaction,
            TURN_SEARCH_DIRTY_NAMESPACE,
            &request.conversation_id,
        )?;
        crate::conversation_header::advance_for_turn(
            database,
            transaction,
            &request.conversation_id,
            request.updated_at_ms,
            request.committed_at_ms,
            false,
        )?;
    }
    encode_response(&json!({"visibleTurnIds": visible_ids}))
}

pub(crate) fn related_announce(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &RelatedAnnounceRequest,
) -> io::Result<Vec<u8>> {
    if request.turn_ids.is_empty() {
        return encode_response(&Value::Bool(false));
    }
    let Some(attempt) = load_attempt_for_update(database, transaction, &request.attempt_id)? else {
        return encode_response(&Value::Bool(false));
    };
    if !matches!(
        attempt.document.get("status").and_then(Value::as_str),
        Some("pending" | "running")
    ) {
        return encode_response(&Value::Bool(false));
    }
    let Some(root) = load_current_turn_for_attempt(
        database,
        transaction,
        &request.attempt_id,
        &attempt.document,
        &attempt.conversation_id,
    )?
    else {
        return encode_response(&Value::Bool(false));
    };
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &attempt.conversation_id,
    )?;
    let root_turn_id = root
        .document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("related root Turn identity is malformed"))?
        .to_owned();
    let mut related_turns = Vec::new();
    let mut related_attempts = Vec::new();
    for turn_id in &request.turn_ids {
        let Some(stored) = database.entity_get(
            transaction,
            &turn_key(transaction, &attempt.conversation_id, turn_id)?,
        )?
        else {
            continue;
        };
        let document = materialize_turn(database, transaction, &stored)?;
        if document.get("conversationId").and_then(Value::as_str)
            != Some(attempt.conversation_id.as_str())
            || document.get("turnId").and_then(Value::as_str) != Some(turn_id.as_str())
        {
            return Err(invalid_data("related Turn identity differs"));
        }
        let public = public_turn(document.clone(), execution_epoch)?;
        if turn_id != &root_turn_id {
            related_turns.push(public);
        }
        let Some(child_attempt_id) = document
            .get("currentAttemptId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let Some(child) = load_attempt_for_update(database, transaction, child_attempt_id)? else {
            continue;
        };
        if child.conversation_id == attempt.conversation_id {
            related_attempts.push(public_attempt(&child.document)?);
        }
    }
    if related_turns.is_empty() && related_attempts.is_empty() {
        return encode_response(&Value::Bool(false));
    }
    let (turn_id, projection, previous_revision, next_revision) = update_attempt_turn_lifecycle(
        database,
        transaction,
        &root,
        &attempt.conversation_id,
        None,
        request.updated_at_ms,
        request.committed_at_ms,
    )?;
    let bridge_patch = projection_patch(&projection, &projection, previous_revision)?
        .as_object()
        .cloned()
        .ok_or_else(|| invalid_data("Turn projection bridge is malformed"))?;
    append_attempt_event(
        database,
        transaction,
        AttemptEventAppend {
            conversation_id: &attempt.conversation_id,
            turn_id: &turn_id,
            attempt_id: &request.attempt_id,
            projection_revision: next_revision,
            event_type: "projection_updated",
            payload: json!({
                "projectionPatch": bridge_patch,
                "turns": related_turns,
                "attempts": related_attempts,
                "updateKind": "related_turns_created"
            }),
            occurred_at_ms: request.updated_at_ms,
            publish_conversation_sync: true,
        },
    )?;
    crate::conversation_header::advance_for_turn(
        database,
        transaction,
        &attempt.conversation_id,
        request.updated_at_ms,
        request.committed_at_ms,
        false,
    )?;
    encode_response(&json!({"changed": true}))
}

pub(super) fn stage_projection_update(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ProjectionUpdateRequest,
    mode: ProjectionUpdateMode,
) -> io::Result<StagedProjectionUpdate> {
    let document_key = turn_key(transaction, &request.conversation_id, &request.turn_id)?;
    let stored = database
        .entity_get(transaction, &document_key)?
        .ok_or_else(|| not_found("turn not found"))?;
    let physical_version = crate::versioned_document::stored_document_version(
        &stored,
        DOCUMENT_IDENTITY,
        &turn_logical_key(&request.conversation_id, &request.turn_id),
    )?;
    let (_, document_json) = crate::versioned_document::materialize_stored_document_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        &stored,
        DOCUMENT_IDENTITY,
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let mut document = decode_turn_value(&document_json)?;
    let projection_head = projection_head_from_document(&document)?;
    if let Some(head) = &projection_head {
        materialize_projection_head(database, transaction, &mut document, head)?;
    }
    if mode != ProjectionUpdateMode::FencedLiveSteer
        && matches!(
            document.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        )
    {
        return Err(if mode == ProjectionUpdateMode::TypedSettledEdit {
            typed_conflict(TurnConflictKind::InProgress)
        } else {
            conflict("running parent turn cannot change branches")
        });
    }
    let current_projection_revision = document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    if current_projection_revision != request.expected_projection_revision {
        return Err(if mode == ProjectionUpdateMode::TypedSettledEdit {
            typed_conflict(TurnConflictKind::ProjectionStale)
        } else {
            conflict("parent turn changed before branch operation")
        });
    }
    let next_projection_revision = current_projection_revision
        .checked_add(1)
        .ok_or_else(|| invalid_data("turn projection revision overflow"))?;
    let previous_projection = document
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("turn projection is malformed"))?;

    let mut next_projection = serde_json::from_slice::<Value>(&request.projection_json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_input("turn projection must be an object"))?;
    fold_projection_initiator(&mut next_projection);

    if mode == ProjectionUpdateMode::TypedSettledEdit {
        tofu_contracts::conversation_dispatch::retain_usage_recovery_confirmation(
            &previous_projection,
            &mut next_projection,
        );
    }

    if crate::model_continuation::model_projections_equal(&previous_projection, &next_projection) {
        let context_revision = model_context_revision(&document)?;
        let offset = next_projection_revision
            .checked_sub(context_revision)
            .ok_or_else(|| invalid_data("Turn context display offset overflow"))?;
        document.insert("_modelContextDisplayOffset".to_owned(), json!(offset));
    }
    let lane_id = document
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn lane identity is malformed"))?
        .to_owned();
    let ordinal = document
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn ordinal is malformed"))?;
    let previous_updated_at_ms = document
        .get("updatedAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn update timestamp is malformed"))?;
    let created_at_ms = document
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn creation timestamp is malformed"))?;
    let activity_timestamp =
        effective_activity_timestamp(next_projection.get("timestamp"), created_at_ms);
    document.insert(
        "projection".to_owned(),
        Value::Object(next_projection.clone()),
    );
    document.insert(
        "projectionRevision".to_owned(),
        Value::from(next_projection_revision),
    );
    document.insert("updatedAt".to_owned(), Value::from(request.updated_at_ms));
    recovery_index::refresh_live_projection(database, transaction, &document, &next_projection)?;
    retire_updated_projection_head(
        database,
        transaction,
        &request.conversation_id,
        &request.turn_id,
        projection_head.as_ref(),
    )?;
    metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: document_key,
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(&request.conversation_id, &request.turn_id),
            value_json: serde_json::to_vec(&Value::Object(document.clone()))
                .map_err(|_| invalid_data("turn cannot be encoded"))?,
            expected_version: Some(physical_version),
            updated_at_ms: request.committed_at_ms,
        },
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let staged = database
        .entity_get(
            transaction,
            &turn_key(transaction, &request.conversation_id, &request.turn_id)?,
        )?
        .ok_or_else(|| invalid_data("staged turn document disappeared"))?;
    store_changed_lane_turn(
        database,
        transaction,
        &request.conversation_id,
        &lane_id,
        ordinal,
        staged,
    )?;
    put_lane_compaction_index(database, transaction, &document)?;
    if lane_id == "main" {
        database.entity_put(
            transaction,
            activity_index_key(transaction, &request.conversation_id, ordinal)?,
            encode_activity_index_value(activity_timestamp),
        )?;
    }
    database.entity_delete(
        transaction,
        updated_index_key(
            transaction,
            &request.conversation_id,
            previous_updated_at_ms,
            &request.turn_id,
        )?,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(
            transaction,
            &request.conversation_id,
            request.updated_at_ms,
            &request.turn_id,
        )?,
        encode_updated_index_value(&request.turn_id, next_projection_revision)?,
    )?;
    crate::search_dirty::mark(
        database,
        transaction,
        TURN_SEARCH_DIRTY_NAMESPACE,
        &request.conversation_id,
    )?;
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let turn = public_turn(document, execution_epoch)?;
    Ok(StagedProjectionUpdate {
        turn,
        before: previous_projection,
        after: next_projection,
    })
}

pub(super) fn collect_deletion_closure(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    wanted_turn_ids: &[String],
    wanted_lane_ids: &[String],
    maximum_materialized_bytes: Option<usize>,
) -> io::Result<BTreeMap<String, DeleteTurnRow>> {
    let mut rows = BTreeMap::new();
    let mut pending_turn_ids = wanted_turn_ids.to_vec();
    let mut pending_lane_ids = wanted_lane_ids.to_vec();
    let mut seen_lane_ids = BTreeSet::new();
    let mut materialized_bytes = 0_usize;
    while !pending_turn_ids.is_empty() || !pending_lane_ids.is_empty() {
        while let Some(turn_id) = pending_turn_ids.pop() {
            if rows.contains_key(&turn_id) {
                continue;
            }
            if rows.len() == MAX_DELETE_ROWS {
                return Err(crate::resource_exhaustion::domain_bound(
                    "turn delete closure exceeds 2000 rows",
                ));
            }
            let document_key = turn_key(transaction, conversation_id, &turn_id)?;
            let stored = database
                .entity_get(transaction, &document_key)?
                .ok_or_else(|| not_found("turn not found"))?;
            let document = materialize_turn(database, transaction, &stored)?;
            if let Some(maximum) = maximum_materialized_bytes {
                materialized_bytes = materialized_bytes
                    .checked_add(
                        serde_json::to_vec(&document)
                            .map_err(|_| invalid_data("Turn deletion row cannot be encoded"))?
                            .len(),
                    )
                    .filter(|bytes| *bytes <= maximum)
                    .ok_or_else(|| {
                        crate::resource_exhaustion::domain_bound(
                            "Turn compaction materialization exceeds 64 MiB",
                        )
                    })?;
            }
            if matches!(
                document.get("status").and_then(Value::as_str),
                Some("pending" | "running")
            ) {
                return Err(conflict("running turn cannot be deleted"));
            }
            if let Some(branch_lanes) = document
                .get("projection")
                .and_then(Value::as_object)
                .and_then(|projection| projection.get("_branchLanes"))
                .and_then(Value::as_array)
            {
                for descriptor in branch_lanes {
                    if let Some(lane_id) = descriptor
                        .as_object()
                        .and_then(|descriptor| descriptor.get("laneId"))
                        .and_then(Value::as_str)
                        .filter(|lane_id| !lane_id.is_empty())
                    {
                        pending_lane_ids.push(lane_id.to_owned());
                    }
                }
            }
            let attempt_id = document
                .get("currentAttemptId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(attempt_id) = &attempt_id {
                if let Some(encoded) = attempt_get(database, transaction, attempt_id)? {
                    let attempt: Value = serde_json::from_slice(&encoded)
                        .map_err(|_| invalid_data("attempt response is malformed"))?;
                    if matches!(
                        attempt.get("status").and_then(Value::as_str),
                        Some("pending" | "running")
                    ) {
                        return Err(conflict("running attempt cannot be deleted"));
                    }
                }
            }
            let row = DeleteTurnRow {
                lane_id: document
                    .get("laneId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_data("turn lane identity is malformed"))?
                    .to_owned(),
                ordinal: document
                    .get("ordinal")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("turn ordinal is malformed"))?,
                updated_at_ms: document
                    .get("updatedAt")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("turn update timestamp is malformed"))?,
                attempt_id,
            };
            rows.insert(turn_id, row);
        }

        let Some(lane_id) = pending_lane_ids.pop() else {
            continue;
        };
        if !seen_lane_ids.insert(lane_id.clone()) {
            continue;
        }
        if seen_lane_ids.len() > MAX_DELETE_BRANCH_LANES {
            return Err(crate::resource_exhaustion::domain_bound(
                "turn delete closure exceeds 256 branch lanes",
            ));
        }
        let prefix = lane_prefix(conversation_id, &lane_id)?;
        let (mut start, end) = EntityKey::prefix_range(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            TURN_LANE_INDEX_NAMESPACE,
            &prefix,
        )?;
        loop {
            let remaining = MAX_DELETE_ROWS + 1 - rows.len().min(MAX_DELETE_ROWS);
            let page_limit = remaining.min(INDEX_PAGE_ROWS);
            let lane_rows = database.entity_scan(transaction, &start, &end, page_limit)?;
            let Some((last_key, _)) = lane_rows.last() else {
                break;
            };
            let row_count = lane_rows.len();
            let continuation = after_key(last_key, transaction, TURN_LANE_INDEX_NAMESPACE)?;
            for (_, stored) in lane_rows {
                let child = materialize_turn(database, transaction, &stored)?;
                if let Some(maximum) = maximum_materialized_bytes {
                    materialized_bytes = materialized_bytes
                        .checked_add(
                            serde_json::to_vec(&child)
                                .map_err(|_| invalid_data("branch Turn cannot be encoded"))?
                                .len(),
                        )
                        .filter(|bytes| *bytes <= maximum)
                        .ok_or_else(|| {
                            crate::resource_exhaustion::domain_bound(
                                "Turn compaction materialization exceeds 64 MiB",
                            )
                        })?;
                }
                let turn_id = child
                    .get("turnId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_data("branch Turn identity is malformed"))?;
                if !rows.contains_key(turn_id) {
                    pending_turn_ids.push(turn_id.to_owned());
                }
            }
            if rows.len() + pending_turn_ids.len() > MAX_DELETE_ROWS {
                return Err(crate::resource_exhaustion::domain_bound(
                    "turn delete closure exceeds 2000 rows",
                ));
            }
            if row_count < page_limit {
                break;
            }
            start = continuation;
        }
    }

    Ok(rows)
}

pub(super) fn delete_owned_identity_claim(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    identity: &str,
) -> io::Result<()> {
    let key = global_identity_claim_key(transaction, namespace, identity)?;
    let expected_owner = transaction.owner_user_id().to_be_bytes();
    match database.entity_get(transaction, &key)? {
        Some(owner)
            if namespace == ATTEMPT_ID_CLAIM_NAMESPACE
                && match decode_attempt_locator(&owner)? {
                    AttemptLocator::LegacyOwner(owner_user_id)
                    | AttemptLocator::Conversation { owner_user_id, .. } => {
                        owner_user_id == transaction.owner_user_id()
                    }
                } =>
        {
            database.entity_delete(transaction, key)
        }
        Some(owner) if owner == expected_owner => database.entity_delete(transaction, key),
        Some(_) => Err(invalid_data("tombstone identity claim owner differs")),
        None => Err(invalid_data("tombstone identity claim is missing")),
    }
}

pub(super) fn prune_expired_tombstones(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    now_ms: u64,
) -> io::Result<usize> {
    let Some(cutoff_ms) = now_ms.checked_sub(TOMBSTONE_RETENTION_MS) else {
        return Ok(0);
    };
    let start = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_TOMBSTONE_AGE_INDEX_NAMESPACE,
        b"",
    )?;
    let end = EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_TOMBSTONE_AGE_INDEX_NAMESPACE,
        &cutoff_ms.to_be_bytes(),
    )?;
    let stale = database.entity_scan(transaction, &start, &end, MAX_TOMBSTONE_PRUNE_ROWS)?;
    let mut pruned = 0;
    for (age_key, attempt_id_bytes) in stale {
        let (deleted_at_ms, conversation_id, turn_id) = decode_age_index_identity(&age_key)?;
        if deleted_at_ms >= cutoff_ms {
            return Err(invalid_data("turn tombstone age scan escaped its bound"));
        }
        // A restored conversation may still own detached old event bytes.
        // Keep their identities reserved until its pinned cleanup has finished.
        if event_retirement::pending(database, transaction, &conversation_id)? {
            continue;
        }
        let attempt_ids = decode_tombstone_attempt_ids(&attempt_id_bytes)?;
        database.entity_delete(transaction, age_key)?;
        database.entity_delete(
            transaction,
            tombstone_index_key(transaction, &conversation_id, deleted_at_ms, &turn_id)?,
        )?;
        delete_owned_identity_claim(database, transaction, TURN_ID_CLAIM_NAMESPACE, &turn_id)?;
        for attempt_id in attempt_ids {
            delete_owned_identity_claim(
                database,
                transaction,
                ATTEMPT_ID_CLAIM_NAMESPACE,
                &attempt_id,
            )?;
        }
        pruned += 1;
    }
    Ok(pruned)
}

fn store_activity_sync_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    revision: u64,
    occurred_at_ms: u64,
) -> io::Result<()> {
    let head_key = entity_key(
        transaction,
        CONVERSATION_SYNC_HEAD_NAMESPACE,
        &conversation_prefix(conversation_id)?,
    )?;
    let sequence = decode_u64(
        database.entity_get(transaction, &head_key)?,
        "conversation sync head is malformed",
    )?
    .checked_add(1)
    .ok_or_else(|| invalid_data("conversation sync sequence overflow"))?;
    let event = conversation_sync_event(
        conversation_id,
        sequence,
        "conversation.activity",
        occurred_at_ms,
        json!({"requiresSnapshot": true, "conversationRevision": revision}),
        Some(turn_id),
        None,
    );
    let mut encoded_key = conversation_prefix(conversation_id)?;
    encoded_key.extend_from_slice(&sequence.to_be_bytes());
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &encoded_key)?,
            namespace: SYNC_DOCUMENT_IDENTITY.to_owned(),
            logical_key: format!("{conversation_id}\u{1f}{sequence:020}"),
            value_json: serde_json::to_vec(&event)
                .map_err(|_| invalid_data("activity sync event cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: occurred_at_ms,
        },
    )?;
    store_sync_retention_indexes(database, transaction, &event)?;
    database.entity_put(transaction, head_key, sequence.to_le_bytes().to_vec())?;
    Ok(())
}

pub(crate) fn compact(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CompactRequest,
) -> io::Result<Vec<u8>> {
    if request.projection_updates.len() > MAX_TURN_COMPACTION_PROJECTION_UPDATES {
        return Err(invalid_input("too many Turn compaction projection updates"));
    }
    let Some((actual_revision, settings)) =
        crate::conversation_header::sync_header(database, transaction, &request.conversation_id)?
    else {
        return Err(not_found("conversation not found"));
    };
    if actual_revision != request.expected_conversation_revision {
        return encode_response(&json!({
            "applied": false,
            "conversationRevision": actual_revision,
        }));
    }
    if request.conversation_id.starts_with("coordinator-") {
        return Err(conflict("coordinator conversations cannot be compacted"));
    }
    let project = match settings.get("projectPath") {
        None | Some(Value::Null) => "",
        Some(Value::String(path)) => path.trim().trim_end_matches(['/', '\\']),
        Some(_) => return Err(invalid_data("conversation project path is malformed")),
    };
    if !project.is_empty() {
        let owner = transaction.owner_user_id();
        let key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
        let binding = crate::versioned_document::record_key(
            transaction.tenant_id(),
            owner,
            "project.coordination.binding.v1",
            &key,
        )?;
        // Unbinding retains the versioned record. Its presence alone protects
        // the project's canonical Turns, even if the value cannot be decoded.
        if database.entity_get(transaction, &binding)?.is_some() {
            return Err(conflict(
                "coordinated project conversations cannot be compacted",
            ));
        }
    }
    let summary_projection = serde_json::from_slice::<Value>(&request.summary_projection_json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_input("compaction summary projection must be an object"))?;
    if summary_projection
        .get("compaction")
        .and_then(Value::as_object)
        .and_then(|compaction| compaction.get("blockId"))
        .and_then(Value::as_str)
        != Some("compaction")
    {
        return Err(invalid_input("Turn compaction summary marker is required"));
    }
    let summary_claim = global_identity_claim_key(
        transaction,
        TURN_ID_CLAIM_NAMESPACE,
        &request.summary_turn_id,
    )?;
    if database.entity_get(transaction, &summary_claim)?.is_some() {
        return Err(conflict("summary Turn already exists"));
    }

    let metadata =
        scan_lane_compaction_metadata(database, transaction, &request.conversation_id, "main")?;
    if metadata.is_empty() {
        return Err(not_found("Turn transcript not found"));
    }
    let metadata_by_id = metadata
        .iter()
        .enumerate()
        .map(|(index, row)| (row.turn_id.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    if metadata_by_id.len() != metadata.len() {
        return Err(invalid_data(
            "Turn compaction metadata identity is duplicated",
        ));
    }
    if request
        .delete_turn_ids
        .iter()
        .any(|turn_id| !metadata_by_id.contains_key(turn_id.as_str()))
    {
        return Err(not_found("compaction Turn not found"));
    }
    let rows = collect_deletion_closure(
        database,
        transaction,
        &request.conversation_id,
        &request.delete_turn_ids,
        &[],
        Some(MAX_TURN_COMPACTION_MATERIALIZED_BYTES),
    )?;
    let deleted_ids = rows.keys().cloned().collect::<BTreeSet<_>>();
    let retained = metadata
        .iter()
        .filter(|row| !deleted_ids.contains(&row.turn_id))
        .collect::<Vec<_>>();
    if retained.is_empty() {
        return Err(invalid_input("compaction must preserve a live tail"));
    }
    if retained
        .iter()
        .any(|row| matches!(row.status.as_str(), "pending" | "running"))
    {
        return Err(conflict("a running Turn cannot be compacted"));
    }
    let after_position = request
        .insert_after_turn_id
        .as_ref()
        .map(|turn_id| {
            retained
                .iter()
                .position(|row| row.turn_id == *turn_id)
                .ok_or_else(|| invalid_input("invalid summary predecessor"))
        })
        .transpose()?;
    let before_position = request
        .insert_before_turn_id
        .as_ref()
        .map(|turn_id| {
            retained
                .iter()
                .position(|row| row.turn_id == *turn_id)
                .ok_or_else(|| invalid_input("invalid summary successor"))
        })
        .transpose()?;
    let after_boundary = after_position.map_or(0, |position| position + 1);
    let before_boundary = before_position.unwrap_or(retained.len());
    if before_boundary != after_boundary {
        return Err(invalid_input(
            "summary anchors must be adjacent after folded Turns are removed",
        ));
    }
    let anchor_positions = [after_position, before_position]
        .into_iter()
        .flatten()
        .collect::<BTreeSet<_>>();
    for position in anchor_positions {
        validate_lane_compaction_metadata_target(
            database,
            transaction,
            &request.conversation_id,
            "main",
            retained[position],
        )?;
    }
    let summary_ordinal = match (after_position, before_position) {
        (Some(position), _) => retained[position]
            .ordinal
            .checked_add(1)
            .ok_or_else(|| conflict("no ordinal gap for compaction summary"))?,
        (None, Some(position)) => retained[position]
            .ordinal
            .checked_sub(1)
            .ok_or_else(|| conflict("no ordinal gap for compaction summary"))?,
        (None, None) => return Err(invalid_input("summary insertion anchor is required")),
    };
    if before_position.is_some_and(|position| summary_ordinal >= retained[position].ordinal) {
        return Err(conflict("no ordinal gap for compaction summary"));
    }

    let mut seen_updates = BTreeSet::new();
    for update in &request.projection_updates {
        let Some(row) = retained.iter().find(|row| row.turn_id == update.turn_id) else {
            return Err(invalid_input("invalid retained Turn update"));
        };
        if !seen_updates.insert(update.turn_id.as_str()) {
            return Err(invalid_input("invalid retained Turn update"));
        }
        if row.projection_revision != update.expected_projection_revision {
            return Err(conflict("a retained Turn changed before compaction"));
        }
    }

    let reparented = retained
        .iter()
        .filter(|row| {
            request.insert_before_turn_id.as_deref() == Some(row.turn_id.as_str())
                || row
                    .parent_turn_id
                    .as_ref()
                    .is_some_and(|parent| deleted_ids.contains(parent))
        })
        .copied()
        .collect::<Vec<_>>();
    if reparented.len() > MAX_TURN_COMPACTION_REPARENTED_TURNS
        || rows
            .len()
            .checked_add(reparented.len())
            .and_then(|count| count.checked_add(request.projection_updates.len()))
            .is_none_or(|count| count > MAX_DELETE_ROWS)
    {
        return Err(crate::resource_exhaustion::domain_bound(
            "Turn compaction mutation set exceeds its bound",
        ));
    }

    let (deleted_turn_ids, deleted_main_turns) = apply_deletion_rows(
        database,
        transaction,
        &request.conversation_id,
        &rows,
        request.now_ms,
    )?;
    let mut reparented_bytes = 0_usize;
    for row in reparented {
        let key = turn_key(transaction, &request.conversation_id, &row.turn_id)?;
        let stored = database
            .entity_get(transaction, &key)?
            .ok_or_else(|| invalid_data("retained Turn disappeared"))?;
        let physical_version = crate::versioned_document::stored_document_version(
            &stored,
            DOCUMENT_IDENTITY,
            &turn_logical_key(&request.conversation_id, &row.turn_id),
        )?;
        let mut document = materialize_turn(database, transaction, &stored)?;
        if document.get("parentTurnId").and_then(Value::as_str) != row.parent_turn_id.as_deref()
            || document.get("projectionRevision").and_then(Value::as_u64)
                != Some(row.projection_revision)
        {
            return Err(invalid_data("Turn compaction metadata target differs"));
        }
        document.insert(
            "parentTurnId".to_owned(),
            Value::String(request.summary_turn_id.clone()),
        );
        document.insert("updatedAt".to_owned(), Value::from(request.now_ms));
        let document_json = serde_json::to_vec(&Value::Object(document.clone()))
            .map_err(|_| invalid_data("retained Turn cannot be encoded"))?;
        reparented_bytes = reparented_bytes
            .checked_add(document_json.len())
            .filter(|bytes| *bytes <= MAX_TURN_COMPACTION_MATERIALIZED_BYTES)
            .ok_or_else(|| {
                crate::resource_exhaustion::domain_bound(
                    "Turn compaction reparenting exceeds 64 MiB",
                )
            })?;
        metadata_summary::put_document(
            database,
            transaction,
            crate::versioned_document::PutRequest {
                key: key.clone(),
                namespace: DOCUMENT_IDENTITY.to_owned(),
                logical_key: turn_logical_key(&request.conversation_id, &row.turn_id),
                value_json: document_json,
                expected_version: Some(physical_version),
                updated_at_ms: request.now_ms,
            },
            crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
        )?;
        let staged = database
            .entity_get(transaction, &key)?
            .ok_or_else(|| invalid_data("staged retained Turn disappeared"))?;
        store_changed_lane_turn(
            database,
            transaction,
            &request.conversation_id,
            "main",
            row.ordinal,
            staged,
        )?;
        put_lane_compaction_index(database, transaction, &document)?;
        database.entity_delete(
            transaction,
            updated_index_key(
                transaction,
                &request.conversation_id,
                row.updated_at_ms,
                &row.turn_id,
            )?,
        )?;
        database.entity_put(
            transaction,
            updated_index_key(
                transaction,
                &request.conversation_id,
                request.now_ms,
                &row.turn_id,
            )?,
            encode_updated_index_value(&row.turn_id, row.projection_revision)?,
        )?;
    }
    for update in &request.projection_updates {
        stage_projection_update(
            database,
            transaction,
            &ProjectionUpdateRequest {
                preserve_activity: false,
                conversation_id: request.conversation_id.clone(),
                turn_id: update.turn_id.clone(),
                projection_json: update.projection_json.clone(),
                expected_projection_revision: update.expected_projection_revision,
                updated_at_ms: request.now_ms,
                committed_at_ms: request.now_ms,
            },
            ProjectionUpdateMode::InternalSettledMutation,
        )?;
    }

    if database
        .entity_get(
            transaction,
            &lane_compaction_index_key(
                transaction,
                &request.conversation_id,
                "main",
                summary_ordinal,
            )?,
        )?
        .is_some()
    {
        return Err(conflict("no ordinal gap for compaction summary"));
    }
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let settlement = json!({
        "outcome": "completed",
        "cause": "manual_compaction",
        "resumeOptions": [],
    });
    let summary_document = json!({
        "turnId": request.summary_turn_id,
        "presentationId": request.summary_turn_id,
        "conversationId": request.conversation_id,
        "laneId": "main",
        "parentTurnId": request.insert_after_turn_id,
        "ordinal": summary_ordinal,
        "actor": "assistant",
        "kind": "compaction",
        "runId": "",
        "status": "completed",
        "currentAttemptId": null,
        "projection": summary_projection,
        "projectionRevision": 1,
        "settlement": settlement,
        "createdAt": request.now_ms,
        "updatedAt": request.now_ms,
        "_executionEpoch": execution_epoch,
    });
    let summary_key = turn_key(
        transaction,
        &request.conversation_id,
        &request.summary_turn_id,
    )?;
    metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: summary_key.clone(),
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(&request.conversation_id, &request.summary_turn_id),
            value_json: serde_json::to_vec(&summary_document)
                .map_err(|_| invalid_data("summary Turn cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: request.now_ms,
        },
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    database.entity_put(
        transaction,
        summary_claim,
        transaction.owner_user_id().to_be_bytes().to_vec(),
    )?;
    let staged = database
        .entity_get(transaction, &summary_key)?
        .ok_or_else(|| invalid_data("staged summary Turn disappeared"))?;
    store_changed_lane_turn(
        database,
        transaction,
        &request.conversation_id,
        "main",
        summary_ordinal,
        staged,
    )?;
    put_lane_compaction_index(
        database,
        transaction,
        summary_document
            .as_object()
            .ok_or_else(|| invalid_data("summary Turn cannot be indexed"))?,
    )?;
    database.entity_put(
        transaction,
        activity_index_key(transaction, &request.conversation_id, summary_ordinal)?,
        encode_activity_index_value(effective_activity_timestamp(
            summary_document
                .get("projection")
                .and_then(Value::as_object)
                .and_then(|p| p.get("timestamp")),
            request.now_ms,
        )),
    )?;
    database.entity_put(
        transaction,
        updated_index_key(
            transaction,
            &request.conversation_id,
            request.now_ms,
            &request.summary_turn_id,
        )?,
        encode_updated_index_value(&request.summary_turn_id, 1)?,
    )?;
    let lane_state = read_lane_state(database, transaction, &request.conversation_id, "main")?;
    let count = lane_count_of(
        database,
        transaction,
        &request.conversation_id,
        "main",
        lane_state.as_ref(),
    )?
    .checked_add(1)
    .ok_or_else(|| invalid_data("Turn lane count overflow"))?;
    database.entity_put(
        transaction,
        lane_state_key(transaction, &request.conversation_id, "main")?,
        encode_lane_state(&LaneState {
            head: lane_state.as_ref().map(|state| state.head).unwrap_or(0),
            count: Some(count),
            last_turn_id: lane_state.and_then(|state| state.last_turn_id.clone()),
        }),
    )?;
    crate::search_dirty::mark(
        database,
        transaction,
        TURN_SEARCH_DIRTY_NAMESPACE,
        &request.conversation_id,
    )?;
    let revision = if deleted_main_turns == 0 {
        crate::conversation_header::advance_for_turn(
            database,
            transaction,
            &request.conversation_id,
            request.now_ms,
            request.now_ms,
            true,
        )?
    } else {
        crate::conversation_header::advance_for_turn_delete(
            database,
            transaction,
            &request.conversation_id,
            deleted_main_turns - 1,
            request.now_ms,
            request.now_ms,
        )?
    };
    if revision != request.expected_conversation_revision + 1 {
        return Err(invalid_data("Turn compaction revision differs"));
    }
    if let Some(archive) = &request.manual_archive_json {
        let archive_id = summary_projection
            .get("compaction")
            .filter(|marker| marker["trigger"] == "manual")
            .and_then(|marker| marker.get("archiveId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.chars().count() <= 128)
            .ok_or_else(|| invalid_input("Manual compaction archive identity is missing"))?;
        crate::compaction_archive::finish_manual_compaction(
            database,
            transaction,
            &request.conversation_id,
            archive_id,
            request.expected_conversation_revision,
            archive,
            request.now_ms,
        )?;
    }
    store_activity_sync_event(
        database,
        transaction,
        &request.conversation_id,
        &request.summary_turn_id,
        revision,
        request.now_ms,
    )?;
    let turn = public_turn(
        summary_document
            .as_object()
            .cloned()
            .ok_or_else(|| invalid_data("summary Turn is malformed"))?,
        execution_epoch,
    )?;
    encode_response(&json!({
        "applied": true,
        "turn": turn,
        "deletedTurnIds": deleted_turn_ids,
        "conversationRevision": revision,
    }))
}

pub(crate) fn delete(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    wanted_turn_ids: &[String],
    deleted_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let rows = collect_deletion_closure(
        database,
        transaction,
        conversation_id,
        wanted_turn_ids,
        &[],
        None,
    )?;
    let (deleted_turn_ids, deleted_main_turns) =
        apply_deletion_rows(database, transaction, conversation_id, &rows, deleted_at_ms)?;
    let revision = crate::conversation_header::advance_for_turn_delete(
        database,
        transaction,
        conversation_id,
        deleted_main_turns,
        deleted_at_ms,
        deleted_at_ms,
    )?;
    store_delete_sync_event(
        database,
        transaction,
        conversation_id,
        &deleted_turn_ids,
        &[],
        revision,
        deleted_at_ms,
    )?;
    encode_response(&json!({
        "deletedTurnIds": deleted_turn_ids,
        "conversationRevision": revision
    }))
}

pub(super) fn apply_deletion_rows(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    rows: &BTreeMap<String, DeleteTurnRow>,
    deleted_at_ms: u64,
) -> io::Result<(Vec<String>, u64)> {
    // Turn deletion discards the conversation's derived model continuations
    // (legacy `_delete_turn_row_set` performs the same cleanup when the
    // deleted closure is non-empty).
    if !rows.is_empty() {
        crate::model_continuation::delete_conversation(database, transaction, conversation_id)?;
    }
    // Deletion changes the visible message stream: the archive falls back
    // to the exact lane read until appends rebuild it.
    if !rows.is_empty() {
        crate::transcript_archive::invalidate(database, transaction, conversation_id)?;
    }
    let missing_attempt_documents_are_inert =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)? > 0;
    let mut attempts_by_turn = BTreeMap::<String, Vec<Map<String, Value>>>::new();
    for (turn_id, row) in rows {
        let count = match database.entity_get(
            transaction,
            &attempt_turn_count_key(transaction, conversation_id, turn_id)?,
        )? {
            None if row.attempt_id.is_some() => 1,
            stored => decode_u64(stored, "turn attempt count is malformed")?,
        };
        let attempts = load_attempt_turn_directory(
            database,
            transaction,
            conversation_id,
            turn_id,
            row.attempt_id.as_deref(),
        )?;
        if attempts.len() as u64 != count
            || row.attempt_id.as_ref().is_some_and(|current| {
                !attempts.iter().any(|entry| {
                    directory_entry_text(entry, "attemptId").ok() == Some(current.as_str())
                })
            })
        {
            return Err(invalid_data("turn attempt directory count is inconsistent"));
        }
        attempts_by_turn.insert(turn_id.clone(), attempts);
    }
    prune_expired_tombstones(database, transaction, deleted_at_ms)?;
    let deleted_turn_ids = rows.keys().cloned().collect::<Vec<_>>();
    let mut deleted_by_lane = BTreeMap::<String, u64>::new();
    let mut deleted_main_turns = 0_u64;
    for (turn_id, row) in rows {
        *deleted_by_lane.entry(row.lane_id.clone()).or_default() += 1;
        deleted_main_turns += u64::from(row.lane_id == "main");

        let document_key = turn_key(transaction, conversation_id, turn_id)?;
        let lane_key = lane_index_key(transaction, conversation_id, &row.lane_id, row.ordinal)?;
        let updated_key =
            updated_index_key(transaction, conversation_id, row.updated_at_ms, turn_id)?;
        let tombstone_key =
            tombstone_index_key(transaction, conversation_id, deleted_at_ms, turn_id)?;
        let tombstone_age_key =
            tombstone_age_index_key(transaction, deleted_at_ms, conversation_id, turn_id)?;
        database.entity_delete(transaction, metadata_summary::key(&document_key)?)?;
        database.entity_delete(transaction, document_key)?;
        database.entity_delete(transaction, lane_key)?;
        database.entity_delete(
            transaction,
            lane_compaction_index_key(transaction, conversation_id, &row.lane_id, row.ordinal)?,
        )?;
        if row.lane_id == "main" {
            database.entity_delete(
                transaction,
                activity_index_key(transaction, conversation_id, row.ordinal)?,
            )?;
        }
        database.entity_delete(transaction, updated_key)?;
        database.entity_delete(
            transaction,
            attempt_turn_count_key(transaction, conversation_id, turn_id)?,
        )?;
        database.entity_delete(
            transaction,
            attempt_turn_directory_key(transaction, conversation_id, turn_id)?,
        )?;
        let attempts = attempts_by_turn
            .get(turn_id)
            .ok_or_else(|| invalid_data("turn attempt directory preflight is missing"))?;
        for entry in attempts {
            let attempt_id = directory_entry_text(entry, "attemptId")?;
            let clustered = attempt_key(transaction, conversation_id, attempt_id)?;
            let legacy = legacy_attempt_key(transaction, attempt_id)?;
            let clustered_stored = database.entity_get(transaction, &clustered)?;
            let legacy_stored = database.entity_get(transaction, &legacy)?;
            let clustered_present = clustered_stored.is_some();
            let legacy_present = legacy_stored.is_some();
            if clustered_present && legacy_present
                || !clustered_present && !legacy_present && !missing_attempt_documents_are_inert
            {
                return Err(invalid_data(
                    "turn attempt storage is missing or has duplicate layouts",
                ));
            }
            remove_directory_entry_indexes(database, transaction, conversation_id, entry)?;
            if clustered_present || legacy_present {
                database.entity_delete(
                    transaction,
                    if clustered_present { clustered } else { legacy },
                )?;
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
        }
        let tombstone_attempt_ids = attempts
            .iter()
            .map(|entry| directory_entry_text(entry, "attemptId").map(str::to_owned))
            .collect::<io::Result<Vec<_>>>()?;
        let tombstone_value = encode_tombstone_attempt_ids(&tombstone_attempt_ids)?;
        database.entity_put(transaction, tombstone_key, tombstone_value.clone())?;
        database.entity_put(transaction, tombstone_age_key, tombstone_value)?;
    }

    for (lane_id, deleted_count) in deleted_by_lane {
        let lane_state = read_lane_state(database, transaction, conversation_id, &lane_id)?;
        let count = lane_count_of(
            database,
            transaction,
            conversation_id,
            &lane_id,
            lane_state.as_ref(),
        )?;
        let remaining = count
            .checked_sub(deleted_count)
            .ok_or_else(|| invalid_data("turn lane count underflow"))?;
        // The fused record stays with an exact count of zero so the head
        // ordinal remains monotonic across deletion gaps (the legacy shape
        // deleted the standalone count key, which the fused format subsumes).
        // The tail identity is cleared on any lane deletion: the next
        // append's one legacy rescan re-seeds the latest surviving
        // predecessor instead of trusting a possibly deleted tail.
        database.entity_put(
            transaction,
            lane_state_key(transaction, conversation_id, &lane_id)?,
            encode_lane_state(&LaneState {
                head: lane_state.as_ref().map(|state| state.head).unwrap_or(0),
                count: Some(remaining),
                last_turn_id: None,
            }),
        )?;
    }
    crate::search_dirty::mark(
        database,
        transaction,
        TURN_SEARCH_DIRTY_NAMESPACE,
        conversation_id,
    )?;
    Ok((deleted_turn_ids, deleted_main_turns))
}

pub(crate) fn branch_create(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &BranchCreateRequest,
) -> io::Result<Vec<u8>> {
    let document_key = turn_key(
        transaction,
        &request.conversation_id,
        &request.parent_turn_id,
    )?;
    let stored = database
        .entity_get(transaction, &document_key)?
        .ok_or_else(|| not_found("parent turn not found"))?;
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let parent = public_turn(
        materialize_turn(database, transaction, &stored)?,
        execution_epoch,
    )?;
    if matches!(
        parent.get("status").and_then(Value::as_str),
        Some("pending" | "running")
    ) {
        return Err(conflict("running parent turn cannot be branched"));
    }
    let current_revision = parent
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("parent projection revision is malformed"))?;
    if current_revision != request.expected_projection_revision {
        return Err(conflict("parent turn changed before branch creation"));
    }
    let mut projection = parent
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("parent projection is malformed"))?;
    let lane = json!({
        "laneId": request.lane_id,
        "parentTurnId": request.parent_turn_id,
        "title": request.title,
        "icon": "⑂",
        "kind": request.kind,
        "anchorText": request.anchor_text,
        "parentSelection": request.parent_selection,
        "createdAt": request.updated_at_ms
    });
    let descriptors = projection
        .entry("_branchLanes".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| invalid_data("parent branch descriptors are malformed"))?;
    descriptors.push(lane.clone());
    let update = ProjectionUpdateRequest {
        preserve_activity: false,
        conversation_id: request.conversation_id.clone(),
        turn_id: request.parent_turn_id.clone(),
        projection_json: serde_json::to_vec(&projection)
            .map_err(|_| invalid_data("branch projection cannot be encoded"))?,
        expected_projection_revision: current_revision,
        updated_at_ms: request.updated_at_ms,
        committed_at_ms: request.committed_at_ms,
    };
    let staged = stage_projection_update(
        database,
        transaction,
        &update,
        ProjectionUpdateMode::InternalSettledMutation,
    )?;
    let conversation_revision = crate::conversation_header::advance_for_turn(
        database,
        transaction,
        &request.conversation_id,
        request.updated_at_ms,
        request.committed_at_ms,
        false,
    )?;
    store_projection_sync_event(
        database,
        transaction,
        &update,
        &staged.before,
        &staged.after,
        conversation_revision,
        &[],
        &[],
    )?;
    encode_response(&json!({
        "turn": staged.turn,
        "lane": lane,
        "conversationRevision": conversation_revision
    }))
}

pub(crate) fn branch_delete(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &BranchDeleteRequest,
) -> io::Result<Vec<u8>> {
    let document_key = turn_key(
        transaction,
        &request.conversation_id,
        &request.parent_turn_id,
    )?;
    let stored = database
        .entity_get(transaction, &document_key)?
        .ok_or_else(|| not_found("parent turn not found"))?;
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let parent = public_turn(
        materialize_turn(database, transaction, &stored)?,
        execution_epoch,
    )?;
    if matches!(
        parent.get("status").and_then(Value::as_str),
        Some("pending" | "running")
    ) {
        return Err(conflict("running parent turn cannot delete a branch"));
    }
    if let Some(attempt_id) = parent.get("currentAttemptId").and_then(Value::as_str) {
        if let Some(encoded) = attempt_get(database, transaction, attempt_id)? {
            let attempt: Value = serde_json::from_slice(&encoded)
                .map_err(|_| invalid_data("parent attempt response is malformed"))?;
            if matches!(
                attempt.get("status").and_then(Value::as_str),
                Some("pending" | "running")
            ) {
                return Err(conflict("running parent turn cannot delete a branch"));
            }
        }
    }
    let projection_revision = parent
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("parent projection revision is malformed"))?;
    let mut projection = parent
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("parent projection is malformed"))?;
    let descriptors = projection
        .get("_branchLanes")
        .and_then(Value::as_array)
        .ok_or_else(|| not_found("branch lane not found"))?;
    let kept = descriptors
        .iter()
        .filter(|descriptor| {
            descriptor.get("laneId").and_then(Value::as_str) != Some(request.lane_id.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    if kept.len() == descriptors.len() {
        return Err(not_found("branch lane not found"));
    }
    projection.insert("_branchLanes".to_owned(), Value::Array(kept));
    let rows = collect_deletion_closure(
        database,
        transaction,
        &request.conversation_id,
        &[],
        std::slice::from_ref(&request.lane_id),
        None,
    )?;
    if rows.contains_key(&request.parent_turn_id) {
        return Err(invalid_data("branch lane contains its parent turn"));
    }
    let (deleted_turn_ids, deleted_main_turns) = apply_deletion_rows(
        database,
        transaction,
        &request.conversation_id,
        &rows,
        request.deleted_at_ms,
    )?;
    let update = ProjectionUpdateRequest {
        preserve_activity: false,
        conversation_id: request.conversation_id.clone(),
        turn_id: request.parent_turn_id.clone(),
        projection_json: serde_json::to_vec(&projection)
            .map_err(|_| invalid_data("branch projection cannot be encoded"))?,
        expected_projection_revision: projection_revision,
        updated_at_ms: request.deleted_at_ms,
        committed_at_ms: request.committed_at_ms,
    };
    let staged = stage_projection_update(
        database,
        transaction,
        &update,
        ProjectionUpdateMode::InternalSettledMutation,
    )?;
    let conversation_revision = crate::conversation_header::advance_for_turn_delete(
        database,
        transaction,
        &request.conversation_id,
        deleted_main_turns,
        request.deleted_at_ms,
        request.committed_at_ms,
    )?;
    store_projection_sync_event(
        database,
        transaction,
        &update,
        &staged.before,
        &staged.after,
        conversation_revision,
        &deleted_turn_ids,
        &[],
    )?;
    encode_response(&json!({
        "turn": staged.turn,
        "deletedLaneId": request.lane_id,
        "deletedTurnIds": deleted_turn_ids,
        "conversationRevision": conversation_revision
    }))
}
