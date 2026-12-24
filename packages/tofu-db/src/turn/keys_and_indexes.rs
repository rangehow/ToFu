//! Turn keys and indexes submodule.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;

use serde::Serialize;
use serde_json::json;
use serde_json::value::RawValue;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::conversation_header::TENANT_GLOBAL_OWNER_ID;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::ATTEMPT_CLAIM_LOCATOR_VERSION;
use crate::generated_tofudb_ir::ATTEMPT_COMMAND_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_DISPATCHABLE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_RETENTION_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_EVENT_SYNC_REFERENCE_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_ID_CLAIM_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_RECOVERY_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_SUPERSEDED_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TIMING_TASK_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TURN_COUNT_NAMESPACE;
use crate::generated_tofudb_ir::ATTEMPT_TURN_DIRECTORY_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_AGE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_EVENT_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::GENERATION_ATTEMPT_NAMESPACE;
use crate::generated_tofudb_ir::MAX_ATTEMPTS_PER_TURN;
use crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_ATTEMPT_TOMBSTONE_BYTES;
use crate::generated_tofudb_ir::MAX_ATTEMPT_TURN_DIRECTORY_BYTES;
use crate::generated_tofudb_ir::MAX_TURN_COMPACTION_METADATA_ROWS;
use crate::generated_tofudb_ir::TURN_ACTIVITY_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_COMPACTION_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_COUNT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_LIVE_ATTEMPT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_METADATA_SUMMARY_NAMESPACE;
use crate::generated_tofudb_ir::TURN_PROJECTION_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::TURN_TOMBSTONE_AGE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_TOMBSTONE_NAMESPACE;
use crate::generated_tofudb_ir::TURN_UPDATED_INDEX_NAMESPACE;

use super::attempts::{load_attempt_for_update, read_attempt_document};
use super::mutations::delete_owned_identity_claim;
use super::projection::{materialize_turn, materialize_turn_at};
use super::reads::tolerant_activity_timestamp;
use super::{
    ledger_ops, model_context, sync_attempt_reference, AppendSettledRequest,
    ProjectionUpdateRequest,
};

pub(super) const DOCUMENT_IDENTITY: &str = "turns";
pub(super) const SYNC_DOCUMENT_IDENTITY: &str = "conversation_sync_events";
pub(super) const ATTEMPT_EVENT_DOCUMENT_IDENTITY: &str = "attempt_events";
pub(super) const PROJECTION_HEAD_DOCUMENT_IDENTITY: &str = "turn_projection_heads";
pub(super) const INDEX_PAGE_ROWS: usize = 1_000;
pub(super) const MAX_LIST_ROWS: usize = 10_000;
pub(super) const MAX_SCAN_PAGES: usize = 11;
pub(super) const MAX_DELTA_ROWS: usize = 2_000;
pub(super) const MAX_DELETE_ROWS: usize = 2_000;
pub(super) const MAX_CLONE_ROWS: usize = 2_000;
pub(crate) const MAX_RELATED_TURNS_PER_ANNOUNCEMENT: usize = 2_000;
pub(crate) const MAX_VISIBLE_TURNS_PER_SYNCHRONIZATION: usize = 2_000;
/// Absolute visible-phase window bound, mirroring the SQL sidecar's
/// `offset + len(messages) > 4096` fence and the executor's
/// `visible_phase_identity` [0, 4096) index domain.
pub(crate) const MAX_VISIBLE_PHASE_INDEX: u64 = 4_096;
pub(super) const MAX_DELETE_BRANCH_LANES: usize = 256;
pub(super) const MAX_TOMBSTONE_PRUNE_ROWS: usize = 256;
pub(super) const SEARCH_PROJECTION_PAGE_BYTES: u64 =
    crate::generated_conversation_search::SOURCE_PAGE_BYTES as u64;
pub(super) const TOMBSTONE_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
pub(super) const DELTA_OVERLAP_MS: u64 = 5_000;
const UPDATED_INDEX_MAGIC: &[u8; 8] = b"TDBTRV01";
const ATTEMPT_LOCATOR_MAGIC: &[u8; 8] = b"TDBATL01";
const ATTEMPT_LOCATOR_FIXED_BYTES: usize = 8 + 4 + 8 + 2;
const ACTIVITY_INDEX_MAGIC: &[u8; 8] = b"TDBACT01";
const TOMBSTONE_ATTEMPTS_MAGIC: &[u8; 8] = b"TDBTSA02";

pub(crate) struct ConversationIdentityRecord {
    pub turn_id: String,
    pub attempt_ids: Vec<String>,
    pub tombstone_deleted_at_ms: Option<u64>,
}

pub(crate) struct CloneTurnSummary {
    pub turn_count: usize,
    pub main_count: u64,
}

pub(super) enum AttemptLocator {
    LegacyOwner(u64),
    Conversation {
        owner_user_id: u64,
        conversation_id: String,
    },
}

pub(super) struct DeleteTurnRow {
    pub(super) lane_id: String,
    pub(super) ordinal: u64,
    pub(super) updated_at_ms: u64,
    pub(super) attempt_id: Option<String>,
}

pub(super) struct CompactTurnMetadata {
    pub(super) turn_id: String,
    pub(super) parent_turn_id: Option<String>,
    pub(super) status: String,
    pub(super) projection_revision: u64,
    pub(super) updated_at_ms: u64,
    pub(super) ordinal: u64,
}

pub(super) fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(super) fn conflict(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message)
}

pub(super) fn not_found(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message)
}

pub(super) fn entity_key(
    transaction: &AuthorityTransaction,
    namespace: &str,
    logical_key: &[u8],
) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        logical_key,
    )
}

pub(super) fn push_text_key(output: &mut Vec<u8>, value: &str) -> io::Result<()> {
    output.extend_from_slice(
        &u16::try_from(value.len())
            .map_err(|_| invalid_input("turn identity exceeds its bound"))?
            .to_be_bytes(),
    );
    output.extend_from_slice(value.as_bytes());
    Ok(())
}

pub(super) fn conversation_prefix(conversation_id: &str) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(2 + conversation_id.len());
    push_text_key(&mut output, conversation_id)?;
    Ok(output)
}

pub(crate) fn conversation_recoverable_ranges(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Vec<(EntityKey, EntityKey)>> {
    let prefix = conversation_prefix(conversation_id)?;
    let mut ranges = [
        TURN_DOCUMENT_NAMESPACE,
        TURN_LANE_INDEX_NAMESPACE,
        TURN_LANE_COMPACTION_INDEX_NAMESPACE,
        TURN_ACTIVITY_INDEX_NAMESPACE,
        TURN_LANE_HEAD_NAMESPACE,
        TURN_LANE_COUNT_NAMESPACE,
        TURN_UPDATED_INDEX_NAMESPACE,
        TURN_TOMBSTONE_NAMESPACE,
        TURN_PROJECTION_HEAD_NAMESPACE,
        TURN_METADATA_SUMMARY_NAMESPACE,
        ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE,
        ATTEMPT_TURN_DIRECTORY_NAMESPACE,
        ATTEMPT_TURN_COUNT_NAMESPACE,
    ]
    .into_iter()
    .map(|namespace| {
        EntityKey::prefix_range(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            namespace,
            &prefix,
        )
    })
    .collect::<io::Result<Vec<_>>>()?;
    let ledger_prefix = ledger_ops::conversation_prefix(conversation_id)?;
    for namespace in ledger_ops::CONVERSATION_SCOPED_NAMESPACES {
        ranges.push(ledger_ops::record_prefix_range(
            transaction,
            namespace,
            &ledger_prefix,
        )?);
    }
    Ok(ranges)
}

pub(crate) fn conversation_executable_ranges(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Vec<(EntityKey, EntityKey)>> {
    let prefix = conversation_prefix(conversation_id)?;
    let mut ranges = [
        GENERATION_ATTEMPT_NAMESPACE,
        ATTEMPT_COMMAND_NAMESPACE,
        CONVERSATION_SYNC_EVENT_NAMESPACE,
        TURN_LANE_LIVE_ATTEMPT_NAMESPACE,
    ]
    .into_iter()
    .map(|namespace| {
        EntityKey::prefix_range(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            namespace,
            &prefix,
        )
    })
    .collect::<io::Result<Vec<_>>>()?;
    ranges.push(entity_key(transaction, CONVERSATION_SYNC_HEAD_NAMESPACE, &prefix)?.exact_range()?);
    Ok(ranges)
}

pub(crate) fn conversation_identity_records(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Vec<ConversationIdentityRecord>> {
    let prefix = conversation_prefix(conversation_id)?;
    let documents = scan_conversation_identity_namespace(
        database,
        transaction,
        TURN_DOCUMENT_NAMESPACE,
        &prefix,
        MAX_DELETE_ROWS,
    )?;
    let mut records = BTreeMap::<String, ConversationIdentityRecord>::new();
    for (document_key, stored) in documents {
        let document = materialize_turn(database, transaction, &stored)?;
        if document.get("conversationId").and_then(Value::as_str) != Some(conversation_id) {
            return Err(invalid_data(
                "conversation purge Turn identity is malformed",
            ));
        }
        let turn_id = document
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_data("conversation purge Turn identity is malformed"))?
            .to_owned();
        let current_attempt_id = document
            .get("currentAttemptId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let attempt_ids = load_attempt_identity_ids(
            database,
            transaction,
            conversation_id,
            &turn_id,
            current_attempt_id.as_deref(),
        )?;
        if document_key != turn_key(transaction, conversation_id, &turn_id)?
            || records
                .insert(
                    turn_id.clone(),
                    ConversationIdentityRecord {
                        turn_id,
                        attempt_ids,
                        tombstone_deleted_at_ms: None,
                    },
                )
                .is_some()
        {
            return Err(invalid_data(
                "conversation purge Turn storage identity is inconsistent",
            ));
        }
    }

    let tombstones = scan_conversation_identity_namespace(
        database,
        transaction,
        TURN_TOMBSTONE_NAMESPACE,
        &prefix,
        MAX_DELETE_ROWS - records.len(),
    )?;
    for (key, attempt_id_bytes) in tombstones {
        let suffix = key
            .key_bytes()
            .get(prefix.len()..)
            .ok_or_else(|| invalid_data("conversation purge tombstone is malformed"))?;
        if suffix.len() < 9 {
            return Err(invalid_data("conversation purge tombstone is malformed"));
        }
        let deleted_at_ms = u64::from_be_bytes(
            suffix[..8]
                .try_into()
                .map_err(|_| invalid_data("conversation purge tombstone is malformed"))?,
        );
        let turn_id = decode_tombstone_turn_id(&key, prefix.len())?;
        let attempt_ids = decode_tombstone_attempt_ids(&attempt_id_bytes)?;
        if records
            .insert(
                turn_id.clone(),
                ConversationIdentityRecord {
                    turn_id,
                    attempt_ids,
                    tombstone_deleted_at_ms: Some(deleted_at_ms),
                },
            )
            .is_some()
        {
            return Err(invalid_data("conversation purge identity is duplicated"));
        }
    }
    Ok(records.into_values().collect())
}

pub(super) fn scan_conversation_identity_namespace(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    prefix: &[u8],
    maximum: usize,
) -> io::Result<Vec<(EntityKey, Vec<u8>)>> {
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        prefix,
    )?;
    let mut rows = Vec::new();
    loop {
        let page_limit = (maximum + 1 - rows.len().min(maximum)).min(INDEX_PAGE_ROWS);
        let page = database.entity_scan(transaction, &start, &end, page_limit)?;
        if rows.len() + page.len() > maximum {
            return Err(crate::resource_exhaustion::domain_bound(
                "conversation identity scan exceeds its bound",
            ));
        }
        if page.len() < page_limit {
            rows.extend(page);
            break;
        }
        let Some((last_key, _)) = page.last() else {
            break;
        };
        start = after_key(last_key, transaction, namespace)?;
        rows.extend(page);
    }
    Ok(rows)
}

pub(crate) fn release_conversation_identity_claims(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    records: &[ConversationIdentityRecord],
) -> io::Result<()> {
    for record in records {
        delete_owned_identity_claim(
            database,
            transaction,
            TURN_ID_CLAIM_NAMESPACE,
            &record.turn_id,
        )?;
        for attempt_id in &record.attempt_ids {
            delete_owned_identity_claim(
                database,
                transaction,
                ATTEMPT_ID_CLAIM_NAMESPACE,
                attempt_id,
            )?;
        }
        if let Some(deleted_at_ms) = record.tombstone_deleted_at_ms {
            database.entity_delete(
                transaction,
                tombstone_age_index_key(
                    transaction,
                    deleted_at_ms,
                    conversation_id,
                    &record.turn_id,
                )?,
            )?;
        }
    }
    Ok(())
}

pub(crate) fn conversation_turn_count(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<u64> {
    let prefix = conversation_prefix(conversation_id)?;
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_HEAD_NAMESPACE,
        &prefix,
    )?;
    let rows = database.entity_scan(transaction, &start, &end, MAX_DELETE_BRANCH_LANES + 1)?;
    if rows.len() > MAX_DELETE_BRANCH_LANES {
        return Err(crate::resource_exhaustion::domain_bound(
            "conversation lane count exceeds 256",
        ));
    }
    rows.into_iter().try_fold(0_u64, |total, (key, value)| {
        let state = decode_lane_state(&value, "turn lane state is malformed")?;
        let count = if let Some(count) = state.count {
            count
        } else {
            // Legacy head-only row: read its historical count key. The key
            // layout is [u16 conversation][u16 lane]; parse the lane segment.
            let key_bytes = key.key_bytes();
            let malformed = |_| invalid_data("turn lane state key is malformed");
            if key_bytes.len() < 2 {
                return Err(malformed(()));
            }
            let conv_len =
                u16::from_be_bytes(key_bytes[..2].try_into().map_err(|_| malformed(()))?) as usize;
            let rest = key_bytes.get(2 + conv_len..).ok_or_else(|| malformed(()))?;
            if rest.len() < 2 {
                return Err(malformed(()));
            }
            let lane_len =
                u16::from_be_bytes(rest[..2].try_into().map_err(|_| malformed(()))?) as usize;
            let lane_bytes = rest.get(2..2 + lane_len).ok_or_else(|| malformed(()))?;
            let lane_id = std::str::from_utf8(lane_bytes).map_err(|_| malformed(()))?;
            decode_u64(
                database.entity_get(
                    transaction,
                    &lane_count_key(transaction, conversation_id, lane_id)?,
                )?,
                "turn lane count is malformed",
            )?
        };
        total
            .checked_add(count)
            .ok_or_else(|| invalid_data("conversation turn count overflow"))
    })
}

pub(super) fn turn_logical_key(conversation_id: &str, turn_id: &str) -> String {
    format!("{conversation_id}\u{1f}{turn_id}")
}

pub(super) fn turn_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, turn_id)?;
    entity_key(transaction, TURN_DOCUMENT_NAMESPACE, &encoded)
}

/// Check persisted human Turn projections under the deleting owner's transaction.
pub(crate) fn has_owned_document_attachment(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    digest: &str,
) -> io::Result<bool> {
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_DOCUMENT_NAMESPACE,
        b"",
    )?;
    loop {
        let page = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
        for (key, raw) in &page {
            let document = materialize_turn_at(database, transaction, Some(key), raw)?;
            if document.get("actor").and_then(Value::as_str) == Some("human")
                && document
                    .get("projection")
                    .and_then(Value::as_object)
                    .is_some_and(|projection| {
                        tofu_contracts::document_attachments::references_document(
                            projection,
                            document_id,
                            digest,
                        )
                    })
            {
                return Ok(true);
            }
        }
        if page.len() < INDEX_PAGE_ROWS {
            return Ok(false);
        }
        start = after_key(
            &page.last().expect("full Turn page").0,
            transaction,
            TURN_DOCUMENT_NAMESPACE,
        )?;
    }
}

/// Cross-authority reads for the exact Swarm lifecycle admission/continue
/// fences (`swarm/lifecycle.rs`). They expose committed Turn/attempt documents
/// for witness checks only and grant no mutation authority.
pub(crate) fn swarm_read_turn_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<Option<Map<String, Value>>> {
    let key = turn_key(transaction, conversation_id, turn_id)?;
    let Some(stored) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    Ok(Some(materialize_turn(database, transaction, &stored)?))
}

pub(crate) fn swarm_read_attempt_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
) -> io::Result<Option<Map<String, Value>>> {
    read_attempt_document(database, transaction, attempt_id)
}

pub(super) fn global_identity_claim_key(
    transaction: &AuthorityTransaction,
    namespace: &str,
    identity: &str,
) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        TENANT_GLOBAL_OWNER_ID,
        namespace,
        identity.as_bytes(),
    )
}

pub(super) fn attempt_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, attempt_id)?;
    entity_key(transaction, GENERATION_ATTEMPT_NAMESPACE, &encoded)
}

pub(super) fn attempt_key_for_owner(
    tenant_id: u64,
    owner_user_id: u64,
    conversation_id: &str,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, attempt_id)?;
    EntityKey::new(
        tenant_id,
        owner_user_id,
        GENERATION_ATTEMPT_NAMESPACE,
        &encoded,
    )
}

pub(super) fn turn_key_for_owner(
    tenant_id: u64,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, turn_id)?;
    EntityKey::new(tenant_id, owner_user_id, TURN_DOCUMENT_NAMESPACE, &encoded)
}

pub(super) fn dispatchable_index_key(
    transaction: &AuthorityTransaction,
    created_at_ms: u64,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(8 + attempt_id.len());
    encoded.extend_from_slice(&created_at_ms.to_be_bytes());
    encoded.extend_from_slice(attempt_id.as_bytes());
    EntityKey::new(
        transaction.tenant_id(),
        TENANT_GLOBAL_OWNER_ID,
        ATTEMPT_DISPATCHABLE_INDEX_NAMESPACE,
        &encoded,
    )
}

pub(super) fn dispatchable_index_value(
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
) -> io::Result<Vec<u8>> {
    serde_json::to_vec(&json!({
        "userId": owner_user_id,
        "conversationId": conversation_id,
        "turnId": turn_id,
        "attemptId": attempt_id,
    }))
    .map_err(|_| invalid_data("attempt dispatchable index cannot be encoded"))
}

pub(super) fn recovery_index_key(
    transaction: &AuthorityTransaction,
    created_at_ms: u64,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(8 + attempt_id.len());
    encoded.extend_from_slice(&created_at_ms.to_be_bytes());
    encoded.extend_from_slice(attempt_id.as_bytes());
    entity_key(transaction, ATTEMPT_RECOVERY_INDEX_NAMESPACE, &encoded)
}

pub(super) fn recovery_index_value(
    attempt: &Map<String, Value>,
    projection_bytes: usize,
) -> io::Result<Vec<u8>> {
    let text = |field: &str| {
        attempt
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("attempt recovery identity is malformed"))
    };
    // Always insert keys in canonical alphabetical order so serialized bytes match
    // pre-`preserve_order` on-disk locators regardless of Cargo feature unification.
    serde_json::to_vec(&json!({
        "attemptId": text("attemptId")?,
        "conversationId": text("conversationId")?,
        "projectionBytes": projection_bytes,
        "taskId": text("taskId")?,
        "turnId": text("turnId")?,
    }))
    .map_err(|_| invalid_data("attempt recovery index cannot be encoded"))
}

pub(super) fn attempt_is_live(attempt: &Map<String, Value>) -> bool {
    matches!(
        attempt.get("status").and_then(Value::as_str),
        Some("pending" | "running")
    )
}

fn worker_owned_attempt(attempt: &Map<String, Value>) -> io::Result<bool> {
    let task_id = attempt
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt recovery task identity is malformed"))?;
    Ok(crate::worker_job::owns_conversation_task(task_id))
}

pub(super) fn put_legacy_recovery_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    created_at_ms: u64,
    attempt: &Map<String, Value>,
    projection_bytes: usize,
) -> io::Result<()> {
    let attempt_id = attempt
        .get("attemptId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt recovery identity is malformed"))?;
    let key = recovery_index_key(transaction, created_at_ms, attempt_id)?;
    if worker_owned_attempt(attempt)? {
        database.entity_delete(transaction, key)
    } else {
        database.entity_put(
            transaction,
            key,
            recovery_index_value(attempt, projection_bytes)?,
        )
    }
}

/// Fenced standalone event appends (`require_attempts_live`) prove inside
/// the append transaction that every listed attempt still exists with a
/// live status — the native half of the SQL sidecar fence in
/// `_records._append_event_row`. A missing attempt fails closed.
pub(crate) fn attempts_all_live(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_ids: &[String],
) -> io::Result<bool> {
    for attempt_id in attempt_ids {
        let Some(loaded) = load_attempt_for_update(database, transaction, attempt_id)? else {
            return Ok(false);
        };
        if !attempt_is_live(&loaded.document) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn update_recovery_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    previous: &Map<String, Value>,
    next: &Map<String, Value>,
) -> io::Result<()> {
    let created_at_ms = previous
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("attempt recovery timestamp is malformed"))?;
    let attempt_id = previous
        .get("attemptId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt recovery identity is malformed"))?;
    let key = recovery_index_key(transaction, created_at_ms, attempt_id)?;
    if worker_owned_attempt(next)? {
        return database.entity_delete(transaction, key);
    }
    if worker_owned_attempt(previous)? {
        return Err(invalid_data(
            "worker attempt cannot enter legacy restart recovery",
        ));
    }
    match (attempt_is_live(previous), attempt_is_live(next)) {
        (true, true) => {
            let existing = database
                .entity_get(transaction, &key)?
                .ok_or_else(|| invalid_data("live attempt recovery index is missing"))?;
            let projection_bytes = serde_json::from_slice::<Value>(&existing)
                .ok()
                .and_then(|value| value.get("projectionBytes").and_then(Value::as_u64))
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| invalid_data("attempt recovery byte evidence is malformed"))?;
            database.entity_put(
                transaction,
                key,
                recovery_index_value(next, projection_bytes)?,
            )
        }
        (true, false) => database.entity_delete(transaction, key),
        (false, true) => Err(invalid_data("terminal attempt cannot become live")),
        (false, false) => Ok(()),
    }
}

fn push_descending_text_key(output: &mut Vec<u8>, value: &str) {
    for byte in value.as_bytes() {
        output.extend_from_slice(&[!byte, 0]);
    }
    output.push(u8::MAX);
}

fn attempt_timing_effective_at(attempt: &Map<String, Value>) -> io::Result<u64> {
    for field in ["settledAt", "startedAt", "createdAt"] {
        match attempt.get(field) {
            Some(Value::Null) | None => {}
            Some(Value::Number(value)) => {
                return value
                    .as_u64()
                    .ok_or_else(|| invalid_data("attempt timing timestamp is malformed"));
            }
            Some(_) => return Err(invalid_data("attempt timing timestamp is malformed")),
        }
    }
    Err(invalid_data("attempt timing timestamp is missing"))
}

fn attempt_timing_task_index_key(
    transaction: &AuthorityTransaction,
    task_id: &str,
    effective_at: u64,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(12 + task_id.len() + attempt_id.len() * 2);
    push_text_key(&mut encoded, task_id)?;
    encoded.extend_from_slice(&(!effective_at).to_be_bytes());
    push_descending_text_key(&mut encoded, attempt_id);
    entity_key(transaction, ATTEMPT_TIMING_TASK_INDEX_NAMESPACE, &encoded)
}

fn attempt_timing_conversation_index_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    created_at: u64,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    encoded.extend_from_slice(&(!created_at).to_be_bytes());
    push_descending_text_key(&mut encoded, attempt_id);
    entity_key(
        transaction,
        ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE,
        &encoded,
    )
}

fn attempt_timing_index_value(attempt: &Map<String, Value>) -> io::Result<Vec<u8>> {
    let text = |field: &str| {
        attempt
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_data("attempt timing index identity is malformed"))
    };
    let created_at = attempt
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("attempt timing creation timestamp is malformed"))?;
    let settled_at = match attempt.get("settledAt") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Number(value)) if value.as_u64().is_some() => Value::Number(value.clone()),
        Some(_) => {
            return Err(invalid_data(
                "attempt timing settlement timestamp is malformed",
            ));
        }
    };
    serde_json::to_vec(&json!({
        "attemptId": text("attemptId")?,
        "conversationId": text("conversationId")?,
        "turnId": text("turnId")?,
        "taskId": text("taskId")?,
        "status": text("status")?,
        "createdAt": created_at,
        "settledAt": settled_at,
        "effectiveAt": attempt_timing_effective_at(attempt)?,
    }))
    .map_err(|_| invalid_data("attempt timing index cannot be encoded"))
}

fn remove_attempt_timing_indexes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt: &Map<String, Value>,
) -> io::Result<()> {
    let Some(task_id) = attempt
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let attempt_id = attempt
        .get("attemptId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt timing identity is malformed"))?;
    let conversation_id = attempt
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt timing conversation identity is malformed"))?;
    let created_at = attempt
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("attempt timing creation timestamp is malformed"))?;
    let effective_at = attempt_timing_effective_at(attempt)?;
    database.entity_delete(
        transaction,
        attempt_timing_task_index_key(transaction, task_id, effective_at, attempt_id)?,
    )?;
    database.entity_delete(
        transaction,
        attempt_timing_conversation_index_key(
            transaction,
            conversation_id,
            created_at,
            attempt_id,
        )?,
    )
}

pub(super) fn put_attempt_timing_indexes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt: &Map<String, Value>,
) -> io::Result<()> {
    let Some(task_id) = attempt
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let attempt_id = attempt
        .get("attemptId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt timing identity is malformed"))?;
    let conversation_id = attempt
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt timing conversation identity is malformed"))?;
    let created_at = attempt
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("attempt timing creation timestamp is malformed"))?;
    let effective_at = attempt_timing_effective_at(attempt)?;
    let value = attempt_timing_index_value(attempt)?;
    database.entity_put(
        transaction,
        attempt_timing_task_index_key(transaction, task_id, effective_at, attempt_id)?,
        value.clone(),
    )?;
    database.entity_put(
        transaction,
        attempt_timing_conversation_index_key(
            transaction,
            conversation_id,
            created_at,
            attempt_id,
        )?,
        value,
    )
}

pub(super) fn update_attempt_timing_indexes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    previous: &Map<String, Value>,
    next: &Map<String, Value>,
) -> io::Result<()> {
    remove_attempt_timing_indexes(database, transaction, previous)?;
    put_attempt_timing_indexes(database, transaction, next)
}

pub(super) fn remove_directory_entry_indexes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    entry: &Map<String, Value>,
) -> io::Result<()> {
    if entry.get("identityOnly").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let attempt_id = directory_entry_text(entry, "attemptId")?;
    let created_at = entry
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("attempt Turn directory timestamp is malformed"))?;
    if entry.get("dispatchMode").and_then(Value::as_str) == Some("conversation_executor") {
        database.entity_delete(
            transaction,
            dispatchable_index_key(transaction, created_at, attempt_id)?,
        )?;
    }
    let effective_at = entry
        .get("effectiveAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("attempt Turn directory timestamp is malformed"))?;
    database.entity_delete(
        transaction,
        attempt_event_retention_index_key(transaction, effective_at, attempt_id)?,
    )?;
    let task_id = directory_entry_text(entry, "taskId")?;
    if task_id.is_empty() {
        return Ok(());
    }
    database.entity_delete(
        transaction,
        attempt_timing_task_index_key(transaction, task_id, effective_at, attempt_id)?,
    )?;
    database.entity_delete(
        transaction,
        attempt_timing_conversation_index_key(
            transaction,
            conversation_id,
            created_at,
            attempt_id,
        )?,
    )
}

pub(super) fn legacy_attempt_key(
    transaction: &AuthorityTransaction,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    entity_key(
        transaction,
        GENERATION_ATTEMPT_NAMESPACE,
        attempt_id.as_bytes(),
    )
}

pub(crate) fn attempt_event_head_key(
    transaction: &AuthorityTransaction,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    entity_key(
        transaction,
        ATTEMPT_EVENT_HEAD_NAMESPACE,
        attempt_id.as_bytes(),
    )
}

pub(crate) fn attempt_event_key(
    transaction: &AuthorityTransaction,
    attempt_id: &str,
    sequence: u64,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(attempt_id.len() + 10);
    push_text_key(&mut encoded, attempt_id)?;
    encoded.extend_from_slice(&sequence.to_be_bytes());
    entity_key(transaction, ATTEMPT_EVENT_NAMESPACE, &encoded)
}

pub(crate) fn attempt_event_prefix(attempt_id: &str) -> io::Result<Vec<u8>> {
    let mut encoded = Vec::with_capacity(attempt_id.len() + 2);
    push_text_key(&mut encoded, attempt_id)?;
    Ok(encoded)
}

pub(crate) fn attempt_event_retention_index_key(
    transaction: &AuthorityTransaction,
    settled_at_ms: u64,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(10 + attempt_id.len());
    encoded.extend_from_slice(&settled_at_ms.to_be_bytes());
    push_text_key(&mut encoded, attempt_id)?;
    entity_key(
        transaction,
        ATTEMPT_EVENT_RETENTION_INDEX_NAMESPACE,
        &encoded,
    )
}

pub(super) fn terminal_attempt_settled_at(attempt: &Map<String, Value>) -> io::Result<Option<u64>> {
    let status = attempt
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt retention status is malformed"))?;
    if matches!(status, "pending" | "running") {
        return Ok(None);
    }
    attempt
        .get("settledAt")
        .and_then(Value::as_u64)
        .map(Some)
        .ok_or_else(|| invalid_data("terminal attempt settlement timestamp is malformed"))
}

pub(crate) fn attempt_event_retention_index_value(
    attempt: &Map<String, Value>,
    next_sequence: u64,
) -> io::Result<Vec<u8>> {
    let text = |field: &str| {
        attempt
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_data("attempt retention identity is malformed"))
    };
    let settled_at_ms = terminal_attempt_settled_at(attempt)?
        .ok_or_else(|| invalid_data("live attempt cannot enter event retention"))?;
    // Always insert keys in canonical alphabetical order so serialized bytes match
    // pre-`preserve_order` on-disk locators regardless of Cargo feature unification.
    serde_json::to_vec(&json!({
        "attemptId": text("attemptId")?,
        "conversationId": text("conversationId")?,
        "nextSequence": next_sequence,
        "settledAt": settled_at_ms,
        "status": text("status")?,
        "turnId": text("turnId")?,
    }))
    .map_err(|_| invalid_data("attempt retention index cannot be encoded"))
}

/// Compare two JSON index locator payloads while tolerating only top-level key
/// reordering across historical builds compiled with vs without
/// `serde_json/preserve_order`. Any field addition, removal, or value difference
/// still fails verification.
pub(super) fn index_locator_json_matches(expected: &[u8], stored: &[u8]) -> bool {
    if expected == stored {
        return true;
    }
    matches!(
        (
            serde_json::from_slice::<Value>(expected),
            serde_json::from_slice::<Value>(stored),
        ),
        (Ok(a), Ok(b)) if a == b
    )
}

pub(super) fn update_attempt_event_retention_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    previous: &Map<String, Value>,
    next: &Map<String, Value>,
) -> io::Result<()> {
    let previous_settled = terminal_attempt_settled_at(previous)?;
    let next_settled = terminal_attempt_settled_at(next)?;
    let previous_attempt_id = previous
        .get("attemptId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt retention identity is malformed"))?;
    let next_attempt_id = next
        .get("attemptId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt retention identity is malformed"))?;
    if previous_attempt_id != next_attempt_id {
        return Err(invalid_data("attempt retention identity changed"));
    }
    if let Some(settled_at_ms) = previous_settled {
        let previous_key =
            attempt_event_retention_index_key(transaction, settled_at_ms, previous_attempt_id)?;
        if next_settled != Some(settled_at_ms) {
            database.entity_delete(transaction, previous_key)?;
        } else if let Some(existing) = database.entity_get(transaction, &previous_key)? {
            let next_sequence = serde_json::from_slice::<Value>(&existing)
                .ok()
                .and_then(|value| value.get("nextSequence").and_then(Value::as_u64))
                .filter(|sequence| *sequence > 0)
                .ok_or_else(|| invalid_data("attempt retention cursor is malformed"))?;
            return database.entity_put(
                transaction,
                previous_key,
                attempt_event_retention_index_value(next, next_sequence)?,
            );
        } else {
            // A missing terminal marker means its stream was already drained.
            return Ok(());
        }
    }
    if let Some(settled_at_ms) = next_settled {
        database.entity_put(
            transaction,
            attempt_event_retention_index_key(transaction, settled_at_ms, next_attempt_id)?,
            attempt_event_retention_index_value(next, 1)?,
        )?;
    }
    Ok(())
}

pub(super) fn attempt_command_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    command_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, command_id)?;
    entity_key(transaction, ATTEMPT_COMMAND_NAMESPACE, &encoded)
}

#[cfg(test)]
pub(crate) fn remove_attempt_command_for_test(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    command_id: &str,
) -> io::Result<()> {
    let key = attempt_command_key(transaction, conversation_id, command_id)?;
    database.entity_delete(transaction, key)
}

pub(super) fn attempt_turn_count_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, turn_id)?;
    entity_key(transaction, ATTEMPT_TURN_COUNT_NAMESPACE, &encoded)
}

pub(super) fn attempt_turn_directory_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, turn_id)?;
    entity_key(transaction, ATTEMPT_TURN_DIRECTORY_NAMESPACE, &encoded)
}

pub(super) fn directory_entry_text<'a>(
    entry: &'a Map<String, Value>,
    field: &str,
) -> io::Result<&'a str> {
    entry
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("attempt Turn directory identity is malformed"))
}

fn attempt_turn_directory_entry(attempt: &Map<String, Value>) -> io::Result<Map<String, Value>> {
    let attempt_id = directory_entry_text(attempt, "attemptId")?;
    let conversation_id = directory_entry_text(attempt, "conversationId")?;
    let turn_id = directory_entry_text(attempt, "turnId")?;
    let task_id = directory_entry_text(attempt, "taskId")?;
    let created_at = attempt
        .get("createdAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("attempt Turn directory timestamp is malformed"))?;
    Ok(Map::from_iter([
        ("attemptId".to_owned(), Value::String(attempt_id.to_owned())),
        (
            "conversationId".to_owned(),
            Value::String(conversation_id.to_owned()),
        ),
        ("turnId".to_owned(), Value::String(turn_id.to_owned())),
        ("taskId".to_owned(), Value::String(task_id.to_owned())),
        ("createdAt".to_owned(), Value::from(created_at)),
        (
            "effectiveAt".to_owned(),
            Value::from(attempt_timing_effective_at(attempt)?),
        ),
        (
            "dispatchMode".to_owned(),
            Value::String(
                attempt
                    .get("_dispatchMode")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
        ),
    ]))
}

pub(super) fn decode_attempt_turn_directory(raw: &[u8]) -> io::Result<Vec<Map<String, Value>>> {
    if raw.len() > MAX_ATTEMPT_TURN_DIRECTORY_BYTES {
        return Err(invalid_data("attempt Turn directory exceeds 64 KiB"));
    }
    let entries = serde_json::from_slice::<Value>(raw)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .ok_or_else(|| invalid_data("attempt Turn directory is malformed"))?;
    if entries.len() > MAX_ATTEMPTS_PER_TURN {
        return Err(invalid_data("attempt Turn directory exceeds 64 entries"));
    }
    let mut seen = BTreeSet::new();
    entries
        .into_iter()
        .map(|entry| {
            let entry = entry
                .as_object()
                .cloned()
                .ok_or_else(|| invalid_data("attempt Turn directory entry is malformed"))?;
            let attempt_id = directory_entry_text(&entry, "attemptId")?;
            if attempt_id.is_empty()
                || attempt_id.chars().count() > 128
                || !seen.insert(attempt_id.to_owned())
                || directory_entry_text(&entry, "conversationId")?.is_empty()
                || directory_entry_text(&entry, "conversationId")?
                    .chars()
                    .count()
                    > 256
                || directory_entry_text(&entry, "turnId")?.is_empty()
                || directory_entry_text(&entry, "turnId")?.chars().count() > 128
                || directory_entry_text(&entry, "taskId")?.chars().count() > 256
                || entry.get("createdAt").and_then(Value::as_u64).is_none()
                || entry.get("effectiveAt").and_then(Value::as_u64).is_none()
                || entry.get("dispatchMode").and_then(Value::as_str).is_none()
            {
                return Err(invalid_data("attempt Turn directory entry is malformed"));
            }
            Ok(entry)
        })
        .collect()
}

pub(super) fn load_attempt_identity_ids(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    legacy_current_attempt_id: Option<&str>,
) -> io::Result<Vec<String>> {
    let stored_count = database.entity_get(
        transaction,
        &attempt_turn_count_key(transaction, conversation_id, turn_id)?,
    )?;
    let expected_count = if stored_count.is_none() && legacy_current_attempt_id.is_some() {
        1
    } else {
        decode_u64(stored_count, "turn attempt count is malformed")?
    };
    let directory_key = attempt_turn_directory_key(transaction, conversation_id, turn_id)?;
    let Some(raw) = database.entity_get(transaction, &directory_key)? else {
        return match (expected_count, legacy_current_attempt_id) {
            (0, None) => Ok(Vec::new()),
            (1, Some(attempt_id)) => Ok(vec![attempt_id.to_owned()]),
            _ => Err(invalid_data("legacy turn attempt directory is incomplete")),
        };
    };
    let entries = decode_attempt_turn_directory(&raw)?;
    if entries.len() as u64 != expected_count
        || entries.iter().any(|entry| {
            directory_entry_text(entry, "conversationId").ok() != Some(conversation_id)
                || directory_entry_text(entry, "turnId").ok() != Some(turn_id)
        })
    {
        return Err(invalid_data("turn attempt directory count is inconsistent"));
    }
    entries
        .into_iter()
        .map(|entry| directory_entry_text(&entry, "attemptId").map(str::to_owned))
        .collect()
}

pub(super) fn load_attempt_turn_directory(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    legacy_current_attempt_id: Option<&str>,
) -> io::Result<Vec<Map<String, Value>>> {
    let key = attempt_turn_directory_key(transaction, conversation_id, turn_id)?;
    let stored_count = database.entity_get(
        transaction,
        &attempt_turn_count_key(transaction, conversation_id, turn_id)?,
    )?;
    let expected_count = if stored_count.is_none() && legacy_current_attempt_id.is_some() {
        1
    } else {
        decode_u64(stored_count, "turn attempt count is malformed")?
    };
    if let Some(raw) = database.entity_get(transaction, &key)? {
        let entries = decode_attempt_turn_directory(&raw)?;
        if entries.len() as u64 != expected_count
            || entries.iter().any(|entry| {
                directory_entry_text(entry, "conversationId").ok() != Some(conversation_id)
                    || directory_entry_text(entry, "turnId").ok() != Some(turn_id)
            })
        {
            return Err(invalid_data("turn attempt directory count is inconsistent"));
        }
        return Ok(entries);
    }
    let Some(attempt_id) = legacy_current_attempt_id else {
        if expected_count != 0 {
            return Err(invalid_data("turn attempt directory is missing"));
        }
        return Ok(Vec::new());
    };
    if expected_count != 1 {
        return Err(invalid_data("legacy turn attempt directory is incomplete"));
    }
    let Some(loaded) = load_attempt_for_update(database, transaction, attempt_id)? else {
        if crate::conversation_header::execution_epoch(database, transaction, conversation_id)? == 0
        {
            return Err(invalid_data("legacy current attempt is missing"));
        }
        return Ok(vec![Map::from_iter([
            ("attemptId".to_owned(), Value::String(attempt_id.to_owned())),
            (
                "conversationId".to_owned(),
                Value::String(conversation_id.to_owned()),
            ),
            ("turnId".to_owned(), Value::String(turn_id.to_owned())),
            ("taskId".to_owned(), Value::String(String::new())),
            ("createdAt".to_owned(), Value::from(0)),
            ("effectiveAt".to_owned(), Value::from(0)),
            ("dispatchMode".to_owned(), Value::String(String::new())),
            ("identityOnly".to_owned(), Value::Bool(true)),
        ])]);
    };
    if loaded.conversation_id != conversation_id
        || loaded.document.get("turnId").and_then(Value::as_str) != Some(turn_id)
    {
        return Err(invalid_data("legacy current attempt target is malformed"));
    }
    Ok(vec![attempt_turn_directory_entry(&loaded.document)?])
}

pub(super) fn store_attempt_turn_directory(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    entries: &[Map<String, Value>],
) -> io::Result<()> {
    if entries.len() > MAX_ATTEMPTS_PER_TURN {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn attempt history exceeds 64 entries",
        ));
    }
    let key = attempt_turn_directory_key(transaction, conversation_id, turn_id)?;
    if entries.is_empty() {
        return database.entity_delete(transaction, key);
    }
    let encoded = serde_json::to_vec(entries)
        .map_err(|_| invalid_data("attempt Turn directory cannot be encoded"))?;
    if encoded.len() > MAX_ATTEMPT_TURN_DIRECTORY_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "attempt Turn directory exceeds 64 KiB",
        ));
    }
    database.entity_put(transaction, key, encoded)
}

pub(super) fn append_attempt_turn_directory(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    legacy_current_attempt_id: Option<&str>,
    attempt: &Map<String, Value>,
) -> io::Result<()> {
    let mut entries = load_attempt_turn_directory(
        database,
        transaction,
        conversation_id,
        turn_id,
        legacy_current_attempt_id,
    )?;
    let next = attempt_turn_directory_entry(attempt)?;
    let attempt_id = directory_entry_text(&next, "attemptId")?;
    if entries
        .iter()
        .any(|entry| directory_entry_text(entry, "attemptId").ok() == Some(attempt_id))
    {
        return Err(invalid_data(
            "attempt Turn directory identity is duplicated",
        ));
    }
    entries.push(next);
    store_attempt_turn_directory(database, transaction, conversation_id, turn_id, &entries)
}

pub(super) fn update_attempt_turn_directory(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt: &Map<String, Value>,
) -> io::Result<()> {
    let conversation_id = directory_entry_text(attempt, "conversationId")?;
    let turn_id = directory_entry_text(attempt, "turnId")?;
    let attempt_id = directory_entry_text(attempt, "attemptId")?;
    let mut entries = load_attempt_turn_directory(
        database,
        transaction,
        conversation_id,
        turn_id,
        Some(attempt_id),
    )?;
    let position = entries
        .iter()
        .position(|entry| directory_entry_text(entry, "attemptId").ok() == Some(attempt_id))
        .ok_or_else(|| invalid_data("attempt Turn directory target is missing"))?;
    entries[position] = attempt_turn_directory_entry(attempt)?;
    store_attempt_turn_directory(database, transaction, conversation_id, turn_id, &entries)
}

pub(super) fn encode_tombstone_attempt_ids(attempt_ids: &[String]) -> io::Result<Vec<u8>> {
    if attempt_ids.len() > MAX_ATTEMPTS_PER_TURN {
        return Err(invalid_data(
            "turn tombstone attempt list exceeds 64 entries",
        ));
    }
    let mut encoded = Vec::with_capacity(10 + attempt_ids.iter().map(String::len).sum::<usize>());
    encoded.extend_from_slice(TOMBSTONE_ATTEMPTS_MAGIC);
    encoded.extend_from_slice(&(attempt_ids.len() as u16).to_le_bytes());
    for attempt_id in attempt_ids {
        push_text_key(&mut encoded, attempt_id)?;
    }
    if encoded.len() > MAX_ATTEMPT_TOMBSTONE_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn tombstone attempt list exceeds 16 KiB",
        ));
    }
    Ok(encoded)
}

pub(super) fn decode_tombstone_attempt_ids(raw: &[u8]) -> io::Result<Vec<String>> {
    if raw.len() > MAX_ATTEMPT_TOMBSTONE_BYTES {
        return Err(invalid_data("turn tombstone attempt list exceeds 16 KiB"));
    }
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if raw.len() < 10 || &raw[..8] != TOMBSTONE_ATTEMPTS_MAGIC {
        return std::str::from_utf8(raw)
            .map(|attempt_id| vec![attempt_id.to_owned()])
            .map_err(|_| invalid_data("legacy tombstone attempt identity is not UTF-8"));
    }
    let count = u16::from_le_bytes(
        raw[8..10]
            .try_into()
            .map_err(|_| invalid_data("turn tombstone attempt list is malformed"))?,
    ) as usize;
    if count > MAX_ATTEMPTS_PER_TURN {
        return Err(invalid_data(
            "turn tombstone attempt list exceeds 64 entries",
        ));
    }
    let mut offset = 10_usize;
    let mut attempt_ids = Vec::with_capacity(count);
    let mut seen = BTreeSet::new();
    for _ in 0..count {
        let length_end = offset
            .checked_add(2)
            .filter(|end| *end <= raw.len())
            .ok_or_else(|| invalid_data("turn tombstone attempt list is malformed"))?;
        let length = u16::from_be_bytes(
            raw[offset..length_end]
                .try_into()
                .map_err(|_| invalid_data("turn tombstone attempt list is malformed"))?,
        ) as usize;
        offset = length_end;
        let value_end = offset
            .checked_add(length)
            .filter(|end| *end <= raw.len())
            .ok_or_else(|| invalid_data("turn tombstone attempt list is malformed"))?;
        let attempt_id = std::str::from_utf8(&raw[offset..value_end])
            .map_err(|_| invalid_data("turn tombstone attempt identity is not UTF-8"))?
            .to_owned();
        if attempt_id.is_empty()
            || attempt_id.chars().count() > 128
            || !seen.insert(attempt_id.clone())
        {
            return Err(invalid_data("turn tombstone attempt identity is malformed"));
        }
        attempt_ids.push(attempt_id);
        offset = value_end;
    }
    if offset != raw.len() {
        return Err(invalid_data(
            "turn tombstone attempt list has trailing bytes",
        ));
    }
    Ok(attempt_ids)
}

pub(crate) fn encode_attempt_locator(
    owner_user_id: u64,
    conversation_id: &str,
) -> io::Result<Vec<u8>> {
    if owner_user_id == 0 || conversation_id.is_empty() {
        return Err(invalid_input("invalid attempt claim locator identity"));
    }
    let conversation_bytes = conversation_id.as_bytes();
    let conversation_length = u16::try_from(conversation_bytes.len())
        .map_err(|_| invalid_input("attempt conversation identity exceeds its bound"))?;
    let mut encoded = Vec::with_capacity(ATTEMPT_LOCATOR_FIXED_BYTES + conversation_bytes.len());
    encoded.extend_from_slice(ATTEMPT_LOCATOR_MAGIC);
    encoded.extend_from_slice(&ATTEMPT_CLAIM_LOCATOR_VERSION.to_le_bytes());
    encoded.extend_from_slice(&owner_user_id.to_be_bytes());
    encoded.extend_from_slice(&conversation_length.to_le_bytes());
    encoded.extend_from_slice(conversation_bytes);
    Ok(encoded)
}

pub(super) fn decode_attempt_locator(encoded: &[u8]) -> io::Result<AttemptLocator> {
    if encoded.len() == 8 {
        let owner_user_id = u64::from_be_bytes(
            encoded
                .try_into()
                .map_err(|_| invalid_data("attempt claim locator is malformed"))?,
        );
        if owner_user_id == 0 {
            return Err(invalid_data("legacy attempt claim owner is invalid"));
        }
        return Ok(AttemptLocator::LegacyOwner(owner_user_id));
    }
    if encoded.len() < ATTEMPT_LOCATOR_FIXED_BYTES || &encoded[..8] != ATTEMPT_LOCATOR_MAGIC {
        return Err(invalid_data("attempt claim locator is malformed"));
    }
    let version = u32::from_le_bytes(
        encoded[8..12]
            .try_into()
            .map_err(|_| invalid_data("attempt claim locator is malformed"))?,
    );
    if version != ATTEMPT_CLAIM_LOCATOR_VERSION {
        return Err(invalid_data("attempt claim locator is malformed"));
    }
    let owner_user_id = u64::from_be_bytes(
        encoded[12..20]
            .try_into()
            .map_err(|_| invalid_data("attempt claim locator is malformed"))?,
    );
    let conversation_length = u16::from_le_bytes(
        encoded[20..22]
            .try_into()
            .map_err(|_| invalid_data("attempt claim locator is malformed"))?,
    ) as usize;
    if owner_user_id == 0 || encoded.len() != ATTEMPT_LOCATOR_FIXED_BYTES + conversation_length {
        return Err(invalid_data("attempt claim locator identity is malformed"));
    }
    let conversation_id = std::str::from_utf8(&encoded[22..])
        .map_err(|_| invalid_data("attempt claim conversation identity is not UTF-8"))?
        .to_owned();
    if conversation_id.is_empty() {
        return Err(invalid_data("attempt claim conversation identity is empty"));
    }
    Ok(AttemptLocator::Conversation {
        owner_user_id,
        conversation_id,
    })
}

pub(super) fn lane_prefix(conversation_id: &str, lane_id: &str) -> io::Result<Vec<u8>> {
    let mut encoded = conversation_prefix(conversation_id)?;
    push_text_key(&mut encoded, lane_id)?;
    Ok(encoded)
}

pub(super) fn lane_index_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    ordinal: u64,
) -> io::Result<EntityKey> {
    let mut encoded = lane_prefix(conversation_id, lane_id)?;
    encoded.extend_from_slice(&ordinal.to_be_bytes());
    entity_key(transaction, TURN_LANE_INDEX_NAMESPACE, &encoded)
}

/// Replace a visible lane entry or insert into its existing order. Every
/// derived transcript page belongs to the old lane contents until this same
/// transaction invalidates it. Fresh tail appends use their separate owner.
pub(super) fn store_changed_lane_turn(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    ordinal: u64,
    stored: Vec<u8>,
) -> io::Result<()> {
    if lane_id == "main" {
        crate::transcript_archive::invalidate_at_ordinal(
            database,
            transaction,
            conversation_id,
            ordinal,
        )?;
    }
    database.entity_put(
        transaction,
        lane_index_key(transaction, conversation_id, lane_id, ordinal)?,
        stored,
    )
}

pub(super) fn lane_compaction_index_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    ordinal: u64,
) -> io::Result<EntityKey> {
    let mut encoded = lane_prefix(conversation_id, lane_id)?;
    encoded.extend_from_slice(&ordinal.to_be_bytes());
    entity_key(transaction, TURN_LANE_COMPACTION_INDEX_NAMESPACE, &encoded)
}

pub(crate) fn model_context_revision(document: &Map<String, Value>) -> io::Result<u64> {
    let revision = document
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Turn projection revision is malformed"))?;
    let offset = match document.get("_modelContextDisplayOffset") {
        None => 0,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid_data("Turn context display offset is malformed"))?,
    };
    revision
        .checked_sub(offset)
        .ok_or_else(|| invalid_data("Turn context display offset exceeds its revision"))
}

pub(super) fn lane_compaction_index_value(document: &Map<String, Value>) -> io::Result<Vec<u8>> {
    let text = |field: &str| {
        document
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("Turn compaction index identity is malformed"))
    };
    let optional_text = |field: &str| match document.get(field) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::String(value)) => Ok(Value::String(value.clone())),
        Some(_) => Err(invalid_data("Turn compaction index identity is malformed")),
    };
    let unsigned = |field: &str| {
        document
            .get(field)
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("Turn compaction index counter is malformed"))
    };
    let mut header = json!({
        "actor": text("actor")?,
        "turnId": text("turnId")?,
        "parentTurnId": optional_text("parentTurnId")?,
        "status": text("status")?,
        "currentAttemptId": optional_text("currentAttemptId")?,
        "projectionRevision": unsigned("projectionRevision")?,
        "updatedAt": unsigned("updatedAt")?,
    });
    // Actor belongs to this existing compact head, not a separately maintained
    // count. Context readers use projectionRevision without a display offset.
    if document.contains_key("_modelContextDisplayOffset") {
        header["modelContextRevision"] = json!(model_context_revision(document)?);
    }
    serde_json::to_vec(&header).map_err(|_| invalid_data("Turn compaction index cannot be encoded"))
}

pub(super) fn put_lane_compaction_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &Map<String, Value>,
) -> io::Result<()> {
    let conversation_id = document
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("Turn conversation identity is malformed"))?;
    let lane_id = document
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("Turn lane identity is malformed"))?;
    let ordinal = document
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Turn ordinal is malformed"))?;
    let key = lane_compaction_index_key(transaction, conversation_id, lane_id, ordinal)?;
    let value = lane_compaction_index_value(document)?;
    model_context::before_header_write(
        database,
        transaction,
        conversation_id,
        lane_id,
        ordinal,
        &key,
        &value,
    )?;
    database.entity_put(transaction, key, value)
}

pub(super) fn scan_lane_compaction_metadata(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<Vec<CompactTurnMetadata>> {
    let prefix = lane_prefix(conversation_id, lane_id)?;
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_COMPACTION_INDEX_NAMESPACE,
        &prefix,
    )?;
    let mut rows = Vec::new();
    while rows.len() <= MAX_TURN_COMPACTION_METADATA_ROWS {
        let limit = (MAX_TURN_COMPACTION_METADATA_ROWS + 1 - rows.len()).min(INDEX_PAGE_ROWS);
        let page = database.entity_scan(transaction, &start, &end, limit)?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        start = after_key(
            &page.last().expect("nonempty compaction metadata page").0,
            transaction,
            TURN_LANE_COMPACTION_INDEX_NAMESPACE,
        )?;
        rows.extend(page);
        if page_len < limit {
            break;
        }
    }
    if rows.len() > MAX_TURN_COMPACTION_METADATA_ROWS {
        return Err(crate::resource_exhaustion::domain_bound(
            "Turn compaction metadata exceeds 100000 rows",
        ));
    }
    let lane_state = read_lane_state(database, transaction, conversation_id, lane_id)?;
    let expected_count = lane_count_of(
        database,
        transaction,
        conversation_id,
        lane_id,
        lane_state.as_ref(),
    )?;
    if expected_count != rows.len() as u64 {
        return Err(invalid_data("Turn compaction metadata count differs"));
    }
    rows.into_iter()
        .map(|(key, encoded)| {
            let value = serde_json::from_slice::<Value>(&encoded)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .ok_or_else(|| invalid_data("Turn compaction metadata is malformed"))?;
            let text = |field: &str| {
                value
                    .get(field)
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_data("Turn compaction metadata identity is malformed"))
            };
            let optional_text = |field: &str| match value.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) => Ok(Some(value.clone())),
                Some(_) => Err(invalid_data(
                    "Turn compaction metadata identity is malformed",
                )),
            };
            let ordinal_offset = prefix.len();
            let ordinal = u64::from_be_bytes(
                key.key_bytes()
                    .get(ordinal_offset..ordinal_offset + 8)
                    .filter(|_| key.key_bytes().len() == ordinal_offset + 8)
                    .ok_or_else(|| invalid_data("Turn compaction metadata key is malformed"))?
                    .try_into()
                    .map_err(|_| invalid_data("Turn compaction metadata key is malformed"))?,
            );
            let metadata = CompactTurnMetadata {
                turn_id: text("turnId")?.to_owned(),
                parent_turn_id: optional_text("parentTurnId")?,
                status: text("status")?.to_owned(),
                projection_revision: value
                    .get("projectionRevision")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("Turn compaction revision is malformed"))?,
                updated_at_ms: value
                    .get("updatedAt")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("Turn compaction timestamp is malformed"))?,
                ordinal,
            };
            if key
                != lane_compaction_index_key(
                    transaction,
                    conversation_id,
                    lane_id,
                    metadata.ordinal,
                )?
            {
                return Err(invalid_data("Turn compaction metadata key differs"));
            }
            Ok(metadata)
        })
        .collect()
}

pub(super) fn validate_lane_compaction_metadata_target(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    metadata: &CompactTurnMetadata,
) -> io::Result<()> {
    let compact_key =
        lane_compaction_index_key(transaction, conversation_id, lane_id, metadata.ordinal)?;
    let indexed = database
        .entity_get(transaction, &compact_key)?
        .ok_or_else(|| invalid_data("Turn compaction metadata target is missing"))?;
    let stored = database
        .entity_get(
            transaction,
            &turn_key(transaction, conversation_id, &metadata.turn_id)?,
        )?
        .ok_or_else(|| invalid_data("Turn compaction target is missing"))?;
    let document = materialize_turn(database, transaction, &stored)?;
    if document.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || document.get("laneId").and_then(Value::as_str) != Some(lane_id)
        || document.get("ordinal").and_then(Value::as_u64) != Some(metadata.ordinal)
        || lane_compaction_index_value(&document)? != indexed
    {
        return Err(invalid_data("Turn compaction metadata target differs"));
    }
    Ok(())
}

pub(super) fn activity_index_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    ordinal: u64,
) -> io::Result<EntityKey> {
    let mut encoded = lane_prefix(conversation_id, "main")?;
    encoded.extend_from_slice(&ordinal.to_be_bytes());
    entity_key(transaction, TURN_ACTIVITY_INDEX_NAMESPACE, &encoded)
}

pub(super) fn encode_activity_index_value(timestamp_ms: i128) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(24);
    encoded.extend_from_slice(ACTIVITY_INDEX_MAGIC);
    encoded.extend_from_slice(&timestamp_ms.to_be_bytes());
    encoded
}

pub(super) fn decode_activity_index_value(encoded: &[u8]) -> io::Result<i128> {
    if encoded.len() != 24 || &encoded[..8] != ACTIVITY_INDEX_MAGIC {
        return Err(invalid_data("Turn activity timestamp index is malformed"));
    }
    Ok(i128::from_be_bytes(encoded[8..].try_into().map_err(
        |_| invalid_data("Turn activity timestamp index is malformed"),
    )?))
}

pub(super) fn effective_activity_timestamp(
    projection_timestamp: Option<&Value>,
    created_at_ms: u64,
) -> i128 {
    let projected = tolerant_activity_timestamp(projection_timestamp);
    if projected == 0 {
        i128::from(created_at_ms)
    } else {
        projected
    }
}

pub(super) fn lane_count_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<EntityKey> {
    entity_key(
        transaction,
        TURN_LANE_COUNT_NAMESPACE,
        &lane_prefix(conversation_id, lane_id)?,
    )
}

pub(super) fn lane_live_attempt_prefix(
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<Vec<u8>> {
    lane_prefix(conversation_id, lane_id)
}

fn lane_live_attempt_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = lane_live_attempt_prefix(conversation_id, lane_id)?;
    push_text_key(&mut encoded, attempt_id)?;
    entity_key(transaction, TURN_LANE_LIVE_ATTEMPT_NAMESPACE, &encoded)
}

pub(crate) fn lane_has_live_attempt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<bool> {
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_LIVE_ATTEMPT_NAMESPACE,
        &lane_live_attempt_prefix(conversation_id, lane_id)?,
    )?;
    Ok(!database
        .entity_scan(transaction, &start, &end, 1)?
        .is_empty())
}

pub(super) fn set_lane_live_attempt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    turn_id: &str,
    attempt_id: &str,
    live: bool,
) -> io::Result<()> {
    let key = lane_live_attempt_key(transaction, conversation_id, lane_id, attempt_id)?;
    if live {
        database.entity_put(transaction, key, turn_id.as_bytes().to_vec())
    } else {
        database.entity_delete(transaction, key)
    }
}

pub(super) fn updated_index_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    updated_at_ms: u64,
    turn_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    encoded.extend_from_slice(&updated_at_ms.to_be_bytes());
    push_text_key(&mut encoded, turn_id)?;
    entity_key(transaction, TURN_UPDATED_INDEX_NAMESPACE, &encoded)
}

pub(super) fn tombstone_index_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    deleted_at_ms: u64,
    turn_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    encoded.extend_from_slice(&deleted_at_ms.to_be_bytes());
    encoded.extend_from_slice(turn_id.as_bytes());
    entity_key(transaction, TURN_TOMBSTONE_NAMESPACE, &encoded)
}

pub(super) fn tombstone_age_index_key(
    transaction: &AuthorityTransaction,
    deleted_at_ms: u64,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(12 + conversation_id.len() + turn_id.len());
    encoded.extend_from_slice(&deleted_at_ms.to_be_bytes());
    push_text_key(&mut encoded, conversation_id)?;
    push_text_key(&mut encoded, turn_id)?;
    entity_key(transaction, TURN_TOMBSTONE_AGE_INDEX_NAMESPACE, &encoded)
}

pub(super) fn attempt_superseded_index_key(
    transaction: &AuthorityTransaction,
    superseded_at_ms: u64,
    conversation_id: &str,
    attempt_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(12 + conversation_id.len() + attempt_id.len());
    encoded.extend_from_slice(&superseded_at_ms.to_be_bytes());
    push_text_key(&mut encoded, conversation_id)?;
    push_text_key(&mut encoded, attempt_id)?;
    entity_key(transaction, ATTEMPT_SUPERSEDED_INDEX_NAMESPACE, &encoded)
}

pub(super) fn decode_superseded_index_key(key: &EntityKey) -> io::Result<(u64, String, String)> {
    let encoded = key.key_bytes();
    if encoded.len() < 12 {
        return Err(invalid_data("attempt superseded index key is malformed"));
    }
    let superseded_at_ms = u64::from_be_bytes(
        encoded[..8]
            .try_into()
            .map_err(|_| invalid_data("attempt superseded index key is malformed"))?,
    );
    let mut offset = 8;
    let read_text = |offset: &mut usize| -> io::Result<String> {
        let length_end = offset
            .checked_add(2)
            .filter(|end| *end <= encoded.len())
            .ok_or_else(|| invalid_data("attempt superseded index key is malformed"))?;
        let length = u16::from_be_bytes(
            encoded[*offset..length_end]
                .try_into()
                .map_err(|_| invalid_data("attempt superseded index key is malformed"))?,
        ) as usize;
        *offset = length_end;
        let value_end = offset
            .checked_add(length)
            .filter(|end| *end <= encoded.len())
            .ok_or_else(|| invalid_data("attempt superseded index key is malformed"))?;
        let value = std::str::from_utf8(&encoded[*offset..value_end])
            .map(str::to_owned)
            .map_err(|_| invalid_data("attempt superseded index identity is not UTF-8"))?;
        *offset = value_end;
        Ok(value)
    };
    let conversation_id = read_text(&mut offset)?;
    let attempt_id = read_text(&mut offset)?;
    if offset != encoded.len() || conversation_id.is_empty() || attempt_id.is_empty() {
        return Err(invalid_data("attempt superseded index key is malformed"));
    }
    Ok((superseded_at_ms, conversation_id, attempt_id))
}

pub(super) fn encode_updated_index_value(
    turn_id: &str,
    projection_revision: u64,
) -> io::Result<Vec<u8>> {
    let mut encoded = Vec::with_capacity(18 + turn_id.len());
    encoded.extend_from_slice(UPDATED_INDEX_MAGIC);
    encoded.extend_from_slice(&projection_revision.to_le_bytes());
    push_text_key(&mut encoded, turn_id)?;
    Ok(encoded)
}

pub(super) fn decode_updated_index_value(value: &[u8]) -> io::Result<(String, u64)> {
    if value.len() < 18 || &value[..8] != UPDATED_INDEX_MAGIC {
        return Err(invalid_data("turn updated index is malformed"));
    }
    let projection_revision = u64::from_le_bytes(
        value[8..16]
            .try_into()
            .map_err(|_| invalid_data("turn updated index is malformed"))?,
    );
    let turn_id_bytes = u16::from_be_bytes(
        value[16..18]
            .try_into()
            .map_err(|_| invalid_data("turn updated index is malformed"))?,
    ) as usize;
    if projection_revision == 0 || value.len() != 18 + turn_id_bytes {
        return Err(invalid_data("turn updated index is malformed"));
    }
    let turn_id = std::str::from_utf8(&value[18..])
        .map_err(|_| invalid_data("turn updated index identity is not UTF-8"))?
        .to_owned();
    Ok((turn_id, projection_revision))
}

pub(super) fn decode_tombstone_turn_id(
    key: &EntityKey,
    conversation_prefix_bytes: usize,
) -> io::Result<String> {
    let suffix = key
        .key_bytes()
        .get(conversation_prefix_bytes..)
        .ok_or_else(|| invalid_data("turn tombstone key is malformed"))?;
    if suffix.len() < 9 {
        return Err(invalid_data("turn tombstone key is malformed"));
    }
    std::str::from_utf8(&suffix[8..])
        .map(str::to_owned)
        .map_err(|_| invalid_data("turn tombstone identity is not UTF-8"))
}

pub(super) fn decode_age_index_identity(key: &EntityKey) -> io::Result<(u64, String, String)> {
    let encoded = key.key_bytes();
    if encoded.len() < 12 {
        return Err(invalid_data("turn tombstone age key is malformed"));
    }
    let deleted_at_ms = u64::from_be_bytes(
        encoded[..8]
            .try_into()
            .map_err(|_| invalid_data("turn tombstone age key is malformed"))?,
    );
    let mut offset = 8;
    let read_text = |offset: &mut usize| -> io::Result<String> {
        let length_end = offset
            .checked_add(2)
            .filter(|end| *end <= encoded.len())
            .ok_or_else(|| invalid_data("turn tombstone age key is malformed"))?;
        let length = u16::from_be_bytes(
            encoded[*offset..length_end]
                .try_into()
                .map_err(|_| invalid_data("turn tombstone age key is malformed"))?,
        ) as usize;
        *offset = length_end;
        let value_end = offset
            .checked_add(length)
            .filter(|end| *end <= encoded.len())
            .ok_or_else(|| invalid_data("turn tombstone age key is malformed"))?;
        let value = std::str::from_utf8(&encoded[*offset..value_end])
            .map(str::to_owned)
            .map_err(|_| invalid_data("turn tombstone age identity is not UTF-8"))?;
        *offset = value_end;
        Ok(value)
    };
    let conversation_id = read_text(&mut offset)?;
    let turn_id = read_text(&mut offset)?;
    if offset != encoded.len() || conversation_id.is_empty() || turn_id.is_empty() {
        return Err(invalid_data("turn tombstone age key is malformed"));
    }
    Ok((deleted_at_ms, conversation_id, turn_id))
}

pub(crate) fn after_key(
    key: &EntityKey,
    transaction: &AuthorityTransaction,
    namespace: &str,
) -> io::Result<EntityKey> {
    let mut next = key.key_bytes().to_vec();
    next.push(0);
    entity_key(transaction, namespace, &next)
}

pub(super) fn decode_u64(value: Option<Vec<u8>>, description: &str) -> io::Result<u64> {
    match value {
        None => Ok(0),
        Some(value) => {
            let bytes: [u8; 8] = value.try_into().map_err(|_| invalid_data(description))?;
            Ok(u64::from_le_bytes(bytes))
        }
    }
}

/// Fused per-lane bookkeeping (2026-09-20, turn-append hot path): the lane
/// head ordinal, the exact lane count, and the latest-appended turn identity
/// live in ONE lane-state record at the historical `TURN_LANE_HEAD_NAMESPACE`
/// key. The append path used to pay three witness-verified descents (head
/// get, count get, predecessor reverse-scan) plus two counter writes per
/// turn; the fused record makes it one read plus one write. Legacy rows
/// (bare 8-byte head u64) decode transparently: count and predecessor fall
/// back to the legacy count key / lane-index reverse scan exactly once per
/// lane, and the next append rewrites the record in the fused format.
/// Deletion keeps the record with an exact count of zero so the head stays
/// monotonic across deletion gaps, and clears `last_turn_id` when the lane
/// tail itself is deleted (the next append's one legacy rescan re-seeds it).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LaneState {
    pub(crate) head: u64,
    pub(crate) count: Option<u64>,
    pub(crate) last_turn_id: Option<String>,
}

const LANE_STATE_MARKER: u8 = 0xFF;

pub(super) fn encode_lane_state(state: &LaneState) -> Vec<u8> {
    let last = state.last_turn_id.as_deref().unwrap_or("");
    let mut out = Vec::with_capacity(19 + last.len());
    out.push(LANE_STATE_MARKER);
    out.extend_from_slice(&state.head.to_le_bytes());
    out.extend_from_slice(&state.count.unwrap_or(0).to_le_bytes());
    out.extend_from_slice(&(last.len() as u16).to_le_bytes());
    out.extend_from_slice(last.as_bytes());
    out
}

pub(super) fn decode_lane_state(value: &[u8], description: &str) -> io::Result<LaneState> {
    if value.len() == 8 {
        return Ok(LaneState {
            head: u64::from_le_bytes(value.try_into().map_err(|_| invalid_data(description))?),
            count: None,
            last_turn_id: None,
        });
    }
    if value.len() >= 19 && value[0] == LANE_STATE_MARKER {
        let head = u64::from_le_bytes(
            value[1..9]
                .try_into()
                .map_err(|_| invalid_data(description))?,
        );
        let count = u64::from_le_bytes(
            value[9..17]
                .try_into()
                .map_err(|_| invalid_data(description))?,
        );
        let last_len = u16::from_le_bytes(
            value[17..19]
                .try_into()
                .map_err(|_| invalid_data(description))?,
        ) as usize;
        if value.len() != 19 + last_len {
            return Err(invalid_data(description));
        }
        let last_turn_id = if last_len == 0 {
            None
        } else {
            Some(
                std::str::from_utf8(&value[19..])
                    .map_err(|_| invalid_data(description))?
                    .to_owned(),
            )
        };
        return Ok(LaneState {
            head,
            count: Some(count),
            last_turn_id,
        });
    }
    Err(invalid_data(description))
}

pub(super) fn lane_state_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<EntityKey> {
    entity_key(
        transaction,
        TURN_LANE_HEAD_NAMESPACE,
        &lane_prefix(conversation_id, lane_id)?,
    )
}

pub(crate) fn read_lane_state(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<Option<LaneState>> {
    let key = lane_state_key(transaction, conversation_id, lane_id)?;
    let Some(value) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    Ok(Some(decode_lane_state(
        &value,
        "turn lane state is malformed",
    )?))
}

/// Exact lane count with the legacy fallback: a fused record carries it;
/// every other shape reads the historical count key (absent means zero,
/// exactly like `decode_u64`).
pub(super) fn lane_count_of(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    state: Option<&LaneState>,
) -> io::Result<u64> {
    if let Some(count) = state.and_then(|state| state.count) {
        return Ok(count);
    }
    decode_u64(
        database.entity_get(
            transaction,
            &lane_count_key(transaction, conversation_id, lane_id)?,
        )?,
        "turn lane count is malformed",
    )
}

/// Latest appended turn identity on the lane, with the legacy fallback: a
/// fused record carries it; a legacy row (or a cleared tail) pays one
/// lane-index reverse scan, and the next append rewrites the fused record.
pub(super) fn lane_last_turn_id(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    state: Option<&LaneState>,
) -> io::Result<Option<String>> {
    let Some(state) = state else {
        return Ok(None);
    };
    if let Some(last) = &state.last_turn_id {
        return Ok(Some(last.clone()));
    }
    // The reverse scan ends BELOW the incoming turn's ordinal (head + 1),
    // exactly like the pre-fusion path — ending at the current head would
    // skip the actual tail entry (2026-09-20 fusion follow-up).
    let state_head = state
        .head
        .checked_add(1)
        .ok_or_else(|| invalid_data("turn lane ordinal overflow"))?;
    let prefix = lane_prefix(conversation_id, lane_id)?;
    let (start, _) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    let end = lane_index_key(transaction, conversation_id, lane_id, state_head)?;
    let Some((_, previous)) = database
        .entity_scan_reverse(transaction, &start, &end, 1)?
        .pop()
    else {
        return Ok(None);
    };
    let logical_key =
        crate::versioned_document::stored_document_logical_key(&previous, DOCUMENT_IDENTITY)?;
    let prefix = format!("{}\u{1f}", conversation_id);
    Ok(Some(
        logical_key
            .strip_prefix(prefix.as_str())
            .filter(|turn_id| !turn_id.is_empty())
            .ok_or_else(|| invalid_data("turn predecessor identity is malformed"))?
            .to_owned(),
    ))
}

pub(super) fn decode_turn_value(bytes: &[u8]) -> io::Result<Map<String, Value>> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(document)) => Ok(document),
        _ => Err(invalid_data("turn document is malformed")),
    }
}

pub(super) fn conversation_sync_event_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    sync_sequence: u64,
) -> io::Result<EntityKey> {
    let mut encoded = conversation_prefix(conversation_id)?;
    encoded.extend_from_slice(&sync_sequence.to_be_bytes());
    entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &encoded)
}

pub(super) fn sync_lineage_hex(value: u64) -> String {
    format!(
        "{value:0width$x}",
        width = crate::generated_storage_v2::CONVERSATION_SYNC_LINEAGE_HEX_DIGITS
    )
}

/// Separates a reference's framed digest input from any stored value's bytes.
const SYNC_ATTEMPT_REFERENCE_DIGEST_DOMAIN: &[u8] =
    b"tofu.conversation-sync.attempt-reference-lineage/v1\0";

/// The digest a replay cursor names (contracts/storage_v2.json
/// `conversationSyncLineage`): SHA-256 of the change's committed value bytes
/// exactly as stored for its key. A blob-backed row stores its manifest, so
/// overlay merges, checkpoints and history retirement, which move bytes
/// physically, never change a digest; a different change at a reused
/// sequence always does. A compact attempt-event reference stores only its
/// event's identity and commit time, which an event recovery appends at the
/// same attempt and sync sequences within one millisecond reproduces, so its
/// digest also covers the referenced event's stored value bytes; the
/// retained reference keeps that event immutable.
pub(super) fn sync_change_digest(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    stored: &[u8],
) -> io::Result<String> {
    let digest = match sync_attempt_reference::referenced_event(database, transaction, stored)? {
        None => Sha256::digest(stored),
        Some(event) => {
            let mut hasher = Sha256::new();
            hasher.update(SYNC_ATTEMPT_REFERENCE_DIGEST_DOMAIN);
            for part in [Some(stored), event.as_deref()] {
                match part {
                    Some(bytes) => {
                        hasher.update((bytes.len() as u64).to_be_bytes());
                        hasher.update(bytes);
                    }
                    None => hasher.update(u64::MAX.to_be_bytes()),
                }
            }
            hasher.finalize()
        }
    };
    Ok(sync_lineage_hex(u64::from_be_bytes(
        digest[..8]
            .try_into()
            .map_err(|_| invalid_data("SHA-256 digest prefix is malformed"))?,
    )))
}

/// The digest of the change committed at `sync_sequence`, or null when the
/// sequence names no change (0) or its change left replay retention.
pub(super) fn sync_change_digest_at(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    sync_sequence: u64,
) -> io::Result<Value> {
    if sync_sequence == 0 {
        return Ok(Value::Null);
    }
    let key = conversation_sync_event_key(transaction, conversation_id, sync_sequence)?;
    Ok(match database.entity_get(transaction, &key)? {
        Some(stored) => Value::String(sync_change_digest(database, transaction, &stored)?),
        None => Value::Null,
    })
}

/// Report this open's epoch and the head change's digest beside rows read in
/// the same transaction; `head_digest` reuses a digest the caller computed.
pub(super) fn insert_sync_lineage(
    response: &mut Value,
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    head: u64,
    head_digest: Option<String>,
) -> io::Result<()> {
    let head_digest = match head_digest {
        Some(digest) => Value::String(digest),
        None => sync_change_digest_at(database, transaction, conversation_id, head)?,
    };
    response[crate::generated_storage_v2::CONVERSATION_SYNC_EPOCH_FIELD] =
        Value::String(sync_lineage_hex(database.sync_lineage_epoch()));
    response[crate::generated_storage_v2::CONVERSATION_SYNC_HEAD_DIGEST_FIELD] = head_digest;
    Ok(())
}

/// Logical state comparisons across opens or databases leave out replay
/// lineage: each open draws a fresh epoch, and a digest names one database's
/// stored record, which carries that database's generated identifiers.
/// `turn_sync_lineage_tests.rs` specifies the lineage facts themselves.
#[cfg(test)]
pub(crate) fn without_sync_lineage(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        for field in [
            crate::generated_storage_v2::CONVERSATION_SYNC_EPOCH_FIELD,
            crate::generated_storage_v2::CONVERSATION_SYNC_HEAD_DIGEST_FIELD,
            crate::generated_storage_v2::CONVERSATION_SYNC_CHANGE_DIGESTS_FIELD,
            crate::generated_storage_v2::CONVERSATION_SYNC_ANCHOR_DIGEST_FIELD,
        ] {
            object.remove(field);
        }
    }
    value
}

pub(super) fn conversation_sync_age_index_key(
    transaction: &AuthorityTransaction,
    occurred_at_ms: u64,
    conversation_id: &str,
    sync_sequence: u64,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(18 + conversation_id.len());
    encoded.extend_from_slice(&occurred_at_ms.to_be_bytes());
    push_text_key(&mut encoded, conversation_id)?;
    encoded.extend_from_slice(&sync_sequence.to_be_bytes());
    entity_key(transaction, CONVERSATION_SYNC_AGE_INDEX_NAMESPACE, &encoded)
}

pub(super) fn attempt_sync_reference_prefix(attempt_id: &str) -> io::Result<Vec<u8>> {
    let mut encoded = Vec::with_capacity(2 + attempt_id.len());
    push_text_key(&mut encoded, attempt_id)?;
    Ok(encoded)
}

pub(super) fn attempt_sync_reference_key(
    transaction: &AuthorityTransaction,
    attempt_id: &str,
    conversation_id: &str,
    sync_sequence: u64,
) -> io::Result<EntityKey> {
    let mut encoded = attempt_sync_reference_prefix(attempt_id)?;
    push_text_key(&mut encoded, conversation_id)?;
    encoded.extend_from_slice(&sync_sequence.to_be_bytes());
    entity_key(
        transaction,
        ATTEMPT_EVENT_SYNC_REFERENCE_NAMESPACE,
        &encoded,
    )
}

/// A retained conversation-sync change starting to reference an Attempt's
/// event stream, exactly as `store_sync_retention_indexes` records it.
#[cfg(test)]
pub(crate) fn reference_attempt_events_for_test(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    attempt_id: &str,
    conversation_id: &str,
    sync_sequence: u64,
    attempt_sequence: u64,
) -> io::Result<()> {
    let key = attempt_sync_reference_key(transaction, attempt_id, conversation_id, sync_sequence)?;
    database.entity_put(transaction, key, attempt_sequence.to_le_bytes().to_vec())
}

pub(super) fn sync_age_index_value(event: &Value) -> io::Result<Vec<u8>> {
    let text = |field: &str| {
        event
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_data("conversation sync retention identity is malformed"))
    };
    let sequence = event
        .get("syncSeq")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation sync retention sequence is malformed"))?;
    let occurred_at_ms = event
        .get("occurredAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation sync retention timestamp is malformed"))?;
    // Always insert keys in canonical alphabetical order so the serialized JSON
    // is byte-identical to `store_turn_upsert_retention_indexes` even when Cargo
    // workspace feature unification enables `serde_json/preserve_order`.
    let mut locator = Map::new();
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
        locator.insert("attemptId".to_owned(), Value::String(attempt_id.to_owned()));
        locator.insert("attemptSequence".to_owned(), Value::from(attempt_sequence));
    }
    locator.insert(
        "conversationId".to_owned(),
        Value::String(text("conversationId")?.to_owned()),
    );
    locator.insert("occurredAt".to_owned(), Value::from(occurred_at_ms));
    locator.insert("syncSeq".to_owned(), Value::from(sequence));
    serde_json::to_vec(&Value::Object(locator))
        .map_err(|_| invalid_data("conversation sync retention index cannot be encoded"))
}

pub(super) fn store_sync_retention_indexes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    event: &Value,
) -> io::Result<()> {
    let conversation_id = event
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("conversation sync identity is malformed"))?;
    let sync_sequence = event
        .get("syncSeq")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation sync sequence is malformed"))?;
    let occurred_at_ms = event
        .get("occurredAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation sync timestamp is malformed"))?;
    database.entity_put(
        transaction,
        conversation_sync_age_index_key(
            transaction,
            occurred_at_ms,
            conversation_id,
            sync_sequence,
        )?,
        sync_age_index_value(event)?,
    )?;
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
        database.entity_put(
            transaction,
            attempt_sync_reference_key(transaction, attempt_id, conversation_id, sync_sequence)?,
            attempt_sequence.to_le_bytes().to_vec(),
        )?;
    }
    transaction.note_conversation_commit(conversation_id, sync_sequence)
}

pub(super) fn conversation_sync_event(
    conversation_id: &str,
    sync_sequence: u64,
    change_type: &str,
    occurred_at_ms: u64,
    payload: Value,
    turn_id: Option<&str>,
    attempt_id: Option<&str>,
) -> Value {
    let mut event = json!({
        "contract": "tofu.conversation-sync.event/v1",
        "type": change_type,
        "conversationId": conversation_id,
        "syncSeq": sync_sequence,
        "occurredAt": occurred_at_ms,
        "payload": payload,
    });
    if let Some(turn_id) = turn_id.filter(|identity| !identity.is_empty()) {
        event["turnId"] = Value::String(turn_id.to_owned());
    }
    if let Some(attempt_id) = attempt_id.filter(|identity| !identity.is_empty()) {
        event["attemptId"] = Value::String(attempt_id.to_owned());
    }
    event
}

/// Serialize-once payload shape for `turn.upsert` sync events. Large turns
/// ride as `&RawValue` byte references, so the event serialization never
/// re-escapes content the caller already encoded: byte-for-byte identical
/// to the previous `json!` + `to_vec` construction (pinned by
/// `raw_turn_upsert_encoding_matches_the_value_path_byte_for_byte`).
#[derive(Serialize)]
pub(super) struct TurnUpsertPayload<'a> {
    pub(super) attempts: Vec<&'a Value>,
    #[serde(rename = "conversationRevision")]
    pub(super) conversation_revision: u64,
    #[serde(rename = "queueItemUpserts", skip_serializing_if = "Vec::is_empty")]
    pub(super) queue_item_upserts: Vec<Value>,
    #[serde(rename = "removedQueueIds", skip_serializing_if = "Vec::is_empty")]
    pub(super) removed_queue_ids: Vec<String>,
    pub(super) turns: Vec<&'a RawValue>,
}

#[derive(Serialize)]
pub(super) struct CreatePairResponse<'a> {
    #[serde(rename = "_needsStart")]
    pub(super) needs_start: bool,
    pub(super) attempt: &'a Value,
    #[serde(rename = "conversationRevision")]
    pub(super) conversation_revision: u64,
    #[serde(rename = "idempotentReplay")]
    pub(super) idempotent_replay: bool,
    #[serde(rename = "position", skip_serializing_if = "Option::is_none")]
    pub(super) position: Option<Value>,
    #[serde(rename = "queueId", skip_serializing_if = "Option::is_none")]
    pub(super) queue_id: Option<String>,
    #[serde(rename = "queueItem", skip_serializing_if = "Option::is_none")]
    pub(super) queue_item: Option<Value>,
    #[serde(rename = "queued", skip_serializing_if = "std::ops::Not::not")]
    pub(super) queued: bool,
    #[serde(rename = "streamCursor")]
    pub(super) stream_cursor: u64,
    #[serde(rename = "submittedTurn")]
    pub(super) submitted_turn: &'a RawValue,
    pub(super) turn: &'a RawValue,
}

#[derive(Serialize)]
pub(super) struct QueueResumeResponse<'a> {
    #[serde(rename = "_needsStart")]
    pub(super) needs_start: bool,
    pub(super) attempt: &'a Value,
    #[serde(rename = "conversationRevision")]
    pub(super) conversation_revision: u64,
    #[serde(rename = "idempotentReplay")]
    pub(super) idempotent_replay: bool,
    #[serde(rename = "queueId")]
    pub(super) queue_id: &'a str,
    pub(super) queued: bool,
    #[serde(rename = "streamCursor")]
    pub(super) stream_cursor: u64,
    #[serde(rename = "submittedTurn")]
    pub(super) submitted_turn: &'a RawValue,
    pub(super) turn: &'a RawValue,
}

pub(super) fn encode_response_raw(value: &impl Serialize) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| invalid_data("response cannot be encoded"))
}

/// Serializes a document map in serde_json's canonical sorted-key order,
/// splicing the already-encoded projection bytes in place instead of
/// re-escaping them. Byte-for-byte identical to
/// `serde_json::to_vec(&Value::Object(document))` whenever
/// `projection_bytes == serde_json::to_vec(&projection)` (pinned by
/// `raw_document_splice_matches_canonical_serialization_byte_for_byte`).
pub(super) fn serialize_document_with_raw_projection(
    document: &Map<String, Value>,
    projection_bytes: &[u8],
) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(document.len() * 24 + projection_bytes.len() + 2);
    output.push(b'{');
    for (index, (key, value)) in document.iter().enumerate() {
        if index > 0 {
            output.push(b',');
        }
        serde_json::to_writer(&mut output, key)
            .map_err(|_| invalid_data("document key cannot be encoded"))?;
        output.push(b':');
        if key == "projection" {
            output.extend_from_slice(projection_bytes);
        } else {
            serde_json::to_writer(&mut output, value)
                .map_err(|_| invalid_data("document value cannot be encoded"))?;
        }
    }
    output.push(b'}');
    Ok(output)
}

#[derive(Serialize)]
pub(super) struct TurnUpsertSyncEvent<'a> {
    #[serde(rename = "attemptId", skip_serializing_if = "Option::is_none")]
    pub(super) attempt_id: Option<&'a str>,
    pub(super) contract: &'static str,
    #[serde(rename = "conversationId")]
    pub(super) conversation_id: &'a str,
    #[serde(rename = "occurredAt")]
    pub(super) occurred_at_ms: u64,
    pub(super) payload: TurnUpsertPayload<'a>,
    #[serde(rename = "syncSeq")]
    pub(super) sync_sequence: u64,
    #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
    pub(super) turn_id: Option<&'a str>,
    #[serde(rename = "type")]
    pub(super) change_type: &'static str,
}

fn store_turn_upsert_retention_indexes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    sync_sequence: u64,
    occurred_at_ms: u64,
) -> io::Result<()> {
    // Byte-identical to `sync_age_index_value` for non-attempt events: the
    // locator is the three scalar fields under serde_json's sorted map,
    // written directly to skip the intermediate map allocation.
    let mut value = Vec::with_capacity(48 + conversation_id.len());
    value.extend_from_slice(b"{\"conversationId\":");
    serde_json::to_writer(&mut value, conversation_id)
        .map_err(|_| invalid_data("conversation sync retention index cannot be encoded"))?;
    value.extend_from_slice(b",\"occurredAt\":");
    value.extend_from_slice(occurred_at_ms.to_string().as_bytes());
    value.extend_from_slice(b",\"syncSeq\":");
    value.extend_from_slice(sync_sequence.to_string().as_bytes());
    value.push(b'}');
    database.entity_put(
        transaction,
        conversation_sync_age_index_key(
            transaction,
            occurred_at_ms,
            conversation_id,
            sync_sequence,
        )?,
        value,
    )?;
    transaction.note_conversation_commit(conversation_id, sync_sequence)
}

/// Claim the next conversation sync sequence. The head row is the single
/// allocator: it advances in the same transaction that stores the event, so
/// `(conversation, sequence)` uniqueness holds across live writes and the
/// offline importer (which restores head and events consistently). The
/// caller computes the conversation prefix once and shares it with the
/// event-key construction.
pub(super) fn next_sync_sequence(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    prefix: &[u8],
) -> io::Result<(EntityKey, u64)> {
    let head_key = entity_key(transaction, CONVERSATION_SYNC_HEAD_NAMESPACE, prefix)?;
    let sequence = decode_u64(
        database.entity_get(transaction, &head_key)?,
        "conversation sync head is malformed",
    )?
    .checked_add(1)
    .ok_or_else(|| invalid_data("conversation sync sequence overflow"))?;
    Ok((head_key, sequence))
}

/// Persist one already-encoded sync event and its retention footprint, then
/// advance the head. The event bytes are caller-serialized and the sequence
/// is head-allocated, so the document insert stores the byte-identical
/// versioned-document envelope without re-validating or re-reading the key.
#[allow(clippy::too_many_arguments)]
pub(super) fn store_sync_event_bytes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    prefix: &[u8],
    head_key: EntityKey,
    sequence: u64,
    event_bytes: Vec<u8>,
    occurred_at_ms: u64,
    committed_at_ms: u64,
) -> io::Result<()> {
    // `{conversation}\u{1f}{sequence:020}` written without the fmt
    // machinery: the logical key is rebuilt per append on the hot path.
    let mut logical_key = String::with_capacity(conversation_id.len() + 21);
    logical_key.push_str(conversation_id);
    logical_key.push('\u{1f}');
    let mut digits = [b'0'; 20];
    let mut remainder = sequence;
    for digit in digits.iter_mut().rev() {
        *digit = b'0' + (remainder % 10) as u8;
        remainder /= 10;
    }
    // sequence is u64, so at most 20 digits and the buffer never overflows.
    logical_key.push_str(std::str::from_utf8(&digits).expect("ASCII digits"));
    let mut encoded_key = prefix.to_vec();
    encoded_key.extend_from_slice(&sequence.to_be_bytes());
    crate::versioned_document::put_fresh_prevalidated(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &encoded_key)?,
            namespace: SYNC_DOCUMENT_IDENTITY.to_owned(),
            logical_key,
            value_json: event_bytes,
            // Freshness comes from the head-allocated sequence, not from a
            // version check (see `put_fresh_prevalidated`).
            expected_version: None,
            updated_at_ms: committed_at_ms,
        },
    )?;
    store_turn_upsert_retention_indexes(
        database,
        transaction,
        conversation_id,
        sequence,
        occurred_at_ms,
    )?;
    database.entity_put(transaction, head_key, sequence.to_le_bytes().to_vec())?;
    Ok(())
}

/// Byte-exact `TurnUpsertSyncEvent` encoding for the settled-append shape —
/// exactly one turn, zero or one attempt, no queue mutations — splicing the
/// already-encoded public turn bytes in place. Assembling directly avoids
/// re-validating the turn through `RawValue` and avoids the intermediate
/// event structure; the output is pinned byte-for-byte against the generic
/// derive encoding (which remains the path for every other `turn.upsert`
/// shape) by `settled_sync_event_splice_matches_the_derive_encoding`.
#[allow(clippy::too_many_arguments)]
pub(super) fn settled_turn_upsert_event_bytes(
    conversation_id: &str,
    turn_id: Option<&str>,
    attempt_id: Option<&str>,
    revision: u64,
    occurred_at_ms: u64,
    sync_sequence: u64,
    turn_bytes: &[u8],
    attempt: Option<&Value>,
) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(turn_bytes.len() + 256);
    output.push(b'{');
    if let Some(attempt_id) = attempt_id.filter(|identity| !identity.is_empty()) {
        output.extend_from_slice(b"\"attemptId\":");
        serde_json::to_writer(&mut output, attempt_id)
            .map_err(|_| invalid_data("sync event cannot be encoded"))?;
        output.push(b',');
    }
    output
        .extend_from_slice(b"\"contract\":\"tofu.conversation-sync.event/v1\",\"conversationId\":");
    serde_json::to_writer(&mut output, conversation_id)
        .map_err(|_| invalid_data("sync event cannot be encoded"))?;
    output.extend_from_slice(b",\"occurredAt\":");
    output.extend_from_slice(occurred_at_ms.to_string().as_bytes());
    output.extend_from_slice(b",\"payload\":{\"attempts\":[");
    if let Some(attempt) = attempt {
        serde_json::to_writer(&mut output, attempt)
            .map_err(|_| invalid_data("sync event cannot be encoded"))?;
    }
    output.extend_from_slice(b"],\"conversationRevision\":");
    output.extend_from_slice(revision.to_string().as_bytes());
    output.extend_from_slice(b",\"turns\":[");
    output.extend_from_slice(turn_bytes);
    output.extend_from_slice(b"]},\"syncSeq\":");
    output.extend_from_slice(sync_sequence.to_string().as_bytes());
    if let Some(turn_id) = turn_id.filter(|identity| !identity.is_empty()) {
        output.extend_from_slice(b",\"turnId\":");
        serde_json::to_writer(&mut output, turn_id)
            .map_err(|_| invalid_data("sync event cannot be encoded"))?;
    }
    output.extend_from_slice(b",\"type\":\"turn.upsert\"}");
    Ok(output)
}

/// Byte-exact `AppendSettledResponse` encoding splicing the same public turn
/// bytes the sync event carries (pinned next to the event splice).
pub(super) fn append_settled_response_bytes(
    attempt: &Option<Value>,
    revision: u64,
    turn_bytes: &[u8],
) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(turn_bytes.len() + 96);
    output.extend_from_slice(b"{\"attempt\":");
    match attempt {
        Some(attempt) => serde_json::to_writer(&mut output, attempt)
            .map_err(|_| invalid_data("response cannot be encoded"))?,
        None => output.extend_from_slice(b"null"),
    }
    output.extend_from_slice(b",\"conversationRevision\":");
    output.extend_from_slice(revision.to_string().as_bytes());
    output.extend_from_slice(b",\"turn\":");
    output.extend_from_slice(turn_bytes);
    output.push(b'}');
    Ok(output)
}

pub(super) fn store_sync_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &AppendSettledRequest,
    turn_bytes: &[u8],
    attempt: Option<&Value>,
    revision: u64,
) -> io::Result<()> {
    let prefix = conversation_prefix(&request.conversation_id)?;
    let (head_key, sequence) = next_sync_sequence(database, transaction, &prefix)?;
    let event_bytes = settled_turn_upsert_event_bytes(
        &request.conversation_id,
        Some(&request.turn_id),
        request.attempt_id.as_deref(),
        revision,
        request.created_at_ms,
        sequence,
        turn_bytes,
        attempt,
    )?;
    store_sync_event_bytes(
        database,
        transaction,
        &request.conversation_id,
        &prefix,
        head_key,
        sequence,
        event_bytes,
        request.created_at_ms,
        request.committed_at_ms,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn store_turn_upsert_sync_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turns: Vec<&RawValue>,
    attempts: Vec<Value>,
    queue_item_upserts: Vec<Value>,
    removed_queue_ids: Vec<String>,
    revision: u64,
    occurred_at_ms: u64,
    committed_at_ms: u64,
    turn_id: Option<&str>,
    attempt_id: Option<&str>,
) -> io::Result<()> {
    let prefix = conversation_prefix(conversation_id)?;
    let (head_key, sequence) = next_sync_sequence(database, transaction, &prefix)?;
    let event = TurnUpsertSyncEvent {
        attempt_id: attempt_id.filter(|identity| !identity.is_empty()),
        contract: "tofu.conversation-sync.event/v1",
        conversation_id,
        occurred_at_ms,
        payload: TurnUpsertPayload {
            attempts: attempts.iter().collect(),
            conversation_revision: revision,
            queue_item_upserts,
            removed_queue_ids,
            turns,
        },
        sync_sequence: sequence,
        turn_id: turn_id.filter(|identity| !identity.is_empty()),
        change_type: "turn.upsert",
    };
    let event_bytes =
        serde_json::to_vec(&event).map_err(|_| invalid_data("sync event cannot be encoded"))?;
    store_sync_event_bytes(
        database,
        transaction,
        conversation_id,
        &prefix,
        head_key,
        sequence,
        event_bytes,
        occurred_at_ms,
        committed_at_ms,
    )
}

/// `queue.injection.ack` publishes one `turn.upsert` change whose payload
/// carries only the drained inbox identities — matching the legacy capture,
/// it deliberately carries no `conversationRevision` because the command
/// never advances the conversation header revision.
pub(crate) fn store_queue_injection_ack_sync_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    removed_queue_ids: &[String],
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
    let payload = json!({
        "turns": [],
        "attempts": [],
        "removedQueueIds": serde_json::to_value(removed_queue_ids)
            .map_err(|_| invalid_data("removed queue identities cannot be encoded"))?,
    });
    let event = conversation_sync_event(
        conversation_id,
        sequence,
        "turn.upsert",
        occurred_at_ms,
        payload,
        None,
        None,
    );
    let logical_key = format!("{conversation_id}\u{1f}{sequence:020}");
    let mut encoded_key = conversation_prefix(conversation_id)?;
    encoded_key.extend_from_slice(&sequence.to_be_bytes());
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &encoded_key)?,
            namespace: SYNC_DOCUMENT_IDENTITY.to_owned(),
            logical_key,
            value_json: serde_json::to_vec(&event)
                .map_err(|_| invalid_data("sync event cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: occurred_at_ms.max(1),
        },
    )?;
    store_sync_retention_indexes(database, transaction, &event)?;
    database.entity_put(transaction, head_key, sequence.to_le_bytes().to_vec())?;
    Ok(())
}

pub(super) fn store_delete_sync_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    deleted_turn_ids: &[String],
    removed_queue_ids: &[String],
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
    let mut payload = json!({
        "deletedTurnIds": deleted_turn_ids,
        "conversationRevision": revision
    });
    if !removed_queue_ids.is_empty() {
        payload["removedQueueIds"] = serde_json::to_value(removed_queue_ids)
            .map_err(|_| invalid_data("removed queue identities cannot be encoded"))?;
    }
    let event = conversation_sync_event(
        conversation_id,
        sequence,
        "turn.deleted",
        occurred_at_ms,
        payload,
        None,
        None,
    );
    let logical_key = format!("{conversation_id}\u{1f}{sequence:020}");
    let mut encoded_key = conversation_prefix(conversation_id)?;
    encoded_key.extend_from_slice(&sequence.to_be_bytes());
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &encoded_key)?,
            namespace: SYNC_DOCUMENT_IDENTITY.to_owned(),
            logical_key,
            value_json: serde_json::to_vec(&event)
                .map_err(|_| invalid_data("sync delete event cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: occurred_at_ms,
        },
    )?;
    store_sync_retention_indexes(database, transaction, &event)?;
    database.entity_put(transaction, head_key, sequence.to_le_bytes().to_vec())?;
    Ok(())
}

pub(super) fn projection_patch(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    base: u64,
) -> io::Result<Value> {
    let target = base
        .checked_add(1)
        .ok_or_else(|| invalid_data("Turn projection revision overflows"))?;
    crate::turn_projection_patch::build_projection_patch(before, after, base, target)
        .map(Value::Object)
        .map_err(|_| {
            crate::resource_exhaustion::domain_bound(
                "Turn projection patch exceeds its deterministic resource bound",
            )
        })
}

pub(crate) struct AttemptEventAppend<'a> {
    pub conversation_id: &'a str,
    pub turn_id: &'a str,
    pub attempt_id: &'a str,
    pub projection_revision: u64,
    pub event_type: &'a str,
    pub payload: Value,
    pub occurred_at_ms: u64,
    pub publish_conversation_sync: bool,
}

pub(crate) fn append_attempt_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    append: AttemptEventAppend<'_>,
) -> io::Result<Value> {
    let AttemptEventAppend {
        conversation_id,
        turn_id,
        attempt_id,
        projection_revision,
        event_type,
        payload,
        occurred_at_ms,
        publish_conversation_sync,
    } = append;
    let head_key = attempt_event_head_key(transaction, attempt_id)?;
    let sequence = decode_u64(
        database.entity_get(transaction, &head_key)?,
        "attempt event head is malformed",
    )?
    .checked_add(1)
    .ok_or_else(|| invalid_data("attempt event sequence overflow"))?;
    let event = json!({
        "conversationId": conversation_id,
        "turnId": turn_id,
        "attemptId": attempt_id,
        "seq": sequence,
        "projectionRevision": projection_revision,
        "type": event_type,
        "payload": payload
    });
    let event_json =
        serde_json::to_vec(&event).map_err(|_| invalid_data("attempt event cannot be encoded"))?;
    // `events_list` materializes each event document within this bound; an
    // acknowledged larger event could never be read back.
    if event_json.len() > MAX_ATTEMPT_EVENT_DOCUMENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "storage_payload_too_large: attempt event exceeds {MAX_ATTEMPT_EVENT_DOCUMENT_BYTES} bytes"
            ),
        ));
    }
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: attempt_event_key(transaction, attempt_id, sequence)?,
            namespace: ATTEMPT_EVENT_DOCUMENT_IDENTITY.to_owned(),
            logical_key: format!("{attempt_id}\u{1f}{sequence:020}"),
            value_json: event_json,
            expected_version: Some(0),
            updated_at_ms: occurred_at_ms,
        },
    )?;
    database.entity_put(transaction, head_key, sequence.to_le_bytes().to_vec())?;
    if publish_conversation_sync {
        let sync_head_key = entity_key(
            transaction,
            CONVERSATION_SYNC_HEAD_NAMESPACE,
            &conversation_prefix(conversation_id)?,
        )?;
        let sync_sequence = decode_u64(
            database.entity_get(transaction, &sync_head_key)?,
            "conversation sync head is malformed",
        )?
        .checked_add(1)
        .ok_or_else(|| invalid_data("conversation sync sequence overflow"))?;
        let envelope = conversation_sync_event(
            conversation_id,
            sync_sequence,
            "attempt.event",
            occurred_at_ms,
            json!({"event": {"seq": sequence}}),
            Some(turn_id),
            Some(attempt_id),
        );
        let logical_key = format!("{conversation_id}\u{1f}{sync_sequence:020}");
        let mut encoded_key = conversation_prefix(conversation_id)?;
        encoded_key.extend_from_slice(&sync_sequence.to_be_bytes());
        crate::versioned_document::put(
            database,
            transaction,
            crate::versioned_document::PutRequest {
                key: entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &encoded_key)?,
                namespace: sync_attempt_reference::DOCUMENT_IDENTITY.to_owned(),
                logical_key,
                value_json: sync_attempt_reference::encode(&envelope)?,
                expected_version: Some(0),
                updated_at_ms: occurred_at_ms,
            },
        )?;
        store_sync_retention_indexes(database, transaction, &envelope)?;
        database.entity_put(
            transaction,
            sync_head_key,
            sync_sequence.to_le_bytes().to_vec(),
        )?;
    }
    Ok(event)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn store_projection_sync_event(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ProjectionUpdateRequest,
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    conversation_revision: u64,
    deleted_turn_ids: &[String],
    removed_queue_ids: &[String],
) -> io::Result<()> {
    let conversation_id = &request.conversation_id;
    let base_projection_revision = request.expected_projection_revision;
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
    let turn_patch = json!({
        "turnId": request.turn_id,
        "baseProjectionRevision": base_projection_revision,
        "targetProjectionRevision": base_projection_revision + 1,
        "updatedAt": request.updated_at_ms,
        "projectionPatch": projection_patch(before, after, base_projection_revision)?
    });
    let mut payload = Map::from_iter([
        ("turnPatches".to_owned(), Value::Array(vec![turn_patch])),
        (
            "conversationRevision".to_owned(),
            Value::from(conversation_revision),
        ),
    ]);
    if !deleted_turn_ids.is_empty() {
        payload.insert(
            "deletedTurnIds".to_owned(),
            serde_json::to_value(deleted_turn_ids)
                .map_err(|_| invalid_data("deleted Turn identities cannot be encoded"))?,
        );
    }
    if !removed_queue_ids.is_empty() {
        payload.insert(
            "removedQueueIds".to_owned(),
            serde_json::to_value(removed_queue_ids)
                .map_err(|_| invalid_data("removed queue identities cannot be encoded"))?,
        );
    }
    let event = conversation_sync_event(
        conversation_id,
        sequence,
        "turn.patch",
        request.updated_at_ms,
        Value::Object(payload),
        Some(&request.turn_id),
        None,
    );
    let logical_key = format!("{conversation_id}\u{1f}{sequence:020}");
    let mut encoded_key = conversation_prefix(conversation_id)?;
    encoded_key.extend_from_slice(&sequence.to_be_bytes());
    crate::versioned_document::put(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &encoded_key)?,
            namespace: SYNC_DOCUMENT_IDENTITY.to_owned(),
            logical_key,
            value_json: serde_json::to_vec(&event)
                .map_err(|_| invalid_data("sync projection event cannot be encoded"))?,
            expected_version: Some(0),
            updated_at_ms: request.updated_at_ms,
        },
    )?;
    store_sync_retention_indexes(database, transaction, &event)?;
    database.entity_put(transaction, head_key, sequence.to_le_bytes().to_vec())?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn main_turn_count(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<u64> {
    let lane_state = read_lane_state(database, transaction, conversation_id, "main")?;
    lane_count_of(
        database,
        transaction,
        conversation_id,
        "main",
        lane_state.as_ref(),
    )
}

#[cfg(test)]
mod sync_age_index_encoding_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sync_age_index_value_uses_canonical_key_order_matching_fastpath() {
        let turn_event = json!({
            "conversationId": "conv-order",
            "syncSeq": 42,
            "occurredAt": 1_000,
            "type": "turn.upsert",
        });
        let encoded = sync_age_index_value(&turn_event).expect("encode turn sync age locator");
        assert_eq!(
            String::from_utf8(encoded).expect("valid utf-8"),
            r#"{"conversationId":"conv-order","occurredAt":1000,"syncSeq":42}"#
        );

        let attempt_event = json!({
            "conversationId": "conv-order",
            "syncSeq": 43,
            "occurredAt": 2_000,
            "type": "attempt.event",
            "attemptId": "att-1",
            "payload": { "event": { "seq": 7 } },
        });
        let encoded_attempt =
            sync_age_index_value(&attempt_event).expect("encode attempt sync age locator");
        assert_eq!(
            String::from_utf8(encoded_attempt).expect("valid utf-8"),
            r#"{"attemptId":"att-1","attemptSequence":7,"conversationId":"conv-order","occurredAt":2000,"syncSeq":43}"#
        );
    }

    #[test]
    fn retention_and_recovery_locators_use_canonical_key_order_and_tolerate_legacy_reordering() {
        let attempt = json!({
            "attemptId": "att-1",
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "taskId": "conversation-attempt:att-1",
            "status": "completed",
            "settledAt": 1_700_000_000_000u64,
        })
        .as_object()
        .cloned()
        .unwrap();

        let retention =
            attempt_event_retention_index_value(&attempt, 12).expect("encode retention");
        assert_eq!(
            String::from_utf8(retention.clone()).expect("valid utf-8"),
            r#"{"attemptId":"att-1","conversationId":"conv-1","nextSequence":12,"settledAt":1700000000000,"status":"completed","turnId":"turn-1"}"#
        );
        let preserve_order_legacy = br#"{"attemptId":"att-1","conversationId":"conv-1","turnId":"turn-1","status":"completed","settledAt":1700000000000,"nextSequence":12}"#;
        assert!(index_locator_json_matches(
            &retention,
            preserve_order_legacy
        ));
        let corrupted = br#"{"attemptId":"att-1","conversationId":"conv-1","turnId":"turn-1","status":"completed","settledAt":1700000000000,"nextSequence":13}"#;
        assert!(!index_locator_json_matches(&retention, corrupted));

        let recovery = recovery_index_value(&attempt, 4096).expect("encode recovery");
        assert_eq!(
            String::from_utf8(recovery.clone()).expect("valid utf-8"),
            r#"{"attemptId":"att-1","conversationId":"conv-1","projectionBytes":4096,"taskId":"conversation-attempt:att-1","turnId":"turn-1"}"#
        );
        let recovery_reordered = br#"{"attemptId":"att-1","conversationId":"conv-1","turnId":"turn-1","taskId":"conversation-attempt:att-1","projectionBytes":4096}"#;
        assert!(index_locator_json_matches(&recovery, recovery_reordered));
    }
}
