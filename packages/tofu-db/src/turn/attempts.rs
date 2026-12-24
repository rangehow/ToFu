//! Turn attempts submodule.

use std::collections::BTreeMap;
use std::io;

use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::conversation_header::TENANT_GLOBAL_OWNER_ID;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::ATTEMPT_DISPATCHABLE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_ID_CLAIM_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TIMING_TASK_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_EXECUTION_EPOCH_NAMESPACE;
use crate::generated_tofudb_ir::GENERATION_ATTEMPT_NAMESPACE;
use crate::generated_tofudb_ir::MAX_ATTEMPTS_PER_TURN;
use crate::generated_tofudb_ir::MAX_DISPATCHABLE_ATTEMPTS_PER_QUERY;
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_CLIENT_OBSERVATIONS;
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_COUNTER;
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_PERSISTED_BYTES;
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_ROWS_PER_QUERY;
use crate::generated_tofudb_ir::MAX_TIMING_TRACE_TASK_CANDIDATES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_HEAD_PATCHES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_PATCH_BYTES;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_PAYLOAD_BYTES;
use crate::generated_tofudb_ir::TURN_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_SEARCH_DIRTY_NAMESPACE;
use crate::generated_tofudb_ir::TURN_TOMBSTONE_NAMESPACE;

use super::events_and_recovery::pending_stop_matches;
use super::keys_and_indexes::{
    activity_index_key, after_key, append_attempt_event, append_attempt_turn_directory,
    attempt_command_key, attempt_is_live, attempt_key, attempt_key_for_owner,
    attempt_turn_count_key, conflict, conversation_prefix, decode_attempt_locator,
    decode_tombstone_turn_id, decode_turn_value, decode_u64, dispatchable_index_key,
    dispatchable_index_value, effective_activity_timestamp, encode_activity_index_value,
    encode_attempt_locator, encode_response_raw, encode_updated_index_value,
    global_identity_claim_key, invalid_data, invalid_input, lane_index_key, lane_prefix,
    legacy_attempt_key, not_found, projection_patch, push_text_key, put_lane_compaction_index,
    put_legacy_recovery_index, set_lane_live_attempt, store_changed_lane_turn,
    store_delete_sync_event, store_projection_sync_event, terminal_attempt_settled_at, turn_key,
    turn_key_for_owner, turn_logical_key, update_attempt_event_retention_index,
    update_attempt_timing_indexes, update_attempt_turn_directory, update_recovery_index,
    updated_index_key, AttemptEventAppend, AttemptLocator, DeleteTurnRow, DOCUMENT_IDENTITY,
    INDEX_PAGE_ROWS, MAX_DELETE_ROWS,
};
use super::mutations::{
    apply_attended_input_edit, apply_deletion_rows, attended_discard_review,
    collect_deletion_closure, complete_guidance_round, has_conversation_references,
    require_acknowledged_later_turn_discard, stage_projection_update,
    valid_conversation_references, valid_reply_quotes,
};
use super::projection::{
    encode_response, materialize_projection_head, materialize_turn, projection_head_from_document,
    projection_head_id, projection_head_value, public_turn, retire_projection_head,
    store_projection_checkpoint, store_projection_head_patch, LoadedAttemptForUpdate,
    LoadedTurnForAttempt, ProjectionHeadDescriptor, ProjectionUpdateMode, StagedProjectionUpdate,
};
use super::reads::get;
use super::{
    dispatchable_index, metadata_read, metadata_summary, project_birth, typed_conflict,
    AttemptCreateRequest, AttemptDispatchWorkerRequest, PerceptionRecordRequest,
    ProjectionUpdateRequest, TurnConflictKind,
};

/// Scoped Attempt rows are detached by range retirement. Legacy random-key
/// rows predate epochs and must stay inaccessible after delete/restore.
fn attempt_conversation_is_active(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    legacy: bool,
) -> io::Result<bool> {
    Ok(
        crate::conversation_header::sync_header(database, transaction, conversation_id)?.is_some()
            && (!legacy
                || crate::conversation_header::execution_epoch(
                    database,
                    transaction,
                    conversation_id,
                )? == 0),
    )
}

pub(super) fn load_attempt_for_update(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
) -> io::Result<Option<LoadedAttemptForUpdate>> {
    let claim_key = global_identity_claim_key(transaction, ATTEMPT_ID_CLAIM_NAMESPACE, attempt_id)?;
    let Some(locator) = database.entity_get(transaction, &claim_key)? else {
        return Ok(None);
    };
    let (key, located_conversation_id) = match decode_attempt_locator(&locator)? {
        AttemptLocator::LegacyOwner(owner_user_id) => {
            if owner_user_id != transaction.owner_user_id() {
                return Ok(None);
            }
            (legacy_attempt_key(transaction, attempt_id)?, None)
        }
        AttemptLocator::Conversation {
            owner_user_id,
            conversation_id,
        } => {
            if owner_user_id != transaction.owner_user_id() {
                return Ok(None);
            }
            (
                attempt_key(transaction, &conversation_id, attempt_id)?,
                Some(conversation_id),
            )
        }
    };
    let Some(stored) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    let physical_version = crate::versioned_document::stored_document_version(
        &stored,
        "generation_attempts",
        attempt_id,
    )?;
    let (_, document_json) = crate::versioned_document::materialize_stored_document(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        &stored,
        "generation_attempts",
    )?;
    let document = serde_json::from_slice::<Value>(&document_json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("attempt document is malformed"))?;
    let conversation_id = document
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt conversation identity is malformed"))?
        .to_owned();
    if located_conversation_id
        .as_deref()
        .is_some_and(|located| located != conversation_id)
    {
        return Err(invalid_data(
            "attempt locator conversation identity differs",
        ));
    }
    if !attempt_conversation_is_active(
        database,
        transaction,
        &conversation_id,
        located_conversation_id.is_none(),
    )? {
        return Ok(None);
    }
    Ok(Some(LoadedAttemptForUpdate {
        key,
        physical_version,
        document,
        conversation_id,
    }))
}

pub(super) fn load_current_turn_for_attempt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    attempt: &Map<String, Value>,
    conversation_id: &str,
) -> io::Result<Option<LoadedTurnForAttempt>> {
    let Some(mut loaded) = load_current_turn_header_for_attempt(
        database,
        transaction,
        attempt_id,
        attempt,
        conversation_id,
    )?
    else {
        return Ok(None);
    };
    if let Some(head) = &loaded.projection_head {
        loaded.verified_stable_segments =
            materialize_projection_head(database, transaction, &mut loaded.document, head)?;
    }
    Ok(Some(loaded))
}

pub(super) fn load_current_turn_header_for_attempt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    attempt: &Map<String, Value>,
    conversation_id: &str,
) -> io::Result<Option<LoadedTurnForAttempt>> {
    let turn_id = attempt
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?;
    let key = turn_key(transaction, conversation_id, turn_id)?;
    let Some(stored) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    let physical_version = crate::versioned_document::stored_document_version(
        &stored,
        DOCUMENT_IDENTITY,
        &turn_logical_key(conversation_id, turn_id),
    )?;
    let (_, physical_json) = crate::versioned_document::materialize_stored_document_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        &stored,
        DOCUMENT_IDENTITY,
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let physical_document = decode_turn_value(&physical_json)?;
    let projection_head = projection_head_from_document(&physical_document)?;
    let document = physical_document;
    if document.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id) {
        return Ok(None);
    }
    Ok(Some(LoadedTurnForAttempt {
        key,
        physical_version,
        document,
        projection_head,
        verified_stable_segments: None,
        projection_bytes: None,
    }))
}

pub(super) fn store_attempt_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    loaded: &LoadedAttemptForUpdate,
    document: &Map<String, Value>,
    committed_at_ms: u64,
) -> io::Result<()> {
    let lane_id = if attempt_is_live(&loaded.document) != attempt_is_live(document) {
        let turn = load_current_turn_for_attempt(
            database,
            transaction,
            attempt_id,
            document,
            &loaded.conversation_id,
        )?
        .ok_or_else(|| invalid_data("attempt owner Turn is missing"))?;
        Some(
            turn.document
                .get("laneId")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_data("attempt lane identity is malformed"))?
                .to_owned(),
        )
    } else {
        None
    };
    store_attempt_document_with_verified_lane(
        database,
        transaction,
        attempt_id,
        loaded,
        document,
        committed_at_ms,
        lane_id.as_deref(),
    )
}

/// The event owner already loaded and verified the current Turn in this same
/// transaction. Reuse its lane instead of rebuilding its entire projection to
/// read one metadata field. Other writers retain the full loader above.
pub(super) fn store_attempt_document_with_verified_lane(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    loaded: &LoadedAttemptForUpdate,
    document: &Map<String, Value>,
    committed_at_ms: u64,
    lane_id: Option<&str>,
) -> io::Result<()> {
    if attempt_is_live(&loaded.document) != attempt_is_live(document) {
        let turn_id = document
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?;
        let lane_id = lane_id.ok_or_else(|| invalid_data("attempt lane identity is malformed"))?;
        set_lane_live_attempt(
            database,
            transaction,
            &loaded.conversation_id,
            lane_id,
            turn_id,
            attempt_id,
            attempt_is_live(document),
        )?;
    }
    update_attempt_timing_indexes(database, transaction, &loaded.document, document)?;
    update_attempt_turn_directory(database, transaction, document)?;
    update_recovery_index(database, transaction, &loaded.document, document)?;
    dispatchable_index::update(database, transaction, &loaded.document, Some(document))?;
    update_attempt_event_retention_index(database, transaction, &loaded.document, document)?;
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: loaded.key.clone(),
            namespace: "generation_attempts".to_owned(),
            logical_key: attempt_id.to_owned(),
            value_json: serde_json::to_vec(document)
                .map_err(|_| invalid_data("attempt cannot be encoded"))?,
            expected_version: Some(loaded.physical_version),
            updated_at_ms: committed_at_ms,
        },
    )
    .map(|_| ())
}

pub(super) fn update_attempt_turn_lifecycle(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    loaded: &LoadedTurnForAttempt,
    conversation_id: &str,
    next_status: Option<&str>,
    updated_at_ms: u64,
    committed_at_ms: u64,
) -> io::Result<(String, Map<String, Value>, u64, u64)> {
    let mut document = loaded.document.clone();
    let turn_id = document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn identity is malformed"))?
        .to_owned();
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
    let previous_revision = document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    let next_revision = previous_revision
        .checked_add(1)
        .ok_or_else(|| invalid_data("turn projection revision overflow"))?;
    let projection = document
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("turn projection is malformed"))?;
    let bridge_patch = projection_patch(&projection, &projection, previous_revision)?
        .as_object()
        .cloned()
        .ok_or_else(|| invalid_data("Turn projection bridge is malformed"))?;
    let bridge_patch_bytes = serde_json::to_vec(&bridge_patch)
        .map_err(|_| invalid_data("Turn projection bridge cannot be encoded"))?
        .len();
    let next_projection_head = if let Some(current) = &loaded.projection_head {
        let next_count = current
            .patch_count
            .checked_add(1)
            .ok_or_else(|| invalid_data("Turn projection patch count overflows"))?;
        let next_bytes = current
            .patch_bytes
            .checked_add(bridge_patch_bytes)
            .ok_or_else(|| invalid_data("Turn projection patch bytes overflow"))?;
        if current.text_tail.is_none()
            && next_count <= MAX_TURN_PROJECTION_HEAD_PATCHES
            && next_bytes <= MAX_TURN_PROJECTION_PATCH_BYTES
        {
            let next = ProjectionHeadDescriptor {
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
                &turn_id,
                &next,
                &bridge_patch,
                committed_at_ms,
            )?;
            Some(next)
        } else {
            retire_projection_head(
                database,
                transaction,
                conversation_id,
                &turn_id,
                Some(current),
            )?;
            let checkpoint = ProjectionHeadDescriptor {
                head_id: projection_head_id(&current.attempt_id, next_revision),
                attempt_id: current.attempt_id.clone(),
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
                &turn_id,
                &checkpoint,
                &projection,
                committed_at_ms,
            )?;
            Some(checkpoint)
        }
    } else {
        None
    };
    if let Some(status) = next_status {
        document.insert("status".to_owned(), Value::String(status.to_owned()));
    }
    if let Some(head) = &next_projection_head {
        document.insert("projection".to_owned(), json!({}));
        document.insert("_projectionHead".to_owned(), projection_head_value(head));
    } else {
        document.insert("projection".to_owned(), Value::Object(projection.clone()));
        document.remove("_projectionHead");
    }
    document.insert("projectionRevision".to_owned(), Value::from(next_revision));
    document.insert("updatedAt".to_owned(), Value::from(updated_at_ms));
    metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: loaded.key.clone(),
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(conversation_id, &turn_id),
            value_json: serde_json::to_vec(&document)
                .map_err(|_| invalid_data("turn cannot be encoded"))?,
            expected_version: Some(loaded.physical_version),
            updated_at_ms: committed_at_ms,
        },
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let staged = database
        .entity_get(transaction, &loaded.key)?
        .ok_or_else(|| invalid_data("staged turn document disappeared"))?;
    store_changed_lane_turn(
        database,
        transaction,
        conversation_id,
        &lane_id,
        ordinal,
        staged,
    )?;
    put_lane_compaction_index(database, transaction, &document)?;
    database.entity_delete(
        transaction,
        updated_index_key(
            transaction,
            conversation_id,
            previous_updated_at_ms,
            &turn_id,
        )?,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(transaction, conversation_id, updated_at_ms, &turn_id)?,
        encode_updated_index_value(&turn_id, next_revision)?,
    )?;
    Ok((turn_id, projection, previous_revision, next_revision))
}

pub(super) fn public_attempt(document: &Map<String, Value>) -> io::Result<Value> {
    if !document.contains_key("commandId") {
        return Ok(Value::Object(document.clone()));
    }
    let required_text = |field: &str| -> io::Result<Value> {
        document
            .get(field)
            .and_then(Value::as_str)
            .map(|value| Value::String(value.to_owned()))
            .ok_or_else(|| invalid_data("attempt public identity is malformed"))
    };
    let mut public = Map::from_iter([
        ("attemptId".to_owned(), required_text("attemptId")?),
        (
            "conversationId".to_owned(),
            required_text("conversationId")?,
        ),
        ("turnId".to_owned(), required_text("turnId")?),
        ("commandId".to_owned(), required_text("commandId")?),
        ("taskId".to_owned(), required_text("taskId")?),
        ("operation".to_owned(), required_text("operation")?),
        ("status".to_owned(), required_text("status")?),
        (
            "baseProjectionRevision".to_owned(),
            Value::from(
                document
                    .get("baseProjectionRevision")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("attempt base revision is malformed"))?,
            ),
        ),
        (
            "resumeAnchor".to_owned(),
            Value::Object(
                document
                    .get("resumeAnchor")
                    .and_then(Value::as_object)
                    .cloned()
                    .ok_or_else(|| invalid_data("attempt resume anchor is malformed"))?,
            ),
        ),
        (
            "createdAt".to_owned(),
            Value::from(
                document
                    .get("createdAt")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("attempt creation timestamp is malformed"))?,
            ),
        ),
        (
            "startedAt".to_owned(),
            document.get("startedAt").cloned().unwrap_or(Value::Null),
        ),
        (
            "settledAt".to_owned(),
            document.get("settledAt").cloned().unwrap_or(Value::Null),
        ),
    ]);
    let queue_id = document
        .get("_queueId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let queue_state = document
        .get("_queueState")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !queue_id.is_empty()
        && queue_state == "pending"
        && document.get("status").and_then(Value::as_str) == Some("pending")
    {
        public.insert(
            "queueBinding".to_owned(),
            json!({"queueId": queue_id, "state": "pending"}),
        );
    }
    Ok(Value::Object(public))
}

pub(crate) fn attempt_dispatchable_list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    created_before_ms: u64,
    limit: usize,
) -> io::Result<Vec<u8>> {
    if transaction.owner_user_id() != TENANT_GLOBAL_OWNER_ID
        || !(1..=MAX_DISPATCHABLE_ATTEMPTS_PER_QUERY).contains(&limit)
    {
        return Err(invalid_input("invalid attempt dispatchable query scope"));
    }
    let start = EntityKey::new(
        transaction.tenant_id(),
        TENANT_GLOBAL_OWNER_ID,
        ATTEMPT_DISPATCHABLE_INDEX_NAMESPACE,
        b"",
    )?;
    let exclusive_cutoff = created_before_ms
        .checked_add(1)
        .ok_or_else(|| invalid_input("attempt dispatchable cutoff overflows"))?;
    let end = EntityKey::new(
        transaction.tenant_id(),
        TENANT_GLOBAL_OWNER_ID,
        ATTEMPT_DISPATCHABLE_INDEX_NAMESPACE,
        &exclusive_cutoff.to_be_bytes(),
    )?;
    let rows = database.entity_scan(transaction, &start, &end, limit)?;
    let mut response = Vec::with_capacity(rows.len());
    for (index_key, raw_locator) in rows {
        let locator = serde_json::from_slice::<Value>(&raw_locator)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("attempt dispatchable index is malformed"))?;
        let owner_user_id = locator
            .get("userId")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0 && *value != TENANT_GLOBAL_OWNER_ID)
            .ok_or_else(|| invalid_data("attempt dispatchable owner is malformed"))?;
        let required_locator_text = |field: &str| {
            locator
                .get(field)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| invalid_data("attempt dispatchable identity is malformed"))
        };
        let conversation_id = required_locator_text("conversationId")?;
        let turn_id = required_locator_text("turnId")?;
        let attempt_id = required_locator_text("attemptId")?;
        let created_at_ms = u64::from_be_bytes(
            index_key
                .key_bytes()
                .get(..8)
                .ok_or_else(|| invalid_data("attempt dispatchable key is malformed"))?
                .try_into()
                .map_err(|_| invalid_data("attempt dispatchable key is malformed"))?,
        );
        if index_key != dispatchable_index_key(transaction, created_at_ms, attempt_id)? {
            return Err(invalid_data("attempt dispatchable key identity differs"));
        }
        for namespace in [
            GENERATION_ATTEMPT_NAMESPACE,
            TURN_DOCUMENT_NAMESPACE,
            CONVERSATION_EXECUTION_EPOCH_NAMESPACE,
        ] {
            database.authorize_entity_namespace_for_owner(transaction, owner_user_id, namespace)?;
        }
        let attempt_key = attempt_key_for_owner(
            transaction.tenant_id(),
            owner_user_id,
            conversation_id,
            attempt_id,
        )?;
        let stored_attempt = database
            .entity_get(transaction, &attempt_key)?
            .ok_or_else(|| invalid_data("attempt dispatchable target is missing"))?;
        crate::versioned_document::stored_document_version(
            &stored_attempt,
            "generation_attempts",
            attempt_id,
        )?;
        let (_, attempt_json) = crate::versioned_document::materialize_stored_document(
            database,
            transaction.tenant_id(),
            owner_user_id,
            &stored_attempt,
            "generation_attempts",
        )?;
        let attempt = serde_json::from_slice::<Value>(&attempt_json)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("attempt dispatchable document is malformed"))?;
        if attempt.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
            || attempt.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
            || attempt.get("turnId").and_then(Value::as_str) != Some(turn_id)
            || attempt.get("createdAt").and_then(Value::as_u64) != Some(created_at_ms)
            || !dispatchable_index::is_dispatchable(&attempt)
        {
            return Err(invalid_data("attempt dispatchable index target differs"));
        }
        let stored_turn = database
            .entity_get(
                transaction,
                &turn_key_for_owner(
                    transaction.tenant_id(),
                    owner_user_id,
                    conversation_id,
                    turn_id,
                )?,
            )?
            .ok_or_else(|| invalid_data("attempt dispatchable Turn is missing"))?;
        let (_, turn_json) = crate::versioned_document::materialize_stored_document_bounded(
            database,
            transaction.tenant_id(),
            owner_user_id,
            &stored_turn,
            DOCUMENT_IDENTITY,
            crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
        )?;
        let turn = decode_turn_value(&turn_json)?;
        if turn.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
            || turn.get("turnId").and_then(Value::as_str) != Some(turn_id)
            || turn.get("status").and_then(Value::as_str) != Some("pending")
            || turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id)
        {
            return Err(invalid_data("attempt dispatchable Turn target differs"));
        }
        let epoch_key = EntityKey::new(
            transaction.tenant_id(),
            owner_user_id,
            CONVERSATION_EXECUTION_EPOCH_NAMESPACE,
            conversation_id.as_bytes(),
        )?;
        let execution_epoch = match database.entity_get(transaction, &epoch_key)? {
            None => 0,
            Some(raw) => u64::from_le_bytes(
                raw.try_into()
                    .map_err(|_| invalid_data("conversation execution epoch is malformed"))?,
            ),
        };
        let config = attempt
            .get("_config")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| invalid_data("attempt config is malformed"))?;
        let item = json!({
            "userId": owner_user_id,
            "turn": public_turn(turn, execution_epoch)?,
            "attempt": public_attempt(&attempt)?,
            "config": config,
        });
        response.push(item);
    }
    // Complete dispatch configurations use the existing chunked transport.
    encode_response_raw(&Value::Array(response))
}

pub(crate) fn attempt_dispatch_worker(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AttemptDispatchWorkerRequest,
) -> io::Result<Vec<u8>> {
    if request.user_id != transaction.owner_user_id() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "conversation worker dispatch escaped its owner scope",
        ));
    }
    let Some(loaded) = load_attempt_for_update(database, transaction, &request.attempt_id)? else {
        return encode_response(&Value::Null);
    };
    let Some(turn) = load_current_turn_for_attempt(
        database,
        transaction,
        &request.attempt_id,
        &loaded.document,
        &loaded.conversation_id,
    )?
    else {
        return encode_response(&Value::Null);
    };
    if let Some(assignment_id) = &request.project_assignment {
        project_birth::check_queue_association(
            database,
            transaction,
            &loaded.document,
            &loaded.conversation_id,
            assignment_id,
            &request.principal["tenant_id"],
            request.cancel_staged_project_assignment,
        )?;
    }
    if let Some(change_id) = &request.project_scope_change_id {
        project_birth::check_scope_cancellation(
            database,
            transaction,
            &loaded.document,
            &loaded.conversation_id,
            &request.principal["tenant_id"],
            change_id,
        )?;
    }
    crate::automation_run::authorize_agent_queue(
        database,
        transaction,
        &loaded.document,
        &loaded.conversation_id,
        request,
    )?;
    let task_id = format!("conversation-attempt:{}", request.attempt_id);
    let actor = turn
        .document
        .get("actor")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("worker Turn actor is missing"))?;
    let (job_kind, job_contract) = tofu_contracts::conversation_dispatch::attempt_job_kind(actor);
    let job_payload = json!({
        "contract": job_contract,
        "conversationId": loaded.conversation_id,
        "turnId": loaded.document.get("turnId").and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt Turn identity is malformed"))?,
        "attemptId": request.attempt_id,
        "principal": request.principal,
        "baseProjectionRevision": loaded.document.get("baseProjectionRevision")
            .and_then(Value::as_u64).unwrap_or(0),
        "operation": loaded.document.get("operation").and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt operation is malformed"))?,
    });
    let payload_json = serde_json::to_vec(&job_payload)
        .map_err(|_| invalid_data("conversation worker payload cannot be encoded"))?;
    if payload_json.len() > MAX_WORKER_JOB_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "storage_payload_too_large: worker job payload exceeds {MAX_WORKER_JOB_PAYLOAD_BYTES} bytes"
            ),
        ));
    }
    let digest_input = serde_json::to_vec(&json!({
        "tenantId": request.tenant_label,
        "taskKind": job_kind,
        "payload": job_payload,
    }))
    .map_err(|_| invalid_data("conversation worker digest cannot be encoded"))?;
    let request_digest = format!("{:x}", Sha256::digest(digest_input));
    let existing_task_id = loaded
        .document
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt task identity is malformed"))?;
    let cancel_only =
        request.project_scope_change_id.is_some() || request.cancel_staged_project_assignment;
    if cancel_only && !existing_task_id.is_empty() {
        return Err(conflict(
            "Use the existing worker job for scope cancellation",
        ));
    }
    let replay = if existing_task_id.is_empty() {
        if loaded.document.get("status").and_then(Value::as_str) != Some("pending")
            || turn.document.get("status").and_then(Value::as_str) != Some("pending")
        {
            return Err(conflict("conversation attempt is not dispatchable"));
        }
        false
    } else if existing_task_id == task_id {
        if crate::worker_job::get(database, transaction, &task_id, request.user_id)?.is_none() {
            return Err(conflict(
                "conversation attempt binding has no durable worker job",
            ));
        }
        true
    } else {
        return Err(conflict(
            "conversation attempt is already bound to another executor",
        ));
    };
    let enqueued = crate::worker_job::enqueue(
        database,
        transaction,
        crate::worker_job::EnqueueRequest {
            task_id: task_id.clone(),
            user_id: request.user_id,
            tenant_id: request.tenant_label.clone(),
            task_kind: job_kind.to_owned(),
            payload: job_payload,
            idempotency_key: task_id.clone(),
            request_digest,
            priority: request.priority,
            available_at_ms: request.now_ms,
            now_ms: request.now_ms,
        },
    )?;
    let enqueued = serde_json::from_slice::<Value>(&enqueued)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("worker enqueue response is malformed"))?;
    let mut job = enqueued
        .get("job")
        .cloned()
        .ok_or_else(|| invalid_data("worker enqueue job is missing"))?;
    let attempt = if replay {
        public_attempt(&loaded.document)?
    } else {
        let bound = attempt_bind(
            database,
            transaction,
            &request.attempt_id,
            &task_id,
            "",
            request.now_ms,
        )?;
        let bound: Value = serde_json::from_slice(&bound)
            .map_err(|_| invalid_data("attempt bind response is malformed"))?;
        if bound.is_null() {
            return Err(conflict(
                "conversation attempt disappeared during worker dispatch",
            ));
        }
        bound
    };
    if cancel_only {
        let reason = if request.cancel_staged_project_assignment {
            "project_assignment_revoked"
        } else {
            "project_scope_change"
        };
        let receipt = crate::worker_job::request_cancel(
            database,
            transaction,
            &task_id,
            request.user_id,
            request.now_ms,
            reason,
        )?
        .ok_or_else(|| conflict("Scope cancellation lost its worker job"))?;
        let receipt: Value = serde_json::from_slice(&receipt)
            .map_err(|_| invalid_data("Invalid scope cancellation receipt"))?;
        if receipt["accepted"] != true || receipt["job"]["taskId"] != task_id {
            return Err(conflict("Cancellation-only job was not signaled"));
        }
        job = receipt["job"].clone();
    }
    let mut response = Map::from_iter([
        (
            "created".to_owned(),
            Value::Bool(!replay && enqueued.get("created") == Some(&Value::Bool(true))),
        ),
        ("attempt".to_owned(), attempt),
        ("job".to_owned(), job),
    ]);
    if replay {
        response.insert("idempotentReplay".to_owned(), Value::Bool(true));
    }
    encode_response(&Value::Object(response))
}

fn resume_option_anchors(
    settlement: &Map<String, Value>,
) -> io::Result<BTreeMap<String, Map<String, Value>>> {
    let options = match settlement.get("resumeOptions") {
        None => &[][..],
        Some(Value::Array(options)) => options.as_slice(),
        Some(_) => return Err(invalid_data("invalid stored resume options")),
    };
    let mut anchors = BTreeMap::new();
    for option in options {
        let (operation, anchor) = match option {
            Value::String(operation) if !operation.is_empty() => (operation.clone(), Map::new()),
            Value::Object(option) => {
                let operation = option
                    .get("operation")
                    .and_then(Value::as_str)
                    .filter(|operation| !operation.is_empty())
                    .ok_or_else(|| invalid_data("invalid stored resume operation"))?
                    .to_owned();
                let anchor = match option.get("anchor") {
                    None => Map::new(),
                    Some(Value::Object(anchor)) => anchor.clone(),
                    Some(_) => return Err(invalid_data("invalid stored resume anchor")),
                };
                (operation, anchor)
            }
            _ => return Err(invalid_data("invalid stored resume option")),
        };
        if anchors.insert(operation, anchor).is_some() {
            return Err(invalid_data("duplicate stored resume operation"));
        }
    }
    Ok(anchors)
}

pub(super) fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn stamp_execution_identity(
    value: &mut Value,
    attempt_id: &str,
    task_id: &str,
    include_segment: bool,
) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if object
        .get("attemptId")
        .is_none_or(|value| !json_truthy(value))
    {
        object.insert("attemptId".to_owned(), Value::String(attempt_id.to_owned()));
    }
    if !task_id.is_empty() && object.get("taskId").is_none_or(|value| !json_truthy(value)) {
        object.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    }
    if include_segment {
        if let Some(round) = object.get_mut("_round") {
            stamp_execution_identity(round, attempt_id, task_id, false);
        }
    }
}

fn projection_history_with_execution_identity(
    projection: &mut Map<String, Value>,
    attempt_id: &str,
    task_id: &str,
) {
    if let Some(Value::Array(rounds)) = projection.get_mut("toolRounds") {
        for round in rounds {
            stamp_execution_identity(round, attempt_id, task_id, false);
        }
    }
    if let Some(Value::Array(segments)) = projection.get_mut("segments") {
        for segment in segments {
            let should_stamp = segment.get("type").and_then(Value::as_str) == Some("tool_use")
                || segment
                    .get("llmRound")
                    .is_some_and(|value| !value.is_null());
            if should_stamp {
                stamp_execution_identity(segment, attempt_id, task_id, true);
            }
        }
    }
}

struct AttemptTurnTransition<'a> {
    conversation_id: &'a str,
    turn_id: &'a str,
    attempt_id: &'a str,
    actor: &'a str,
    kind: &'a str,
    projection: Map<String, Value>,
    updated_at_ms: u64,
    committed_at_ms: u64,
}

fn stage_attempt_turn_transition(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    stored: &[u8],
    transition: AttemptTurnTransition<'_>,
) -> io::Result<StagedProjectionUpdate> {
    let AttemptTurnTransition {
        conversation_id,
        turn_id,
        attempt_id,
        actor,
        kind,
        projection,
        updated_at_ms,
        committed_at_ms,
    } = transition;
    let physical_version = crate::versioned_document::stored_document_version(
        stored,
        DOCUMENT_IDENTITY,
        &turn_logical_key(conversation_id, turn_id),
    )?;
    let mut document = materialize_turn(database, transaction, stored)?;
    let previous_projection = document
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("turn projection is malformed"))?;
    let previous_revision = document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    let next_revision = previous_revision
        .checked_add(1)
        .ok_or_else(|| invalid_data("turn projection revision overflow"))?;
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
    document.insert("status".to_owned(), Value::String("pending".to_owned()));
    document.insert(
        "currentAttemptId".to_owned(),
        Value::String(attempt_id.to_owned()),
    );
    document.insert("projection".to_owned(), Value::Object(projection.clone()));
    document.insert("projectionRevision".to_owned(), Value::from(next_revision));
    document.insert("settlement".to_owned(), Value::Object(Map::new()));
    document.insert("actor".to_owned(), Value::String(actor.to_owned()));
    document.insert("kind".to_owned(), Value::String(kind.to_owned()));
    document.insert("updatedAt".to_owned(), Value::from(updated_at_ms));
    let key = turn_key(transaction, conversation_id, turn_id)?;
    metadata_summary::put_document(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: key.clone(),
            namespace: DOCUMENT_IDENTITY.to_owned(),
            logical_key: turn_logical_key(conversation_id, turn_id),
            value_json: serde_json::to_vec(&document)
                .map_err(|_| invalid_data("turn cannot be encoded"))?,
            expected_version: Some(physical_version),
            updated_at_ms: committed_at_ms,
        },
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let staged = database
        .entity_get(transaction, &key)?
        .ok_or_else(|| invalid_data("staged turn document disappeared"))?;
    store_changed_lane_turn(
        database,
        transaction,
        conversation_id,
        &lane_id,
        ordinal,
        staged,
    )?;
    put_lane_compaction_index(database, transaction, &document)?;
    if lane_id == "main" {
        database.entity_put(
            transaction,
            activity_index_key(transaction, conversation_id, ordinal)?,
            encode_activity_index_value(effective_activity_timestamp(
                projection.get("timestamp"),
                created_at_ms,
            )),
        )?;
    }
    database.entity_delete(
        transaction,
        updated_index_key(
            transaction,
            conversation_id,
            previous_updated_at_ms,
            turn_id,
        )?,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(transaction, conversation_id, updated_at_ms, turn_id)?,
        encode_updated_index_value(turn_id, next_revision)?,
    )?;
    crate::search_dirty::mark(
        database,
        transaction,
        TURN_SEARCH_DIRTY_NAMESPACE,
        conversation_id,
    )?;
    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)?;
    Ok(StagedProjectionUpdate {
        turn: public_turn(document, execution_epoch)?,
        before: previous_projection,
        after: projection,
    })
}

/// Cancellation withdraws new execution; an entered owner still drains evidence.
pub(crate) fn attempt_has_entered(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
) -> io::Result<bool> {
    Ok(load_attempt_for_update(database, transaction, attempt_id)?
        .is_some_and(|attempt| attempt.document.get("startedAt").is_some_and(Value::is_u64)))
}

/// Worker-entry evidence (`turn.attempt.start`): the owned Turn's current
/// Attempt bound to exactly `task_id`. A later Attempt that reuses a task
/// identity must present it before it takes over that identity's record.
pub(crate) fn current_attempt_bound_to_task(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    task_id: &str,
) -> io::Result<bool> {
    // No stored Attempt can carry an identity beyond its admission bound.
    if attempt_id.is_empty() || attempt_id.chars().count() > 128 {
        return Ok(false);
    }
    let Some(loaded) = load_attempt_for_update(database, transaction, attempt_id)? else {
        return Ok(false);
    };
    if loaded.document.get("taskId").and_then(Value::as_str) != Some(task_id) {
        return Ok(false);
    }
    Ok(load_current_turn_header_for_attempt(
        database,
        transaction,
        attempt_id,
        &loaded.document,
        &loaded.conversation_id,
    )?
    .is_some())
}

/// Read the registering attempt and its current Turn in the same transaction
/// as the wait write. A settled/pending/superseded attempt has no authority.
pub(crate) fn desktop_wait_attempt_config(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &tofu_contracts::desktop_device_waits::Registration,
    task_id: &str,
) -> io::Result<Option<Value>> {
    current_main_attempt_config(
        database,
        transaction,
        &request.conversation_id,
        &request.turn_id,
        &request.attempt_id,
        task_id,
        None,
    )
}

pub(crate) fn current_main_attempt_config(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    task_id: &str,
    dispatch_mode: Option<&str>,
) -> io::Result<Option<Value>> {
    let Some(attempt) = load_attempt_for_update(database, transaction, attempt_id)? else {
        return Ok(None);
    };
    let document = &attempt.document;
    if attempt.conversation_id != conversation_id
        || document["turnId"] != turn_id
        || document["taskId"] != task_id
        || document["status"] != "running"
        || document["_queueState"] != ""
        || dispatch_mode.is_some_and(|mode| document["_dispatchMode"] != mode)
    {
        return Ok(None);
    }
    let Some(turn) = load_current_turn_header_for_attempt(
        database,
        transaction,
        attempt_id,
        document,
        &attempt.conversation_id,
    )?
    else {
        return Ok(None);
    };
    if turn.document["status"] != "running" || turn.document["laneId"] != "main" {
        return Ok(None);
    }
    let config = document["_config"]
        .as_object()
        .ok_or_else(|| invalid_data("attempt execution config is malformed"))?;
    Ok(Some(Value::Object(config.clone())))
}

pub(crate) fn attempt_get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
) -> io::Result<Option<Vec<u8>>> {
    attempt_get_with_config(database, transaction, attempt_id, false)
}

/// Resolve one conversation's committed `turn.create_pair`/attempt command
/// identity through the authority's `attempt_command_key` index. Returns the
/// same public Attempt shape as [`attempt_get_with_config`], or `None` when
/// the command has never been committed for this conversation.
pub(crate) fn attempt_get_by_command_with_config(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    command_id: &str,
    include_execution_config: bool,
) -> io::Result<Option<Vec<u8>>> {
    let command_key = attempt_command_key(transaction, conversation_id, command_id)?;
    let Some(existing_id) = database.entity_get(transaction, &command_key)? else {
        return Ok(None);
    };
    let attempt_id = std::str::from_utf8(&existing_id)
        .map_err(|_| invalid_data("attempt command identity is not UTF-8"))?;
    attempt_get_with_config(database, transaction, attempt_id, include_execution_config)
}

pub(crate) fn attempt_get_with_config(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    include_execution_config: bool,
) -> io::Result<Option<Vec<u8>>> {
    let Some(document) = read_attempt_document(database, transaction, attempt_id)? else {
        return Ok(None);
    };
    let mut result = public_attempt(&document)?;
    if include_execution_config {
        result["config"] = match document.get("_config") {
            Some(Value::Object(config)) => Value::Object(config.clone()),
            // An already settled transcript import never admitted an execution configuration.
            None if document.get("operation").is_some_and(|op| op == "ingest")
                && document.get("taskId").is_some_and(|task| task == "")
                && terminal_attempt_settled_at(&document)?.is_some() =>
            {
                Value::Object(Map::new())
            }
            _ => return Err(invalid_data("attempt execution config is malformed")),
        };
    }
    encode_response(&result).map(Some)
}

/// Current projection revision of the live Turn owned by `attempt_id`.
///
/// Reads in a rolled-back transaction solely so a stale `turn.event.record`
/// patch can be safely rebased at the semantic executor boundary when the
/// attempt is still the Turn's live attempt.
pub(crate) fn live_turn_projection_revision(
    database: &AuthorityDatabase,
    tenant_id: u64,
    owner_user_id: u64,
    attempt_id: &str,
) -> io::Result<Option<u64>> {
    let mut transaction = database.begin_with_identity_claim_scopes(tenant_id, owner_user_id)?;
    let Some(attempt) = read_attempt_document(database, &mut transaction, attempt_id)? else {
        return Ok(None);
    };
    if !matches!(
        attempt.get("status").and_then(Value::as_str),
        Some("pending" | "queued" | "running")
    ) {
        return Ok(None);
    }
    let Some(conversation_id) = attempt.get("conversationId").and_then(Value::as_str) else {
        return Err(invalid_data("attempt conversation identity is malformed"));
    };
    let Some(turn_id) = attempt.get("turnId").and_then(Value::as_str) else {
        return Err(invalid_data("attempt Turn identity is malformed"));
    };
    let key = turn_key(&transaction, conversation_id, turn_id)?;
    let Some(bytes) = database.entity_get(&mut transaction, &key)? else {
        return Ok(None);
    };
    let turn = materialize_turn(database, &mut transaction, &bytes)?;
    if turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id) {
        return Ok(None);
    }
    Ok(turn.get("projectionRevision").and_then(Value::as_u64))
}

pub(super) fn read_attempt_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
) -> io::Result<Option<Map<String, Value>>> {
    let claim_key = global_identity_claim_key(transaction, ATTEMPT_ID_CLAIM_NAMESPACE, attempt_id)?;
    let Some(locator) = database.entity_get(transaction, &claim_key)? else {
        return Ok(None);
    };
    let (key, located_conversation_id) = match decode_attempt_locator(&locator)? {
        AttemptLocator::LegacyOwner(owner_user_id) => {
            if owner_user_id != transaction.owner_user_id() {
                return Ok(None);
            }
            (legacy_attempt_key(transaction, attempt_id)?, None)
        }
        AttemptLocator::Conversation {
            owner_user_id,
            conversation_id,
        } => {
            if owner_user_id != transaction.owner_user_id() {
                return Ok(None);
            }
            if crate::conversation_header::sync_header(database, transaction, &conversation_id)?
                .is_none()
            {
                return Ok(None);
            }
            (
                attempt_key(transaction, &conversation_id, attempt_id)?,
                Some(conversation_id),
            )
        }
    };
    let Some(envelope) = crate::versioned_document::get(
        database,
        transaction,
        &key,
        "generation_attempts",
        attempt_id,
    )?
    else {
        return Ok(None);
    };
    let value = serde_json::from_slice::<Value>(&envelope)
        .ok()
        .and_then(|value| value.get("value").cloned())
        .ok_or_else(|| invalid_data("attempt document is malformed"))?;
    let conversation_id = value
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt conversation identity is malformed"))?;
    if located_conversation_id
        .as_deref()
        .is_some_and(|located| located != conversation_id)
    {
        return Err(invalid_data(
            "attempt locator conversation identity differs",
        ));
    }
    if located_conversation_id.is_none()
        && !attempt_conversation_is_active(database, transaction, conversation_id, true)?
    {
        return Ok(None);
    }
    let Value::Object(document) = &value else {
        return Err(invalid_data("attempt document is malformed"));
    };
    if located_conversation_id.is_some() {
        let turn_id = document
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?;
        if database
            .entity_get(
                transaction,
                &turn_key(transaction, conversation_id, turn_id)?,
            )?
            .is_none()
        {
            return Ok(None);
        }
    }
    match value {
        Value::Object(document) => Ok(Some(document)),
        _ => Err(invalid_data("attempt document is malformed")),
    }
}

/// Read only the exact prospective source pin. Both witnesses come from this
/// query's transaction; a pin freezes neither replay inputs nor execution rights.
pub(crate) fn resume_plan_read(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    projection_revision: u64,
) -> io::Result<Vec<u8>> {
    let unavailable = || encode_response(&json!({"status": "source_unavailable"}));
    if !attempt_conversation_is_active(database, transaction, conversation_id, false)? {
        return unavailable();
    }
    let Some(turn) = metadata_read::get_value(database, transaction, conversation_id, turn_id)?
    else {
        return unavailable();
    };
    if turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id)
        || turn.get("projectionRevision").and_then(Value::as_u64) != Some(projection_revision)
    {
        return encode_response(&json!({"status": "stale_source"}));
    }
    let Some(attempt) = read_attempt_document(database, transaction, attempt_id)? else {
        return unavailable();
    };
    let source_status = attempt.get("status").and_then(Value::as_str);
    if attempt.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
        || attempt.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || attempt.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || !matches!(source_status, Some("interrupted" | "truncated" | "failed"))
        || source_status != turn.get("status").and_then(Value::as_str)
    {
        return unavailable();
    }
    encode_response(&json!({
        "status": "source_pinned",
        "conversationId": conversation_id,
        "turnId": turn_id,
        "attemptId": attempt_id,
        "projectionRevision": projection_revision,
        "sourceStatus": source_status,
    }))
}

/// Existence probe for the invocation registrar's fallback parent proof: an
/// attempt carrying this exact task ID was born inside this conversation.
/// Ports the legacy `storage_generation_attempts JOIN storage_conversations`
/// lookup; owner scoping comes from the entity key, and the caller has
/// already required the conversation to be active.
pub(crate) fn attempt_exists_for_task_in_conversation(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task_id: &str,
    conversation_id: &str,
) -> io::Result<bool> {
    let mut prefix = Vec::with_capacity(2 + task_id.len());
    push_text_key(&mut prefix, task_id)?;
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_TIMING_TASK_INDEX_NAMESPACE,
        &prefix,
    )?;
    let candidates = database.entity_scan(
        transaction,
        &start,
        &end,
        MAX_TIMING_TRACE_TASK_CANDIDATES + 1,
    )?;
    for (position, (_, raw)) in candidates.iter().enumerate() {
        if position == MAX_TIMING_TRACE_TASK_CANDIDATES {
            return Err(crate::resource_exhaustion::domain_bound(
                "invocation parent candidates exceed their bound",
            ));
        }
        let indexed = decode_attempt_timing_index(raw)?;
        if indexed.get("taskId").and_then(Value::as_str) != Some(task_id) {
            return Err(invalid_data("attempt task index escaped its prefix"));
        }
        if indexed.get("conversationId").and_then(Value::as_str) == Some(conversation_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn decode_attempt_timing_index(raw: &[u8]) -> io::Result<Map<String, Value>> {
    let record = serde_json::from_slice::<Value>(raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("attempt timing index is malformed"))?;
    for field in ["attemptId", "conversationId", "turnId", "taskId", "status"] {
        if record
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(invalid_data("attempt timing index identity is malformed"));
        }
    }
    if record.get("createdAt").and_then(Value::as_u64).is_none()
        || record.get("effectiveAt").and_then(Value::as_u64).is_none()
    {
        return Err(invalid_data("attempt timing index timestamp is malformed"));
    }
    match record.get("settledAt") {
        None | Some(Value::Null) => {}
        Some(Value::Number(value)) if value.as_u64().is_some() => {}
        Some(_) => return Err(invalid_data("attempt timing index timestamp is malformed")),
    }
    Ok(record)
}

pub(super) const TRACE_MAX_SPANS: usize = 256;
const TRACE_MAX_GAPS: usize = 128;
pub(super) const TRACE_MAX_STATUS_ENTRIES: usize = 128;

fn trace_text(value: &Value, maximum: usize) -> String {
    let text = match value {
        Value::String(value) => value.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    text.chars().take(maximum).collect()
}

fn sanitize_trace_value(value: &Value, depth: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(value) => Value::String(value.chars().take(400).collect()),
        Value::Object(object) if depth < 5 => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !key.starts_with('_'))
                .take(32)
                .filter_map(|(key, child)| {
                    let key: String = key.chars().take(100).collect();
                    (!key.is_empty()).then(|| (key, sanitize_trace_value(child, depth + 1)))
                })
                .collect(),
        ),
        Value::Array(items) if depth < 5 => Value::Array(
            items
                .iter()
                .take(32)
                .map(|item| sanitize_trace_value(item, depth + 1))
                .collect(),
        ),
        other => Value::String(trace_text(other, 200)),
    }
}

fn bounded_trace_rows(
    value: Option<&Value>,
    maximum: usize,
    keep_recent: bool,
) -> (Vec<Value>, usize) {
    let rows = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|row| row.is_object())
        .map(|row| sanitize_trace_value(row, 0))
        .collect::<Vec<_>>();
    if rows.len() <= maximum {
        return (rows, 0);
    }
    let dropped = rows.len() - maximum;
    if keep_recent {
        return (rows[dropped..].to_vec(), dropped);
    }
    let head = maximum / 2;
    let tail = maximum - head;
    (
        rows[..head]
            .iter()
            .chain(rows[rows.len() - tail..].iter())
            .cloned()
            .collect(),
        dropped,
    )
}

fn add_trace_dropped(trace: &mut Map<String, Value>, field: &str, count: usize) {
    if count == 0 {
        return;
    }
    let previous = trace.get(field).and_then(Value::as_u64).unwrap_or(0);
    trace.insert(
        field.to_owned(),
        Value::from(
            previous
                .saturating_add(count as u64)
                .min(MAX_TIMING_TRACE_COUNTER),
        ),
    );
    trace.insert("compacted".to_owned(), Value::Bool(true));
}

fn trace_encoded_len(trace: &Map<String, Value>) -> io::Result<usize> {
    serde_json::to_vec(trace)
        .map(|encoded| encoded.len())
        .map_err(|_| invalid_data("timing trace cannot be encoded"))
}

fn trim_trace_lane(
    trace: &mut Map<String, Value>,
    lane: &str,
    floor: usize,
    dropped_field: &str,
    keep_recent: bool,
) -> io::Result<()> {
    while trace_encoded_len(trace)? > MAX_TIMING_TRACE_PERSISTED_BYTES {
        let removed = {
            let Some(rows) = trace.get_mut(lane).and_then(Value::as_array_mut) else {
                break;
            };
            if rows.len() <= floor {
                break;
            }
            let remove = (rows.len() / 4).max(1).min(rows.len() - floor);
            let start = if keep_recent {
                0
            } else {
                (rows.len() - remove) / 2
            };
            rows.drain(start..start + remove);
            remove
        };
        add_trace_dropped(trace, dropped_field, removed);
    }
    Ok(())
}

pub(super) fn compact_timing_trace(
    document: &Map<String, Value>,
) -> io::Result<Map<String, Value>> {
    let mut out = Map::new();
    for field in [
        "version",
        "taskId",
        "eventsAvailable",
        "eventLogAvailable",
        "status",
        "running",
        "coverage",
        "coverageReason",
        "clockSource",
        "tStart",
        "tEnd",
        "totalMs",
    ] {
        if let Some(value) = document.get(field) {
            out.insert(field.to_owned(), sanitize_trace_value(value, 0));
        }
    }
    if let Some(source) = document.get("source") {
        let source = trace_text(source, 40);
        if !source.is_empty() {
            out.insert("source".to_owned(), Value::String(source));
        }
    }
    for flag in ["detailCompacted", "compacted"] {
        if document.get(flag).and_then(Value::as_bool) == Some(true) {
            out.insert(flag.to_owned(), Value::Bool(true));
        }
    }
    let mut dropped_over_budget = 0;
    if let Some(summary) = document.get("summary").and_then(Value::as_object) {
        let mut summary = sanitize_trace_value(&Value::Object(summary.clone()), 0)
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let Some(over_budget) = document
            .get("summary")
            .and_then(Value::as_object)
            .and_then(|summary| summary.get("overBudget"))
        {
            let (rows, dropped) = bounded_trace_rows(Some(over_budget), TRACE_MAX_SPANS, false);
            summary.insert("overBudget".to_owned(), Value::Array(rows));
            dropped_over_budget = dropped;
        }
        out.insert("summary".to_owned(), Value::Object(summary));
    }
    for (lane, maximum, recent, dropped_field) in [
        ("spans", TRACE_MAX_SPANS, false, "droppedSpans"),
        ("gaps", TRACE_MAX_GAPS, false, "droppedGaps"),
        (
            "statusHistory",
            TRACE_MAX_STATUS_ENTRIES,
            true,
            "statusDroppedCount",
        ),
        (
            "clientObservations",
            MAX_TIMING_TRACE_CLIENT_OBSERVATIONS,
            true,
            "clientObservationDroppedCount",
        ),
    ] {
        let (rows, dropped) = bounded_trace_rows(document.get(lane), maximum, recent);
        if !rows.is_empty() || document.contains_key(lane) {
            out.insert(lane.to_owned(), Value::Array(rows));
        }
        let prior = document
            .get(dropped_field)
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(MAX_TIMING_TRACE_COUNTER);
        if prior > 0 {
            out.insert(dropped_field.to_owned(), Value::from(prior));
        }
        add_trace_dropped(&mut out, dropped_field, dropped);
    }
    let prior_over_budget = document
        .get("overBudgetDroppedCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(MAX_TIMING_TRACE_COUNTER);
    if prior_over_budget > 0 {
        out.insert(
            "overBudgetDroppedCount".to_owned(),
            Value::from(prior_over_budget),
        );
    }
    add_trace_dropped(&mut out, "overBudgetDroppedCount", dropped_over_budget);

    for (lane, floor, dropped, recent) in [
        ("spans", 24, "droppedSpans", false),
        ("statusHistory", 16, "statusDroppedCount", true),
        ("gaps", 16, "droppedGaps", false),
        (
            "clientObservations",
            16,
            "clientObservationDroppedCount",
            true,
        ),
    ] {
        trim_trace_lane(&mut out, lane, floor, dropped, recent)?;
    }
    if trace_encoded_len(&out)? > MAX_TIMING_TRACE_PERSISTED_BYTES {
        if let Some(spans) = out.get_mut("spans").and_then(Value::as_array_mut) {
            for span in spans {
                if let Some(span) = span.as_object_mut() {
                    if span.contains_key("attrs") {
                        span.insert("attrs".to_owned(), json!({}));
                    }
                }
            }
        }
        out.insert("detailCompacted".to_owned(), Value::Bool(true));
        out.insert("compacted".to_owned(), Value::Bool(true));
    }
    for (lane, floor, dropped, recent) in [
        ("gaps", 0, "droppedGaps", false),
        ("spans", 1, "droppedSpans", false),
        ("statusHistory", 1, "statusDroppedCount", true),
        (
            "clientObservations",
            1,
            "clientObservationDroppedCount",
            true,
        ),
    ] {
        trim_trace_lane(&mut out, lane, floor, dropped, recent)?;
    }
    while trace_encoded_len(&out)? > MAX_TIMING_TRACE_PERSISTED_BYTES {
        let removed = out
            .get_mut("summary")
            .and_then(Value::as_object_mut)
            .and_then(|summary| summary.get_mut("overBudget"))
            .and_then(Value::as_array_mut)
            .and_then(|rows| (!rows.is_empty()).then(|| rows.remove(rows.len() / 2)))
            .is_some();
        if !removed {
            break;
        }
        add_trace_dropped(&mut out, "overBudgetDroppedCount", 1);
        out.insert("detailCompacted".to_owned(), Value::Bool(true));
    }
    if trace_encoded_len(&out)? > MAX_TIMING_TRACE_PERSISTED_BYTES {
        for (lane, dropped) in [
            ("gaps", "droppedGaps"),
            ("spans", "droppedSpans"),
            ("statusHistory", "statusDroppedCount"),
            ("clientObservations", "clientObservationDroppedCount"),
        ] {
            let removed = out
                .get_mut(lane)
                .and_then(Value::as_array_mut)
                .map_or(0, |rows| {
                    let length = rows.len();
                    rows.clear();
                    length
                });
            add_trace_dropped(&mut out, dropped, removed);
        }
        if let Some(summary) = out.get_mut("summary").and_then(Value::as_object_mut) {
            let aggregate = [
                "totalMs",
                "llmMs",
                "toolMs",
                "waitMs",
                "compactionMs",
                "approvalWaitMs",
                "unattributedMs",
                "ttftMs",
            ]
            .into_iter()
            .filter_map(|key| {
                summary
                    .get(key)
                    .cloned()
                    .map(|value| (key.to_owned(), value))
            })
            .collect::<Map<_, _>>();
            *summary = aggregate;
            summary.insert("overBudget".to_owned(), Value::Array(Vec::new()));
        }
        out.insert("detailCompacted".to_owned(), Value::Bool(true));
        out.insert("compacted".to_owned(), Value::Bool(true));
    }
    if trace_encoded_len(&out)? > MAX_TIMING_TRACE_PERSISTED_BYTES {
        return Err(invalid_data("timing trace exceeds its durable byte bound"));
    }
    Ok(out)
}

fn perception_integer(value: &Value, maximum: u64) -> Option<u64> {
    value
        .as_u64()
        .filter(|value| *value <= maximum)
        .or_else(|| {
            let value = value.as_f64()?;
            (value.is_finite() && value >= 0.0 && value <= maximum as f64 && value.fract() == 0.0)
                .then_some(value as u64)
        })
}

pub(crate) fn perception_observation_is_valid(
    observation: &Map<String, Value>,
    attempt_id: &str,
) -> bool {
    const TEXT_FIELDS: [(&str, usize, bool); 8] = [
        ("observationId", 160, true),
        ("attemptId", 128, true),
        ("clientId", 64, true),
        ("phase", 80, false),
        ("detailKey", 160, false),
        ("reason", 160, false),
        ("healthState", 32, false),
        ("visibility", 16, false),
    ];
    const NUMERIC_FIELDS: [(&str, u64); 9] = [
        ("serverEmittedAt", 9_007_199_254_740_991),
        ("receivedAt", 9_007_199_254_740_991),
        ("paintedAt", 9_007_199_254_740_991),
        ("observedAt", 9_007_199_254_740_991),
        ("durationMs", 9_007_199_254_740_991),
        ("generation", MAX_TIMING_TRACE_COUNTER),
        ("projectionRevision", 9_007_199_254_740_991),
        ("retryCount", MAX_TIMING_TRACE_COUNTER),
        ("clientDroppedBefore", MAX_TIMING_TRACE_COUNTER),
    ];
    if observation.keys().any(|field| {
        field != "kind"
            && !TEXT_FIELDS
                .iter()
                .any(|(candidate, _, _)| field == candidate)
            && !NUMERIC_FIELDS
                .iter()
                .any(|(candidate, _)| field == candidate)
    }) {
        return false;
    }
    if TEXT_FIELDS.iter().any(|(field, maximum, required)| {
        observation.get(*field).map_or(*required, |value| {
            value.as_str().is_none_or(|value| {
                (*required && value.is_empty()) || value.chars().count() > *maximum
            })
        })
    }) {
        return false;
    }
    let Some(observation_id) = observation.get("observationId").and_then(Value::as_str) else {
        return false;
    };
    if observation_id.len() > 160
        || !observation_id.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric()
                || (index > 0 && matches!(byte, b'.' | b'_' | b':' | b'~' | b'-'))
        })
        || observation.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
        || !matches!(
            observation.get("kind").and_then(Value::as_str),
            Some(
                "phase_painted" | "terminal_painted" | "transport_degraded" | "transport_recovered"
            )
        )
        || !matches!(
            observation.get("visibility").and_then(Value::as_str),
            None | Some("visible" | "hidden")
        )
        || !matches!(
            observation.get("healthState").and_then(Value::as_str),
            None | Some(
                "idle" | "connecting" | "live" | "recovering" | "degraded" | "offline" | "closed"
            )
        )
    {
        return false;
    }
    !NUMERIC_FIELDS.iter().any(|(field, maximum)| {
        observation
            .get(*field)
            .is_some_and(|value| perception_integer(value, *maximum).is_none())
    })
}

pub(super) fn append_perception_observation(
    trace: &Map<String, Value>,
    observation: &Map<String, Value>,
    task_id: &str,
    attempt_id: &str,
    recorded_at_ms: u64,
) -> io::Result<(Map<String, Value>, bool)> {
    if !perception_observation_is_valid(observation, attempt_id) {
        return Err(invalid_input("invalid perception observation"));
    }
    let observation_id = observation["observationId"]
        .as_str()
        .expect("validated observation identity");
    let mut observations = trace
        .get("clientObservations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .cloned()
        .collect::<Vec<_>>();
    if observations
        .iter()
        .any(|row| row.get("observationId").and_then(Value::as_str) == Some(observation_id))
    {
        return compact_timing_trace(trace).map(|trace| (trace, false));
    }
    let mut row = Map::from_iter([
        (
            "observationId".to_owned(),
            Value::String(observation_id.to_owned()),
        ),
        ("kind".to_owned(), observation["kind"].clone()),
        (
            "taskId".to_owned(),
            Value::String(task_id.chars().take(256).collect()),
        ),
        (
            "attemptId".to_owned(),
            Value::String(attempt_id.chars().take(128).collect()),
        ),
        ("clientId".to_owned(), observation["clientId"].clone()),
        ("recordedAt".to_owned(), Value::from(recorded_at_ms)),
    ]);
    for field in ["phase", "detailKey", "reason", "healthState", "visibility"] {
        if let Some(value) = observation.get(field).and_then(Value::as_str) {
            if !value.is_empty() {
                row.insert(field.to_owned(), Value::String(value.to_owned()));
            }
        }
    }
    for (field, maximum) in [
        ("serverEmittedAt", 9_007_199_254_740_991),
        ("receivedAt", 9_007_199_254_740_991),
        ("paintedAt", 9_007_199_254_740_991),
        ("observedAt", 9_007_199_254_740_991),
        ("durationMs", 9_007_199_254_740_991),
        ("generation", MAX_TIMING_TRACE_COUNTER),
        ("projectionRevision", 9_007_199_254_740_991),
        ("retryCount", MAX_TIMING_TRACE_COUNTER),
        ("clientDroppedBefore", MAX_TIMING_TRACE_COUNTER),
    ] {
        if let Some(value) = observation.get(field) {
            row.insert(
                field.to_owned(),
                Value::from(perception_integer(value, maximum).expect("validated integer")),
            );
        }
    }
    if let (Some(received_at), Some(painted_at)) = (
        row.get("receivedAt").and_then(Value::as_u64),
        row.get("paintedAt").and_then(Value::as_u64),
    ) {
        row.insert(
            "renderMs".to_owned(),
            Value::from(painted_at.saturating_sub(received_at).min(600_000)),
        );
    }
    if let (Some(emitted_at), Some(received_at)) = (
        row.get("serverEmittedAt").and_then(Value::as_u64),
        row.get("receivedAt").and_then(Value::as_u64),
    ) {
        let delta = i128::from(received_at) - i128::from(emitted_at);
        if (-60_000..=86_400_000).contains(&delta) {
            row.insert("transportMs".to_owned(), Value::from(delta.max(0) as u64));
            if delta < 0 {
                row.insert("clockSkewSuspected".to_owned(), Value::Bool(true));
            }
        } else {
            row.insert("clockSkewSuspected".to_owned(), Value::Bool(true));
        }
    }
    observations.push(row);
    let overflow = observations
        .len()
        .saturating_sub(MAX_TIMING_TRACE_CLIENT_OBSERVATIONS);
    if overflow > 0 {
        observations.drain(..overflow);
    }
    let mut trace = trace.clone();
    trace.insert("version".to_owned(), Value::from(1));
    trace.insert(
        "taskId".to_owned(),
        Value::String(task_id.chars().take(256).collect()),
    );
    trace.insert(
        "clientObservations".to_owned(),
        Value::Array(observations.into_iter().map(Value::Object).collect()),
    );
    add_trace_dropped(&mut trace, "clientObservationDroppedCount", overflow);
    compact_timing_trace(&trace).map(|trace| (trace, true))
}

pub(crate) fn perception_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &PerceptionRecordRequest,
) -> io::Result<Vec<u8>> {
    let Some(loaded) = load_attempt_for_update(database, transaction, &request.attempt_id)? else {
        return Err(not_found("Turn attempt not found"));
    };
    if loaded.conversation_id != request.conversation_id
        || loaded.document.get("turnId").and_then(Value::as_str) != Some(&request.turn_id)
    {
        return Err(not_found("Turn attempt not found"));
    }
    let task_id = loaded
        .document
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|task_id| !task_id.is_empty())
        .ok_or_else(|| conflict("Turn attempt has no executor task identity"))?
        .to_owned();
    let key = turn_key(transaction, &request.conversation_id, &request.turn_id)?;
    let Some(stored_turn) = database.entity_get(transaction, &key)? else {
        return Err(not_found("Turn attempt not found"));
    };
    let turn = materialize_turn(database, transaction, &stored_turn)?;
    let projection_revision = turn
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    let mut trace = loaded
        .document
        .get("_timingTrace")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if trace.is_empty() {
        if let Some(projected) = turn
            .get("projection")
            .and_then(Value::as_object)
            .and_then(|projection| projection.get("timingTrace"))
            .and_then(Value::as_object)
            .filter(|trace| trace.get("taskId").and_then(Value::as_str) == Some(&task_id))
            .filter(|trace| trace.get("clientObservations").is_some_and(Value::is_array))
        {
            trace.insert("version".to_owned(), Value::from(1));
            trace.insert("taskId".to_owned(), Value::String(task_id.clone()));
            trace.insert(
                "clientObservations".to_owned(),
                projected["clientObservations"].clone(),
            );
            if let Some(dropped) = projected.get("clientObservationDroppedCount") {
                if dropped.as_u64().unwrap_or(0) > 0 {
                    trace.insert("clientObservationDroppedCount".to_owned(), dropped.clone());
                }
            }
        }
    }
    let (trace, applied) = append_perception_observation(
        &trace,
        &request.observation,
        &task_id,
        &request.attempt_id,
        request.recorded_at_ms,
    )?;
    if applied {
        let mut attempt = loaded.document.clone();
        attempt.insert("_timingTrace".to_owned(), Value::Object(trace));
        store_attempt_document(
            database,
            transaction,
            &request.attempt_id,
            &loaded,
            &attempt,
            request.recorded_at_ms,
        )?;
    }
    let conversation_revision =
        crate::conversation_header::revision(database, transaction, &request.conversation_id)?;
    let mut response = Map::from_iter([
        ("applied".to_owned(), Value::Bool(applied)),
        (
            "conversationRevision".to_owned(),
            Value::from(conversation_revision),
        ),
        (
            "projectionRevision".to_owned(),
            Value::from(projection_revision),
        ),
    ]);
    if !applied {
        response.insert("idempotentReplay".to_owned(), Value::Bool(true));
    }
    encode_response(&Value::Object(response))
}

pub(crate) fn timing_trace_get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    task_id: &str,
) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = Vec::with_capacity(2 + task_id.len());
    push_text_key(&mut prefix, task_id)?;
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_TIMING_TASK_INDEX_NAMESPACE,
        &prefix,
    )?;
    let candidates = database.entity_scan(
        transaction,
        &start,
        &end,
        MAX_TIMING_TRACE_TASK_CANDIDATES + 1,
    )?;
    for (position, (_, raw)) in candidates.iter().enumerate() {
        if position == MAX_TIMING_TRACE_TASK_CANDIDATES {
            return Err(crate::resource_exhaustion::domain_bound(
                "timing trace task candidates exceed 100 rows",
            ));
        }
        let indexed = decode_attempt_timing_index(raw)?;
        if indexed.get("taskId").and_then(Value::as_str) != Some(task_id) {
            return Err(invalid_data("timing trace task index escaped its prefix"));
        }
        let attempt_id = indexed
            .get("attemptId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("timing trace attempt identity is malformed"))?;
        let Some(loaded) = load_attempt_for_update(database, transaction, attempt_id)? else {
            continue;
        };
        let attempt = &loaded.document;
        let turn_id = attempt
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("timing trace Turn identity is malformed"))?;
        if attempt.get("taskId").and_then(Value::as_str) != Some(task_id)
            || indexed.get("conversationId").and_then(Value::as_str)
                != Some(loaded.conversation_id.as_str())
            || indexed.get("turnId").and_then(Value::as_str) != Some(turn_id)
            || indexed.get("status").and_then(Value::as_str)
                != attempt.get("status").and_then(Value::as_str)
        {
            return Err(invalid_data("timing trace index target differs"));
        }
        let mut timing_trace = attempt
            .get("_timingTrace")
            .and_then(Value::as_object)
            .filter(|trace| !trace.is_empty())
            .cloned();
        if timing_trace.is_none() {
            let turn_key = turn_key(transaction, &loaded.conversation_id, turn_id)?;
            let Some(stored_turn) = database.entity_get(transaction, &turn_key)? else {
                continue;
            };
            let turn = materialize_turn(database, transaction, &stored_turn)?;
            timing_trace = turn
                .get("projection")
                .and_then(Value::as_object)
                .and_then(|projection| projection.get("timingTrace"))
                .and_then(Value::as_object)
                .filter(|trace| trace.get("taskId").and_then(Value::as_str) == Some(task_id))
                .cloned();
        }
        let Some(timing_trace) = timing_trace else {
            return Ok(None);
        };
        return encode_response(&json!({
            "attemptId": attempt_id,
            "attemptStatus": attempt.get("status").and_then(Value::as_str)
                .ok_or_else(|| invalid_data("timing trace attempt status is malformed"))?,
            "turnId": turn_id,
            "timingTrace": timing_trace,
        }))
        .map(Some);
    }
    Ok(None)
}

pub(crate) fn timing_trace_list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    before_created_at: Option<u64>,
    limit: usize,
    include_request_counts: bool,
) -> io::Result<Vec<u8>> {
    if !(1..=MAX_TIMING_TRACE_ROWS_PER_QUERY).contains(&limit) {
        return Err(invalid_input("invalid timing trace list limit"));
    }
    if before_created_at == Some(0) {
        return encode_response(&json!({"records": [], "has_more": false}));
    }
    let prefix = conversation_prefix(conversation_id)?;
    let (_, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE,
        &prefix,
    )?;
    let start = match before_created_at {
        None => EntityKey::new(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE,
            &prefix,
        )?,
        Some(before) => {
            let mut raw = prefix.clone();
            raw.extend_from_slice(&(!(before - 1)).to_be_bytes());
            EntityKey::new(
                transaction.tenant_id(),
                transaction.owner_user_id(),
                ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE,
                &raw,
            )?
        }
    };
    let mut rows = database.entity_scan(transaction, &start, &end, limit + 1)?;
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let records = rows
        .into_iter()
        .map(|(_, raw)| {
            let indexed = decode_attempt_timing_index(&raw)?;
            if indexed.get("conversationId").and_then(Value::as_str) != Some(conversation_id) {
                return Err(invalid_data(
                    "timing trace conversation index escaped its prefix",
                ));
            }
            let mut record = json!({
                "attempt_id": indexed["attemptId"],
                "task_id": indexed["taskId"],
                "status": indexed["status"],
                "turn_id": indexed["turnId"],
                "created_at": indexed["createdAt"],
                "settled_at": indexed.get("settledAt").cloned().unwrap_or(Value::Null),
            });
            if include_request_counts {
                if let Some(task_id) = indexed["taskId"].as_str().filter(|task_id| {
                    indexed["attemptId"].as_str().is_some_and(|attempt_id| {
                        tofu_contracts::conversation_task_read::attempt_id(task_id)
                            == Some(attempt_id)
                    })
                }) {
                    record["request_count"] = json!(crate::indexed_stream::model_round_count(
                        database,
                        transaction,
                        task_id,
                    )?);
                }
            }
            Ok(record)
        })
        .collect::<io::Result<Vec<_>>>()?;
    encode_response(&json!({"records": records, "has_more": has_more}))
}

fn lane_tail_turn_ids(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    ordinal: u64,
) -> io::Result<Vec<String>> {
    let prefix = lane_prefix(conversation_id, lane_id)?;
    let (_, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    let target = lane_index_key(transaction, conversation_id, lane_id, ordinal)?;
    let mut start = after_key(&target, transaction, TURN_LANE_INDEX_NAMESPACE)?;
    let mut turn_ids = Vec::new();
    while turn_ids.len() <= MAX_DELETE_ROWS {
        let page_limit = (MAX_DELETE_ROWS + 1 - turn_ids.len()).min(INDEX_PAGE_ROWS);
        let rows = database.entity_scan(transaction, &start, &end, page_limit)?;
        if rows.is_empty() {
            break;
        }
        let row_count = rows.len();
        let continuation = after_key(
            &rows.last().expect("nonempty lane tail page").0,
            transaction,
            TURN_LANE_INDEX_NAMESPACE,
        )?;
        for (_, stored) in rows {
            let turn = materialize_turn(database, transaction, &stored)?;
            turn_ids.push(
                turn.get("turnId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_data("lane tail Turn identity is malformed"))?
                    .to_owned(),
            );
        }
        if row_count < page_limit {
            break;
        }
        start = continuation;
    }
    if turn_ids.len() > MAX_DELETE_ROWS {
        return Err(crate::resource_exhaustion::domain_bound(
            "regenerate lane tail exceeds 2000 turns",
        ));
    }
    Ok(turn_ids)
}

fn tombstones_at(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    deleted_at_ms: u64,
) -> io::Result<Vec<String>> {
    let mut prefix = conversation_prefix(conversation_id)?;
    prefix.extend_from_slice(&deleted_at_ms.to_be_bytes());
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_TOMBSTONE_NAMESPACE,
        &prefix,
    )?;
    let mut cursor = start;
    let mut rows = Vec::new();
    while rows.len() <= MAX_DELETE_ROWS {
        let limit = (MAX_DELETE_ROWS + 1 - rows.len()).min(INDEX_PAGE_ROWS);
        let page = database.entity_scan(transaction, &cursor, &end, limit)?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        cursor = after_key(
            &page.last().expect("nonempty tombstone page").0,
            transaction,
            TURN_TOMBSTONE_NAMESPACE,
        )?;
        rows.extend(page);
        if page_len < limit {
            break;
        }
    }
    if rows.len() > MAX_DELETE_ROWS {
        return Err(crate::resource_exhaustion::domain_bound(
            "attempt replay tombstones exceed 2000 rows",
        ));
    }
    rows.into_iter()
        .map(|(key, _)| decode_tombstone_turn_id(&key, conversation_prefix(conversation_id)?.len()))
        .collect()
}

type AttemptSource = (Option<String>, Option<Value>, Option<Value>);

pub(super) fn attempt_source(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    public: &Value,
    expected_revision: u64,
) -> io::Result<AttemptSource> {
    let current_revision = public
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    if current_revision != expected_revision {
        return Err(typed_conflict(TurnConflictKind::ProjectionStale));
    }
    let current_attempt_id = public
        .get("currentAttemptId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let current_attempt = match current_attempt_id.as_deref() {
        None => None,
        Some(attempt_id) => {
            read_attempt_document(database, transaction, attempt_id)?.filter(|attempt| {
                attempt.get("attemptId").and_then(Value::as_str) == Some(attempt_id)
                    && attempt.get("conversationId") == public.get("conversationId")
                    && attempt.get("turnId") == public.get("turnId")
            })
        }
    };
    let source_config = current_attempt
        .as_ref()
        .and_then(|attempt| attempt.get("_config"))
        .cloned();
    let current_attempt = current_attempt.as_ref().map(public_attempt).transpose()?;
    if current_attempt.as_ref().is_some_and(|attempt| {
        matches!(
            attempt.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        )
    }) {
        return Err(conflict("this turn already has a live attempt"));
    }
    Ok((current_attempt_id, current_attempt, source_config))
}

pub(super) fn attempt_resume_anchor(
    public: &Value,
    operation: &str,
    requested_anchor: Option<&Map<String, Value>>,
) -> io::Result<Map<String, Value>> {
    let settlement = public
        .get("settlement")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data("invalid stored turn settlement"))?;
    let anchors = resume_option_anchors(settlement)?;
    let anchor = if operation == "regenerate" {
        // Regenerate is always available; a caller may echo its advertised
        // anchor (`turn_start`), exactly as the SQL authority admits.
        anchors.get("regenerate").cloned().unwrap_or_default()
    } else {
        anchors.get(operation).cloned().ok_or_else(|| {
            conflict("attempt operation is not available for the current settlement")
        })?
    };
    // A checkpoint anchor's retainedToolRoundPositions is a derived index of
    // the canonical retention selection, not an independent choice. A caller
    // that echoes every other field but omits that list asks for the SAME
    // checkpoint, so refusing it strands valid saved work — production
    // 2026-11-09, a Coordinator resuming a 367-round turn after a provider
    // 402 received a bare database_conflict here. Admit that shorthand and
    // substitute the stored anchor below: without positions the legacy
    // fallback would keep rounds[..kept] INCLUDING superseded provider
    // attempts, so the derived list must come from the settlement, never be
    // recomputed from the projection. Any explicit positions or other field
    // that differs still conflicts. The accepted anchor stays the stored
    // canonical one, so a repeated command replays the same Attempt.
    //
    // The refusal keeps the bare `Conflict` taxonomy of this admission path:
    // a resume anchor that does not match the current settlement is an
    // ordinary optimistic-concurrency conflict like the surrounding
    // live-attempt, parent and submitted-turn fences. `ConflictFence` is
    // reserved for deterministic fences that carry a compile-time literal
    // reason to the client (the ownership fences in worker_job.rs and the
    // command-receipt identity fence in authority.rs); routing this check
    // through it would change the variant callers match on and silently drop
    // the reason SQL already returns ("The requested resume anchor is not
    // current."). Do not "improve" the message by re-classifying it.
    if let Some(requested) = requested_anchor {
        if requested != &anchor {
            let shorthand_matches = operation == "checkpoint_resume"
                && !requested.contains_key("retainedToolRoundPositions")
                && anchor.get("retainedToolRoundPositions").is_some()
                && requested
                    .iter()
                    .all(|(key, value)| anchor.get(key) == Some(value))
                && anchor.len() == requested.len() + 1;
            if !shorthand_matches {
                return Err(conflict("the requested resume anchor is not current"));
            }
        }
    }
    Ok(anchor)
}

fn attended_recovery_checkpoint(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AttemptCreateRequest,
    turn: &Value,
    anchor: &mut Map<String, Value>,
    source: Option<&Value>,
) -> io::Result<String> {
    let unavailable =
        || conflict("The interrupted Turn has no eligible checkpoint for the requested resume");
    let rewind = request.operation == "checkpoint_resume";
    let late_guidance = request.operation == "answer_guidance";
    let anchor_type = if rewind {
        "tool_checkpoint"
    } else if late_guidance {
        "human_guidance"
    } else {
        "replay_only"
    };
    let source = source.ok_or_else(unavailable)?;
    let source_id = source["attemptId"].as_str().ok_or_else(unavailable)?;
    let task_id = format!("conversation-attempt:{source_id}");
    let turn_status = turn["status"].as_str().unwrap_or("");
    let source_status = source["status"].as_str().unwrap_or("");
    let source_operation = source["operation"].as_str().unwrap_or("");
    let error_kind = turn["settlement"]["error"]["kind"].as_str().unwrap_or("");
    let usage_unconfirmed_err = tofu_contracts::turn_settlement_resume::is_usage_unconfirmed_error(
        &turn["settlement"]["error"],
    );
    let usage_complete_false = turn["projection"]["usageComplete"] == false;
    if !matches!(turn_status, "interrupted" | "failed")
        || source_status != turn_status
        || source["taskId"] != task_id
        || !matches!(
            source_operation,
            "generate" | "continue" | "checkpoint_resume" | "answer_guidance"
        )
        || !(anchor.is_empty() || anchor.get("type").and_then(Value::as_str) == Some(anchor_type))
        || json_truthy(&turn["projection"]["content"]) != rewind
        || (usage_complete_false && turn_status != "interrupted")
        || usage_unconfirmed_err
        || error_kind == "budget_exceeded"
        || json_truthy(&turn["settlement"]["error"]["unknownEffects"])
        || json_truthy(&turn["projection"]["error"]["unknownEffects"])
    {
        return Err(unavailable());
    }
    let source_document =
        read_attempt_document(database, transaction, source_id)?.ok_or_else(unavailable)?;
    let source_config = source_document.get("_config").ok_or_else(unavailable)?;
    if usage_complete_false
        && tofu_contracts::turn_settlement_resume::has_bounded_execution_limits(source_config)
    {
        return Err(unavailable());
    }
    let source_identity = &source_config["_conversationExecutionIdentity"];
    let principal = &request
        .attended_dispatch
        .as_ref()
        .ok_or_else(unavailable)?
        .principal;
    if source_identity["attended"] != true
        || source_identity["principal"]["kind"] != "user"
        || source_identity["principal"]["owner_user_id"] != principal["owner_user_id"]
        || source_identity["principal"]["tenant_id"] != principal["tenant_id"]
        || source_config.get("_projectDispatchAdmission").is_some()
    {
        return Err(unavailable());
    }
    let archive_id = format!("ckpt-{source_id}");
    let bytes = crate::compaction_archive::get(
        database,
        transaction,
        &crate::compaction_archive::GetRequest {
            conversation_id: request.conversation_id.clone(),
            archive_id: archive_id.clone(),
            archive_scope: String::new(),
            include_messages: false,
            include_post_messages: false,
        },
    )?
    .ok_or_else(unavailable)?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid_data("Could not decode the Continue checkpoint"))?;
    let archive = &value["archive"];
    let receipt = &archive["receipt"];
    if archive["resultStatus"] != "completed"
        || archive["taskId"] != task_id
        || receipt["attemptId"] != source_id
        || receipt["turnId"] != request.turn_id
        || receipt["implementation"] != "suspended_working_context"
        || receipt["trigger"] != "checkpoint"
        || receipt["resumeWitness"]["version"] != 1
        || receipt["resumeWitness"]["turnId"] != request.turn_id
        || !archive["msgsAfter"].as_u64().is_some_and(|count| count > 0)
    {
        return Err(unavailable());
    }
    if late_guidance {
        use tofu_contracts::pending_guidance::{PendingGuidanceWitness, SOURCE_EVENT_TYPES};
        let witness = PendingGuidanceWitness::from_checkpoint(receipt).ok_or_else(unavailable)?;
        let canonical = witness
            .anchor(&turn["projection"])
            .ok_or_else(unavailable)?;
        if canonical.as_object() != Some(anchor)
            || json_truthy(&turn["projection"]["thinking"])
            || turn["settlement"]["cause"] != "server_restart"
        {
            return Err(unavailable());
        }
        let encoded = crate::indexed_stream::list(
            database,
            transaction,
            &crate::indexed_stream::ListRequest {
                task_id: task_id.clone(),
                after_sequence: None,
                limit: 1000,
                types: SOURCE_EVENT_TYPES
                    .iter()
                    .map(|kind| (*kind).to_owned())
                    .collect(),
                type_prefixes: Vec::new(),
                payload_types: None,
                inspector_projection: false,
            },
        )?;
        let events: Vec<Value> = serde_json::from_slice(&encoded)
            .map_err(|_| invalid_data("Malformed source guidance events"))?;
        if witness.paid_round(&events).is_none() {
            return Err(unavailable());
        }
    }
    if rewind {
        let rounds = turn["projection"]["toolRounds"]
            .as_array()
            .ok_or_else(unavailable)?;
        let count = rounds.len();
        if count == 0
            || receipt["resumeWitness"]["toolRoundCount"] != count
            || rounds.iter().any(|round| {
                !round["toolCallId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
                    || !round["toolName"]
                        .as_str()
                        .is_some_and(|name| !name.is_empty())
                    || !round["toolContent"].is_string()
                    || !matches!(
                        round["status"].as_str(),
                        Some("done" | "completed" | "error")
                    )
            })
        {
            return Err(unavailable());
        }
        // An empty advertised legacy anchor did not carry the retained
        // prefix. Fill it only from the owned archive and exact current rows.
        let canonical = json!({
            "type":"tool_checkpoint","keptToolRounds":count,"replayableToolRounds":count,
            "retainedToolRoundPositions":(0..count).collect::<Vec<_>>(),
            "content":"","thinking":"","segments":[],
        });
        if !anchor.is_empty() && canonical.as_object() != Some(anchor) {
            return Err(unavailable());
        }
        if let Value::Object(canonical_map) = canonical {
            *anchor = canonical_map;
        }
    }
    Ok(archive_id)
}

pub(super) fn attempt_later_turns(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    public: &Value,
) -> io::Result<BTreeMap<String, DeleteTurnRow>> {
    // Validate the complete later tail before staging ANY mutations,
    // especially submitted-input edits: a live later Turn or rooted branch
    // refuses every operation. Only regenerate discards that tail, and only
    // the exact closure the owner acknowledged; a resume completes the
    // earlier Turn in place and preserves every later Turn, whose model
    // context reads only the lane prefix through its ordinal.
    let lane_id = public
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn lane identity is malformed"))?;
    let ordinal = public
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn ordinal is malformed"))?;
    let tail = lane_tail_turn_ids(database, transaction, conversation_id, lane_id, ordinal)?;
    collect_deletion_closure(database, transaction, conversation_id, &tail, &[], None)
}

pub(super) fn attempt_resume_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    public: &Value,
    current_attempt_id: Option<&str>,
    current_attempt: Option<&Value>,
    retain_history: bool,
) -> io::Result<(Map<String, Value>, u64, EntityKey)> {
    let conversation_id = public
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn conversation identity is malformed"))?;
    let turn_id = public
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn identity is malformed"))?;
    let mut projection = public
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("turn projection is malformed"))?;
    let count_key = attempt_turn_count_key(transaction, conversation_id, turn_id)?;
    let stored_count = database.entity_get(transaction, &count_key)?;
    let attempt_count = if stored_count.is_none() && current_attempt_id.is_some() {
        1
    } else {
        decode_u64(stored_count, "turn attempt count is malformed")?
    };
    if retain_history && attempt_count <= 1 {
        if let (Some(attempt_id), Some(current)) = (current_attempt_id, current_attempt) {
            projection_history_with_execution_identity(
                &mut projection,
                attempt_id,
                current.get("taskId").and_then(Value::as_str).unwrap_or(""),
            );
        }
    }
    Ok((projection, attempt_count, count_key))
}

// Same private issuance contract as conversation_sync.execution_identity.
// An existing binding must survive copies unchanged so restore can refuse them.
pub(super) fn bind_accepted_capabilities(
    config: &mut Map<String, Value>,
    conversation: &str,
    turn: &str,
    attempt: &str,
) {
    if let Some(binding) = config
        .get_mut("_conversationExecutionIdentity")
        .and_then(|envelope| envelope.get_mut("capabilityBinding"))
        .filter(|binding| binding.is_null())
    {
        *binding = json!({"conversationId": conversation, "turnId": turn, "attemptId": attempt});
    }
}

pub(crate) fn attempt_create(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AttemptCreateRequest,
) -> io::Result<Vec<u8>> {
    let late_answer = request
        .attended_dispatch
        .as_ref()
        .filter(|_| request.operation == "answer_guidance")
        .map(|_| {
            tofu_contracts::pending_guidance::requested_answer(
                &request.config["_humanGuidanceAnswer"],
                true,
            )
            .ok_or_else(|| invalid_input("Invalid attended guidance answer"))
        })
        .transpose()?;
    let command_key =
        attempt_command_key(transaction, &request.conversation_id, &request.command_id)?;
    if let Some(existing_attempt_id) = database.entity_get(transaction, &command_key)? {
        let existing_attempt_id = std::str::from_utf8(&existing_attempt_id)
            .map_err(|_| invalid_data("attempt command index is not UTF-8"))?;
        let attempt = attempt_get(database, transaction, existing_attempt_id)?
            .ok_or_else(|| invalid_data("attempt command index target is missing"))?;
        let attempt: Value = serde_json::from_slice(&attempt)
            .map_err(|_| invalid_data("attempt replay response is malformed"))?;
        if request.attended_dispatch.is_some()
            && (attempt["turnId"] != request.turn_id
                || attempt["operation"] != request.operation
                || attempt["taskId"] != format!("conversation-attempt:{existing_attempt_id}"))
        {
            return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
        }
        if let Some(response) = late_answer {
            let accepted = read_attempt_document(database, transaction, existing_attempt_id)?
                .ok_or_else(|| invalid_data("Guidance replay Attempt is missing"))?;
            if accepted["_config"]["_humanGuidanceAnswer"]["response"] != response
                || request
                    .resume_anchor
                    .as_ref()
                    .is_some_and(|anchor| attempt["resumeAnchor"].as_object() != Some(anchor))
            {
                return Err(conflict(
                    "Human guidance command already accepted differently",
                ));
            }
        }
        let turn_id = attempt
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt replay Turn identity is malformed"))?;
        let turn = get(database, transaction, &request.conversation_id, turn_id)?
            .ok_or_else(|| invalid_data("attempt replay Turn is missing"))?;
        let turn: Value = serde_json::from_slice(&turn)
            .map_err(|_| invalid_data("attempt replay Turn is malformed"))?;
        let revision =
            crate::conversation_header::revision(database, transaction, &request.conversation_id)?;
        let needs_start = attempt.get("status").and_then(Value::as_str) == Some("pending")
            && attempt.get("taskId").and_then(Value::as_str) == Some("");
        let attempt_created_at = attempt
            .get("createdAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("attempt replay creation timestamp is malformed"))?;
        let submitted =
            if request.attended_dispatch.is_some() && request.input_update.is_some() {
                let parent_id = turn["parentTurnId"]
                    .as_str()
                    .ok_or_else(|| invalid_data("Regenerate replay parent identity is missing"))?;
                let parent = get(database, transaction, &request.conversation_id, parent_id)?
                    .ok_or_else(|| invalid_data("Regenerate replay submitted Turn is missing"))?;
                Some(serde_json::from_slice(&parent).map_err(|_| {
                    invalid_data("Regenerate replay submitted Turn cannot be decoded")
                })?)
            } else {
                None
            };
        let mut response = Map::from_iter([
            ("turn".to_owned(), turn),
            ("attempt".to_owned(), attempt),
            ("conversationRevision".to_owned(), Value::from(revision)),
            ("streamCursor".to_owned(), Value::from(1)),
            ("idempotentReplay".to_owned(), Value::Bool(true)),
            ("_needsStart".to_owned(), Value::Bool(needs_start)),
        ]);
        if let Some(submitted) = submitted {
            response.insert("submittedTurn".to_owned(), submitted);
        }
        response.insert(
            "deletedTurnIds".to_owned(),
            if request.attended_dispatch.is_some() && request.operation != "regenerate" {
                Value::Array(Vec::new())
            } else {
                Value::Array(
                    tombstones_at(
                        database,
                        transaction,
                        &request.conversation_id,
                        attempt_created_at,
                    )?
                    .into_iter()
                    .map(Value::String)
                    .collect(),
                )
            },
        );
        return encode_response(&Value::Object(response));
    }

    if let Some(dispatch) = &request.attended_dispatch {
        if pending_stop_matches(
            database,
            transaction,
            &request.conversation_id,
            request.config.get("_dispatchRequestStartedAtMs"),
            request.committed_at_ms,
        )? {
            return encode_response(&json!({"aborted": true}));
        }
        if crate::conversation_header::revision(database, transaction, &request.conversation_id)?
            != dispatch.conversation_revision
        {
            return Err(typed_conflict(TurnConflictKind::LaneAdvanced));
        }
    }
    let turn_key_value = turn_key(transaction, &request.conversation_id, &request.turn_id)?;
    let stored = database
        .entity_get(transaction, &turn_key_value)?
        .ok_or_else(|| not_found("turn not found"))?;
    let execution_epoch = crate::conversation_header::execution_epoch(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let raw_turn = materialize_turn(database, transaction, &stored)?;
    let public = public_turn(raw_turn.clone(), execution_epoch)?;
    if request.attended_dispatch.is_some() {
        let parent = public["parentTurnId"]
            .as_str()
            .ok_or_else(|| typed_conflict(TurnConflictKind::ParentInvalid))?;
        let parent = get(database, transaction, &request.conversation_id, parent)?
            .ok_or_else(|| typed_conflict(TurnConflictKind::ParentInvalid))?;
        let parent: Value = serde_json::from_slice(&parent)
            .map_err(|_| invalid_data("Submitted regenerate Turn cannot be decoded"))?;
        let images = &parent["projection"]["images"];
        let retained_images = tofu_contracts::image_attachments::valid_retained_images(images);
        let videos = &parent["projection"]["videos"];
        let retained_videos = tofu_contracts::video_attachments::valid_retained_videos(videos);
        if public["actor"] != "assistant"
            || public["kind"] != "reply"
            || parent["actor"] != "human"
            || json_truthy(&public["runId"])
            || json_truthy(&parent["runId"])
            || !parent["projection"]["content"]
                .as_str()
                .is_some_and(|text| {
                    !text.trim().is_empty()
                        || has_conversation_references(&parent["projection"]["convRefs"])
                        || parent["projection"]["attachments"]
                            .as_array()
                            .is_some_and(|entries| !entries.is_empty())
                        || retained_images
                        || retained_videos
                })
            || json_truthy(&parent["projection"]["pdfTexts"])
            || (json_truthy(images) && (request.operation != "regenerate" || !retained_images))
            || (json_truthy(videos) && (request.operation != "regenerate" || !retained_videos))
            || (json_truthy(&parent["projection"]["attachments"])
                && (request.operation != "regenerate"
                    || !tofu_contracts::document_attachments::valid_retained_documents(
                        &parent["projection"]["attachments"],
                    )))
            || parent["projection"].get("convRefs").is_some_and(|refs| {
                json_truthy(refs)
                    && (request.operation != "regenerate" || !valid_conversation_references(refs))
            })
            || parent["projection"]
                .get("replyQuotes")
                .is_some_and(|quotes| {
                    json_truthy(quotes)
                        && (request.operation != "regenerate" || !valid_reply_quotes(quotes))
                })
        {
            return Err(typed_conflict(TurnConflictKind::ParentInvalid));
        }
        if let Some(echo) = request
            .input_update
            .as_ref()
            .and_then(|update| update.get("attachments"))
        {
            if !tofu_contracts::document_attachments::matches_document_echo(
                echo,
                &parent["projection"]["attachments"],
            ) {
                return Err(typed_conflict(TurnConflictKind::ParentInvalid));
            }
        }
        if request.input_update.is_some()
            && (parent["status"] != "completed"
                || parent["laneId"] != public["laneId"]
                || !parent["ordinal"]
                    .as_u64()
                    .and_then(|ordinal| ordinal.checked_add(1))
                    .is_some_and(|expected| public["ordinal"].as_u64() == Some(expected))
                || json_truthy(&parent["projection"]["_branchLanes"]))
        {
            return Err(typed_conflict(TurnConflictKind::ParentInvalid));
        }
    }
    let current_revision = request.expected_projection_revision;
    let (current_attempt_id, current_attempt, source_config) =
        attempt_source(database, transaction, &public, current_revision)?;
    let lane_id = public["laneId"].as_str().unwrap_or("");
    let target_has_external_runtime = !request.config["externalRuntime"].is_null();
    let source_has_external_runtime = source_config
        .as_ref()
        .is_some_and(|source| !source["externalRuntime"].is_null());
    if target_has_external_runtime {
        let required_capability = match (
            request.config["externalRuntime"]
                .get("runtime")
                .and_then(Value::as_str),
            request.config["externalRuntime"]
                .get("subscription")
                .and_then(Value::as_str),
        ) {
            (Some("acp"), Some("antigravity")) => Some("external_runtime.local_cli.antigravity"),
            (Some("opencode_acp"), Some("opencode")) => Some("external_runtime.local_cli.opencode"),
            _ => None,
        };
        let identity_envelope = request
            .config
            .get("_conversationExecutionIdentity")
            .and_then(Value::as_object);
        let has_fresh_capability = required_capability.is_some_and(|cap| {
            identity_envelope.is_some_and(|env| {
                env.get("capabilityBinding").is_some_and(Value::is_null)
                    && env
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .is_some_and(|caps| caps.iter().any(|item| item.as_str() == Some(cap)))
            })
        });
        if request.operation != "regenerate"
            || request.attended_dispatch.is_none()
            || lane_id != "main"
            || !has_fresh_capability
        {
            return Err(conflict(
                "External-runtime Turns need a new interactive dispatch",
            ));
        }
    } else if source_has_external_runtime
        && request.operation != "regenerate"
        && request.attended_dispatch.is_none()
    {
        return Err(conflict(
            "External-runtime Turns need a new interactive dispatch",
        ));
    }
    if let Some(scope) = tofu_contracts::coordinator_report::successor_scope(
        source_config.as_ref(),
        &request.config,
        transaction.owner_user_id(),
        &request.conversation_id,
        public["laneId"].as_str().unwrap_or(""),
        request.attended_dispatch.is_some(),
    )
    .map_err(conflict)?
    {
        crate::coordinator_report_publication::require_scope(database, transaction, &scope)?;
    }
    let mut anchor =
        attempt_resume_anchor(&public, &request.operation, request.resume_anchor.as_ref())?;
    let checkpoint = if request.attended_dispatch.is_some() && request.operation != "regenerate" {
        Some(attended_recovery_checkpoint(
            database,
            transaction,
            request,
            &public,
            &mut anchor,
            current_attempt.as_ref(),
        )?)
    } else {
        None
    };
    let later_rows = attempt_later_turns(database, transaction, &request.conversation_id, &public)?;
    let discarded_rows = if request.operation == "regenerate" {
        later_rows
    } else {
        BTreeMap::new()
    };
    if let Some(dispatch) = &request.attended_dispatch {
        if let Some(review) = attended_discard_review(
            database,
            transaction,
            request,
            &public,
            &discarded_rows,
            dispatch,
        )? {
            return encode_response(&review);
        }
    } else {
        require_acknowledged_later_turn_discard(
            request.discard_later_turn_ids.as_ref(),
            &discarded_rows,
        )?;
    }

    let (mut projection, attempt_count, count_key) = attempt_resume_projection(
        database,
        transaction,
        &public,
        current_attempt_id.as_deref(),
        current_attempt.as_ref(),
        request.operation != "regenerate",
    )?;
    if attempt_count >= MAX_ATTEMPTS_PER_TURN as u64 {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn attempt history exceeds 64 entries",
        ));
    }
    let mut rewound_thinking = false;
    if request.operation != "regenerate" {
        let lane_continues = matches!(request.operation.as_str(), "continue" | "answer_guidance")
            && projection.get("content").is_some_and(json_truthy);
        let content_tail = projection
            .get("content")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let thinking_tail = projection
            .get("thinking")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let rolled_content = (request.operation == "checkpoint_resume")
            .then_some(content_tail)
            .flatten();
        let rolled_thinking = (!lane_continues).then_some(thinking_tail).flatten();
        rewound_thinking = rolled_thinking.is_some();
        if rolled_content.is_some() || rolled_thinking.is_some() {
            let mut rolled = Map::from_iter([
                (
                    "blockId".to_owned(),
                    Value::String(format!(
                        "rolled-back:{}",
                        current_attempt_id.as_deref().unwrap_or(&request.turn_id)
                    )),
                ),
                ("at".to_owned(), Value::from(request.created_at_ms)),
            ]);
            if let Some(content) = rolled_content {
                rolled.insert("content".to_owned(), Value::String(content));
            }
            if let Some(thinking) = rolled_thinking {
                rolled.insert("thinking".to_owned(), Value::String(thinking));
            }
            if let Some(attempt_id) = current_attempt_id.as_deref() {
                rolled.insert("attemptId".to_owned(), Value::String(attempt_id.to_owned()));
            }
            let mut history = projection
                .get("rolledBack")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item.is_object())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            history.push(Value::Object(rolled));
            if history.len() > 4 {
                history.drain(..history.len() - 4);
            }
            projection.insert("rolledBack".to_owned(), Value::Array(history));
        }
    }

    let mut submitted = None;
    let mut submitted_update = None;
    if let Some(input_update) = &request.input_update {
        let parent_turn_id = raw_turn
            .get("parentTurnId")
            .and_then(Value::as_str)
            .ok_or_else(|| conflict("generated turn has no editable submitted parent"))?;
        let parent_key = turn_key(transaction, &request.conversation_id, parent_turn_id)?;
        let parent_stored = database
            .entity_get(transaction, &parent_key)?
            .ok_or_else(|| conflict("generated turn has no editable submitted parent"))?;
        let parent = materialize_turn(database, transaction, &parent_stored)?;
        if !matches!(
            parent.get("actor").and_then(Value::as_str),
            Some("human" | "virtual_user" | "critic")
        ) {
            return Err(conflict("generated turn has no editable submitted parent"));
        }
        let parent_revision = parent
            .get("projectionRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("submitted turn projection revision is malformed"))?;
        let next_projection = if request.operation == "regenerate" {
            // Regenerate replaces the submitted projection outright, fenced on
            // the revision the editor saw.
            if Some(parent_revision) != request.expected_input_projection_revision {
                return Err(if request.attended_dispatch.is_some() {
                    typed_conflict(TurnConflictKind::ProjectionStale)
                } else {
                    conflict("submitted turn changed since editing began")
                });
            }
            if request.attended_dispatch.is_some() {
                let mut next = apply_attended_input_edit(&parent, input_update)?;
                for (field, kind) in
                    tofu_contracts::turn_attachments::TurnAttachmentKind::EDITABLE_MEDIA
                {
                    let Some(media) = input_update.get(field) else {
                        continue;
                    };
                    let retained = crate::knowledge::retain_turn_attachments(
                        database,
                        transaction,
                        kind,
                        media,
                        request.committed_at_ms,
                    )?;
                    next.insert(field.into(), Value::Array(retained));
                }
                next
            } else {
                input_update.clone()
            }
        } else {
            // Resume operations (continue/checkpoint_resume/answer_guidance)
            // surgically rebind the contextSnapshot rail onto the CURRENT
            // submitted projection: submitted content stays immutable
            // historical evidence and the rail snapshot is last-writer-wins
            // display state — no client revision fence (the attempt's own
            // projection CAS already gates the operation). Mirrors the
            // sidecar's _resume_ctx_rebound_projection.
            let mut merged = parent
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| invalid_data("submitted turn projection is malformed"))?;
            merged.remove("_ctx");
            match input_update.get("contextSnapshot") {
                None | Some(Value::Null) => {
                    merged.remove("contextSnapshot");
                }
                Some(Value::Object(ctx)) => {
                    let snapshot =
                        ctx.get("snapshot")
                            .and_then(Value::as_object)
                            .ok_or_else(|| {
                                invalid_input("contextSnapshot must carry a snapshot object")
                            })?;
                    let block_id = ctx
                        .get("blockId")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .unwrap_or("turn-context");
                    let block_id: String = block_id.chars().take(80).collect();
                    merged.insert(
                        "contextSnapshot".to_owned(),
                        json!({"blockId": block_id, "snapshot": snapshot}),
                    );
                }
                Some(_) => {
                    return Err(invalid_input("contextSnapshot must be an object or null"));
                }
            }
            merged
        };
        let update = ProjectionUpdateRequest {
            preserve_activity: false,
            conversation_id: request.conversation_id.clone(),
            turn_id: parent_turn_id.to_owned(),
            projection_json: serde_json::to_vec(&next_projection)
                .map_err(|_| invalid_input("submitted projection cannot be encoded"))?,
            expected_projection_revision: parent_revision,
            updated_at_ms: request.created_at_ms,
            committed_at_ms: request.committed_at_ms,
        };
        let staged = stage_projection_update(
            database,
            transaction,
            &update,
            ProjectionUpdateMode::InternalSettledMutation,
        )?;
        submitted = Some(staged.turn.clone());
        submitted_update = Some((update, staged));
    }

    let (deleted_turn_ids, deleted_main_turns) = if discarded_rows.is_empty() {
        (Vec::new(), 0)
    } else {
        apply_deletion_rows(
            database,
            transaction,
            &request.conversation_id,
            &discarded_rows,
            request.created_at_ms,
        )?
    };
    if request.operation == "regenerate" {
        projection = Map::from_iter([
            ("content".to_owned(), Value::String(String::new())),
            ("thinking".to_owned(), Value::String(String::new())),
            ("segments".to_owned(), Value::Array(Vec::new())),
            ("toolRounds".to_owned(), Value::Array(Vec::new())),
        ]);
    } else if request.operation == "checkpoint_resume" {
        if !matches!(anchor.get("content"), None | Some(Value::String(_)))
            || !matches!(anchor.get("thinking"), None | Some(Value::String(_)))
        {
            return Err(invalid_data("invalid checkpoint projection anchor"));
        }
        let segments = match anchor.get("segments") {
            None => Vec::new(),
            Some(Value::Array(segments)) => segments.clone(),
            Some(_) => return Err(invalid_data("invalid checkpoint projection anchor")),
        };
        let kept = match anchor.get("keptToolRounds") {
            None => 0,
            Some(Value::Number(value)) => value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| invalid_data("invalid checkpoint tool-round boundary"))?,
            Some(_) => return Err(invalid_data("invalid checkpoint tool-round boundary")),
        };
        let rounds = match projection.get("toolRounds") {
            None => Vec::new(),
            Some(Value::Array(rounds)) => rounds.clone(),
            Some(_) => return Err(invalid_data("invalid checkpoint tool-round projection")),
        };
        if kept > rounds.len() {
            return Err(invalid_data(
                "checkpoint tool-round boundary exceeds the projection",
            ));
        }
        let retained = match anchor.get("retainedToolRoundPositions") {
            None => rounds[..kept].to_vec(),
            Some(Value::Array(positions)) => {
                let mut previous = None;
                let mut selected = Vec::new();
                for position in positions {
                    let position = position
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .ok_or_else(|| invalid_data("invalid checkpoint tool-round position"))?;
                    if position >= kept
                        || position >= rounds.len()
                        || previous.is_some_and(|previous| position <= previous)
                    {
                        return Err(invalid_data("invalid checkpoint tool-round position"));
                    }
                    selected.push(rounds[position].clone());
                    previous = Some(position);
                }
                let replayable = match anchor.get("replayableToolRounds") {
                    None => 0,
                    Some(Value::Number(value)) => value
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .ok_or_else(|| {
                            invalid_data("checkpoint replayable tool-round count is inconsistent")
                        })?,
                    Some(_) => {
                        return Err(invalid_data(
                            "checkpoint replayable tool-round count is inconsistent",
                        ));
                    }
                };
                if replayable > selected.len() {
                    return Err(invalid_data(
                        "checkpoint replayable tool-round count is inconsistent",
                    ));
                }
                selected
            }
            Some(_) => return Err(invalid_data("invalid checkpoint tool-round positions")),
        };
        projection.insert("content".to_owned(), Value::String(String::new()));
        projection.insert("thinking".to_owned(), Value::String(String::new()));
        projection.insert("toolRounds".to_owned(), Value::Array(retained));
        projection.insert("segments".to_owned(), Value::Array(segments));
    } else if matches!(request.operation.as_str(), "continue" | "answer_guidance")
        && rewound_thinking
    {
        projection.insert("thinking".to_owned(), Value::String(String::new()));
    }
    if matches!(
        request.operation.as_str(),
        "regenerate" | "checkpoint_resume"
    ) {
        // The same transaction commits this canonical rewrite and retires the
        // frame's append-only ledger rows. A crash can no longer leave the
        // rewritten Turn visible beside pre-rewrite ledger spans, so the next
        // ledger-bound Attempt backfills from canonical Turns instead of
        // replaying replaced input or a discarded reply.
        let frame_id = request
            .config
            .get("frameId")
            .or_else(|| request.config.get("frame_id"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let ledger_owner = crate::turn::ledger_ops::LedgerOwner {
            owner_user_id: transaction.owner_user_id(),
            conversation_id: request.conversation_id.clone(),
            frame_id: crate::turn::span_ledger::FrameId(frame_id),
        };
        crate::turn::ledger_ops::reset_frame(
            database,
            transaction,
            &ledger_owner,
            request.committed_at_ms,
        )?;
    }

    if let Some(response) = late_answer {
        let rounds = projection
            .get_mut("toolRounds")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| conflict("The original human question changed"))?;
        let [question] = rounds.as_mut_slice() else {
            return Err(conflict("The original human question changed"));
        };
        let question = question
            .as_object_mut()
            .filter(|question| {
                question.get("guidanceId") == anchor.get("guidanceId")
                    && question.get("toolCallId") == anchor.get("toolCallId")
            })
            .ok_or_else(|| conflict("The original human question changed"))?;
        complete_guidance_round(question, response, &request.command_id);
        question.insert("guidanceAnswerAttemptId".into(), json!(request.attempt_id));
    }

    let next_actor = request
        .target_actor
        .as_deref()
        .unwrap_or_else(|| raw_turn.get("actor").and_then(Value::as_str).unwrap_or(""));
    let next_kind = request
        .target_kind
        .as_deref()
        .unwrap_or_else(|| raw_turn.get("kind").and_then(Value::as_str).unwrap_or(""));
    if next_actor.is_empty() || next_kind.is_empty() {
        return Err(invalid_data("turn actor or kind is malformed"));
    }
    if request.operation == "checkpoint_resume" {
        // The accepted anchor clears the unfinished prose tail, while its
        // completed tool receipts remain visible. Materialize those blocks
        // at this producer boundary before publishing a pending attempt;
        // readers must keep rejecting malformed committed projections.
        projection = crate::turn_projection_segments::stabilize_for_patch(
            &projection,
            next_actor,
            "running",
        )?;
    }
    let mut accepted_config = request
        .config
        .as_object()
        .cloned()
        .ok_or_else(|| invalid_input("attempt config must be an object"))?;
    bind_accepted_capabilities(
        &mut accepted_config,
        &request.conversation_id,
        &request.turn_id,
        &request.attempt_id,
    );
    if request.attended_dispatch.is_some() && request.operation == "regenerate" {
        // The resident worker rebuilds the prompt from the parent of a fresh reply.
        accepted_config.remove("_resumeSource");
    } else {
        let settlement = &public["settlement"];
        accepted_config.insert("_resumeSource".to_owned(), json!({
            "attemptId": current_attempt_id.as_deref().unwrap_or(""),
            "taskId": current_attempt.as_ref().and_then(|value| value.get("taskId")).and_then(Value::as_str).unwrap_or(""),
            "status": current_attempt.as_ref().and_then(|value| value.get("status")).and_then(Value::as_str).unwrap_or(""),
            "cause": settlement.get("cause").or_else(|| settlement.get("reason")).and_then(Value::as_str).unwrap_or("")
        }));
    }
    accepted_config.remove("_attendedCheckpointContinue");
    accepted_config.remove("_attendedCheckpointRewind");
    accepted_config.remove("_attendedLateGuidance");
    if let Some(archive_id) = checkpoint {
        let marker = match request.operation.as_str() {
            "checkpoint_resume" => "_attendedCheckpointRewind",
            "answer_guidance" => "_attendedLateGuidance",
            _ => "_attendedCheckpointContinue",
        };
        accepted_config.insert(marker.to_owned(), Value::Bool(true));
        accepted_config.remove("checkpointArchiveId");
        accepted_config.insert("_checkpointArchiveId".to_owned(), Value::String(archive_id));
    }
    let attempt_document = Map::from_iter([
        (
            "attemptId".to_owned(),
            Value::String(request.attempt_id.clone()),
        ),
        (
            "conversationId".to_owned(),
            Value::String(request.conversation_id.clone()),
        ),
        ("turnId".to_owned(), Value::String(request.turn_id.clone())),
        (
            "commandId".to_owned(),
            Value::String(request.command_id.clone()),
        ),
        ("taskId".to_owned(), Value::String(String::new())),
        (
            "operation".to_owned(),
            Value::String(request.operation.clone()),
        ),
        ("status".to_owned(), Value::String("pending".to_owned())),
        (
            "baseProjectionRevision".to_owned(),
            Value::from(current_revision),
        ),
        ("resumeAnchor".to_owned(), Value::Object(anchor.clone())),
        ("createdAt".to_owned(), Value::from(request.created_at_ms)),
        ("startedAt".to_owned(), Value::Null),
        ("settledAt".to_owned(), Value::Null),
        (
            "_dispatchMode".to_owned(),
            Value::String(request.dispatch_mode.clone()),
        ),
        ("_queueId".to_owned(), Value::String(String::new())),
        ("_queueState".to_owned(), Value::String(String::new())),
        ("_config".to_owned(), Value::Object(accepted_config)),
        ("_error".to_owned(), Value::Object(Map::new())),
    ]);
    let attempt_claim =
        global_identity_claim_key(transaction, ATTEMPT_ID_CLAIM_NAMESPACE, &request.attempt_id)?;
    if database.entity_get(transaction, &attempt_claim)?.is_some() {
        return Err(conflict("attempt identity already exists"));
    }
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: attempt_key(transaction, &request.conversation_id, &request.attempt_id)?,
            namespace: "generation_attempts".to_owned(),
            logical_key: request.attempt_id.clone(),
            value_json: serde_json::to_vec(&attempt_document)
                .map_err(|_| invalid_input("attempt cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: request.committed_at_ms,
        },
    )?;
    append_attempt_turn_directory(
        database,
        transaction,
        &request.conversation_id,
        &request.turn_id,
        current_attempt_id.as_deref(),
        &attempt_document,
    )?;
    database.entity_put(
        transaction,
        attempt_claim,
        encode_attempt_locator(transaction.owner_user_id(), &request.conversation_id)?,
    )?;
    if request.dispatch_mode == "conversation_executor" {
        database.entity_put(
            transaction,
            dispatchable_index_key(transaction, request.created_at_ms, &request.attempt_id)?,
            dispatchable_index_value(
                transaction.owner_user_id(),
                &request.conversation_id,
                &request.turn_id,
                &request.attempt_id,
            )?,
        )?;
    }
    put_legacy_recovery_index(
        database,
        transaction,
        request.created_at_ms,
        &attempt_document,
        serde_json::to_vec(&projection)
            .map_err(|_| invalid_data("turn projection cannot be encoded"))?
            .len(),
    )?;
    let lane_id = raw_turn
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn lane identity is malformed"))?;
    set_lane_live_attempt(
        database,
        transaction,
        &request.conversation_id,
        lane_id,
        &request.turn_id,
        &request.attempt_id,
        true,
    )?;
    database.entity_put(
        transaction,
        command_key,
        request.attempt_id.as_bytes().to_vec(),
    )?;
    database.entity_put(
        transaction,
        count_key,
        attempt_count
            .checked_add(1)
            .ok_or_else(|| invalid_data("turn attempt count overflow"))?
            .to_le_bytes()
            .to_vec(),
    )?;
    let staged_turn = stage_attempt_turn_transition(
        database,
        transaction,
        &stored,
        AttemptTurnTransition {
            conversation_id: &request.conversation_id,
            turn_id: &request.turn_id,
            attempt_id: &request.attempt_id,
            actor: next_actor,
            kind: next_kind,
            projection,
            updated_at_ms: request.created_at_ms,
            committed_at_ms: request.committed_at_ms,
        },
    )?;
    let revision = if deleted_main_turns == 0 {
        crate::conversation_header::advance_for_turn(
            database,
            transaction,
            &request.conversation_id,
            request.created_at_ms,
            request.committed_at_ms,
            false,
        )?
    } else {
        crate::conversation_header::advance_for_turn_delete(
            database,
            transaction,
            &request.conversation_id,
            deleted_main_turns,
            request.created_at_ms,
            request.committed_at_ms,
        )?
    };
    if let Some((update, staged)) = &submitted_update {
        store_projection_sync_event(
            database,
            transaction,
            update,
            &staged.before,
            &staged.after,
            revision,
            &[],
            &[],
        )?;
    }
    if !deleted_turn_ids.is_empty() {
        store_delete_sync_event(
            database,
            transaction,
            &request.conversation_id,
            &deleted_turn_ids,
            &[],
            revision,
            request.created_at_ms,
        )?;
    }
    let public_attempt = public_attempt(&attempt_document)?;
    append_attempt_event(
        database,
        transaction,
        AttemptEventAppend {
            conversation_id: &request.conversation_id,
            turn_id: &request.turn_id,
            attempt_id: &request.attempt_id,
            projection_revision: current_revision
                .checked_add(1)
                .ok_or_else(|| invalid_data("turn projection revision overflow"))?,
            event_type: "status_changed",
            payload: json!({
                "status": "pending",
                "operation": request.operation,
                "projectionPatch": projection_patch(
                    &staged_turn.before,
                    &staged_turn.after,
                    current_revision,
                )?,
                "turnState": {
                    "turnId": request.turn_id,
                    "status": "pending",
                    "actor": next_actor,
                    "kind": next_kind,
                    "currentAttemptId": request.attempt_id,
                    "settlement": {},
                    "updatedAt": request.created_at_ms,
                },
                "attempts": [public_attempt.clone()],
            }),
            occurred_at_ms: request.created_at_ms,
            publish_conversation_sync: true,
        },
    )?;
    let (public_attempt, turn, revision) = if let Some(dispatch) = &request.attended_dispatch {
        let owner = transaction.owner_user_id();
        let dispatched = attempt_dispatch_worker(
            database,
            transaction,
            &AttemptDispatchWorkerRequest {
                attempt_id: request.attempt_id.clone(),
                automation_agent: None,
                user_id: owner,
                project_assignment: None,
                project_scope_change_id: None,
                cancel_staged_project_assignment: false,
                principal: dispatch.principal.clone(),
                tenant_label: dispatch.tenant_label.clone(),
                priority: 100,
                now_ms: request.committed_at_ms,
            },
        )?;
        let mut dispatched: Value = serde_json::from_slice(&dispatched)
            .map_err(|_| invalid_data("Worker dispatch response cannot be decoded"))?;
        let attempt = dispatched
            .get_mut("attempt")
            .filter(|attempt| attempt.is_object())
            .map(Value::take)
            .ok_or_else(|| invalid_data("Regenerate attempt was not dispatched"))?;
        let turn = get(
            database,
            transaction,
            &request.conversation_id,
            &request.turn_id,
        )?
        .ok_or_else(|| invalid_data("Dispatched regenerate Turn is missing"))?;
        let turn = serde_json::from_slice(&turn)
            .map_err(|_| invalid_data("Dispatched regenerate Turn cannot be decoded"))?;
        let revision =
            crate::conversation_header::revision(database, transaction, &request.conversation_id)?;
        (attempt, turn, revision)
    } else {
        (public_attempt, staged_turn.turn, revision)
    };
    let mut response = Map::from_iter([
        ("turn".to_owned(), turn),
        ("attempt".to_owned(), public_attempt),
        ("conversationRevision".to_owned(), Value::from(revision)),
        ("streamCursor".to_owned(), Value::from(1)),
        ("idempotentReplay".to_owned(), Value::Bool(false)),
        (
            "_needsStart".to_owned(),
            Value::Bool(request.attended_dispatch.is_none()),
        ),
    ]);
    if let Some(submitted) = submitted {
        response.insert("submittedTurn".to_owned(), submitted);
    }
    response.insert(
        "deletedTurnIds".to_owned(),
        Value::Array(deleted_turn_ids.into_iter().map(Value::String).collect()),
    );
    encode_response(&Value::Object(response))
}

pub(crate) fn attempt_claim(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    dispatch_owner_id: &str,
    committed_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let claim_key = global_identity_claim_key(transaction, ATTEMPT_ID_CLAIM_NAMESPACE, attempt_id)?;
    let Some(locator) = database.entity_get(transaction, &claim_key)? else {
        return encode_response(&Value::Bool(false));
    };
    let (key, located_conversation_id) = match decode_attempt_locator(&locator)? {
        AttemptLocator::LegacyOwner(owner_user_id) => {
            if owner_user_id != transaction.owner_user_id() {
                return encode_response(&Value::Bool(false));
            }
            (legacy_attempt_key(transaction, attempt_id)?, None)
        }
        AttemptLocator::Conversation {
            owner_user_id,
            conversation_id,
        } => {
            if owner_user_id != transaction.owner_user_id() {
                return encode_response(&Value::Bool(false));
            }
            if crate::conversation_header::sync_header(database, transaction, &conversation_id)?
                .is_none()
            {
                return encode_response(&Value::Bool(false));
            }
            (
                attempt_key(transaction, &conversation_id, attempt_id)?,
                Some(conversation_id),
            )
        }
    };
    let Some(stored) = database.entity_get(transaction, &key)? else {
        return encode_response(&Value::Bool(false));
    };
    let physical_version = crate::versioned_document::stored_document_version(
        &stored,
        "generation_attempts",
        attempt_id,
    )?;
    let (_, document_json) = crate::versioned_document::materialize_stored_document(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        &stored,
        "generation_attempts",
    )?;
    let mut attempt = serde_json::from_slice::<Value>(&document_json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("attempt document is malformed"))?;
    let conversation_id = attempt
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt conversation identity is malformed"))?;
    if located_conversation_id
        .as_deref()
        .is_some_and(|located| located != conversation_id)
    {
        return Err(invalid_data(
            "attempt locator conversation identity differs",
        ));
    }
    if located_conversation_id.is_none()
        && !attempt_conversation_is_active(database, transaction, conversation_id, true)?
    {
        return encode_response(&Value::Bool(false));
    }
    if located_conversation_id.is_some() {
        let turn_id = attempt
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt turn identity is malformed"))?;
        if database
            .entity_get(
                transaction,
                &turn_key(transaction, conversation_id, turn_id)?,
            )?
            .is_none()
        {
            return encode_response(&Value::Bool(false));
        }
    }
    let status = attempt
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt status is malformed"))?;
    let queue_state = match attempt
        .get("_queueState")
        .or_else(|| attempt.get("queueState"))
    {
        None => "",
        Some(Value::String(value)) => value,
        Some(_) => return Err(invalid_data("attempt queue state is malformed")),
    };
    if status != "pending" || !queue_state.is_empty() {
        return encode_response(&Value::Bool(false));
    }
    let legacy_claim = format!("@dispatching:{attempt_id}");
    let dispatch_claim = if dispatch_owner_id.is_empty() {
        legacy_claim.clone()
    } else {
        format!("{legacy_claim}:{dispatch_owner_id}")
    };
    let existing_task_id = attempt
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt task identity is malformed"))?;
    if existing_task_id == dispatch_claim {
        return encode_response(&Value::Bool(!dispatch_owner_id.is_empty()));
    }
    if !existing_task_id.is_empty() {
        return encode_response(&Value::Bool(false));
    }
    let previous_attempt = attempt.clone();
    attempt.insert("taskId".to_owned(), Value::String(dispatch_claim));
    dispatchable_index::update(database, transaction, &previous_attempt, Some(&attempt))?;
    update_attempt_timing_indexes(database, transaction, &previous_attempt, &attempt)?;
    update_attempt_turn_directory(database, transaction, &attempt)?;
    update_recovery_index(database, transaction, &previous_attempt, &attempt)?;
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key,
            namespace: "generation_attempts".to_owned(),
            logical_key: attempt_id.to_owned(),
            value_json: serde_json::to_vec(&Value::Object(attempt))
                .map_err(|_| invalid_data("attempt cannot be encoded"))?,
            expected_version: Some(physical_version),
            updated_at_ms: committed_at_ms,
        },
    )?;
    encode_response(&Value::Bool(true))
}

pub(crate) fn attempt_bind(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    task_id: &str,
    dispatch_owner_id: &str,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let Some(loaded) = load_attempt_for_update(database, transaction, attempt_id)? else {
        return encode_response(&Value::Null);
    };
    let status = loaded
        .document
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt status is malformed"))?
        .to_owned();
    if !matches!(status.as_str(), "pending" | "running") {
        return encode_response(&Value::Null);
    }
    let Some(turn) = load_current_turn_for_attempt(
        database,
        transaction,
        attempt_id,
        &loaded.document,
        &loaded.conversation_id,
    )?
    else {
        return encode_response(&Value::Null);
    };
    let existing_task_id = loaded
        .document
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt task identity is malformed"))?;
    let legacy_claim = format!("@dispatching:{attempt_id}");
    let dispatch_claim = if dispatch_owner_id.is_empty() {
        legacy_claim.clone()
    } else {
        format!("{legacy_claim}:{dispatch_owner_id}")
    };
    if !existing_task_id.is_empty()
        && existing_task_id != legacy_claim
        && existing_task_id != dispatch_claim
        && existing_task_id != task_id
    {
        return Err(conflict("generation attempt is already bound to a task"));
    }
    if existing_task_id == task_id {
        return encode_response(&public_attempt(&loaded.document)?);
    }
    let mut attempt = loaded.document.clone();
    attempt.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    store_attempt_document(database, transaction, attempt_id, &loaded, &attempt, now_ms)?;
    if status == "pending" {
        let (turn_id, projection, previous_revision, next_revision) =
            update_attempt_turn_lifecycle(
                database,
                transaction,
                &turn,
                &loaded.conversation_id,
                None,
                now_ms,
                now_ms,
            )?;
        crate::conversation_header::advance_for_turn(
            database,
            transaction,
            &loaded.conversation_id,
            now_ms,
            now_ms,
            false,
        )?;
        append_attempt_event(
            database,
            transaction,
            AttemptEventAppend {
                conversation_id: &loaded.conversation_id,
                turn_id: &turn_id,
                attempt_id,
                projection_revision: next_revision,
                event_type: "status_changed",
                payload: json!({
                "status": "pending",
                "dispatchState": "queued",
                "attempts": [public_attempt(&attempt)?],
                "projectionPatch": projection_patch(
                    &projection,
                    &projection,
                    previous_revision,
                )?
                }),
                occurred_at_ms: now_ms,
                publish_conversation_sync: true,
            },
        )?;
    }
    encode_response(&public_attempt(&attempt)?)
}

#[cfg(test)]
pub(crate) fn attempt_start(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    task_id: &str,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    attempt_start_with_automation(
        database,
        transaction,
        attempt_id,
        task_id,
        now_ms,
        None,
        false,
        None,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn attempt_start_with_automation(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    task_id: &str,
    now_ms: u64,
    automation_context: Option<&crate::automation_events::TaskStartedContext>,
    native_automation_event: bool,
    worker_claim: Option<&crate::worker_job::PublicationClaim>,
    worker_process: Option<&Value>,
    project_segmented_grants: bool,
) -> io::Result<Vec<u8>> {
    let Some(loaded) = load_attempt_for_update(database, transaction, attempt_id)? else {
        return encode_response(&Value::Null);
    };
    if loaded.document.get("taskId").and_then(Value::as_str) != Some(task_id) {
        return encode_response(&Value::Null);
    }
    let Some(turn) = load_current_turn_for_attempt(
        database,
        transaction,
        attempt_id,
        &loaded.document,
        &loaded.conversation_id,
    )?
    else {
        return encode_response(&Value::Null);
    };
    let status = loaded
        .document
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt status is malformed"))?;
    crate::worker_job::require_conversation_publication_claim(
        database,
        transaction,
        attempt_id,
        task_id,
        worker_claim,
        false,
        false,
    )?;
    use crate::generated_tofudb_ir::WORKER_EXECUTION_CONFIG_KEY;
    let witness = worker_process
        .map(|process| crate::worker_job::execution_witness(process, worker_claim))
        .transpose()?;
    if status == "running" {
        if witness.as_ref().is_some_and(|witness| {
            loaded
                .document
                .get("_config")
                .and_then(|value| value.get(WORKER_EXECUTION_CONFIG_KEY))
                != Some(witness)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "worker entry identity cannot change after entry",
            ));
        }
        return encode_response(&public_attempt(&loaded.document)?);
    }
    if status != "pending" || turn.document.get("status").and_then(Value::as_str) != Some("pending")
    {
        return encode_response(&Value::Null);
    }
    if worker_claim.is_some()
        && pending_stop_matches(
            database,
            transaction,
            &loaded.conversation_id,
            loaded
                .document
                .get("_config")
                .and_then(|config| config.get("_dispatchRequestStartedAtMs")),
            now_ms,
        )?
    {
        let owner = transaction.owner_user_id();
        crate::worker_job::request_cancel(
            database,
            transaction,
            task_id,
            owner,
            now_ms,
            "attempt_stopped_by_user",
        )?
        .ok_or_else(|| invalid_data("pending Stop lost its worker job"))?;
        return encode_response(&json!({"entryRefused": "conversation_stop"}));
    }
    let mut attempt = loaded.document.clone();
    let project_reservation = if attempt
        .get("_config")
        .and_then(|config| config.get(project_birth::CONSULTATION))
        .is_some_and(Value::is_string)
    {
        if worker_claim.is_none() {
            return Err(conflict(
                "Project model entry requires its durable worker fence",
            ));
        }
        Some(project_birth::reserve_model(
            database,
            transaction,
            &attempt,
            &loaded.conversation_id,
            task_id,
            now_ms,
            project_segmented_grants,
        )?)
    } else {
        None
    };
    if let Some(witness) = witness {
        let config = attempt
            .get_mut("_config")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| invalid_data("attempt execution configuration is malformed"))?;
        config.insert(WORKER_EXECUTION_CONFIG_KEY.to_owned(), witness);
    }
    attempt.insert("status".to_owned(), Value::String("running".to_owned()));
    if attempt.get("startedAt").is_none_or(Value::is_null) {
        attempt.insert("startedAt".to_owned(), Value::from(now_ms));
    }
    store_attempt_document(database, transaction, attempt_id, &loaded, &attempt, now_ms)?;
    let (turn_id, projection, previous_revision, next_revision) = update_attempt_turn_lifecycle(
        database,
        transaction,
        &turn,
        &loaded.conversation_id,
        Some("running"),
        now_ms,
        now_ms,
    )?;
    crate::conversation_header::advance_for_turn(
        database,
        transaction,
        &loaded.conversation_id,
        now_ms,
        now_ms,
        false,
    )?;
    append_attempt_event(
        database,
        transaction,
        AttemptEventAppend {
            conversation_id: &loaded.conversation_id,
            turn_id: &turn_id,
            attempt_id,
            projection_revision: next_revision,
            event_type: "status_changed",
            payload: json!({
            "status": "running",
            "dispatchState": "running",
            "attempts": [public_attempt(&attempt)?],
            "projectionPatch": projection_patch(
                &projection,
                &projection,
                previous_revision,
            )?
            }),
            occurred_at_ms: now_ms,
            publish_conversation_sync: true,
        },
    )?;
    let derived_context = if native_automation_event
        && worker_claim.is_some()
        && loaded.document["operation"] == "generate"
        && project_reservation.is_none()
    {
        crate::automation_events::owned_human_task_start(
            database,
            transaction,
            task_id,
            &loaded.conversation_id,
            turn.document.get("parentTurnId").and_then(Value::as_str),
        )?
    } else {
        None
    };
    if let Some(context) = automation_context.or(derived_context.as_ref()) {
        crate::automation_events::enqueue_task_start(
            database,
            transaction,
            context,
            attempt_id,
            task_id,
            &loaded.conversation_id,
            &turn_id,
            attempt["startedAt"]
                .as_u64()
                .ok_or_else(|| invalid_data("missing actual task start"))?,
        )?;
    }
    let mut response = public_attempt(&attempt)?;
    if let Some(reservation) = project_reservation {
        response["projectModelReservation"] = reservation;
    }
    encode_response(&response)
}
