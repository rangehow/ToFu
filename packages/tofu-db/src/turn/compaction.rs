//! Atomic Turn compaction (`turn.compact`) extracted from `turn/mutations.rs`.
//!
//! Deletes the folded Turn closure, reparents surviving successors, inserts the
//! compaction summary Turn, resets context ledger frame 0 when present so
//! manual `/compact` never replays pre-compaction ledger spans, and advances
//! the conversation revision atomically.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;

use serde_json::json;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::generated_tofudb_ir::MAX_TURN_COMPACTION_MATERIALIZED_BYTES;
use crate::generated_tofudb_ir::MAX_TURN_COMPACTION_PROJECTION_UPDATES;
use crate::generated_tofudb_ir::MAX_TURN_COMPACTION_REPARENTED_TURNS;
use crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE;
use crate::generated_tofudb_ir::TURN_SEARCH_DIRTY_NAMESPACE;

use super::keys_and_indexes::{
    activity_index_key, conflict, effective_activity_timestamp, encode_activity_index_value,
    encode_lane_state, encode_updated_index_value, global_identity_claim_key, invalid_data,
    invalid_input, lane_compaction_index_key, lane_count_of, lane_state_key, not_found,
    put_lane_compaction_index, read_lane_state, scan_lane_compaction_metadata,
    store_changed_lane_turn, store_sync_event, turn_key, turn_logical_key, updated_index_key,
    validate_lane_compaction_metadata_target, LaneState, DOCUMENT_IDENTITY, MAX_DELETE_ROWS,
};
use super::metadata_summary;
use super::mutations::{
    apply_deletion_rows, collect_deletion_closure, reset_main_ledger_frame_if_present,
    stage_projection_update, store_activity_sync_event,
};
use super::projection::{encode_response, materialize_turn, public_turn, ProjectionUpdateMode};
use super::{AppendSettledRequest, CompactRequest, ProjectionUpdateRequest};

pub(super) fn record_settled_turn_sync(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AppendSettledRequest,
    turn_bytes: &[u8],
    attempt: Option<&Value>,
    revision: u64,
) -> io::Result<()> {
    if request.kind == "session_boundary" && request.lane_id == "main" {
        reset_main_ledger_frame_if_present(
            database,
            transaction,
            &request.conversation_id,
            request.committed_at_ms,
        )?;
        store_activity_sync_event(
            database,
            transaction,
            &request.conversation_id,
            &request.turn_id,
            revision,
            request.committed_at_ms,
        )
    } else {
        store_sync_event(
            database,
            transaction,
            request,
            turn_bytes,
            attempt,
            revision,
        )
    }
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
    // Atomically reset context ledger frame 0 when present so the next
    // ledger-bound Attempt backfills from the compacted canonical Turns instead
    // of replaying stale pre-compaction ledger spans.
    reset_main_ledger_frame_if_present(
        database,
        transaction,
        &request.conversation_id,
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
