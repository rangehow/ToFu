//! Turn projection submodule.

use std::collections::BTreeMap;
use std::io;

use serde::Serialize;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use tofu_contracts::turn_steer::{ORIGIN_FORWARDED_FIELDS, VALID_ORIGIN_FIELDS as ORIGIN_FIELDS};

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_HEAD_PATCHES;
use crate::generated_tofudb_ir::MAX_TURN_PROJECTION_PATCH_BYTES;
use crate::generated_tofudb_ir::TURN_PROJECTION_HEAD_NAMESPACE;

use super::attempts::json_truthy;
use super::keys_and_indexes::{
    conversation_prefix, entity_key, invalid_data, invalid_input, model_context_revision,
    push_text_key, DOCUMENT_IDENTITY, PROJECTION_HEAD_DOCUMENT_IDENTITY,
};
use super::{agent_machine_tokens, execution_frame, projection_residency, text_tail};

pub(super) struct StagedProjectionUpdate {
    pub(super) turn: Value,
    pub(super) before: Map<String, Value>,
    pub(super) after: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProjectionUpdateMode {
    TypedSettledEdit,
    InternalSettledMutation,
    FencedLiveSteer,
}

pub(super) struct LoadedAttemptForUpdate {
    pub(super) key: EntityKey,
    pub(super) physical_version: u64,
    pub(super) document: Map<String, Value>,
    pub(super) conversation_id: String,
}

pub(super) struct LoadedTurnForAttempt {
    pub(super) key: EntityKey,
    pub(super) physical_version: u64,
    pub(super) document: Map<String, Value>,
    pub(super) projection_head: Option<ProjectionHeadDescriptor>,
    pub(super) verified_stable_segments: Option<execution_frame::VerifiedStableSegments>,
    /// Exact encoded length of `document["projection"]`, known only when
    /// that projection is a reused committed (or adjacent-step) projection.
    pub(super) projection_bytes: Option<usize>,
}

/// The preceding event's owned reconstruction, valid only between adjacent
/// event steps in one IR transaction. The IR owner drops it at every other
/// step and hands the final one to the commit (`publish_with`). Scope and the
/// complete physical header must still match a fresh transactional read
/// before it can be moved.
pub(crate) struct AdjacentEventProjection {
    pub(super) key: EntityKey,
    pub(super) resident: projection_residency::ResidentProjection,
}

impl AdjacentEventProjection {
    /// Retain the last step's projection beyond the transaction that stores it.
    pub(crate) fn publish_with(self, transaction: &mut AuthorityTransaction) {
        transaction.publish_resident_projection(self.key, self.resident);
    }
}

/// The exact projection of this loaded live head, from the preceding step of
/// the same transaction or from the commit that stored this header.
pub(super) fn take_reusable_projection(
    database: &AuthorityDatabase,
    loaded: &LoadedTurnForAttempt,
    preceding: &mut Option<AdjacentEventProjection>,
) -> Option<projection_residency::ResidentProjection> {
    loaded.projection_head.as_ref()?;
    match preceding.take() {
        Some(previous)
            if previous.key == loaded.key && previous.resident.header == loaded.document =>
        {
            Some(previous.resident)
        }
        _ => database
            .resident_projections()
            .take(&loaded.key, &loaded.document),
    }
}

pub(super) fn materialize_event_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    loaded: &mut LoadedTurnForAttempt,
    preceding: &mut Option<AdjacentEventProjection>,
) -> io::Result<()> {
    if let Some(head) = &loaded.projection_head {
        if let Some(reused) = take_reusable_projection(database, loaded, preceding) {
            loaded
                .document
                .insert("projection".into(), Value::Object(reused.projection));
            // Normalization still proves segment semantics for this request;
            // no persisted witness is inferred from the owned buffer.
            loaded.verified_stable_segments = None;
            loaded.projection_bytes = Some(reused.projection_bytes);
        } else {
            loaded.verified_stable_segments =
                materialize_projection_head(database, transaction, &mut loaded.document, head)?;
            loaded.projection_bytes = None;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ProjectionHeadDescriptor {
    pub(super) head_id: String,
    pub(super) attempt_id: String,
    pub(super) base_revision: u64,
    pub(super) patch_count: usize,
    pub(super) patch_bytes: usize,
    pub(super) text_tail: Option<text_tail::TextTail>,
    pub(super) frame_witness: Option<execution_frame::ProjectionWitness>,
}

pub(super) fn projection_head_prefix(
    conversation_id: &str,
    turn_id: &str,
    head_id: &str,
) -> io::Result<Vec<u8>> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, turn_id)?;
    push_text_key(&mut encoded, head_id)?;
    Ok(encoded)
}

pub(super) fn projection_checkpoint_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = projection_head_prefix(conversation_id, turn_id, head_id)?;
    encoded.push(0);
    entity_key(transaction, TURN_PROJECTION_HEAD_NAMESPACE, &encoded)
}

pub(super) fn projection_patch_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head_id: &str,
    target_revision: u64,
) -> io::Result<EntityKey> {
    let mut encoded = projection_head_prefix(conversation_id, turn_id, head_id)?;
    encoded.push(1);
    encoded.extend_from_slice(&target_revision.to_be_bytes());
    entity_key(transaction, TURN_PROJECTION_HEAD_NAMESPACE, &encoded)
}

pub(super) fn projection_head_range(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head_id: &str,
) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_PROJECTION_HEAD_NAMESPACE,
        &projection_head_prefix(conversation_id, turn_id, head_id)?,
    )
}

pub(super) fn projection_head_id(attempt_id: &str, base_revision: u64) -> String {
    let mut digest = Sha256::new();
    digest.update(b"tofu.turn-projection-head/v1\0");
    digest.update(attempt_id.as_bytes());
    digest.update([0]);
    digest.update(base_revision.to_be_bytes());
    format!("{:x}", digest.finalize())
}

pub(super) fn projection_head_from_document(
    document: &Map<String, Value>,
) -> io::Result<Option<ProjectionHeadDescriptor>> {
    let Some(raw) = document.get("_projectionHead") else {
        return Ok(None);
    };
    let raw = raw
        .as_object()
        .ok_or_else(|| invalid_data("Turn projection head is malformed"))?;
    let head_id = raw
        .get("headId")
        .and_then(Value::as_str)
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| invalid_data("Turn projection head identity is malformed"))?
        .to_owned();
    let attempt_id = raw
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= 128)
        .ok_or_else(|| invalid_data("Turn projection head attempt is malformed"))?
        .to_owned();
    let base_revision = raw
        .get("baseRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Turn projection head revision is malformed"))?;
    let patch_count = raw
        .get("patchCount")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value <= MAX_TURN_PROJECTION_HEAD_PATCHES)
        .ok_or_else(|| invalid_data("Turn projection head count is malformed"))?;
    let patch_bytes = raw
        .get("patchBytes")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value <= MAX_TURN_PROJECTION_PATCH_BYTES)
        .ok_or_else(|| invalid_data("Turn projection head bytes are malformed"))?;
    let text_tail = raw
        .get("textTail")
        .map(text_tail::TextTail::decode)
        .transpose()?;
    let frame_witness = match raw.get("frameWitness") {
        Some(raw) => execution_frame::ProjectionWitness::decode(
            raw,
            document
                .get("projectionRevision")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid_data("Turn frame revision is malformed"))?,
        )?,
        None => None,
    };
    if frame_witness.is_some() && text_tail.is_some() {
        return Err(invalid_data("Turn frame witness cannot cross a text tail"));
    }
    let expected_revision = base_revision
        .checked_add(patch_count as u64)
        .and_then(|value| value.checked_add(text_tail.as_ref().map_or(0, |tail| tail.revisions)));
    if (patch_count == 0) != (patch_bytes == 0)
        || !matches!(
            document.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        )
        || document.get("currentAttemptId").and_then(Value::as_str) != Some(&attempt_id)
        || document.get("projectionRevision").and_then(Value::as_u64) != expected_revision
        || document
            .get("projection")
            .and_then(Value::as_object)
            .is_none_or(|projection| !projection.is_empty())
    {
        return Err(invalid_data("Turn projection head is inconsistent"));
    }
    Ok(Some(ProjectionHeadDescriptor {
        head_id,
        attempt_id,
        base_revision,
        patch_count,
        patch_bytes,
        text_tail,
        frame_witness,
    }))
}

pub(super) fn projection_head_value(head: &ProjectionHeadDescriptor) -> Value {
    let mut value = json!({
        "headId": head.head_id,
        "attemptId": head.attempt_id,
        "baseRevision": head.base_revision,
        "patchCount": head.patch_count,
        "patchBytes": head.patch_bytes,
    });
    if let Some(tail) = &head.text_tail {
        value["textTail"] =
            serde_json::to_value(tail).expect("bounded text descriptor is JSON safe");
    }
    if let Some(witness) = &head.frame_witness {
        value["frameWitness"] =
            serde_json::to_value(witness).expect("bounded frame witness is JSON safe");
    }
    value
}

pub(super) fn store_projection_checkpoint(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head: &ProjectionHeadDescriptor,
    projection: &Map<String, Value>,
    updated_at_ms: u64,
) -> io::Result<()> {
    let value = json!({
        "attemptId": head.attempt_id,
        "revision": head.base_revision,
        "projection": projection,
    });
    crate::versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: projection_checkpoint_key(transaction, conversation_id, turn_id, &head.head_id)?,
            namespace: PROJECTION_HEAD_DOCUMENT_IDENTITY.to_owned(),
            logical_key: format!("{}\u{1f}checkpoint", head.head_id),
            value_json: serde_json::to_vec(&value)
                .map_err(|_| invalid_data("Turn projection checkpoint cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms,
        },
        transaction.owner_user_id(),
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )
    .map(|_| ())
}

pub(super) fn store_projection_head_patch(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head: &ProjectionHeadDescriptor,
    patch: &Map<String, Value>,
    updated_at_ms: u64,
) -> io::Result<()> {
    let target_revision = patch
        .get("targetRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_input("Turn projection patch target is malformed"))?;
    let value = json!({"attemptId": head.attempt_id, "patch": patch});
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: projection_patch_key(
                transaction,
                conversation_id,
                turn_id,
                &head.head_id,
                target_revision,
            )?,
            namespace: PROJECTION_HEAD_DOCUMENT_IDENTITY.to_owned(),
            logical_key: format!("{}\u{1f}{target_revision:020}", head.head_id),
            value_json: serde_json::to_vec(&value)
                .map_err(|_| invalid_data("Turn projection patch cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms,
        },
    )
    .map(|_| ())
}

pub(super) fn retire_projection_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head: Option<&ProjectionHeadDescriptor>,
) -> io::Result<()> {
    if let Some(head) = head {
        let (start, end) =
            projection_head_range(transaction, conversation_id, turn_id, &head.head_id)?;
        database.entity_retire_range(transaction, &start, &end)?;
    }
    Ok(())
}

/// One head's range and its rows, read up to one row past a normal head (one
/// checkpoint, at most 64 patches and its text pages). The scan is the rows'
/// OCC witness: an insertion into the range refuses the commit. `None` rows
/// mean an unexpectedly larger head, which callers retire structurally.
fn scan_projection_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head: &ProjectionHeadDescriptor,
) -> io::Result<(EntityKey, EntityKey, Option<Vec<EntityKey>>)> {
    let (start, end) = projection_head_range(transaction, conversation_id, turn_id, &head.head_id)?;
    let text_pages = head.text_tail.as_ref().map_or(0, |tail| tail.page_count());
    let maximum_rows = MAX_TURN_PROJECTION_HEAD_PATCHES + 1 + text_pages;
    let rows = database.entity_scan(transaction, &start, &end, maximum_rows + 1)?;
    let rows = (rows.len() <= maximum_rows).then(|| rows.into_iter().map(|(key, _)| key).collect());
    Ok((start, end, rows))
}

/// Single-event cleanup only. Bulk recovery keeps structural retirement so
/// hundreds of heads cannot expand past the transaction's point-write budget.
pub(super) fn retire_event_projection_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head: Option<&ProjectionHeadDescriptor>,
) -> io::Result<()> {
    if let Some(head) = head {
        // Structural range retirement drains the authority-wide overlay before
        // committing, coupling each settled Turn to every other conversation's
        // pending work. Exact tombstones keep bounded cleanup in the same
        // ordinary WAL delta; unexpected larger ranges stay structural.
        let (start, end, rows) =
            scan_projection_head(database, transaction, conversation_id, turn_id, head)?;
        match rows {
            Some(rows) => {
                for key in rows {
                    database.entity_delete(transaction, key)?;
                }
            }
            None => database.entity_retire_range(transaction, &start, &end)?,
        }
    }
    Ok(())
}

/// A single-Turn projection update (steer, branch, compaction or mode edit)
/// retires the head it replaces with exact tombstones while they fit the
/// transaction's remaining overlay envelope (`entity_overlay_delta_room`), so
/// the edit stays an overlay commit instead of draining every pending overlay
/// write under the writer. Otherwise it keeps the structural retirement these
/// updates always used.
pub(super) fn retire_updated_projection_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    head: Option<&ProjectionHeadDescriptor>,
) -> io::Result<()> {
    let Some(head) = head else { return Ok(()) };
    let (start, end, rows) =
        scan_projection_head(database, transaction, conversation_id, turn_id, head)?;
    let fitting = rows.filter(|rows| {
        rows.iter()
            .map(|key| crate::entity::overlay_write_bytes(key.encoded().len(), None))
            .sum::<usize>()
            <= database.entity_overlay_delta_room(transaction)
    });
    match fitting {
        Some(rows) => {
            for key in rows {
                database.entity_delete(transaction, key)?;
            }
        }
        None => database.entity_retire_range(transaction, &start, &end)?,
    }
    Ok(())
}

#[cfg(test)]
thread_local! { pub(crate) static HEAD_MATERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub(super) fn materialize_projection_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &mut Map<String, Value>,
    head: &ProjectionHeadDescriptor,
) -> io::Result<Option<execution_frame::VerifiedStableSegments>> {
    #[cfg(test)]
    HEAD_MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
    let _head_timer =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PROJECTION_HEAD_MATERIALIZE);
    let checkpoint_timer =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PROJECTION_HEAD_CHECKPOINT);
    let conversation_id = document
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("Turn projection head conversation is malformed"))?;
    let turn_id = document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("Turn projection head Turn identity is malformed"))?;
    let checkpoint_key =
        projection_checkpoint_key(transaction, conversation_id, turn_id, &head.head_id)?;
    let checkpoint_stored = database
        .entity_get(transaction, &checkpoint_key)?
        .ok_or_else(|| invalid_data("Turn projection checkpoint is missing"))?;
    let (_, checkpoint_value, checkpoint_source_bytes) =
        crate::versioned_document::materialize_stored_document_value_bounded(
            database,
            transaction.tenant_id(),
            transaction.owner_user_id(),
            &checkpoint_stored,
            PROJECTION_HEAD_DOCUMENT_IDENTITY,
            crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
        )?;
    database.note_projection_checkpoint_bytes(checkpoint_source_bytes);
    crate::fsync_stats::note_projection_checkpoint_bytes(checkpoint_source_bytes);
    let Value::Object(mut checkpoint) = checkpoint_value else {
        return Err(invalid_data("Turn projection checkpoint is malformed"));
    };
    if checkpoint.get("attemptId").and_then(Value::as_str) != Some(&head.attempt_id)
        || checkpoint.get("revision").and_then(Value::as_u64) != Some(head.base_revision)
    {
        return Err(invalid_data("Turn projection checkpoint fence differs"));
    }
    let Some(Value::Object(mut projection)) = checkpoint.remove("projection") else {
        return Err(invalid_data(
            "Turn projection checkpoint value is malformed",
        ));
    };
    drop(checkpoint_timer);
    let mut observed_patch_bytes = 0_usize;
    for offset in 1..=head.patch_count {
        let load_timer = crate::fsync_stats::StageTimer::new(
            crate::fsync_stats::STAGE_PROJECTION_HEAD_PATCH_LOAD,
        );
        let target_revision = head
            .base_revision
            .checked_add(offset as u64)
            .ok_or_else(|| invalid_data("Turn projection head revision overflows"))?;
        let patch_key = projection_patch_key(
            transaction,
            conversation_id,
            turn_id,
            &head.head_id,
            target_revision,
        )?;
        let patch_stored = database
            .entity_get(transaction, &patch_key)?
            .ok_or_else(|| invalid_data("Turn projection patch is missing"))?;
        let (_, patch_value, patch_source_bytes) =
            crate::versioned_document::materialize_stored_document_value_bounded(
                database,
                transaction.tenant_id(),
                transaction.owner_user_id(),
                &patch_stored,
                PROJECTION_HEAD_DOCUMENT_IDENTITY,
                crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES,
            )?;
        crate::fsync_stats::note_projection_patch_bytes(patch_source_bytes);
        let Value::Object(envelope) = patch_value else {
            return Err(invalid_data("Turn projection patch envelope is malformed"));
        };
        if envelope.get("attemptId").and_then(Value::as_str) != Some(&head.attempt_id) {
            return Err(invalid_data("Turn projection patch attempt fence differs"));
        }
        let patch = envelope
            .get("patch")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_data("Turn projection patch value is malformed"))?;
        if patch.get("baseRevision").and_then(Value::as_u64) != target_revision.checked_sub(1)
            || patch.get("targetRevision").and_then(Value::as_u64) != Some(target_revision)
        {
            return Err(invalid_data("Turn projection patch revision chain differs"));
        }
        observed_patch_bytes = observed_patch_bytes
            .checked_add(
                serde_json::to_vec(patch)
                    .map_err(|_| invalid_data("Turn projection patch cannot be encoded"))?
                    .len(),
            )
            .filter(|bytes| *bytes <= MAX_TURN_PROJECTION_PATCH_BYTES)
            .ok_or_else(|| invalid_data("Turn projection patch chain exceeds its byte bound"))?;
        drop(load_timer);
        let _apply_timer = crate::fsync_stats::StageTimer::new(
            crate::fsync_stats::STAGE_PROJECTION_HEAD_PATCH_APPLY,
        );
        projection = crate::turn_projection_patch::apply_projection_patch_owned(projection, patch)
            .map_err(|_| invalid_data("Turn projection patch chain is invalid"))?;
        crate::fsync_stats::note_projection_patch_applied();
    }
    if observed_patch_bytes != head.patch_bytes {
        return Err(invalid_data("Turn projection patch byte witness differs"));
    }
    text_tail::materialize(
        database,
        transaction,
        conversation_id,
        turn_id,
        head,
        &mut projection,
    )?;
    let verified_stable_segments = if let Some(witness) = &head.frame_witness {
        witness.verify(
            &projection,
            document
                .get("actor")
                .and_then(Value::as_str)
                .unwrap_or("assistant"),
            document
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running"),
        )?
    } else {
        None
    };
    document.insert("projection".to_owned(), Value::Object(projection));
    document.remove("_projectionHead");
    Ok(verified_stable_segments)
}

pub(super) fn materialize_turn(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    stored: &[u8],
) -> io::Result<Map<String, Value>> {
    materialize_turn_at(database, transaction, None, stored)
}

/// Depth that encloses a projection value inside a stored patch document:
/// envelope, patch, operations array and operation (`turn_projection_patch.rs`).
const STORED_PATCH_VALUE_ENCLOSING_DEPTH: usize = 4;

/// With the Turn's document key, a live head whose committed projection is
/// resident under exactly this stored header reads that projection instead of
/// decoding its checkpoint and patch chain again: the header names the
/// projection revision and head chain that commit produced
/// (`projection_residency::ResidentProjections::peek`). That holds only for a
/// snapshot without staged writes of its own, and only for a projection a
/// parser reproduces from its stored documents; any other read decodes the
/// head, which owns its integrity checks and refusals.
pub(super) fn materialize_turn_at(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: Option<&EntityKey>,
    stored: &[u8],
) -> io::Result<Map<String, Value>> {
    // The bounded scoped reader transfers its single parsed value; Turn
    // reconstruction owns that object and does not rebuild or clone its tree.
    let (_, value, _) = crate::versioned_document::materialize_stored_document_value_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        stored,
        DOCUMENT_IDENTITY,
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let Value::Object(mut document) = value else {
        return Err(invalid_data("turn document is malformed"));
    };
    if let Some(head) = projection_head_from_document(&document)? {
        let resident = key
            .filter(|_| transaction.reads_committed_snapshot())
            .and_then(|key| {
                database
                    .resident_projections()
                    .peek(key, &document, |resident| {
                        crate::response_json::canonical_object_depth(
                            &resident.projection,
                            STORED_PATCH_VALUE_ENCLOSING_DEPTH,
                        )
                        .map(|_| resident.projection.clone())
                    })
            });
        match resident {
            Some(projection) => {
                document.insert("projection".to_owned(), Value::Object(projection));
                document.remove("_projectionHead");
            }
            None => {
                materialize_projection_head(database, transaction, &mut document, &head)?;
            }
        }
    }
    if let Some(projection) = document
        .get_mut("projection")
        .and_then(Value::as_object_mut)
    {
        fold_projection_initiator(projection);
        tofu_contracts::turn_steer::normalize_projection_wire_hygiene(projection);
    }
    Ok(document)
}

pub(super) fn encode_response(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let encoded =
        serde_json::to_vec(value).map_err(|_| invalid_data("turn response cannot be encoded"))?;
    if encoded.len() > crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn response exceeds its bounded streamed payload",
        ));
    }
    Ok(encoded)
}

/// Normalize one settlement map in place: overwrite the derived scalars and
/// fill the defaulted keys without allocating throwaway key strings when the
/// keys are already present (the common settled-turn case). The resulting
/// map is identical to the previous remove/rebuild pass.
fn normalize_settlement_in_place(settlement: &mut Map<String, Value>, status: &str) {
    // Canonical terminal outcomes have static spellings. Preserve the existing
    // owned strings on the common normalized path instead of replacing them.
    let outcome = match settlement.get("outcome").and_then(Value::as_str).unwrap_or(
        if status == "superseded" {
            "interrupted"
        } else {
            status
        },
    ) {
        "completed" => "completed",
        "interrupted" => "interrupted",
        "truncated" => "truncated",
        _ => "failed",
    };
    if settlement.get("outcome").and_then(Value::as_str) != Some(outcome) {
        settlement.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
    }
    if settlement.get("cause").and_then(Value::as_str).is_none() {
        settlement.insert("cause".to_owned(), Value::String("ingested".to_owned()));
    }
    for key in ["providerFinishReason", "error", "streamState"] {
        if !settlement.contains_key(key) {
            settlement.insert(key.to_owned(), Value::Null);
        }
    }
    if !settlement.contains_key("resumeOptions") {
        settlement.insert("resumeOptions".to_owned(), json!([]));
    }
    if !settlement.contains_key("evidence") {
        let cause = settlement
            .get("cause")
            .and_then(Value::as_str)
            .unwrap_or("ingested");
        let evidence = match (outcome, cause) {
            (_, "server_restart" | "conversation_deleted") => "system_recovery",
            ("truncated", _) => "provider_limit",
            ("failed", _) => "generation_error",
            ("completed", "provider_finished") => "legacy_finish",
            _ => "external_authority",
        };
        settlement.insert("evidence".to_owned(), Value::String(evidence.to_owned()));
    }
}

pub(super) fn terminalize_restored_projection(value: &mut Value) {
    const RUNTIME_KEYS: &[&str] = &[
        "_commandPending",
        "_flowRunId",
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
    match value {
        Value::Array(values) => {
            for value in values {
                terminalize_restored_projection(value);
            }
        }
        Value::Object(object) => {
            for key in RUNTIME_KEYS {
                object.remove(*key);
            }
            if let Some(Value::Array(rounds)) = object.get_mut("toolRounds") {
                for round in rounds {
                    if let Some(round) = round.as_object_mut() {
                        let terminal = matches!(
                            round.get("status").and_then(Value::as_str),
                            Some(
                                "abort"
                                    | "aborted"
                                    | "completed"
                                    | "done"
                                    | "error"
                                    | "failed"
                                    | "not-run"
                                    | "not_run"
                                    | "rejected"
                                    | "skipped"
                                    | "succeeded"
                                    | "success"
                                    | "unknown"
                            )
                        );
                        if !terminal {
                            round.insert("status".to_owned(), Value::String("aborted".to_owned()));
                        }
                    }
                }
            }
            if let Some(Value::Object(trace)) = object.get_mut("timingTrace") {
                trace.insert("status".to_owned(), Value::String("aborted".to_owned()));
                trace.insert("running".to_owned(), Value::Bool(false));
            }
            if object.get("type").and_then(Value::as_str) == Some("tool_use") {
                if let Some(Value::Object(result)) = object.get_mut("result") {
                    let terminal = matches!(
                        result.get("status").and_then(Value::as_str),
                        Some(
                            "abort"
                                | "aborted"
                                | "completed"
                                | "done"
                                | "error"
                                | "failed"
                                | "not-run"
                                | "not_run"
                                | "rejected"
                                | "skipped"
                                | "succeeded"
                                | "success"
                                | "unknown"
                        )
                    );
                    if !terminal {
                        result.insert("status".to_owned(), Value::String("aborted".to_owned()));
                    }
                }
            }
            for value in object.values_mut() {
                terminalize_restored_projection(value);
            }
        }
        _ => {}
    }
}

pub(super) fn public_turn(
    mut document: Map<String, Value>,
    current_execution_epoch: u64,
) -> io::Result<Value> {
    let _profile = crate::request_profile::Probe::new(crate::request_profile::TURN_PUBLIC);

    // Match SQL and the full conversation read: a legacy header without a
    // presentation identity uses its own Turn ID, not an execution identity.
    if document
        .get("presentationId")
        .is_none_or(|value| value.as_str() == Some(""))
    {
        if let Some(turn_id) = document.get("turnId").and_then(Value::as_str) {
            document.insert(
                "presentationId".to_owned(),
                Value::String(turn_id.to_owned()),
            );
        }
    }

    if let Some(projection) = document
        .get_mut("projection")
        .and_then(Value::as_object_mut)
    {
        fold_projection_initiator(projection);
        tofu_contracts::turn_steer::normalize_projection_wire_hygiene(projection);
    }
    let context_revision = model_context_revision(&document)?;
    document.remove("_modelContextDisplayOffset");
    if let Some(slot) = document.get_mut("modelContextRevision") {
        *slot = Value::from(context_revision);
    } else {
        document.insert(
            "modelContextRevision".to_owned(),
            Value::from(context_revision),
        );
    }
    let document_epoch = match document.remove("_executionEpoch") {
        None => 0,
        Some(Value::Number(value)) => value
            .as_u64()
            .ok_or_else(|| invalid_data("turn execution epoch is malformed"))?,
        Some(_) => return Err(invalid_data("turn execution epoch is malformed")),
    };
    if document_epoch != current_execution_epoch {
        document.insert("currentAttemptId".to_owned(), Value::Null);
        document.insert("runId".to_owned(), Value::String(String::new()));
        if matches!(
            document.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        ) {
            document.insert("status".to_owned(), Value::String("interrupted".to_owned()));
            document.insert(
                "settlement".to_owned(),
                json!({
                    "outcome": "interrupted",
                    "cause": "conversation_deleted",
                    "resumeOptions": []
                }),
            );
        }
        if let Some(projection) = document.get_mut("projection") {
            terminalize_restored_projection(projection);
        }
    }
    let status = document
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn status is malformed"))?;
    let active = matches!(status, "pending" | "running");
    let terminal = matches!(
        status,
        "completed" | "interrupted" | "truncated" | "failed" | "superseded"
    );
    // Unknown statuses retain their original public spelling, while their
    // missing/invalid terminal settlement still normalizes to failed.
    let default_outcome = match status {
        "completed" => "completed",
        "interrupted" | "superseded" => "interrupted",
        "truncated" => "truncated",
        _ => "failed",
    };
    let settlement = match document.get_mut("settlement") {
        Some(Value::Object(settlement)) => settlement,
        _ => return Err(invalid_data("turn settlement is malformed")),
    };
    if !active {
        normalize_settlement_in_place(settlement, default_outcome);
    }
    let public_status = if terminal {
        match settlement.get("outcome").and_then(Value::as_str) {
            Some("completed") => Some("completed"),
            Some("interrupted") => Some("interrupted"),
            Some("truncated") => Some("truncated"),
            Some("failed") => Some("failed"),
            _ => None,
        }
    } else {
        None
    };
    if let Some(status) = public_status {
        if document.get("status").and_then(Value::as_str) != Some(status) {
            document.insert("status".to_owned(), Value::String(status.to_owned()));
        }
    }
    Ok(Value::Object(document))
}

pub(super) fn visible_flow_kind(kind: &str) -> bool {
    ["flow_", "autopilot_", "endpoint_"]
        .iter()
        .any(|prefix| kind.starts_with(prefix))
}

fn visible_execution_identity(round: &Map<String, Value>) -> (String, String) {
    let text = |primary: &str, legacy: &str| {
        round
            .get(primary)
            .or_else(|| round.get(legacy))
            .and_then(|value| match value {
                Value::String(value) => Some(value.clone()),
                Value::Number(value) => Some(value.to_string()),
                _ => None,
            })
            .map(|value| value.trim().chars().take(256).collect::<String>())
            .filter(|value| !value.starts_with("@dispatching:"))
            .unwrap_or_default()
    };
    (text("attemptId", "_attemptId"), text("taskId", "_taskId"))
}

fn visible_llm_round(round: &Map<String, Value>) -> Option<Value> {
    match round.get("llmRound") {
        Some(Value::Number(value)) if value.as_i64().is_some() => {
            Some(Value::Number(value.clone()))
        }
        Some(Value::String(value)) if !value.trim().is_empty() && value.chars().count() <= 64 => {
            Some(Value::String(value.trim().to_owned()))
        }
        _ => None,
    }
}

fn visible_round_is_synthetic(round: &Map<String, Value>) -> bool {
    [
        "_inboxInject",
        "_peerInject",
        "_userSteerInject",
        "_stallNudge",
        "_programSynthetic",
    ]
    .iter()
    .any(|field| round.get(*field).is_some_and(json_truthy))
}

fn is_superseded_provider_attempt_round(round: &Map<String, Value>) -> bool {
    if round.get("_providerAttemptDiscarded") == Some(&Value::Bool(true)) {
        return true;
    }
    let Some(Value::Array(results)) = round.get("results") else {
        return false;
    };
    let Some(Value::Object(first)) = results.first() else {
        return false;
    };
    if first.get("badge").and_then(Value::as_str) != Some("superseded") {
        return false;
    }
    let has_fetched_chars = first
        .get("fetchedChars")
        .and_then(Value::as_f64)
        .is_some_and(|chars| chars > 0.0);
    let has_real_result = round
        .get("toolContent")
        .is_some_and(|value| !value.is_null())
        || first.get("fetched") == Some(&Value::Bool(true))
        || has_fetched_chars;
    !has_real_result
}

pub(crate) fn visible_tool_segment(round: &Map<String, Value>, position: usize) -> Value {
    // Match the public segment constructor in tasks_pkg/segments/_assemble.
    // Missing/non-string verdicts are omitted, never serialized as status:null.
    // The segment is thin: when the round carries `toolContent`, the body
    // lives only there (the browser's rich-body authority) and readers
    // resolve it by the segment's call identity instead of storing the
    // same payload twice in every stored projection and snapshot.
    let mut result = Map::new();
    if !matches!(round.get("toolContent"), Some(value) if !value.is_null()) {
        result.insert(
            "content".to_owned(),
            round.get("toolContent").cloned().unwrap_or(Value::Null),
        );
    }
    if let Some(Value::String(status)) = round.get("status") {
        if !status.is_empty() {
            result.insert("status".to_owned(), json!(status));
        }
    }
    if let Some(model_content) = round
        .get("toolModelContent")
        .filter(|value| !value.is_null())
    {
        result.insert("modelContent".to_owned(), model_content.clone());
    }
    let call_id = round
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let (attempt_id, task_id) = visible_execution_identity(round);
    let llm_round = visible_llm_round(round);
    let scope = if attempt_id.is_empty() {
        task_id.as_str()
    } else {
        attempt_id.as_str()
    };
    let prefix = if scope.is_empty() {
        String::new()
    } else {
        format!("attempt-{scope}:")
    };
    let suffix = if let Some(llm_round) = &llm_round {
        format!("{prefix}llm-{}", py_string(llm_round))
    } else if let Some(round_number) = round.get("roundNum").filter(|value| !value.is_null()) {
        format!("{prefix}round-{}", py_string(round_number))
    } else {
        format!("{prefix}legacy-{position}")
    };
    let mut segment = Map::from_iter([
        ("type".to_owned(), json!("tool_use")),
        (
            "blockId".to_owned(),
            json!(if call_id.is_empty() {
                format!("tool:{suffix}")
            } else {
                format!("tool:{call_id}")
            }),
        ),
        ("id".to_owned(), json!(call_id)),
        (
            "name".to_owned(),
            round.get("toolName").cloned().unwrap_or_else(|| json!("")),
        ),
        (
            "input".to_owned(),
            round.get("toolArgs").cloned().unwrap_or_else(|| json!("")),
        ),
        ("llmRound".to_owned(), llm_round.unwrap_or(Value::Null)),
        ("result".to_owned(), Value::Object(result)),
    ]);
    // Public JavaScript round indices must be exact, nonnegative integers.
    const MAX_PUBLIC_ROUND_NUMBER: u64 = 9_007_199_254_740_991;
    if let Some(round_number) = round
        .get("roundNum")
        .and_then(Value::as_u64)
        .filter(|number| *number <= MAX_PUBLIC_ROUND_NUMBER)
    {
        segment.insert("roundNum".to_owned(), json!(round_number));
    }
    if !attempt_id.is_empty() {
        segment.insert("attemptId".to_owned(), json!(attempt_id));
    }
    if !task_id.is_empty() {
        segment.insert("taskId".to_owned(), json!(task_id));
    }
    if is_superseded_provider_attempt_round(round) {
        segment.insert("_providerAttemptDiscarded".to_owned(), Value::Bool(true));
    }
    Value::Object(segment)
}

/// Append synthesized `tool_use` segments for rounds the projection's
/// segment list does not cover yet, preserving existing segment order and
/// identities. Terminal settlement runs this so a stable-attested patch
/// indexed against the stored segment list keeps its producer numbering
/// while settled tool blocks still materialize (thin: bodies stay on the
/// rounds). Mirrors the seal repair in [`visible_shape`].
pub(super) fn append_missing_tool_segments(projection: &mut Map<String, Value>) {
    let rounds = projection
        .get("toolRounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if rounds.is_empty() {
        return;
    }
    let covered: std::collections::BTreeSet<String> = projection
        .get("segments")
        .and_then(Value::as_array)
        .map(|segments| {
            segments
                .iter()
                .filter(|segment| segment.get("type").and_then(Value::as_str) == Some("tool_use"))
                .filter_map(|segment| segment.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<Value> = rounds
        .iter()
        .enumerate()
        .filter_map(|(position, round)| {
            let round = round.as_object()?;
            if visible_round_is_synthetic(round) {
                return None;
            }
            let call_id = round.get("toolCallId").and_then(Value::as_str)?;
            if call_id.is_empty() || covered.contains(call_id) {
                return None;
            }
            Some(visible_tool_segment(round, position))
        })
        .collect();
    if !missing.is_empty() {
        let segments = projection
            .entry("segments".to_owned())
            .or_insert_with(|| json!([]));
        if let Some(segments) = segments.as_array_mut() {
            segments.extend(missing);
        }
    }
}

fn visible_stable_segments(projection: &mut Map<String, Value>, actor: &str) {
    let preserved_notes =
        crate::turn_projection_segments::preserved_notes(projection.get("segments"));
    let rounds = projection
        .get("toolRounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut segments = Vec::new();
    let mut previous_batch: Option<(String, String)> = None;
    for (position, value) in rounds.iter().enumerate() {
        let Some(round) = value.as_object() else {
            continue;
        };
        if visible_round_is_synthetic(round) {
            continue;
        }
        let (attempt_id, task_id) = visible_execution_identity(round);
        let scope = if attempt_id.is_empty() {
            task_id
        } else {
            attempt_id
        };
        let batch = (
            scope.clone(),
            visible_llm_round(round)
                .map(|value| value.to_string())
                .unwrap_or_else(|| format!("position-{position}")),
        );
        if previous_batch.as_ref() != Some(&batch) {
            previous_batch = Some(batch.clone());
            let suffix = if let Some(llm_round) = visible_llm_round(round) {
                if scope.is_empty() {
                    format!("llm-{llm_round}")
                } else {
                    format!("attempt-{scope}:llm-{llm_round}")
                }
            } else if let Some(round_number) = round.get("roundNum") {
                if scope.is_empty() {
                    format!("round-{round_number}")
                } else {
                    format!("attempt-{scope}:round-{round_number}")
                }
            } else {
                format!("legacy-{position}")
            };
            for (field, segment_type) in [("thinking", "thinking"), ("assistantContent", "text")] {
                if let Some(text) = round
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    let mut segment = json!({
                        "type": segment_type,
                        "text": text,
                        "blockId": format!("{segment_type}:{suffix}"),
                        "deliverable": false,
                        "llmRound": visible_llm_round(round).unwrap_or(Value::Null)
                    });
                    if !scope.is_empty() {
                        segment["attemptId"] = json!(scope);
                    }
                    segments.push(segment);
                }
            }
        }
        segments.push(visible_tool_segment(round, position));
    }
    let thinking = projection
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !thinking.is_empty() {
        segments.push(json!({
            "type": "thinking", "blockId": "thinking:terminal", "text": thinking,
            "deliverable": false, "terminal": true
        }));
    }
    let content = projection
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !content.is_empty() || actor != "human" {
        segments.push(json!({
            "type": "text", "blockId": "text:terminal", "text": content,
            "deliverable": true, "terminal": true
        }));
    }
    // Completion-only imports may already carry accepted context notes.
    // Preserve them with the same round/attempt ordering as the producer;
    // dropping them here makes an identical terminal replay add new evidence.
    for note in preserved_notes {
        let round = note.get("llmRound").and_then(Value::as_i64);
        let scope = note.get("attemptId").and_then(Value::as_str).unwrap_or("");
        let position = segments
            .iter()
            .position(|segment| {
                segment["terminal"] == true
                    || (round
                        .zip(segment["llmRound"].as_i64())
                        .is_some_and(|(a, b)| b > a)
                        && (scope.is_empty() || segment["attemptId"].as_str() == Some(scope)))
            })
            .unwrap_or(segments.len());
        segments.insert(position, Value::Object(note));
    }
    projection.insert("segments".to_owned(), Value::Array(segments));
    crate::turn_projection_segments::normalize_file_changes(projection);
}

/// Mirror of `lib.agent_core.output_settlement.seal_output_projection` for
/// the visible-sync slice: live blocks own recorded evidence, completion may
/// extend a text/thinking prefix or append new evidence, never replace it.
fn visible_seal_rounds(rounds: &mut Vec<Value>, additions: &[Value]) {
    for source in additions {
        let Some(row) = source.as_object() else {
            continue;
        };
        let call_id = row.get("toolCallId").and_then(Value::as_str).unwrap_or("");
        let matched = if call_id.is_empty() {
            None
        } else {
            let candidates: Vec<usize> = rounds
                .iter()
                .enumerate()
                .filter_map(|(index, existing)| {
                    let existing = existing.as_object()?;
                    (existing.get("toolCallId").and_then(Value::as_str) == Some(call_id))
                        .then_some(index)
                })
                .collect();
            (candidates.len() == 1).then(|| candidates[0])
        };
        match matched {
            None => rounds.push(Value::Object(row.clone())),
            Some(index) => {
                if let Some(existing) = rounds[index].as_object_mut() {
                    for (key, value) in row {
                        existing.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
        }
    }
}

/// Native consumer of the Python-owned token registry, generated with the
/// browser consumer. Normalize machine metadata before sealing; never dedupe
/// prose or change tool/reasoning evidence. No new execution or storage owner.
pub(super) fn strip_agent_machine_tokens(text: &str) -> String {
    static PATTERNS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    static BLANK_LINES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        agent_machine_tokens::MACHINE_TOKEN_PATTERNS
            .iter()
            .map(|(pattern, ignore_case)| {
                regex::RegexBuilder::new(pattern)
                    .case_insensitive(*ignore_case)
                    .build()
                    .expect("generated machine-token pattern must compile")
            })
            .collect()
    });
    let mut out = text.to_owned();
    let mut changed = false;
    for pattern in patterns {
        if pattern.is_match(&out) {
            out = pattern.replace_all(&out, "").into_owned();
            changed = true;
        }
    }
    if !changed {
        return out;
    }
    let blank_lines = BLANK_LINES.get_or_init(|| {
        regex::Regex::new(r"\n{3,}").expect("static blank-lines regex must compile")
    });
    blank_lines
        .replace_all(&out, "\n\n")
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}'))
        .to_owned()
}

fn normalize_virtual_user_live_output(projection: &mut Map<String, Value>) {
    if let Some(content) = projection.get("content").and_then(Value::as_str) {
        let normalized = strip_agent_machine_tokens(content);
        projection.insert("content".to_owned(), json!(normalized));
    }
    if let Some(segments) = projection.get_mut("segments").and_then(Value::as_array_mut) {
        for block in segments {
            if block.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            if let Some(object) = block.as_object_mut() {
                if let Some(text) = object.get("text").and_then(Value::as_str) {
                    let normalized = strip_agent_machine_tokens(text);
                    object.insert("text".to_owned(), json!(normalized));
                }
            }
        }
    }
}

fn visible_seal_projection(
    live: &Map<String, Value>,
    completion: &Map<String, Value>,
) -> Map<String, Value> {
    const OUTPUT_FIELDS: &[&str] = &["content", "thinking", "toolRounds", "segments"];
    let mut result = live.clone();
    for (key, value) in completion {
        if OUTPUT_FIELDS.contains(&key.as_str()) {
            continue;
        }
        match (
            value.as_object(),
            result.get(key).and_then(Value::as_object),
        ) {
            (Some(addition), Some(existing)) => {
                let mut merged = existing.clone();
                for (inner_key, inner_value) in addition {
                    merged.insert(inner_key.clone(), inner_value.clone());
                }
                result.insert(key.clone(), Value::Object(merged));
            }
            _ => {
                result.insert(key.clone(), value.clone());
            }
        }
    }
    let mut segments = result
        .get("segments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Completion segment blocks append by durable identity; text/thinking
    // may extend an already recorded prefix in place.
    for (position, source) in completion
        .get("segments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let Some(block) = source.as_object() else {
            continue;
        };
        let identity = block
            .get("blockId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "{}:completion-block-{position}",
                    block.get("type").and_then(Value::as_str).unwrap_or("")
                )
            });
        let previous = segments.iter_mut().find(|segment| {
            segment.get("blockId").and_then(Value::as_str) == Some(identity.as_str())
        });
        match previous {
            None => {
                let mut block = block.clone();
                block.insert("blockId".to_owned(), json!(identity));
                segments.push(Value::Object(block));
            }
            Some(previous) => {
                let extends = matches!(
                    (block.get("type").and_then(Value::as_str),
                     previous.get("type").and_then(Value::as_str)),
                    (Some(kind), Some(existing)) if kind == existing
                        && matches!(kind, "text" | "thinking")
                ) && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| {
                        text.starts_with(previous.get("text").and_then(Value::as_str).unwrap_or(""))
                    });
                if extends {
                    if let (Some(previous), Some(text)) = (
                        previous.as_object_mut(),
                        block.get("text").and_then(Value::as_str),
                    ) {
                        previous.insert("text".to_owned(), json!(text));
                    }
                }
            }
        }
    }
    let terminal_text = segments
        .iter()
        .rev()
        .find(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && block.get("terminal") == Some(&json!(true))
        })
        .cloned();
    let old_content = live.get("content").and_then(Value::as_str).unwrap_or("");
    let final_content = completion
        .get("content")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            terminal_text
                .as_ref()
                .and_then(|block| block.get("text"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    if !final_content.is_empty() && final_content != old_content {
        let recorded_index = segments.iter().rposition(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && block.get("text").and_then(Value::as_str) == Some(final_content)
        });
        let extends = !old_content.is_empty() && final_content.starts_with(old_content);
        let mut recorded = recorded_index;
        let mut preserved = false;
        for (index, block) in segments.iter_mut().enumerate() {
            if block.get("type").and_then(Value::as_str) != Some("text")
                || block.get("terminal") != Some(&json!(true))
            {
                continue;
            }
            if extends
                && block.get("text").and_then(Value::as_str) == Some(old_content)
                && recorded.is_none()
            {
                if let Some(object) = block.as_object_mut() {
                    object.insert("text".to_owned(), json!(final_content));
                }
                recorded = Some(index);
            }
            if recorded != Some(index) {
                if let Some(object) = block.as_object_mut() {
                    object.remove("terminal");
                    object.insert("deliverable".to_owned(), json!(false));
                }
            }
            preserved = preserved || block.get("text").and_then(Value::as_str) == Some(old_content);
        }
        if !old_content.is_empty()
            && !extends
            && !preserved
            && !segments.iter().any(|block| {
                block.get("type").and_then(Value::as_str) == Some("text")
                    && block.get("text").and_then(Value::as_str) == Some(old_content)
            })
        {
            segments.push(json!({
                "type": "text", "text": old_content, "deliverable": false,
            }));
        }
        if recorded.is_none() {
            let mut suffix = segments.len();
            let used: std::collections::BTreeSet<String> = segments
                .iter()
                .filter_map(|block| {
                    block
                        .get("blockId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            while used.contains(&format!("text:completion-{suffix}")) {
                suffix += 1;
            }
            segments.push(json!({
                "type": "text", "text": final_content,
                "blockId": format!("text:completion-{suffix}"),
                "terminal": true, "deliverable": true,
            }));
            recorded = Some(segments.len() - 1);
        }
        if let Some(index) = recorded {
            if let Some(object) = segments[index].as_object_mut() {
                object.insert("terminal".to_owned(), json!(true));
                object.insert("deliverable".to_owned(), json!(true));
            }
        }
        result.insert("content".to_owned(), json!(final_content));
    } else {
        result
            .entry("content".to_owned())
            .or_insert_with(|| json!(old_content));
    }
    let old_thinking = live.get("thinking").and_then(Value::as_str).unwrap_or("");
    let final_thinking = completion
        .get("thinking")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            segments
                .iter()
                .rev()
                .find(|block| {
                    block.get("type").and_then(Value::as_str) == Some("thinking")
                        && block.get("terminal") == Some(&json!(true))
                })
                .and_then(|block| block.get("text"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    result.insert(
        "thinking".to_owned(),
        json!(if final_thinking.starts_with(old_thinking) {
            final_thinking
        } else {
            old_thinking
        }),
    );
    if !segments.is_empty() {
        result.insert("segments".to_owned(), Value::Array(segments));
    }
    let mut rounds = result
        .get("toolRounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    visible_seal_rounds(
        &mut rounds,
        completion
            .get("toolRounds")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    );
    result.insert("toolRounds".to_owned(), Value::Array(rounds));
    result
}

// Mirror of packages/tofu-front-rs/host/src/routes/conversations_ext VALID_INITIATORS and the origin fields of
// packages/tofu-core-utils/src/turn_projection.rs: an initiator missing here falls back to legacy
// flags and would surface a nonhuman input as human.
const VALID_INITIATORS: &[&str] = &[
    "human",
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];
const ORIGIN_CHANNEL_FIELDS: &[&str] = &["channel", "thread", "eventIds", "title"];
const ORIGIN_BRAIN_FIELDS: &[&str] = &[
    "epicId",
    "epicTitle",
    "originatorConv",
    "originatorTitle",
    "route",
    "method",
    "answered",
];

fn copy_named_fields(source: Option<&Value>, fields: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(Value::Object(source)) = source {
        for field in fields {
            if let Some(item) = source.get(*field) {
                out.insert((*field).to_owned(), item.clone());
            }
        }
    }
    out
}

fn py_or<'a>(first: Option<&'a Value>, second: Option<&'a Value>) -> Option<&'a Value> {
    match first {
        Some(value) if json_truthy(value) => Some(value),
        _ => second,
    }
}

pub(super) fn py_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn visible_origin_legacy_initiator(message: &Map<String, Value>) -> String {
    if let Some(declared) = message.get("_initiator").and_then(Value::as_str) {
        if VALID_INITIATORS.contains(&declared) {
            return declared.to_owned();
        }
    }
    if message.get("_peerMessage").is_some_and(json_truthy) {
        return if message.get("_peerHuman").is_some_and(json_truthy) {
            "operator".to_owned()
        } else {
            "peer".to_owned()
        };
    }
    if message.get("_isVirtualUser").is_some_and(json_truthy)
        || message.get("_autopilotRunId").is_some_and(json_truthy)
    {
        return "autopilot".to_owned();
    }
    if message.get("_proactive").is_some_and(json_truthy) {
        return "proactive".to_owned();
    }
    if message.get("_timer").is_some_and(json_truthy) {
        return "timer".to_owned();
    }
    if message.get("_brainDispatch").is_some_and(json_truthy) {
        return "brain".to_owned();
    }
    if message.get("_swarmAutoContinue").is_some_and(json_truthy) {
        return "swarm".to_owned();
    }
    "human".to_owned()
}

/// Port of the sidecar's `_normalize_origin` (turn_projection_patch): the
/// projection origin block is synthesized from the legacy message flags so a
/// visible phase surfaces its true initiator on both authorities.
pub(super) fn normalize_visible_origin(message: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut origin = copy_named_fields(message.get("origin"), &ORIGIN_FIELDS);
    let mut brain = copy_named_fields(origin.get("brain"), ORIGIN_BRAIN_FIELDS);
    let legacy_brain = copy_named_fields(message.get("_brainEpic"), ORIGIN_BRAIN_FIELDS);
    brain.extend(legacy_brain);
    if !brain.is_empty() {
        origin.insert("brain".to_owned(), Value::Object(brain));
    } else {
        origin.remove("brain");
    }
    let channel = copy_named_fields(origin.get("channel"), ORIGIN_CHANNEL_FIELDS);
    if channel.get("channel").is_some_and(json_truthy)
        && channel.get("thread").is_some_and(json_truthy)
    {
        let channel = channel
            .into_iter()
            .map(|(key, value)| {
                let value = if key == "eventIds" {
                    match value {
                        Value::Array(items) => {
                            Value::Array(items.iter().map(|item| json!(py_string(item))).collect())
                        }
                        _ => json!([]),
                    }
                } else {
                    json!(py_string(&value))
                };
                (key, value)
            })
            .collect();
        origin.insert("channel".to_owned(), Value::Object(channel));
    } else {
        origin.remove("channel");
    }
    // A malformed router forward is not a forward; require_human_turn
    // verifies a kept pointer before it grants any authority.
    let forwarded = copy_named_fields(
        origin.remove("forwardedFrom").as_ref(),
        &ORIGIN_FORWARDED_FIELDS,
    );
    if forwarded
        .values()
        .all(|value| value.as_str().is_some_and(|text| !text.is_empty()))
        && forwarded.contains_key("conversationId")
        && forwarded.contains_key("turnId")
    {
        origin.insert("forwardedFrom".to_owned(), Value::Object(forwarded));
    }
    let initiator = match origin.get("initiator").and_then(Value::as_str) {
        Some(declared) if VALID_INITIATORS.contains(&declared) => declared.to_owned(),
        _ => visible_origin_legacy_initiator(message),
    };
    let has_legacy_origin = [
        "_initiator",
        "_peerMessage",
        "_peerHuman",
        "_fromConv",
        "_brainDispatch",
        "_brainEpic",
        "_isVirtualUser",
        "_autopilotRunId",
        "_proactive",
        "_proactiveTaskId",
        "_timer",
        "_swarmAutoContinue",
        "_boardTaskId",
        "boardTaskId",
    ]
    .into_iter()
    .any(|key| message.get(key).is_some());
    if initiator == "human" && origin.is_empty() && !has_legacy_origin {
        return None;
    }
    let block_id = origin
        .get("blockId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("origin")
        .to_owned();
    origin.insert("blockId".to_owned(), json!(block_id));
    origin.insert("initiator".to_owned(), json!(initiator));
    if let Some(source_conversation_id) =
        py_or(origin.get("sourceConversationId"), message.get("_fromConv"))
    {
        if json_truthy(source_conversation_id) {
            origin.insert(
                "sourceConversationId".to_owned(),
                json!(py_string(source_conversation_id)),
            );
        }
    }
    if let Some(peer_human) = message.get("_peerHuman") {
        origin.insert("peerHuman".to_owned(), json!(json_truthy(peer_human)));
    }
    for (target, legacy) in [
        ("autopilotRunId", "_autopilotRunId"),
        ("boardTaskId", "_boardTaskId"),
        ("scheduledTaskId", "_proactiveTaskId"),
    ] {
        let value = if target == "boardTaskId" {
            py_or(
                py_or(origin.get(target), message.get(legacy)),
                message.get("boardTaskId"),
            )
        } else {
            py_or(origin.get(target), message.get(legacy))
        };
        if let Some(value) = value {
            if json_truthy(value) {
                origin.insert(target.to_owned(), json!(py_string(value)));
            }
        }
    }
    Some(origin)
}

/// Historical producers wrote the initiator at the projection top level, or
/// leaked undeclared fields (such as `sourceTurnId`) inside `origin`, which
/// the sync wire contract rejects (`TurnOrigin` has `additionalProperties: false`).
/// Always sanitize `origin` against `ORIGIN_FIELDS` and fold any legacy top-level
/// `initiator` into `origin` on both write and read so stored turns and live sync
/// events stay contract-compliant.
pub(crate) fn fold_projection_initiator(projection: &mut Map<String, Value>) -> bool {
    let top_initiator = projection.remove("initiator");
    let mut changed = top_initiator.is_some();
    let declared_top = top_initiator
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| VALID_INITIATORS.contains(value));
    if let Some(origin) = projection.get_mut("origin").and_then(Value::as_object_mut) {
        let before_len = origin.len();
        origin.retain(|key, _| ORIGIN_FIELDS.contains(&key.as_str()));
        if origin.len() != before_len {
            changed = true;
        }
        if origin
            .get("blockId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            origin.insert("blockId".to_owned(), Value::String("origin".to_owned()));
            changed = true;
        }
        let has_valid_initiator = origin
            .get("initiator")
            .and_then(Value::as_str)
            .is_some_and(|value| VALID_INITIATORS.contains(&value));
        if !has_valid_initiator {
            if let Some(top) = declared_top {
                origin.insert("initiator".to_owned(), Value::String(top.to_owned()));
                changed = true;
            }
        }
        return changed;
    }
    if projection.get("origin").is_some() {
        projection.remove("origin");
        changed = true;
    }
    if top_initiator.is_none() {
        return changed;
    }
    if let Some(mut origin) = normalize_visible_origin(projection) {
        if origin.get("initiator").and_then(Value::as_str) == Some("human")
            && projection.get("_initiator").is_none()
        {
            if let Some(top) = declared_top.filter(|value| *value != "human") {
                origin.insert("initiator".to_owned(), Value::String(top.to_owned()));
            }
        }
        projection.insert("origin".to_owned(), Value::Object(origin));
    } else if let Some(top) = declared_top {
        projection.insert(
            "origin".to_owned(),
            json!({"blockId": "origin", "initiator": top}),
        );
    }
    true
}

pub(super) fn visible_shape(
    raw: &Map<String, Value>,
    default_kind: &str,
    live_projection: &Map<String, Value>,
    seal_live: bool,
) -> (String, String, Map<String, Value>) {
    let mut message = raw.clone();
    for (legacy, current) in [
        ("_isEndpointPlanner", "_isFlowPlanner"),
        ("_isEndpointReview", "_isFlowReview"),
        ("_epIteration", "_flowIteration"),
        ("_epPlannerIteration", "_flowPlannerIteration"),
        ("_epApproved", "_flowApproved"),
        ("_epNextPhase", "_flowNextPhase"),
        ("_epStateChangingCount", "_flowStateChangingCount"),
    ] {
        if !message.contains_key(current) {
            if let Some(value) = message.get(legacy).cloned() {
                message.insert(current.to_owned(), value);
            }
        }
        message.remove(legacy);
    }
    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
    let (actor, kind) = if message.get("_isVirtualUser").is_some_and(json_truthy) {
        ("virtual_user", "autopilot_virtual_user")
    } else if message.get("_isFlowReview").is_some_and(json_truthy) {
        ("critic", "flow_node")
    } else if message.get("_isFlowPlanner").is_some_and(json_truthy) {
        ("planner", "flow_node")
    } else if message.get("_flowNodeId").is_some_and(json_truthy)
        || message.get("_flowRunId").is_some_and(json_truthy)
    {
        (
            if role == "user" {
                "critic"
            } else {
                "assistant"
            },
            "flow_node",
        )
    } else {
        (
            if role == "user" {
                "critic"
            } else {
                "assistant"
            },
            if default_kind.is_empty() {
                "flow_node"
            } else {
                default_kind
            },
        )
    };
    const PUBLIC_FIELDS: &[&str] = &[
        "content",
        "thinking",
        "toolRounds",
        "segments",
        "usage",
        "usageComplete",
        "apiRounds",
        "cost",
        "lastRoundUsage",
        "model",
        "preset",
        "providerId",
        "routeSnapshot",
        "thinkingDepth",
        "modifiedFiles",
        "modifiedFileList",
        "fileChanges",
        "todoState",
        "waitingOn",
        "fallbackModel",
        "fallbackFrom",
        "fallbackReason",
        "fallbackKind",
        "translatedContent",
        "originalContent",
        "translation",
        "timestamp",
        "images",
        "attachments",
        "videos",
        "pdfTexts",
        "convRefs",
        "replyQuotes",
        "_branchLanes",
        "orchestration",
        "provenance",
        "_inboxInjects",
        "_peerInjects",
        "_userSteerInjects",
        "_stallNudges",
        "origin",
        "contextSnapshot",
        "compaction",
        "imageGeneration",
        "proposedPlan",
        "planExecution",
        "turnIntent",
        "wakeEvent",
        "controlOutcome",
        "usageRecovery",
        "activityTimeline",
        "timingTrace",
        "evidenceLedger",
        "rolledBack",
    ];
    let mut projection = Map::new();
    for field in PUBLIC_FIELDS {
        if let Some(value) = message.get(*field) {
            projection.insert((*field).to_owned(), value.clone());
        }
    }
    if !projection.contains_key("providerId") {
        if let Some(value) = message.get("provider_id") {
            projection.insert("providerId".to_owned(), value.clone());
        }
    }
    if !projection.contains_key("content") {
        projection.insert(
            "content".to_owned(),
            message
                .get("text")
                .cloned()
                .filter(|v| !v.is_null())
                .unwrap_or_else(|| json!("")),
        );
    }
    projection
        .entry("thinking".to_owned())
        .or_insert_with(|| json!(""));
    projection
        .entry("toolRounds".to_owned())
        .or_insert_with(|| json!([]));
    if !projection
        .get("routeSnapshot")
        .is_some_and(Value::is_object)
    {
        let model_id = projection
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(256)
            .collect::<String>();
        let provider_id = projection
            .get("providerId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(256)
            .collect::<String>();
        if !model_id.is_empty() || !provider_id.is_empty() {
            projection.insert(
                "routeSnapshot".to_owned(),
                json!({
                    "contract_version":"tofu.route-snapshot/v2",
                    "legacy":true,
                    "selected_model":null,
                    "provider_scoped_selection":null,
                    "preferred_provider_id":provider_id,
                    "actual_model":if model_id.is_empty() {
                        Value::Null
                    } else {
                        json!({"creator_id":"legacy", "model_id":model_id})
                    },
                    "provider_id":provider_id,
                    "offering_id":"",
                    "deployment_id":"",
                    "connection_id":"",
                    "credential":null,
                    "wire_model_id":model_id,
                    "transitions":[],
                    "degradation_reasons":["legacy_turn_projection"],
                    "recorded_at":0.0
                }),
            );
        }
    }
    if let Some(Value::Array(rounds)) = projection.get_mut("toolRounds") {
        for round in rounds {
            if let Some(round) = round.as_object_mut() {
                if round.get("results").is_some_and(Value::is_null) {
                    round.remove("results");
                }
            }
        }
    }
    // Origin synthesis runs on the normalized message (never on the stored
    // projection), exactly like `normalize_projection_document`; when it
    // yields no block the message's own passthrough stays untouched.
    if let Some(origin) = normalize_visible_origin(&message) {
        projection.insert("origin".to_owned(), Value::Object(origin));
    }
    fold_projection_initiator(&mut projection);
    if seal_live {
        let mut sealed_live = live_projection.clone();
        // Preserve durable block identities on settlement and exact replay.
        if !sealed_live
            .get("segments")
            .and_then(Value::as_array)
            .is_some_and(|segments| !segments.is_empty())
        {
            visible_stable_segments(&mut sealed_live, actor);
        }
        if actor == "virtual_user" {
            normalize_virtual_user_live_output(&mut sealed_live);
        }
        projection = visible_seal_projection(&sealed_live, &projection);
        // Repair only tool blocks the seal left uncovered; never rebuild
        // already-recorded blocks (matches `_append_missing_live_tool_segments`).
        let covered: std::collections::BTreeSet<String> = projection
            .get("segments")
            .and_then(Value::as_array)
            .map(|segments| {
                segments
                    .iter()
                    .filter(|segment| {
                        segment.get("type").and_then(Value::as_str) == Some("tool_use")
                    })
                    .filter_map(|segment| {
                        segment.get("id").and_then(Value::as_str).map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let missing: Vec<Value> = projection
            .get("toolRounds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .filter_map(|(position, round)| {
                let round = round.as_object()?;
                if visible_round_is_synthetic(round) {
                    return None;
                }
                let call_id = round.get("toolCallId").and_then(Value::as_str)?;
                if call_id.is_empty() || covered.contains(call_id) {
                    return None;
                }
                Some(visible_tool_segment(round, position))
            })
            .collect();
        if !missing.is_empty() {
            let segments = projection
                .entry("segments".to_owned())
                .or_insert_with(|| json!([]));
            if let Some(segments) = segments.as_array_mut() {
                segments.extend(missing);
            }
        }
    } else if let (Some(Value::Array(rounds)), Some(Value::Array(live_rounds))) = (
        projection.get_mut("toolRounds"),
        live_projection.get("toolRounds"),
    ) {
        let live_by_id: BTreeMap<String, &Map<String, Value>> = live_rounds
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|round| {
                round
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(|value| (value.to_owned(), round))
            })
            .collect();
        for round in rounds.iter_mut().filter_map(Value::as_object_mut) {
            let Some(live) = round
                .get("toolCallId")
                .and_then(Value::as_str)
                .and_then(|call_id| live_by_id.get(call_id))
            else {
                continue;
            };
            for field in [
                "toolArgs",
                "toolContent",
                "tStart",
                "tEnd",
                "attemptId",
                "taskId",
            ] {
                let missing = matches!(round.get(field), None | Some(Value::Null))
                    || round.get(field).and_then(Value::as_str) == Some("");
                if missing {
                    if let Some(value) = live
                        .get(field)
                        .filter(|value| !matches!(value, Value::Null) && value.as_str() != Some(""))
                    {
                        round.insert(field.to_owned(), value.clone());
                    }
                }
            }
        }
    }
    let mut orchestration = projection
        .get("orchestration")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(value) = message
        .get("_flowIteration")
        .filter(|value| json_truthy(value))
        .or_else(|| {
            message
                .get("_flowPlannerIteration")
                .filter(|value| json_truthy(value))
        })
    {
        orchestration.insert("iteration".to_owned(), value.clone());
    }
    for (target, source) in [
        ("approved", "_flowApproved"),
        ("nextPhase", "_flowNextPhase"),
        ("stuck", "_isStuck"),
        ("flowNodeId", "_flowNodeId"),
        ("flowRunId", "_flowRunId"),
    ] {
        if let Some(value) = message.get(source).filter(|value| !value.is_null()) {
            orchestration.insert(target.to_owned(), value.clone());
        }
    }
    projection.insert("orchestration".to_owned(), Value::Object(orchestration));
    // A sealed projection already carries its recorded segment timeline;
    // only completion-only imports assemble the terminal timeline here.
    if !seal_live {
        visible_stable_segments(&mut projection, actor);
    }
    (actor.to_owned(), kind.to_owned(), projection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_projection_initiator_sanitizes_undeclared_origin_fields_without_top_level_initiator() {
        let mut projection: Map<String, Value> = serde_json::from_value(json!({
            "content": "relay wake notice",
            "origin": {
                "initiator": "peer",
                "sourceTurnId": "relay-task-42",
                "sourceConversationId": "conv-source",
                "unexpectedExtra": true
            }
        }))
        .unwrap();

        assert!(fold_projection_initiator(&mut projection));
        assert_eq!(
            projection.get("origin"),
            Some(&json!({
                "blockId": "origin",
                "initiator": "peer",
                "sourceConversationId": "conv-source"
            }))
        );
        // Second pass on an already-clean origin is a no-op.
        assert!(!fold_projection_initiator(&mut projection));
    }

    #[test]
    fn fold_projection_initiator_sanitizes_origin_and_folds_top_level_initiator() {
        let mut projection: Map<String, Value> = serde_json::from_value(json!({
            "initiator": "operator",
            "origin": {
                "blockId": "origin",
                "sourceTurnId": "relay-task-99"
            }
        }))
        .unwrap();

        assert!(fold_projection_initiator(&mut projection));
        assert!(projection.get("initiator").is_none());
        assert_eq!(
            projection.get("origin"),
            Some(&json!({
                "blockId": "origin",
                "initiator": "operator"
            }))
        );
    }

    #[test]
    fn normalize_visible_origin_preserves_all_canonical_forwarded_fields() {
        let message: Map<String, Value> = serde_json::from_value(json!({
            "origin": {
                "blockId": "origin",
                "initiator": "human",
                "sourceTurnId": "leaked",
                "forwardedFrom": {
                    "conversationId": "conv-1",
                    "turnId": "turn-1",
                    "steerId": "steer-1",
                    "instructionId": "inst-1",
                    "questionId": "q-1",
                    "question": "Run checks?",
                    "excerpt": "abc123",
                    "undeclared": "drop"
                }
            }
        }))
        .unwrap();
        let origin = normalize_visible_origin(&message).expect("normalized origin");
        assert!(!origin.contains_key("sourceTurnId"));
        assert_eq!(
            origin.get("forwardedFrom"),
            Some(&json!({
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "steerId": "steer-1",
                "instructionId": "inst-1",
                "questionId": "q-1",
                "question": "Run checks?",
                "excerpt": "abc123"
            }))
        );
    }
}
