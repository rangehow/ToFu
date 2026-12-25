//! Atomic conversation-header state used by the storage.v1 semantic compiler.
//!
//! This module owns the tenant-global ID claim, owner-local exact count, header
//! document, and reconstructible search-dirty marker. Callers enter only through
//! the bounded Transaction IR steps; physical namespaces are not public API.

pub(crate) mod recency;
pub(crate) mod trash_migration;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::io;
use std::ops::ControlFlow;

use serde_json::{json, Map, Value};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{
    CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE,
    CONVERSATION_ACTIVITY_CANDIDATE_STATE_NAMESPACE, CONVERSATION_COUNT_NAMESPACE,
    CONVERSATION_DOCUMENT_NAMESPACE, CONVERSATION_EXECUTION_EPOCH_NAMESPACE,
    CONVERSATION_FOLDER_INDEX_NAMESPACE, CONVERSATION_FOLDER_INDEX_STATE_NAMESPACE,
    CONVERSATION_ID_CLAIM_NAMESPACE, CONVERSATION_SEARCH_DIRTY_NAMESPACE,
    CONVERSATION_TRASH_AGE_INDEX_NAMESPACE, CONVERSATION_TRASH_METADATA_NAMESPACE,
    CONVERSATION_TRASH_SETTINGS_OVERLAY_NAMESPACE, CONVERSATION_UPDATED_INDEX_NAMESPACE,
    MAX_ACTIVITY_CANDIDATE_BACKFILL_ROWS_PER_TRANSACTION,
    MAX_ACTIVITY_CANDIDATE_BACKFILL_SOURCE_BYTES_PER_TRANSACTION,
    MAX_FOLDER_INDEX_BACKFILL_ROWS_PER_TRANSACTION, MAX_TASK_RESULT_CACHE_FACT,
};

pub(crate) const TENANT_GLOBAL_OWNER_ID: u64 = u64::MAX;
const COUNT_KEY: &[u8] = b"count";
const INDEX_SCAN_PAGE_ROWS: usize = 1_000;
const MAX_INDEX_SCAN_PAGES: usize = 1_024;
const ACTIVITY_CANDIDATE_MAGIC: &[u8; 8] = b"TDBACD01";
const ACTIVITY_CANDIDATE_STATE_MAGIC: &[u8; 8] = b"TDBACS01";
const ACTIVITY_CANDIDATE_STATE_KEY: &[u8] = b"complete";
const ACTIVITY_CANDIDATE_BUILDING_MAGIC: &[u8; 8] = b"TDBASB01";
const ACTIVITY_CANDIDATE_BUILDING_KEY: &[u8] = b"building";
const FOLDER_INDEX_MAGIC: &[u8; 8] = b"TDBFR001";
const FOLDER_INDEX_STATE_MAGIC: &[u8; 8] = b"TDBFRS01";
const FOLDER_INDEX_BUILDING_MAGIC: &[u8; 8] = b"TDBFRB01";
const MAX_FOLDER_ID_CHARACTERS: usize = 512;

#[derive(Clone, Debug, Eq, PartialEq)]
enum FolderIndexState {
    Absent,
    Building(Vec<u8>),
    Complete,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ActivityCandidateIndexState {
    Absent,
    Building(Vec<u8>),
    Complete,
}

pub(crate) struct ActivityCandidateBackfillBatch {
    pub processed_rows: usize,
    pub source_bytes: usize,
    pub complete: bool,
    pub changed: bool,
}

pub(crate) struct CreateRequest {
    pub conversation_id: String,
    pub title: String,
    pub settings_json: Vec<u8>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub committed_at_ms: u64,
}

pub(crate) struct SettingsUpdateRequest {
    pub conversation_id: String,
    pub updates_json: Vec<u8>,
    pub replace: bool,
    pub expected_settings_json: Option<Vec<u8>>,
    pub expected_revision: Option<u64>,
    pub committed_at_ms: u64,
}

pub(crate) struct MetadataUpdateRequest {
    pub conversation_id: String,
    pub title: Option<String>,
    pub expected_title: Option<String>,
    pub updated_at_ms: Option<u64>,
    pub committed_at_ms: u64,
}

pub(crate) struct DeleteRequest {
    pub conversation_id: String,
    pub deleted_at_ms: u64,
}

pub(crate) struct RestoreRequest {
    pub conversation_id: String,
    pub committed_at_ms: u64,
}

pub(crate) struct CloneRequest {
    pub source_conversation_id: String,
    pub destination_conversation_id: String,
    pub title: Option<String>,
    pub identity_seed: [u8; 32],
    pub committed_at_ms: u64,
}

pub(crate) struct PurgeRequest {
    pub conversation_id: String,
    pub purged_at_ms: u64,
}

pub(crate) struct TrashPruneRequest {
    pub deleted_before_ms: u64,
    pub maximum_conversations: usize,
}

#[derive(Clone, Debug)]
pub struct TurnDefaults {
    pub allow_create: bool,
    pub title: String,
    pub settings_json: Vec<u8>,
    pub created_at_ms: u64,
}

pub(crate) struct CatalogPageRequest {
    pub folder_id: Option<String>,
    pub before_updated_at_ms: Option<u64>,
    pub before_id: String,
    pub limit: usize,
    pub settings_keys: Option<Vec<String>>,
    pub exclude_workers: bool,
}

#[inline]
fn is_delegated_worker_id(conversation_id: &str) -> bool {
    conversation_id.starts_with("worker-")
}

#[inline]
fn is_delegated_worker_id_bytes(conversation_id: &[u8]) -> bool {
    conversation_id.starts_with(b"worker-")
}

#[derive(Clone, Copy)]
pub(crate) enum ListOrder {
    UpdatedDescending,
    IdAscending,
}

#[derive(Clone)]
pub(crate) struct ListRequest {
    pub project_path: Option<String>,
    pub title_contains: Option<String>,
    pub ids: Option<std::collections::BTreeSet<String>>,
    pub updated_at_gte: Option<i64>,
    pub updated_at_gt: Option<i64>,
    pub created_at_lt: Option<i64>,
    pub order: ListOrder,
    pub settings_keys: Option<Vec<String>>,
    pub include_messages: bool,
    pub limit: usize,
}

pub(crate) struct ActivityDatesRequest {
    pub updated_at_gte: i64,
    pub created_at_lt: Option<i64>,
    pub day_boundaries_ms: Vec<i64>,
    pub limit: usize,
}

pub(crate) struct TurnUsageRequest {
    pub conversation_id: String,
    pub timestamp_gte: i64,
    pub timestamp_lt: i64,
    pub title_fallback_characters: usize,
}

pub(crate) struct TaskResultParentSnapshot {
    conversation_id: String,
    header: Map<String, Value>,
    physical_version: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskResultCacheFacts {
    pub cache_prefix_hwm: Option<u64>,
    pub last_turn_cache_read: Option<u64>,
    /// Annex of `last_turn_cache_read`: every written last read replaces
    /// `cacheBaseline` with this object, or removes it when absent.
    pub cache_baseline: Option<Value>,
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn conflict() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "conversation already exists")
}

fn key(
    tenant_id: u64,
    owner_user_id: u64,
    namespace: &str,
    logical_key: &[u8],
) -> io::Result<EntityKey> {
    EntityKey::new(tenant_id, owner_user_id, namespace, logical_key)
}

fn decode_count(value: Option<Vec<u8>>) -> io::Result<u64> {
    match value {
        None => Ok(0),
        Some(value) => {
            let bytes: [u8; 8] = value
                .try_into()
                .map_err(|_| invalid_data("conversation count is malformed"))?;
            Ok(u64::from_le_bytes(bytes))
        }
    }
}

fn document_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_DOCUMENT_NAMESPACE,
        conversation_id.as_bytes(),
    )
}

pub(crate) fn active_exists(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<bool> {
    Ok(database
        .entity_get(transaction, &document_key(transaction, conversation_id)?)?
        .is_some())
}

fn trash_metadata_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_TRASH_METADATA_NAMESPACE,
        conversation_id.as_bytes(),
    )
}

fn execution_epoch_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_EXECUTION_EPOCH_NAMESPACE,
        conversation_id.as_bytes(),
    )
}

pub(crate) fn execution_epoch(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<u64> {
    match database.entity_get(
        transaction,
        &execution_epoch_key(transaction, conversation_id)?,
    )? {
        None => Ok(0),
        Some(value) => {
            let bytes: [u8; 8] = value
                .try_into()
                .map_err(|_| invalid_data("conversation execution epoch is malformed"))?;
            Ok(u64::from_le_bytes(bytes))
        }
    }
}

pub(crate) fn trash_pin_id(transaction: &AuthorityTransaction, conversation_id: &str) -> Vec<u8> {
    let mut pin_id = Vec::with_capacity(57);
    pin_id.extend_from_slice(b"trash/v1/");
    pin_id.extend_from_slice(&transaction.tenant_id().to_be_bytes());
    pin_id.extend_from_slice(&transaction.owner_user_id().to_be_bytes());
    pin_id.extend_from_slice(blake3::hash(conversation_id.as_bytes()).as_bytes());
    pin_id
}
fn trash_settings_overlay_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_TRASH_SETTINGS_OVERLAY_NAMESPACE,
        conversation_id.as_bytes(),
    )
}

fn read_trash_settings_overlay(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Option<Map<String, Value>>> {
    let overlay_key = trash_settings_overlay_key(transaction, conversation_id)?;
    let Some(raw) = database.entity_get(transaction, &overlay_key)? else {
        return Ok(None);
    };
    let settings = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("conversation trash settings overlay is malformed"))?;
    Ok(Some(settings))
}

fn replace_project_path_references(
    settings: &Map<String, Value>,
    old_path: &str,
    new_path: &str,
) -> Option<Map<String, Value>> {
    let mut rewritten = settings.clone();
    let mut changed = false;
    if rewritten.get("projectPath").and_then(Value::as_str) == Some(old_path) {
        rewritten.insert("projectPath".to_owned(), Value::String(new_path.to_owned()));
        changed = true;
    }
    for plane in ["projectPaths", "readOnlyPaths"] {
        let Some(values) = rewritten.get(plane).and_then(Value::as_array) else {
            continue;
        };
        if !values.iter().any(|item| item.as_str() == Some(old_path)) {
            continue;
        }
        let mut deduplicated: Vec<Value> = Vec::with_capacity(values.len());
        for item in values {
            let candidate = if item.as_str() == Some(old_path) {
                Value::String(new_path.to_owned())
            } else {
                item.clone()
            };
            if !deduplicated.contains(&candidate) {
                deduplicated.push(candidate);
            }
        }
        rewritten.insert(plane.to_owned(), Value::Array(deduplicated));
        changed = true;
    }
    changed.then_some(rewritten)
}

fn trash_age_index_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    deleted_at_ms: u64,
) -> io::Result<EntityKey> {
    let mut logical_key = Vec::with_capacity(10 + conversation_id.len());
    logical_key.extend_from_slice(&deleted_at_ms.to_be_bytes());
    logical_key.extend_from_slice(
        &u16::try_from(conversation_id.len())
            .map_err(|_| invalid_input("conversation identity exceeds its bound"))?
            .to_be_bytes(),
    );
    logical_key.extend_from_slice(conversation_id.as_bytes());
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_TRASH_AGE_INDEX_NAMESPACE,
        &logical_key,
    )
}

fn decode_trash_age_index_key(key: &EntityKey) -> io::Result<(u64, String)> {
    let encoded = key.key_bytes();
    if encoded.len() < 10 {
        return Err(invalid_data("conversation trash age key is malformed"));
    }
    let deleted_at_ms = u64::from_be_bytes(
        encoded[..8]
            .try_into()
            .map_err(|_| invalid_data("conversation trash age key is malformed"))?,
    );
    let identity_bytes = u16::from_be_bytes(
        encoded[8..10]
            .try_into()
            .map_err(|_| invalid_data("conversation trash age key is malformed"))?,
    ) as usize;
    if deleted_at_ms == 0 || encoded.len() != 10 + identity_bytes {
        return Err(invalid_data("conversation trash age key is malformed"));
    }
    let conversation_id = std::str::from_utf8(&encoded[10..])
        .map_err(|_| invalid_data("conversation trash identity is not UTF-8"))?
        .to_owned();
    if conversation_id.is_empty() {
        return Err(invalid_data("conversation trash identity is empty"));
    }
    Ok((deleted_at_ms, conversation_id))
}

fn recoverable_ranges(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    updated_at_ms: u64,
) -> io::Result<Vec<(EntityKey, EntityKey)>> {
    let mut ranges = crate::turn::conversation_recoverable_ranges(transaction, conversation_id)?;
    ranges.extend(crate::frozen_transcript::recoverable_ranges(
        transaction,
        conversation_id,
    )?);
    ranges.push(document_key(transaction, conversation_id)?.exact_range()?);
    ranges.push(execution_epoch_key(transaction, conversation_id)?.exact_range()?);
    ranges.push(
        updated_index_key(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            updated_at_ms,
            conversation_id,
        )?
        .exact_range()?,
    );
    ranges.push(
        activity_candidate_key(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            updated_at_ms,
            conversation_id,
        )?
        .exact_range()?,
    );
    ranges.push(
        folder_index_key(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            conversation_id,
        )?
        .exact_range()?,
    );
    ranges.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(ranges)
}

fn updated_index_key(
    tenant_id: u64,
    owner_user_id: u64,
    updated_at_ms: u64,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    let mut encoded = Vec::with_capacity(9 + conversation_id.len() * 2);
    encoded.extend_from_slice(&(!updated_at_ms).to_be_bytes());
    for byte in conversation_id.as_bytes() {
        encoded.extend_from_slice(&[!byte, 0]);
    }
    // Continuation pairs sort before this terminator, reversing prefix order
    // as well as differing bytes (SQL: updated DESC, id DESC).
    encoded.push(u8::MAX);
    key(
        tenant_id,
        owner_user_id,
        CONVERSATION_UPDATED_INDEX_NAMESPACE,
        &encoded,
    )
}

fn activity_candidate_key(
    tenant_id: u64,
    owner_user_id: u64,
    _updated_at_ms: u64,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    // The timestamp belongs in the value: rekeying on every streamed update
    // leaves an unbounded history of tombstones in the scan path.
    EntityKey::new(
        tenant_id,
        owner_user_id,
        CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE,
        conversation_id.as_bytes(),
    )
}

fn activity_candidate_state_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_ACTIVITY_CANDIDATE_STATE_NAMESPACE,
        ACTIVITY_CANDIDATE_STATE_KEY,
    )
}

fn activity_candidate_building_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_ACTIVITY_CANDIDATE_STATE_NAMESPACE,
        ACTIVITY_CANDIDATE_BUILDING_KEY,
    )
}

fn encode_activity_candidate_cursor(cursor: &[u8]) -> io::Result<Vec<u8>> {
    let cursor_length = u16::try_from(cursor.len())
        .map_err(|_| invalid_data("conversation activity backfill cursor exceeds its bound"))?;
    let mut encoded = Vec::with_capacity(10 + cursor.len());
    encoded.extend_from_slice(ACTIVITY_CANDIDATE_BUILDING_MAGIC);
    encoded.extend_from_slice(&cursor_length.to_be_bytes());
    encoded.extend_from_slice(cursor);
    Ok(encoded)
}

fn decode_activity_candidate_cursor(encoded: &[u8]) -> io::Result<Vec<u8>> {
    if encoded.len() < 10 || &encoded[..8] != ACTIVITY_CANDIDATE_BUILDING_MAGIC {
        return Err(invalid_data(
            "conversation activity backfill state is malformed",
        ));
    }
    let cursor_length = u16::from_be_bytes(
        encoded[8..10]
            .try_into()
            .map_err(|_| invalid_data("conversation activity backfill state is malformed"))?,
    ) as usize;
    if encoded.len() != 10 + cursor_length {
        return Err(invalid_data(
            "conversation activity backfill state is malformed",
        ));
    }
    Ok(encoded[10..].to_vec())
}

fn activity_candidate_index_state(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<ActivityCandidateIndexState> {
    database.flush_deferred_indexes(transaction)?;
    let complete = database.entity_get(transaction, &activity_candidate_state_key(transaction)?)?;
    let building =
        database.entity_get(transaction, &activity_candidate_building_key(transaction)?)?;
    match (complete, building) {
        (None, None) => Ok(ActivityCandidateIndexState::Absent),
        (Some(value), None) if value == ACTIVITY_CANDIDATE_STATE_MAGIC => {
            Ok(ActivityCandidateIndexState::Complete)
        }
        (None, Some(value)) => {
            decode_activity_candidate_cursor(&value).map(ActivityCandidateIndexState::Building)
        }
        (Some(_), None) => Err(invalid_data(
            "conversation activity candidate state is malformed",
        )),
        (Some(_), Some(_)) => Err(invalid_data(
            "conversation activity candidate states overlap",
        )),
    }
}

fn activity_candidate_index_is_complete(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<bool> {
    Ok(matches!(
        activity_candidate_index_state(database, transaction)?,
        ActivityCandidateIndexState::Complete
    ))
}

fn activity_candidate_index_is_maintained(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<bool> {
    // Fast path: the steady state is Complete, and the complete marker alone
    // proves maintenance. The building key is only consulted when the
    // complete marker is absent, preserving the full state machine's
    // malformed/overlap detection off the hot path.
    if let Some(value) =
        database.entity_get(transaction, &activity_candidate_state_key(transaction)?)?
    {
        if value == ACTIVITY_CANDIDATE_STATE_MAGIC {
            return Ok(true);
        }
        return Err(invalid_data(
            "conversation activity candidate state is malformed",
        ));
    }
    match database.entity_get(transaction, &activity_candidate_building_key(transaction)?)? {
        None => Ok(false),
        Some(value) => {
            decode_activity_candidate_cursor(&value)?;
            Ok(true)
        }
    }
}

fn owner_has_trashed_conversations(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<bool> {
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_TRASH_METADATA_NAMESPACE,
        b"",
    )?;
    Ok(!database
        .entity_scan(transaction, &start, &end, 1)?
        .is_empty())
}

fn encode_activity_candidate(
    conversation_id: &str,
    created_at_ms: u64,
    updated_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let identity_bytes = u16::try_from(conversation_id.len())
        .map_err(|_| invalid_input("conversation identity exceeds its bound"))?;
    let mut encoded = Vec::with_capacity(26 + conversation_id.len());
    encoded.extend_from_slice(ACTIVITY_CANDIDATE_MAGIC);
    encoded.extend_from_slice(&created_at_ms.to_be_bytes());
    encoded.extend_from_slice(&updated_at_ms.to_be_bytes());
    encoded.extend_from_slice(&identity_bytes.to_be_bytes());
    encoded.extend_from_slice(conversation_id.as_bytes());
    Ok(encoded)
}

fn decode_activity_candidate(encoded: &[u8]) -> io::Result<(String, u64, u64)> {
    if encoded.len() < 26 || &encoded[..8] != ACTIVITY_CANDIDATE_MAGIC {
        return Err(invalid_data("conversation activity candidate is malformed"));
    }
    let created_at_ms = u64::from_be_bytes(
        encoded[8..16]
            .try_into()
            .map_err(|_| invalid_data("conversation activity candidate is malformed"))?,
    );
    let updated_at_ms = u64::from_be_bytes(
        encoded[16..24]
            .try_into()
            .map_err(|_| invalid_data("conversation activity candidate is malformed"))?,
    );
    let identity_bytes = u16::from_be_bytes(
        encoded[24..26]
            .try_into()
            .map_err(|_| invalid_data("conversation activity candidate is malformed"))?,
    ) as usize;
    if encoded.len() != 26 + identity_bytes {
        return Err(invalid_data("conversation activity candidate is malformed"));
    }
    let conversation_id = std::str::from_utf8(&encoded[26..])
        .map_err(|_| invalid_data("conversation activity identity is not UTF-8"))?
        .to_owned();
    if conversation_id.is_empty() {
        return Err(invalid_data("conversation activity identity is empty"));
    }
    Ok((conversation_id, created_at_ms, updated_at_ms))
}

fn put_activity_candidate_if_maintained(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    created_at_ms: u64,
    updated_at_ms: u64,
) -> io::Result<()> {
    if activity_candidate_index_is_maintained(database, transaction)? {
        database.entity_put(
            transaction,
            activity_candidate_key(
                transaction.tenant_id(),
                transaction.owner_user_id(),
                updated_at_ms,
                conversation_id,
            )?,
            encode_activity_candidate(conversation_id, created_at_ms, updated_at_ms)?,
        )?;
    }
    Ok(())
}

fn rekey_activity_candidate_if_maintained(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    created_at_ms: u64,
    _previous_updated_at_ms: u64,
    updated_at_ms: u64,
) -> io::Result<()> {
    if activity_candidate_index_is_maintained(database, transaction)? {
        // The candidate key is timestamp-free by design (the timestamp lives
        // in the value to avoid tombstone history), so the old and new keys
        // are identical: the put alone rekeys, no delete is needed.
        database.entity_put(
            transaction,
            activity_candidate_key(
                transaction.tenant_id(),
                transaction.owner_user_id(),
                updated_at_ms,
                conversation_id,
            )?,
            encode_activity_candidate(conversation_id, created_at_ms, updated_at_ms)?,
        )?;
    }
    Ok(())
}

fn header_folder_id(header: &Map<String, Value>) -> Option<&str> {
    let folder = header
        .get("settings")
        .and_then(Value::as_object)
        .and_then(|settings| settings.get("folderId"))
        .and_then(Value::as_str)?;
    (!folder.is_empty()
        && folder.chars().count() <= MAX_FOLDER_ID_CHARACTERS
        && folder.len() <= u16::MAX as usize)
        .then_some(folder)
}

fn folder_index_key(
    tenant_id: u64,
    owner_user_id: u64,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    EntityKey::new(
        tenant_id,
        owner_user_id,
        CONVERSATION_FOLDER_INDEX_NAMESPACE,
        conversation_id.as_bytes(),
    )
}

fn folder_index_state_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_FOLDER_INDEX_STATE_NAMESPACE,
        ACTIVITY_CANDIDATE_STATE_KEY,
    )
}

fn folder_index_building_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_FOLDER_INDEX_STATE_NAMESPACE,
        ACTIVITY_CANDIDATE_BUILDING_KEY,
    )
}

fn encode_folder_membership(folder_id: Option<&str>) -> io::Result<Vec<u8>> {
    let bytes = folder_id.map(str::as_bytes).unwrap_or(&[]);
    let len = u16::try_from(bytes.len())
        .map_err(|_| invalid_input("conversation folder identity exceeds its bound"))?;
    let mut encoded = Vec::with_capacity(FOLDER_INDEX_MAGIC.len() + 2 + bytes.len());
    encoded.extend_from_slice(FOLDER_INDEX_MAGIC);
    encoded.extend_from_slice(&len.to_be_bytes());
    encoded.extend_from_slice(bytes);
    Ok(encoded)
}

fn decode_folder_membership(encoded: &[u8]) -> io::Result<Option<String>> {
    if encoded.len() < 10 || &encoded[..8] != FOLDER_INDEX_MAGIC {
        return Err(invalid_data("conversation folder membership is malformed"));
    }
    let len = u16::from_be_bytes(
        encoded[8..10]
            .try_into()
            .map_err(|_| invalid_data("conversation folder membership is malformed"))?,
    ) as usize;
    if encoded.len() != 10 + len {
        return Err(invalid_data("conversation folder membership is malformed"));
    }
    if len == 0 {
        return Ok(None);
    }
    let folder = std::str::from_utf8(&encoded[10..])
        .map_err(|_| invalid_data("conversation folder identity is not UTF-8"))?;
    if folder.is_empty() || folder.chars().count() > MAX_FOLDER_ID_CHARACTERS {
        return Err(invalid_data("conversation folder membership is malformed"));
    }
    Ok(Some(folder.to_owned()))
}

fn encode_folder_index_cursor(cursor: &[u8]) -> io::Result<Vec<u8>> {
    let cursor_length = u16::try_from(cursor.len())
        .map_err(|_| invalid_data("conversation folder backfill cursor exceeds its bound"))?;
    let mut encoded = Vec::with_capacity(10 + cursor.len());
    encoded.extend_from_slice(FOLDER_INDEX_BUILDING_MAGIC);
    encoded.extend_from_slice(&cursor_length.to_be_bytes());
    encoded.extend_from_slice(cursor);
    Ok(encoded)
}

fn decode_folder_index_cursor(encoded: &[u8]) -> io::Result<Vec<u8>> {
    if encoded.len() < 10 || &encoded[..8] != FOLDER_INDEX_BUILDING_MAGIC {
        return Err(invalid_data(
            "conversation folder backfill state is malformed",
        ));
    }
    let cursor_length = u16::from_be_bytes(
        encoded[8..10]
            .try_into()
            .map_err(|_| invalid_data("conversation folder backfill state is malformed"))?,
    ) as usize;
    if encoded.len() != 10 + cursor_length {
        return Err(invalid_data(
            "conversation folder backfill state is malformed",
        ));
    }
    Ok(encoded[10..].to_vec())
}

fn folder_index_state(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<FolderIndexState> {
    database.flush_deferred_indexes(transaction)?;
    let complete = database.entity_get(transaction, &folder_index_state_key(transaction)?)?;
    let building = database.entity_get(transaction, &folder_index_building_key(transaction)?)?;
    match (complete, building) {
        (None, None) => Ok(FolderIndexState::Absent),
        (Some(value), None) if value == FOLDER_INDEX_STATE_MAGIC => Ok(FolderIndexState::Complete),
        (None, Some(value)) => decode_folder_index_cursor(&value).map(FolderIndexState::Building),
        (Some(_), None) => Err(invalid_data(
            "conversation folder membership state is malformed",
        )),
        (Some(_), Some(_)) => Err(invalid_data(
            "conversation folder membership states overlap",
        )),
    }
}

fn mark_folder_index_complete(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<()> {
    if database
        .entity_get(transaction, &folder_index_building_key(transaction)?)?
        .is_some()
    {
        database.entity_delete(transaction, folder_index_building_key(transaction)?)?;
    }
    database.entity_put(
        transaction,
        folder_index_state_key(transaction)?,
        FOLDER_INDEX_STATE_MAGIC.to_vec(),
    )
}

fn put_folder_membership_value(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    folder_id: Option<&str>,
) -> io::Result<()> {
    database.entity_put(
        transaction,
        folder_index_key(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            conversation_id,
        )?,
        encode_folder_membership(folder_id)?,
    )
}

fn put_folder_membership_for_header(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    header: &Map<String, Value>,
) -> io::Result<()> {
    put_folder_membership_value(
        database,
        transaction,
        conversation_id,
        header_folder_id(header),
    )
}

/// Drive at most one bounded folder-membership backfill batch for an authority
/// created before the derived index existed. The index is an additive sibling
/// of the activity candidate index; complete owners never scan here.
pub(super) fn advance_folder_index_backfill(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<()> {
    let state = folder_index_state(database, transaction)?;
    let cursor = match state {
        FolderIndexState::Complete => return Ok(()),
        FolderIndexState::Absent => Vec::new(),
        FolderIndexState::Building(cursor) => cursor,
    };
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let (mut start, end) = EntityKey::prefix_range(
        tenant_id,
        owner_user_id,
        CONVERSATION_DOCUMENT_NAMESPACE,
        b"",
    )?;
    if !cursor.is_empty() {
        let mut after = cursor;
        after.push(0);
        start = key(
            tenant_id,
            owner_user_id,
            CONVERSATION_DOCUMENT_NAMESPACE,
            &after,
        )?;
    }
    let rows = database.entity_scan(
        transaction,
        &start,
        &end,
        MAX_FOLDER_INDEX_BACKFILL_ROWS_PER_TRANSACTION,
    )?;
    for (source_key, stored) in &rows {
        let (conversation_id, header) =
            header_from_index_value(database, tenant_id, owner_user_id, stored)?;
        if document_key(transaction, &conversation_id)? != *source_key {
            return Err(invalid_data(
                "conversation folder backfill document identity is inconsistent",
            ));
        }
        put_folder_membership_for_header(database, transaction, &conversation_id, &header)?;
    }
    if rows.len() < MAX_FOLDER_INDEX_BACKFILL_ROWS_PER_TRANSACTION {
        mark_folder_index_complete(database, transaction)?;
    } else if let Some((last_key, _)) = rows.last() {
        let cursor = encode_folder_index_cursor(last_key.key_bytes())?;
        database.entity_put(transaction, folder_index_building_key(transaction)?, cursor)?;
    }
    Ok(())
}

fn after_index_key(
    key: &EntityKey,
    tenant_id: u64,
    owner_user_id: u64,
    namespace: &str,
) -> io::Result<EntityKey> {
    let mut successor = key.key_bytes().to_vec();
    successor.push(0);
    EntityKey::new(tenant_id, owner_user_id, namespace, &successor)
}

fn header_from_index_value(
    database: &AuthorityDatabase,
    tenant_id: u64,
    owner_user_id: u64,
    stored: &[u8],
) -> io::Result<(String, serde_json::Map<String, Value>)> {
    let (logical_key, header, _) =
        header_from_index_value_with_bytes(database, tenant_id, owner_user_id, stored)?;
    Ok((logical_key, header))
}

fn header_from_index_value_with_bytes(
    database: &AuthorityDatabase,
    tenant_id: u64,
    owner_user_id: u64,
    stored: &[u8],
) -> io::Result<(String, serde_json::Map<String, Value>, usize)> {
    let (logical_key, value) = crate::versioned_document::materialize_stored_document(
        database,
        tenant_id,
        owner_user_id,
        stored,
        "conversations",
    )?;
    let header = serde_json::from_slice::<Value>(&value)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("conversation covering index value is malformed"))?;
    if header.get("id").and_then(Value::as_str) != Some(&logical_key)
        || header.get("user_id").and_then(Value::as_u64) != Some(owner_user_id)
    {
        return Err(invalid_data(
            "conversation covering index identity is malformed",
        ));
    }
    Ok((logical_key, header, value.len()))
}

fn project_header(
    mut header: serde_json::Map<String, Value>,
    settings_keys: Option<&[String]>,
) -> io::Result<Value> {
    if let Some(settings_keys) = settings_keys {
        let settings = header
            .get("settings")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
        let selected = settings_keys
            .iter()
            .filter_map(|key| settings.get(key).cloned().map(|value| (key.clone(), value)))
            .collect();
        header.insert("settings".to_owned(), Value::Object(selected));
    }
    header.insert("search_text".to_owned(), Value::String(String::new()));
    Ok(json!({"metadata": header, "messages": [], "source": "sidecar"}))
}

fn load_header(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Option<(serde_json::Map<String, Value>, u64)>> {
    let key = document_key(transaction, conversation_id)?;
    // Single-parse hot path: the projection envelope the generic get used to
    // build (parse -> re-serialize -> parse -> clone) collapses into one parse
    // whose object map is moved out untouched.
    let (value, physical_version) = match crate::versioned_document::get_value_with_version(
        database,
        transaction,
        &key,
        "conversations",
        conversation_id,
    )? {
        None => return Ok(None),
        Some(parts) => parts,
    };
    let header = match serde_json::from_slice::<Value>(&value) {
        Ok(Value::Object(header)) => header,
        _ => return Err(invalid_data("conversation header is malformed")),
    };
    Ok(Some((header, physical_version)))
}

/// Settings that attribute usage to a model when its Turn names none.
const TURN_USAGE_SETTINGS_FIELDS: [&str; 3] = ["model", "preset", "effort"];

/// `conversation.turn_usage`: header fields plus the usage rows of one
/// conversation's main-lane messages in a turn-time window (docs/STORAGE.md
/// "Per-Turn usage projection"). No transcript content is returned.
pub(crate) fn turn_usage(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &TurnUsageRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    let conversation_id = request.conversation_id.as_str();
    let Some((header, _physical_version)) = load_header(database, transaction, conversation_id)?
    else {
        return Ok(None);
    };
    let title = header
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("conversation header text field is malformed"))?;
    let (Some(created_at), Some(updated_at)) = (
        header.get("created_at").and_then(Value::as_u64),
        header.get("updated_at").and_then(Value::as_u64),
    ) else {
        return Err(invalid_data(
            "conversation header integer field is malformed",
        ));
    };
    let settings = header
        .get("settings")
        .and_then(Value::as_object)
        .filter(|_| header.get("id").and_then(Value::as_str) == Some(conversation_id))
        .ok_or_else(|| invalid_data("conversation header identity is malformed"))?;
    let attribution: Map<String, Value> = TURN_USAGE_SETTINGS_FIELDS
        .iter()
        .filter_map(|field| {
            settings
                .get(*field)
                .map(|value| ((*field).to_owned(), value.clone()))
        })
        .collect();
    let window = (request.timestamp_gte, request.timestamp_lt);
    let characters = if title.is_empty() {
        request.title_fallback_characters
    } else {
        0
    };
    let (message_count, rows, title_fallback) = match crate::turn::usage_projection::main_lane(
        database,
        transaction,
        conversation_id,
        window,
        characters,
        deadline_elapsed,
    )? {
        Some(lane) => (lane.message_count, lane.rows, lane.title_fallback),
        None => {
            // A frozen pre-Turn archive keeps raw message timestamps; only a
            // non-zero integer outside the window proves a row irrelevant.
            let mut rows = Vec::new();
            let mut title_fallback = String::new();
            let count = crate::frozen_transcript::for_each_message(
                database,
                transaction,
                conversation_id,
                &mut |index, message| {
                    let Value::Object(message) = message else {
                        return Err(invalid_data("frozen transcript message is malformed"));
                    };
                    if index == 0 && characters != 0 {
                        title_fallback =
                            crate::turn::usage_projection::content_prefix(&message, characters);
                    }
                    let timestamp = message.get("timestamp").cloned();
                    let integer = timestamp
                        .as_ref()
                        .and_then(|value| {
                            value
                                .as_i64()
                                .map(i128::from)
                                .or_else(|| value.as_u64().map(i128::from))
                        })
                        .filter(|time| *time != 0);
                    if integer
                        .is_some_and(|time| !crate::turn::usage_projection::in_window(time, window))
                    {
                        return Ok(());
                    }
                    if let Some(row) =
                        crate::turn::usage_projection::usage_row(&message, index as u64, timestamp)
                    {
                        rows.push(row);
                    }
                    Ok(())
                },
            )?;
            (count.unwrap_or(0) as u64, rows, title_fallback)
        }
    };
    let response = json!({
        "metadata": {
            "id": conversation_id,
            "title": title,
            "created_at": created_at,
            "updated_at": updated_at,
            "settings": attribution,
        },
        "message_count": message_count,
        "title_fallback": title_fallback,
        "turns": rows,
    });
    let encoded = serde_json::to_vec(&response)
        .map_err(|_| invalid_data("conversation usage cannot be encoded"))?;
    if encoded.len() > crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "conversation usage exceeds its bounded streamed payload",
        ));
    }
    Ok(Some(encoded))
}

pub(crate) fn require_active(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<()> {
    if load_header(database, transaction, conversation_id)?.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "conversation not found",
        ));
    }
    Ok(())
}

pub(crate) fn is_active(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<bool> {
    Ok(load_header(database, transaction, conversation_id)?.is_some())
}

pub(crate) fn task_result_parent_snapshot(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Option<TaskResultParentSnapshot>> {
    let Some((header, physical_version)) = load_header(database, transaction, conversation_id)?
    else {
        return Ok(None);
    };
    if header.get("id").and_then(Value::as_str) != Some(conversation_id)
        || header.get("user_id").and_then(Value::as_u64) != Some(transaction.owner_user_id())
    {
        return Err(invalid_data("task result parent identity is malformed"));
    }
    if !header.get("settings").is_some_and(Value::is_object) {
        return Err(invalid_data("conversation settings are malformed"));
    }
    Ok(Some(TaskResultParentSnapshot {
        conversation_id: conversation_id.to_owned(),
        header,
        physical_version,
    }))
}

fn task_result_bounded_cache_fact(settings: &Map<String, Value>, field: &str) -> u64 {
    settings
        .get(field)
        .and_then(Value::as_u64)
        .filter(|value| (1..=MAX_TASK_RESULT_CACHE_FACT).contains(value))
        .unwrap_or(0)
}

pub(crate) fn merge_task_result_cache_facts(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    mut parent: TaskResultParentSnapshot,
    requested: TaskResultCacheFacts,
    ambiguous_replay: bool,
    committed_at_ms: u64,
) -> io::Result<TaskResultCacheFacts> {
    let mut settings = parent
        .header
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
    let mut changed = false;
    let cache_prefix_hwm = requested.cache_prefix_hwm.map(|requested| {
        let current = task_result_bounded_cache_fact(&settings, "cachePrefixHWM");
        let merged = current.max(requested);
        if merged != current {
            settings.insert("cachePrefixHWM".to_owned(), Value::from(merged));
            changed = true;
        }
        merged
    });
    let requested_baseline = requested.cache_baseline;
    let last_turn_cache_read = requested.last_turn_cache_read.map(|requested| {
        let current = settings
            .get("lastTurnCacheRead")
            .and_then(Value::as_u64)
            .filter(|value| *value <= MAX_TASK_RESULT_CACHE_FACT);
        let merged = if ambiguous_replay {
            current.unwrap_or(requested)
        } else {
            requested
        };
        if Some(merged) != current {
            settings.insert("lastTurnCacheRead".to_owned(), Value::from(merged));
            changed = true;
        }
        if !ambiguous_replay || current.is_none() {
            let baseline_differs = settings.get("cacheBaseline") != requested_baseline.as_ref();
            if baseline_differs {
                match &requested_baseline {
                    Some(baseline) => {
                        settings.insert("cacheBaseline".to_owned(), baseline.clone());
                    }
                    None => {
                        settings.remove("cacheBaseline");
                    }
                }
                changed = true;
            }
        }
        merged
    });
    let cache_baseline = last_turn_cache_read
        .and(settings.get("cacheBaseline"))
        .filter(|baseline| baseline.is_object())
        .cloned();
    if changed {
        let updated_at_ms = parent
            .header
            .get("updated_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
        parent
            .header
            .insert("settings".to_owned(), Value::Object(settings));
        let index_value = store_header(
            database,
            transaction,
            &parent.conversation_id,
            parent.header,
            parent.physical_version,
            committed_at_ms,
        )?;
        database.entity_put(
            transaction,
            updated_index_key(
                transaction.tenant_id(),
                transaction.owner_user_id(),
                updated_at_ms,
                &parent.conversation_id,
            )?,
            index_value,
        )?;
    }
    Ok(TaskResultCacheFacts {
        cache_prefix_hwm,
        last_turn_cache_read,
        cache_baseline,
    })
}

pub(crate) fn search_projection_header(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Option<(u64, String)>> {
    let Some((header, _)) = load_header(database, transaction, conversation_id)? else {
        return Ok(None);
    };
    if header.get("id").and_then(Value::as_str) != Some(conversation_id)
        || header.get("user_id").and_then(Value::as_u64) != Some(transaction.owner_user_id())
    {
        return Err(invalid_data(
            "conversation search source identity is malformed",
        ));
    }
    header
        .get("updated_at")
        .and_then(Value::as_u64)
        .map(|time| {
            Some((
                time,
                header
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ))
        })
        .ok_or_else(|| invalid_data("conversation search source timestamp is malformed"))
}

/// Store the header after an in-transaction `load_header`: the load already
/// registered the document key's point witness on this transaction's
/// snapshot, so the put neither re-reads the key for its CAS check (the
/// caller-supplied version is the same snapshot's value) nor re-parses the
/// machine-produced JSON for validation. OCC conflict detection is identical:
/// a concurrent commit still invalidates the load's witness. `restore` is the
/// one exception caller — see `store_header_with_cas_read`.
fn store_header(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    header: serde_json::Map<String, Value>,
    expected_physical_version: u64,
    committed_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let recency_updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let key = document_key(transaction, conversation_id)?;
    let value_json = serde_json::to_vec(&Value::Object(header))
        .map_err(|_| invalid_data("conversation header cannot be encoded"))?;
    let stored_envelope = crate::versioned_document::put_known_version_returning_envelope(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key,
            namespace: "conversations".to_owned(),
            logical_key: conversation_id.to_owned(),
            value_json,
            expected_version: Some(expected_physical_version),
            updated_at_ms: committed_at_ms,
        },
        expected_physical_version,
    )?;
    // Recency-directory maintenance rides the same transaction as the header
    // write (docs/TOFUDB_RECENCY_DIRECTORY.md): upsert with the exact sort
    // key the legacy sidebar comparator reads.
    recency::note_upsert(
        database,
        transaction,
        conversation_id,
        recency_updated_at_ms,
    )?;
    Ok(stored_envelope)
}

/// Legacy header store for callers that did NOT read the document in this
/// transaction (restore reads it through the trash capsule's snapshot
/// transaction instead). The put performs the generic CAS read so the
/// document key's point witness is registered on this transaction.
fn store_header_with_cas_read(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    header: serde_json::Map<String, Value>,
    expected_physical_version: u64,
    committed_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let recency_updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let key = document_key(transaction, conversation_id)?;
    let value_json = serde_json::to_vec(&Value::Object(header))
        .map_err(|_| invalid_data("conversation header cannot be encoded"))?;
    let (_, stored_envelope) = crate::versioned_document::put_returning_envelope(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key,
            namespace: "conversations".to_owned(),
            logical_key: conversation_id.to_owned(),
            value_json,
            expected_version: Some(expected_physical_version),
            updated_at_ms: committed_at_ms,
        },
    )?;
    recency::note_upsert(
        database,
        transaction,
        conversation_id,
        recency_updated_at_ms,
    )?;
    Ok(stored_envelope)
}

#[cfg(test)]
fn stored_document_envelope(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Vec<u8>> {
    let key = document_key(transaction, conversation_id)?;
    database
        .entity_get(transaction, &key)?
        .ok_or_else(|| invalid_data("staged conversation document disappeared"))
}

pub(crate) fn ensure_for_turn(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    defaults: &TurnDefaults,
    now_ms: u64,
    committed_at_ms: u64,
) -> io::Result<()> {
    if load_header(database, transaction, conversation_id)?.is_none() {
        if !defaults.allow_create {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "conversation not found",
            ));
        }
        create(
            database,
            transaction,
            &CreateRequest {
                conversation_id: conversation_id.to_owned(),
                title: defaults.title.chars().take(500).collect(),
                settings_json: defaults.settings_json.clone(),
                created_at_ms: defaults.created_at_ms,
                updated_at_ms: now_ms,
                committed_at_ms,
            },
        )?;
    }
    let incoming = serde_json::from_slice::<Value>(&defaults.settings_json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("turn conversation defaults are malformed"))?;
    if incoming.is_empty() {
        return Ok(());
    }
    let (mut header, physical_version) = load_header(database, transaction, conversation_id)?
        .ok_or_else(|| invalid_data("turn conversation header disappeared"))?;
    let previous_folder_id = header_folder_id(&header).map(str::to_owned);
    let mut settings = header
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
    settings.extend(
        incoming
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    settings.remove("activeTaskId");
    tofu_contracts::conversation_settings::normalize_conversation_model_choice(
        &mut settings,
        Some(&incoming),
    );
    header.insert("settings".to_owned(), Value::Object(settings));
    let folder_id = header_folder_id(&header).map(str::to_owned);
    store_header(
        database,
        transaction,
        conversation_id,
        header,
        physical_version,
        committed_at_ms,
    )?;
    if folder_id != previous_folder_id {
        put_folder_membership_value(database, transaction, conversation_id, folder_id.as_deref())?;
    }
    Ok(())
}

/// Preserve catalog recency during derived translation writes while advancing revision.
pub(crate) fn activity_timestamp(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<u64> {
    let (header, _) = load_header(database, transaction, conversation_id)?
        .ok_or_else(|| invalid_data("conversation header disappeared"))?;
    header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation activity timestamp is malformed"))
}

pub(crate) fn advance_for_turn(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    now_ms: u64,
    committed_at_ms: u64,
    increment_message_count: bool,
) -> io::Result<u64> {
    advance_for_turn_with_search_dirty(
        database,
        transaction,
        conversation_id,
        now_ms,
        committed_at_ms,
        increment_message_count,
        true,
    )
}

/// Variant of `advance_for_turn` allowing mid-stream non-terminal Turn deltas
/// to advance conversation revision/recency without waking the full-text search
/// indexer on every token (search is marked dirty on attempt start and terminal
/// settlement).
pub(crate) fn advance_for_turn_with_search_dirty(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    now_ms: u64,
    committed_at_ms: u64,
    increment_message_count: bool,
    mark_search_dirty: bool,
) -> io::Result<u64> {
    advance_for_turn_changes(
        database,
        transaction,
        conversation_id,
        now_ms,
        committed_at_ms,
        u64::from(increment_message_count),
        1,
        mark_search_dirty,
    )
}

pub(crate) fn advance_for_turns(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    now_ms: u64,
    committed_at_ms: u64,
    added_main_turns: u64,
) -> io::Result<u64> {
    advance_for_turn_changes(
        database,
        transaction,
        conversation_id,
        now_ms,
        committed_at_ms,
        added_main_turns,
        1,
        true,
    )
}

/// One explicitly atomic Turn frame preserves every logical revision while
/// publishing only the final header and derived activity/recency indexes.
#[cfg(test)]
pub(crate) fn advance_for_turn_event_frame(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    now_ms: u64,
    revisions: u64,
) -> io::Result<u64> {
    if revisions == 0 {
        return Err(invalid_input("empty Turn execution frame"));
    }
    advance_for_turn_changes(
        database,
        transaction,
        conversation_id,
        now_ms,
        now_ms,
        0,
        revisions,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn advance_for_turn_changes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    now_ms: u64,
    committed_at_ms: u64,
    added_main_turns: u64,
    revisions: u64,
    mark_search_dirty: bool,
) -> io::Result<u64> {
    let (mut header, physical_version) = load_header(database, transaction, conversation_id)?
        .ok_or_else(|| invalid_data("turn conversation header disappeared"))?;
    let previous_updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let created_at_ms = header
        .get("created_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
    let revision = header
        .get("rev")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_add(revisions))
        .ok_or_else(|| invalid_data("conversation revision overflow"))?;
    let message_count = header
        .get("msg_count")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_add(added_main_turns))
        .ok_or_else(|| invalid_data("conversation message count overflow"))?;
    header.insert("rev".to_owned(), Value::from(revision));
    header.insert("msg_count".to_owned(), Value::from(message_count));
    header.insert("updated_at".to_owned(), Value::from(now_ms));
    let index_value = store_header(
        database,
        transaction,
        conversation_id,
        header,
        physical_version,
        committed_at_ms,
    )?;
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    database.entity_delete(
        transaction,
        updated_index_key(
            tenant_id,
            owner_user_id,
            previous_updated_at_ms,
            conversation_id,
        )?,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(tenant_id, owner_user_id, now_ms, conversation_id)?,
        index_value,
    )?;
    rekey_activity_candidate_if_maintained(
        database,
        transaction,
        conversation_id,
        created_at_ms,
        previous_updated_at_ms,
        now_ms,
    )?;
    if mark_search_dirty {
        crate::search_dirty::mark_recency(database, transaction, conversation_id)?;
    }
    Ok(revision)
}

/// Fused hot-path equivalent of `ensure_for_turn` + `execution_epoch` +
/// `advance_for_turn` for `turn.append_settled`: the conversation header is
/// loaded and stored once per append when the conversation already exists
/// and carries no settings merge. Creation and settings merges fall back to
/// the legacy three-call sequence so version/CAS outcomes stay identical on
/// those paths. Returns `(execution_epoch, revision)`.
pub(crate) fn advance_for_turn_append(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    defaults: &TurnDefaults,
    now_ms: u64,
    committed_at_ms: u64,
    increment_message_count: bool,
) -> io::Result<(u64, u64)> {
    let Some((mut header, mut physical_version)) =
        load_header(database, transaction, conversation_id)?
    else {
        ensure_for_turn(
            database,
            transaction,
            conversation_id,
            defaults,
            now_ms,
            committed_at_ms,
        )?;
        let epoch = execution_epoch(database, transaction, conversation_id)?;
        let revision = advance_for_turn(
            database,
            transaction,
            conversation_id,
            now_ms,
            committed_at_ms,
            increment_message_count,
        )?;
        return Ok((epoch, revision));
    };
    let epoch = execution_epoch(database, transaction, conversation_id)?;
    let incoming = serde_json::from_slice::<Value>(&defaults.settings_json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("turn conversation defaults are malformed"))?;
    if !incoming.is_empty() {
        // Preserve the legacy two-store version sequence for settings merges.
        let previous_folder_id = header_folder_id(&header).map(str::to_owned);
        let mut settings = header
            .get("settings")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
        settings.extend(
            incoming
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        settings.remove("activeTaskId");
        tofu_contracts::conversation_settings::normalize_conversation_model_choice(
            &mut settings,
            Some(&incoming),
        );
        header.insert("settings".to_owned(), Value::Object(settings));
        let folder_id = header_folder_id(&header).map(str::to_owned);
        store_header(
            database,
            transaction,
            conversation_id,
            header.clone(),
            physical_version,
            committed_at_ms,
        )?;
        if folder_id != previous_folder_id {
            put_folder_membership_value(
                database,
                transaction,
                conversation_id,
                folder_id.as_deref(),
            )?;
        }
        physical_version = physical_version
            .checked_add(1)
            .ok_or_else(|| invalid_data("conversation document version overflow"))?;
    }
    let previous_updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let created_at_ms = header
        .get("created_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
    let revision = header
        .get("rev")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| invalid_data("conversation revision overflow"))?;
    let message_count = header
        .get("msg_count")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_add(u64::from(increment_message_count)))
        .ok_or_else(|| invalid_data("conversation message count overflow"))?;
    header.insert("rev".to_owned(), Value::from(revision));
    header.insert("msg_count".to_owned(), Value::from(message_count));
    header.insert("updated_at".to_owned(), Value::from(now_ms));
    // The stored envelope comes straight from the put instead of a second
    // read of the entity the put just wrote; bytes are identical.
    let index_value = store_header(
        database,
        transaction,
        conversation_id,
        header,
        physical_version,
        committed_at_ms,
    )?;
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    database.entity_delete(
        transaction,
        updated_index_key(
            tenant_id,
            owner_user_id,
            previous_updated_at_ms,
            conversation_id,
        )?,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(tenant_id, owner_user_id, now_ms, conversation_id)?,
        index_value,
    )?;
    rekey_activity_candidate_if_maintained(
        database,
        transaction,
        conversation_id,
        created_at_ms,
        previous_updated_at_ms,
        now_ms,
    )?;
    crate::search_dirty::mark_recency(database, transaction, conversation_id)?;
    Ok((epoch, revision))
}

pub(crate) fn advance_for_turn_delete(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    deleted_main_turns: u64,
    now_ms: u64,
    committed_at_ms: u64,
) -> io::Result<u64> {
    let (mut header, physical_version) = load_header(database, transaction, conversation_id)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "conversation not found"))?;
    let previous_updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let created_at_ms = header
        .get("created_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
    let revision = header
        .get("rev")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| invalid_data("conversation revision overflow"))?;
    let message_count = header
        .get("msg_count")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_sub(deleted_main_turns))
        .ok_or_else(|| invalid_data("conversation message count underflow"))?;
    header.insert("rev".to_owned(), Value::from(revision));
    header.insert("msg_count".to_owned(), Value::from(message_count));
    header.insert("updated_at".to_owned(), Value::from(now_ms));
    let index_value = store_header(
        database,
        transaction,
        conversation_id,
        header,
        physical_version,
        committed_at_ms,
    )?;
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    database.entity_delete(
        transaction,
        updated_index_key(
            tenant_id,
            owner_user_id,
            previous_updated_at_ms,
            conversation_id,
        )?,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(tenant_id, owner_user_id, now_ms, conversation_id)?,
        index_value,
    )?;
    rekey_activity_candidate_if_maintained(
        database,
        transaction,
        conversation_id,
        created_at_ms,
        previous_updated_at_ms,
        now_ms,
    )?;
    crate::search_dirty::mark(
        database,
        transaction,
        CONVERSATION_SEARCH_DIRTY_NAMESPACE,
        conversation_id,
    )?;
    Ok(revision)
}

pub(crate) fn revision(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<u64> {
    let Some((header, _)) = load_header(database, transaction, conversation_id)? else {
        return Ok(0);
    };
    header
        .get("rev")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation revision is malformed"))
}

pub(crate) fn sync_header(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Option<(u64, Map<String, Value>)>> {
    let Some((header, _)) = load_header(database, transaction, conversation_id)? else {
        return Ok(None);
    };
    let revision = header
        .get("rev")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation revision is malformed"))?;
    let settings = header
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
    Ok(Some((revision, settings)))
}

// Creation count/activity maintenance is sequencer-owned unless a later
// predicate reads it; those reads flush pending effects on the original view.
fn read_count(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &EntityKey,
) -> io::Result<u64> {
    database.flush_deferred_indexes(transaction)?;
    decode_count(database.entity_get(transaction, key)?)
}

pub(crate) fn apply_created_metadata(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    created_at_ms: u64,
    updated_at_ms: u64,
) -> io::Result<()> {
    let count_key = key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_COUNT_NAMESPACE,
        COUNT_KEY,
    )?;
    let current_count = read_count(database, transaction, &count_key)?;
    let next_count = current_count
        .checked_add(1)
        .ok_or_else(|| invalid_data("conversation count overflow"))?;
    if current_count == 0
        && matches!(
            activity_candidate_index_state(database, transaction)?,
            ActivityCandidateIndexState::Absent
        )
        && !owner_has_trashed_conversations(database, transaction)?
    {
        database.entity_put(
            transaction,
            activity_candidate_state_key(transaction)?,
            ACTIVITY_CANDIDATE_STATE_MAGIC.to_vec(),
        )?;
        mark_folder_index_complete(database, transaction)?;
    }
    database.entity_put(transaction, count_key, next_count.to_le_bytes().to_vec())?;
    put_activity_candidate_if_maintained(
        database,
        transaction,
        conversation_id,
        created_at_ms,
        updated_at_ms,
    )
}

pub(crate) fn create(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CreateRequest,
) -> io::Result<()> {
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let claim_key = key(
        tenant_id,
        TENANT_GLOBAL_OWNER_ID,
        CONVERSATION_ID_CLAIM_NAMESPACE,
        request.conversation_id.as_bytes(),
    )?;
    if database.entity_get(transaction, &claim_key)?.is_some() {
        return Err(conflict());
    }

    let settings: Value = serde_json::from_slice(&request.settings_json)
        .map_err(|_| invalid_data("conversation settings are malformed"))?;
    if !settings.is_object() {
        return Err(invalid_data("conversation settings are not an object"));
    }
    let folder_id = settings
        .get("folderId")
        .and_then(Value::as_str)
        .filter(|folder| {
            !folder.is_empty()
                && folder.chars().count() <= MAX_FOLDER_ID_CHARACTERS
                && folder.len() <= u16::MAX as usize
        })
        .map(str::to_owned);
    let document_json = serde_json::to_vec(&json!({
        "id": request.conversation_id,
        "user_id": owner_user_id,
        "title": request.title,
        "created_at": request.created_at_ms,
        "updated_at": request.updated_at_ms,
        "settings": settings,
        "msg_count": 0,
        "rev": 0
    }))
    .map_err(|_| invalid_data("conversation header cannot be encoded"))?;
    let document_key = key(
        tenant_id,
        owner_user_id,
        CONVERSATION_DOCUMENT_NAMESPACE,
        request.conversation_id.as_bytes(),
    )?;
    let (_, index_value) = crate::versioned_document::put_returning_envelope(
        database,
        transaction,
        crate::versioned_document::PutRequest {
            key: document_key,
            namespace: "conversations".to_owned(),
            logical_key: request.conversation_id.clone(),
            value_json: document_json,
            expected_version: Some(0),
            updated_at_ms: request.committed_at_ms,
        },
    )?;
    database.entity_put(transaction, claim_key, owner_user_id.to_be_bytes().to_vec())?;
    if database.is_preparing_transaction() {
        database.defer_index_update(
            transaction,
            recency::DeferredMutation::Created {
                conversation_id: request.conversation_id.clone(),
                created_at_ms: request.created_at_ms,
                updated_at_ms: request.updated_at_ms,
            },
        )?;
    } else {
        apply_created_metadata(
            database,
            transaction,
            &request.conversation_id,
            request.created_at_ms,
            request.updated_at_ms,
        )?;
    }
    recency::note_upsert(
        database,
        transaction,
        &request.conversation_id,
        request.updated_at_ms,
    )?;
    put_folder_membership_value(
        database,
        transaction,
        &request.conversation_id,
        folder_id.as_deref(),
    )?;
    database.entity_put(
        transaction,
        updated_index_key(
            tenant_id,
            owner_user_id,
            request.updated_at_ms,
            &request.conversation_id,
        )?,
        index_value,
    )?;
    crate::search_dirty::mark(
        database,
        transaction,
        CONVERSATION_SEARCH_DIRTY_NAMESPACE,
        &request.conversation_id,
    )?;
    database.entity_put(
        transaction,
        execution_epoch_key(transaction, &request.conversation_id)?,
        0_u64.to_le_bytes().to_vec(),
    )?;
    Ok(())
}

pub(crate) fn clone_conversation(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CloneRequest,
) -> io::Result<Vec<u8>> {
    let Some((source_header, _)) =
        load_header(database, transaction, &request.source_conversation_id)?
    else {
        return serde_json::to_vec(&json!({
            "cloned": false,
            "missing": true,
            "busy": false
        }))
        .map_err(|_| invalid_data("conversation clone response cannot be encoded"));
    };
    let source_title = source_header
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("source conversation title is malformed"))?;
    let source_title = if source_title.is_empty() {
        "Untitled"
    } else {
        source_title
    };
    let title = request
        .title
        .clone()
        .unwrap_or_else(|| format!("{source_title} (copy)"))
        .chars()
        .take(500)
        .collect::<String>();
    if title.trim().is_empty() {
        return Err(invalid_input("conversation clone title is empty"));
    }
    let mut settings = source_header
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("source conversation settings are malformed"))?;
    settings.remove("activeTaskId");
    settings.remove("_activeAttemptId");
    tofu_contracts::desktop_step::clear_consent(&mut settings);
    settings.insert(
        "clonedFrom".to_owned(),
        Value::String(request.source_conversation_id.clone()),
    );
    create(
        database,
        transaction,
        &CreateRequest {
            conversation_id: request.destination_conversation_id.clone(),
            title,
            settings_json: serde_json::to_vec(&Value::Object(settings))
                .map_err(|_| invalid_data("cloned conversation settings cannot be encoded"))?,
            created_at_ms: request.committed_at_ms,
            updated_at_ms: request.committed_at_ms,
            committed_at_ms: request.committed_at_ms,
        },
    )?;
    let summary = crate::turn::clone_conversation_turns(
        database,
        transaction,
        &request.source_conversation_id,
        &request.destination_conversation_id,
        request.identity_seed,
        request.committed_at_ms,
    )?;
    let frozen_count = crate::frozen_transcript::clone_history(
        database,
        transaction,
        &request.source_conversation_id,
        &request.destination_conversation_id,
        request.committed_at_ms,
    )?;
    let archive_count = crate::compaction_archive::clone_conversation_archives(
        database,
        transaction,
        &request.source_conversation_id,
        &request.destination_conversation_id,
        request.identity_seed,
        request.committed_at_ms,
    )?;
    let (mut destination_header, physical_version) =
        load_header(database, transaction, &request.destination_conversation_id)?
            .ok_or_else(|| invalid_data("staged cloned conversation disappeared"))?;
    destination_header.insert(
        "msg_count".to_owned(),
        Value::from(if summary.main_count == 0 {
            frozen_count as u64
        } else {
            summary.main_count
        }),
    );
    let index_value = store_header(
        database,
        transaction,
        &request.destination_conversation_id,
        destination_header,
        physical_version,
        request.committed_at_ms,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            request.committed_at_ms,
            &request.destination_conversation_id,
        )?,
        index_value,
    )?;
    serde_json::to_vec(&json!({
        "cloned": true,
        "missing": false,
        "busy": false,
        "conversationId": request.destination_conversation_id,
        "turnCount": summary.turn_count,
        "archiveCount": archive_count,
        "rev": 0
    }))
    .map_err(|_| invalid_data("conversation clone response cannot be encoded"))
}

pub(crate) fn delete(
    database: &mut AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &DeleteRequest,
) -> io::Result<Vec<u8>> {
    let metadata_key = trash_metadata_key(transaction, &request.conversation_id)?;
    let Some((header, _)) = load_header(database, transaction, &request.conversation_id)? else {
        let already_deleted = database.entity_get(transaction, &metadata_key)?.is_some();
        return serde_json::to_vec(&json!({
            "deleted": false,
            "alreadyDeleted": already_deleted
        }))
        .map_err(|_| invalid_data("conversation delete response cannot be encoded"));
    };
    let updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let count_key = key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_COUNT_NAMESPACE,
        COUNT_KEY,
    )?;
    let count = read_count(database, transaction, &count_key)?;
    let next_count = count
        .checked_sub(1)
        .ok_or_else(|| invalid_data("conversation count is inconsistent"))?;
    let turn_count =
        crate::turn::conversation_turn_count(database, transaction, &request.conversation_id)?;
    crate::queue::delete_conversation(database, transaction, &request.conversation_id)?;
    crate::timer::delete_conversation(database, transaction, &request.conversation_id)?;
    crate::raw_archive::delete_conversation(database, transaction, &request.conversation_id)?;
    crate::turn::dispatchable_index::retire_conversation(
        database,
        transaction,
        &request.conversation_id,
    )?;
    // Derived model continuations are discarded, never archived with trash.
    crate::model_continuation::delete_conversation(
        database,
        transaction,
        &request.conversation_id,
    )?;

    let recoverable_ranges =
        recoverable_ranges(transaction, &request.conversation_id, updated_at_ms)?;
    let pin_id = trash_pin_id(transaction, &request.conversation_id);
    database.stage_persistent_range_snapshot_pin(transaction, &pin_id, &recoverable_ranges)?;
    let retiring_epoch = execution_epoch(database, transaction, &request.conversation_id)?;
    crate::turn::event_retirement::enqueue(
        database,
        transaction,
        &request.conversation_id,
        retiring_epoch,
    )?;

    let mut retired_ranges = recoverable_ranges;
    retired_ranges.extend(crate::turn::conversation_executable_ranges(
        transaction,
        &request.conversation_id,
    )?);
    retired_ranges.sort_by(|left, right| left.0.cmp(&right.0));
    for (start, end) in retired_ranges {
        database.entity_retire_range(transaction, &start, &end)?;
    }
    crate::search_dirty::mark(
        database,
        transaction,
        CONVERSATION_SEARCH_DIRTY_NAMESPACE,
        &request.conversation_id,
    )?;
    database.entity_put(transaction, count_key, next_count.to_le_bytes().to_vec())?;
    recency::note_remove(database, transaction, &request.conversation_id)?;
    database.entity_put(
        transaction,
        metadata_key,
        serde_json::to_vec(&json!({
            "conversationId": request.conversation_id,
            "deletedAt": request.deleted_at_ms,
            "turnCount": turn_count
        }))
        .map_err(|_| invalid_data("conversation trash metadata cannot be encoded"))?,
    )?;
    database.entity_put(
        transaction,
        trash_age_index_key(transaction, &request.conversation_id, request.deleted_at_ms)?,
        request.conversation_id.as_bytes().to_vec(),
    )?;
    serde_json::to_vec(&json!({
        "deleted": true,
        "recoverable": true,
        "deletedAt": request.deleted_at_ms
    }))
    .map_err(|_| invalid_data("conversation delete response cannot be encoded"))
}

pub(crate) fn restore(
    database: &mut AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &RestoreRequest,
) -> io::Result<Vec<u8>> {
    if load_header(database, transaction, &request.conversation_id)?.is_some() {
        return serde_json::to_vec(&json!({
            "restored": false,
            "conflict": true,
            "missing": false
        }))
        .map_err(|_| invalid_data("conversation restore response cannot be encoded"));
    }
    let metadata_key = trash_metadata_key(transaction, &request.conversation_id)?;
    let Some(metadata_bytes) = database.entity_get(transaction, &metadata_key)? else {
        return serde_json::to_vec(&json!({
            "restored": false,
            "conflict": false,
            "missing": true
        }))
        .map_err(|_| invalid_data("conversation restore response cannot be encoded"));
    };
    let metadata = serde_json::from_slice::<Value>(&metadata_bytes)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("conversation trash metadata is malformed"))?;
    if metadata.get("conversationId").and_then(Value::as_str)
        != Some(request.conversation_id.as_str())
    {
        return Err(invalid_data("conversation trash identity is malformed"));
    }
    let deleted_at_ms = metadata
        .get("deletedAt")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation trash timestamp is malformed"))?;
    let turn_count = metadata
        .get("turnCount")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation trash Turn count is malformed"))?;
    let pin_id = trash_pin_id(transaction, &request.conversation_id);
    let mut trash = database
        .begin_persistent_snapshot(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            &pin_id,
        )?
        .ok_or_else(|| invalid_data("conversation trash capsule is missing"))?;
    let (mut header, _) = load_header(database, &mut trash, &request.conversation_id)?
        .ok_or_else(|| invalid_data("conversation trash header is missing"))?;
    let previous_epoch = execution_epoch(database, &mut trash, &request.conversation_id)?;
    drop(trash);
    if let Some(overlay) =
        read_trash_settings_overlay(database, transaction, &request.conversation_id)?
    {
        header.insert("settings".to_owned(), Value::Object(overlay));
        database.entity_delete(
            transaction,
            trash_settings_overlay_key(transaction, &request.conversation_id)?,
        )?;
    }
    let updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let created_at_ms = header
        .get("created_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
    let revision = header
        .get("rev")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| invalid_data("conversation revision overflow"))?;
    let next_epoch = previous_epoch
        .checked_add(1)
        .ok_or_else(|| invalid_data("conversation execution epoch overflow"))?;
    let settings = header
        .get_mut("settings")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
    settings.remove("activeTaskId");
    settings.remove("_activeAttemptId");
    header.insert("rev".to_owned(), Value::from(revision));

    let ranges = recoverable_ranges(transaction, &request.conversation_id, updated_at_ms)?;
    database.stage_persistent_range_snapshot_restore(transaction, &pin_id, &ranges)?;
    // Restore advances the execution epoch, which changes public_turn
    // output for older turns: archived at-append messages would diverge
    // from the exact read, so the archive falls back until rebuilt.
    crate::transcript_archive::invalidate(database, transaction, &request.conversation_id)?;
    // The recency directory records the live count when the header funnel
    // maintains it, so the restored conversation must be counted first.
    let count_key = key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_COUNT_NAMESPACE,
        COUNT_KEY,
    )?;
    let next_count = read_count(database, transaction, &count_key)?
        .checked_add(1)
        .ok_or_else(|| invalid_data("conversation count overflow"))?;
    database.entity_put(transaction, count_key, next_count.to_le_bytes().to_vec())?;
    let folder_id = header_folder_id(&header).map(str::to_owned);
    let stored = store_header_with_cas_read(
        database,
        transaction,
        &request.conversation_id,
        header,
        0,
        request.committed_at_ms,
    )?;
    database.entity_put(
        transaction,
        updated_index_key(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            updated_at_ms,
            &request.conversation_id,
        )?,
        stored,
    )?;
    put_activity_candidate_if_maintained(
        database,
        transaction,
        &request.conversation_id,
        created_at_ms,
        updated_at_ms,
    )?;
    put_folder_membership_value(
        database,
        transaction,
        &request.conversation_id,
        folder_id.as_deref(),
    )?;
    database.entity_put(
        transaction,
        execution_epoch_key(transaction, &request.conversation_id)?,
        next_epoch.to_le_bytes().to_vec(),
    )?;
    crate::transcript_archive::invalidate(database, transaction, &request.conversation_id)?;
    crate::search_dirty::mark(
        database,
        transaction,
        CONVERSATION_SEARCH_DIRTY_NAMESPACE,
        &request.conversation_id,
    )?;
    database.entity_delete(transaction, metadata_key)?;
    database.entity_delete(
        transaction,
        trash_age_index_key(transaction, &request.conversation_id, deleted_at_ms)?,
    )?;
    if !database.remove_persistent_snapshot_pin(transaction, &pin_id)? {
        return Err(invalid_data("conversation trash capsule disappeared"));
    }
    serde_json::to_vec(&json!({
        "restored": true,
        "conflict": false,
        "missing": false,
        "rev": revision,
        "turnCount": turn_count
    }))
    .map_err(|_| invalid_data("conversation restore response cannot be encoded"))
}

pub(crate) fn purge(
    database: &mut AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &PurgeRequest,
) -> io::Result<Vec<u8>> {
    crate::transcript_archive::invalidate(database, transaction, &request.conversation_id)?;
    let metadata_key = trash_metadata_key(transaction, &request.conversation_id)?;
    let active = load_header(database, transaction, &request.conversation_id)?.is_some();
    let (identities, deleted_at_ms) = if active {
        let identities = crate::turn::conversation_identity_records(
            database,
            transaction,
            &request.conversation_id,
        )?;
        delete(
            database,
            transaction,
            &DeleteRequest {
                conversation_id: request.conversation_id.clone(),
                deleted_at_ms: request.purged_at_ms,
            },
        )?;
        (identities, request.purged_at_ms)
    } else {
        let Some(metadata_bytes) = database.entity_get(transaction, &metadata_key)? else {
            return serde_json::to_vec(&json!({"purged": false}))
                .map_err(|_| invalid_data("conversation purge response cannot be encoded"));
        };
        let metadata = serde_json::from_slice::<Value>(&metadata_bytes)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("conversation trash metadata is malformed"))?;
        if metadata.get("conversationId").and_then(Value::as_str)
            != Some(request.conversation_id.as_str())
        {
            return Err(invalid_data("conversation trash identity is malformed"));
        }
        let deleted_at_ms = metadata
            .get("deletedAt")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("conversation trash timestamp is malformed"))?;
        let pin_id = trash_pin_id(transaction, &request.conversation_id);
        let mut trash = database
            .begin_persistent_snapshot(
                transaction.tenant_id(),
                transaction.owner_user_id(),
                &pin_id,
            )?
            .ok_or_else(|| invalid_data("conversation trash capsule is missing"))?;
        let identities = crate::turn::conversation_identity_records(
            database,
            &mut trash,
            &request.conversation_id,
        )?;
        drop(trash);
        (identities, deleted_at_ms)
    };

    crate::turn::event_retirement::reclaim_for_purge(
        database,
        transaction,
        &request.conversation_id,
        &identities,
    )?;
    crate::turn::release_conversation_identity_claims(
        database,
        transaction,
        &request.conversation_id,
        &identities,
    )?;
    crate::compaction_archive::delete_conversation_all_scopes(
        database,
        transaction,
        &request.conversation_id,
    )?;
    let claim_key = key(
        transaction.tenant_id(),
        TENANT_GLOBAL_OWNER_ID,
        CONVERSATION_ID_CLAIM_NAMESPACE,
        request.conversation_id.as_bytes(),
    )?;
    match database.entity_get(transaction, &claim_key)? {
        Some(owner) if owner == transaction.owner_user_id().to_be_bytes() => {
            database.entity_delete(transaction, claim_key)?;
        }
        Some(_) => return Err(invalid_data("conversation claim owner differs")),
        None => return Err(invalid_data("conversation claim is missing")),
    }
    database.entity_delete(
        transaction,
        trash_settings_overlay_key(transaction, &request.conversation_id)?,
    )?;
    database.entity_delete(transaction, metadata_key)?;
    database.entity_delete(
        transaction,
        trash_age_index_key(transaction, &request.conversation_id, deleted_at_ms)?,
    )?;
    let pin_id = trash_pin_id(transaction, &request.conversation_id);
    if !database.remove_persistent_snapshot_pin(transaction, &pin_id)? {
        return Err(invalid_data("conversation trash capsule disappeared"));
    }
    serde_json::to_vec(&json!({"purged": true}))
        .map_err(|_| invalid_data("conversation purge response cannot be encoded"))
}

pub(crate) fn trash_prune(
    database: &mut AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &TrashPruneRequest,
) -> io::Result<Vec<u8>> {
    let start = key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_TRASH_AGE_INDEX_NAMESPACE,
        b"",
    )?;
    let end = key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_TRASH_AGE_INDEX_NAMESPACE,
        &request.deleted_before_ms.to_be_bytes(),
    )?;
    let mut rows =
        database.entity_scan(transaction, &start, &end, request.maximum_conversations + 1)?;
    let remaining = rows.len() > request.maximum_conversations;
    rows.truncate(request.maximum_conversations);
    let mut purged = 0_usize;
    for (age_key, stored_identity) in rows {
        let (deleted_at_ms, conversation_id) = decode_trash_age_index_key(&age_key)?;
        if deleted_at_ms >= request.deleted_before_ms
            || stored_identity != conversation_id.as_bytes()
        {
            return Err(invalid_data("conversation trash age index is inconsistent"));
        }
        let response = purge(
            database,
            transaction,
            &PurgeRequest {
                conversation_id,
                purged_at_ms: request.deleted_before_ms,
            },
        )?;
        if serde_json::from_slice::<Value>(&response)
            .ok()
            .and_then(|value| value.get("purged").and_then(Value::as_bool))
            != Some(true)
        {
            return Err(invalid_data(
                "conversation trash index points to missing trash",
            ));
        }
        purged += 1;
    }
    serde_json::to_vec(&json!({
        "purgedConversations": purged,
        "remaining": remaining
    }))
    .map_err(|_| invalid_data("conversation trash prune response cannot be encoded"))
}

pub(crate) fn relink_project_settings(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    old_path: &str,
    new_path: &str,
    committed_at_ms: u64,
) -> io::Result<(usize, usize)> {
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let mut active_candidates: Vec<String> = Vec::new();
    let mut trashed_candidates: Vec<String> = Vec::new();

    let (document_start, document_end) = EntityKey::prefix_range(
        tenant_id,
        owner_user_id,
        CONVERSATION_DOCUMENT_NAMESPACE,
        b"",
    )?;
    let mut page_start = document_start;
    loop {
        let rows = database.entity_scan(
            transaction,
            &page_start,
            &document_end,
            INDEX_SCAN_PAGE_ROWS,
        )?;
        if rows.is_empty() {
            break;
        }
        let mut last_key: Option<EntityKey> = None;
        for (row_key, _) in rows {
            let conversation_id = std::str::from_utf8(row_key.key_bytes())
                .map_err(|_| invalid_data("conversation identity is not UTF-8"))?
                .to_owned();
            if let Some((header, _)) = load_header(database, transaction, &conversation_id)? {
                let settings = header
                    .get("settings")
                    .and_then(Value::as_object)
                    .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
                if replace_project_path_references(settings, old_path, new_path).is_some() {
                    active_candidates.push(conversation_id);
                }
            }
            last_key = Some(row_key);
        }
        let last_key = last_key.ok_or_else(|| invalid_data("conversation scan page is empty"))?;
        page_start = after_index_key(
            &last_key,
            tenant_id,
            owner_user_id,
            CONVERSATION_DOCUMENT_NAMESPACE,
        )?;
    }

    let (trash_start, trash_end) = EntityKey::prefix_range(
        tenant_id,
        owner_user_id,
        CONVERSATION_TRASH_METADATA_NAMESPACE,
        b"",
    )?;
    let mut page_start = trash_start;
    loop {
        let rows =
            database.entity_scan(transaction, &page_start, &trash_end, INDEX_SCAN_PAGE_ROWS)?;
        if rows.is_empty() {
            break;
        }
        let mut last_key: Option<EntityKey> = None;
        for (row_key, _) in rows {
            let conversation_id = std::str::from_utf8(row_key.key_bytes())
                .map_err(|_| invalid_data("conversation trash identity is not UTF-8"))?
                .to_owned();
            let settings =
                match read_trash_settings_overlay(database, transaction, &conversation_id)? {
                    Some(overlay) => overlay,
                    None => {
                        let pin_id = trash_pin_id(transaction, &conversation_id);
                        let mut trash = database
                            .begin_persistent_snapshot(tenant_id, owner_user_id, &pin_id)?
                            .ok_or_else(|| invalid_data("conversation trash capsule is missing"))?;
                        let (header, _) = load_header(database, &mut trash, &conversation_id)?
                            .ok_or_else(|| invalid_data("conversation trash header is missing"))?;
                        drop(trash);
                        header
                            .get("settings")
                            .and_then(Value::as_object)
                            .cloned()
                            .ok_or_else(|| invalid_data("conversation settings are malformed"))?
                    }
                };
            if replace_project_path_references(&settings, old_path, new_path).is_some() {
                trashed_candidates.push(conversation_id);
            }
            last_key = Some(row_key);
        }
        let last_key = last_key.ok_or_else(|| invalid_data("conversation scan page is empty"))?;
        page_start = after_index_key(
            &last_key,
            tenant_id,
            owner_user_id,
            CONVERSATION_TRASH_METADATA_NAMESPACE,
        )?;
    }

    for conversation_id in &active_candidates {
        let (mut header, physical_version) =
            load_header(database, transaction, conversation_id)?
                .ok_or_else(|| invalid_data("conversation candidate disappeared"))?;
        let settings = header
            .get("settings")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
        let rewritten = replace_project_path_references(settings, old_path, new_path)
            .ok_or_else(|| invalid_data("conversation relink candidate changed"))?;
        let updated_at_ms = header
            .get("updated_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
        header.insert("settings".to_owned(), Value::Object(rewritten));
        let index_value = store_header(
            database,
            transaction,
            conversation_id,
            header,
            physical_version,
            committed_at_ms,
        )?;
        database.entity_put(
            transaction,
            updated_index_key(tenant_id, owner_user_id, updated_at_ms, conversation_id)?,
            index_value,
        )?;
    }
    for conversation_id in &trashed_candidates {
        let settings = match read_trash_settings_overlay(database, transaction, conversation_id)? {
            Some(overlay) => overlay,
            None => {
                let pin_id = trash_pin_id(transaction, conversation_id);
                let mut trash = database
                    .begin_persistent_snapshot(tenant_id, owner_user_id, &pin_id)?
                    .ok_or_else(|| invalid_data("conversation trash capsule is missing"))?;
                let (header, _) = load_header(database, &mut trash, conversation_id)?
                    .ok_or_else(|| invalid_data("conversation trash header is missing"))?;
                drop(trash);
                header
                    .get("settings")
                    .and_then(Value::as_object)
                    .cloned()
                    .ok_or_else(|| invalid_data("conversation settings are malformed"))?
            }
        };
        let rewritten = replace_project_path_references(&settings, old_path, new_path)
            .ok_or_else(|| invalid_data("conversation relink candidate changed"))?;
        database.entity_put(
            transaction,
            trash_settings_overlay_key(transaction, conversation_id)?,
            serde_json::to_vec(&Value::Object(rewritten)).map_err(|_| {
                invalid_data("conversation trash settings overlay cannot be encoded")
            })?,
        )?;
    }
    Ok((active_candidates.len(), trashed_candidates.len()))
}
pub(crate) fn count_encoded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<crate::response_json::EncodedResponse> {
    let count_key = key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_COUNT_NAMESPACE,
        COUNT_KEY,
    )?;
    crate::response_json::EncodedResponse::from_value(json!({
        "count": read_count(database, transaction, &count_key)?
    }))
    .map_err(|_| invalid_data("conversation count cannot be encoded"))
}

pub(crate) fn backfill_activity_candidates(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    maximum_rows: usize,
) -> io::Result<ActivityCandidateBackfillBatch> {
    if !(1..=MAX_ACTIVITY_CANDIDATE_BACKFILL_ROWS_PER_TRANSACTION).contains(&maximum_rows) {
        return Err(invalid_input(
            "conversation activity backfill row bound is invalid",
        ));
    }
    let state = activity_candidate_index_state(database, transaction)?;
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let cursor = match state {
        ActivityCandidateIndexState::Complete => {
            return Ok(ActivityCandidateBackfillBatch {
                processed_rows: 0,
                source_bytes: 0,
                complete: true,
                changed: false,
            });
        }
        ActivityCandidateIndexState::Absent => {
            let (candidate_start, candidate_end) = EntityKey::prefix_range(
                tenant_id,
                owner_user_id,
                CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE,
                b"",
            )?;
            if !database
                .entity_scan(transaction, &candidate_start, &candidate_end, 1)?
                .is_empty()
            {
                return Err(invalid_data(
                    "conversation activity candidate index exists without state",
                ));
            }
            Vec::new()
        }
        ActivityCandidateIndexState::Building(cursor) => cursor,
    };
    let (namespace_start, namespace_end) = EntityKey::prefix_range(
        tenant_id,
        owner_user_id,
        CONVERSATION_DOCUMENT_NAMESPACE,
        b"",
    )?;
    let start = if cursor.is_empty() {
        namespace_start
    } else {
        let cursor_key = EntityKey::new(
            tenant_id,
            owner_user_id,
            CONVERSATION_DOCUMENT_NAMESPACE,
            &cursor,
        )?;
        after_index_key(
            &cursor_key,
            tenant_id,
            owner_user_id,
            CONVERSATION_DOCUMENT_NAMESPACE,
        )?
    };
    let rows = database.entity_scan(
        transaction,
        &start,
        &namespace_end,
        maximum_rows
            .checked_add(1)
            .ok_or_else(|| invalid_input("conversation activity backfill bound overflow"))?,
    )?;
    let mut processed_rows = 0_usize;
    let mut source_bytes = 0_usize;
    for (source_key, stored) in rows.iter().take(maximum_rows) {
        let (conversation_id, header, header_bytes) =
            header_from_index_value_with_bytes(database, tenant_id, owner_user_id, stored)?;
        let next_source_bytes = source_bytes
            .checked_add(header_bytes)
            .ok_or_else(|| invalid_data("conversation activity backfill byte count overflow"))?;
        if next_source_bytes > MAX_ACTIVITY_CANDIDATE_BACKFILL_SOURCE_BYTES_PER_TRANSACTION {
            if processed_rows == 0 {
                return Err(crate::resource_exhaustion::domain_bound(
                    "conversation activity backfill source row exceeds its byte bound",
                ));
            }
            break;
        }
        let created_at_ms = header
            .get("created_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
        let updated_at_ms = header
            .get("updated_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
        if document_key(transaction, &conversation_id)? != *source_key {
            return Err(invalid_data(
                "conversation activity backfill document identity is inconsistent",
            ));
        }
        database.maintenance_entity_put(
            transaction,
            activity_candidate_key(tenant_id, owner_user_id, updated_at_ms, &conversation_id)?,
            encode_activity_candidate(&conversation_id, created_at_ms, updated_at_ms)?,
        )?;
        processed_rows += 1;
        source_bytes = next_source_bytes;
    }
    let has_more = rows.len() > processed_rows;
    let building_key = activity_candidate_building_key(transaction)?;
    if has_more {
        let next_cursor = rows[processed_rows - 1].0.key_bytes();
        database.maintenance_entity_put(
            transaction,
            building_key,
            encode_activity_candidate_cursor(next_cursor)?,
        )?;
    } else {
        database.maintenance_entity_delete(transaction, building_key)?;
        database.maintenance_entity_put(
            transaction,
            activity_candidate_state_key(transaction)?,
            ACTIVITY_CANDIDATE_STATE_MAGIC.to_vec(),
        )?;
    }
    Ok(ActivityCandidateBackfillBatch {
        processed_rows,
        source_bytes,
        complete: !has_more,
        changed: true,
    })
}

pub(crate) fn activity_dates(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ActivityDatesRequest,
) -> io::Result<Vec<u8>> {
    if !(2..=367).contains(&request.day_boundaries_ms.len())
        || request
            .day_boundaries_ms
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
        || !(1..=10_000).contains(&request.limit)
    {
        return Err(invalid_input("invalid conversation activity-date request"));
    }
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let compact_candidates = activity_candidate_index_is_complete(database, transaction)?;
    let candidate_namespace = if compact_candidates {
        CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE
    } else {
        CONVERSATION_DOCUMENT_NAMESPACE
    };
    let (mut start, end) =
        EntityKey::prefix_range(tenant_id, owner_user_id, candidate_namespace, b"")?;
    let mut candidates = BinaryHeap::with_capacity(request.limit.min(1_000));
    let mut scanned_candidate_rows = 0_u64;
    let mut exhausted_candidate_index = false;
    for page_number in 0..MAX_INDEX_SCAN_PAGES {
        let rows = database.entity_scan(transaction, &start, &end, INDEX_SCAN_PAGE_ROWS)?;
        if rows.is_empty() {
            exhausted_candidate_index = true;
            break;
        }
        let row_count = rows.len();
        let continuation = after_index_key(
            &rows.last().expect("nonempty conversation page").0,
            tenant_id,
            owner_user_id,
            candidate_namespace,
        )?;
        for (candidate_key, stored) in rows {
            scanned_candidate_rows = scanned_candidate_rows
                .checked_add(1)
                .ok_or_else(|| invalid_data("conversation activity candidate count overflow"))?;
            let (conversation_id, created_at_ms, updated_at_ms) = if compact_candidates {
                let decoded = decode_activity_candidate(&stored)?;
                if activity_candidate_key(tenant_id, owner_user_id, decoded.2, &decoded.0)?
                    != candidate_key
                {
                    return Err(invalid_data(
                        "conversation activity candidate identity is inconsistent",
                    ));
                }
                decoded
            } else {
                let (conversation_id, header) =
                    header_from_index_value(database, tenant_id, owner_user_id, &stored)?;
                let updated_at_ms = header
                    .get("updated_at")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
                let created_at_ms = header
                    .get("created_at")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
                (conversation_id, created_at_ms, updated_at_ms)
            };
            if i128::from(updated_at_ms) < i128::from(request.updated_at_gte)
                || request
                    .created_at_lt
                    .is_some_and(|bound| i128::from(created_at_ms) >= i128::from(bound))
            {
                continue;
            }
            // Keep only the newest requested candidates, with SQL's id DESC
            // tie-break, while scanning stable IDs in bounded pages.
            let candidate = Reverse((updated_at_ms, conversation_id, created_at_ms));
            if candidates.len() < request.limit {
                candidates.push(candidate);
            } else if candidates
                .peek()
                .is_some_and(|oldest| candidate.0 > oldest.0)
            {
                candidates.pop();
                candidates.push(candidate);
            }
        }
        if row_count < INDEX_SCAN_PAGE_ROWS {
            exhausted_candidate_index = true;
            break;
        }
        if page_number + 1 == MAX_INDEX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "conversation activity-date scan exceeds its page budget",
            ));
        }
        start = continuation;
    }
    if compact_candidates && exhausted_candidate_index {
        let count_key = key(
            tenant_id,
            owner_user_id,
            CONVERSATION_COUNT_NAMESPACE,
            COUNT_KEY,
        )?;
        let authoritative_count = read_count(database, transaction, &count_key)?;
        if scanned_candidate_rows != authoritative_count {
            return Err(invalid_data(
                "conversation activity candidate count is inconsistent",
            ));
        }
    }
    let mut counts = vec![0_u64; request.day_boundaries_ms.len() - 1];
    let mut remaining_turn_rows = crate::generated_tofudb_ir::MAX_ACTIVITY_TURN_ROWS_PER_QUERY;
    for Reverse((updated_at_ms, conversation_id, created_at_ms)) in &candidates {
        let fallback_timestamp_ms = if *updated_at_ms == 0 {
            *created_at_ms
        } else {
            *updated_at_ms
        };
        for interval in crate::turn::activity_intervals(
            database,
            transaction,
            conversation_id,
            fallback_timestamp_ms,
            &request.day_boundaries_ms,
            &mut remaining_turn_rows,
        )? {
            counts[interval] = counts[interval]
                .checked_add(1)
                .ok_or_else(|| invalid_data("conversation activity-date count overflow"))?;
        }
    }
    serde_json::to_vec(&json!({
        "candidate_count": candidates.len(),
        "counts": counts,
    }))
    .map_err(|_| invalid_data("conversation activity dates cannot be encoded"))
}

pub(crate) fn get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    include_messages: bool,
    message_window: usize,
    before_sequence: Option<i64>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    get_anchored(
        database,
        transaction,
        conversation_id,
        include_messages,
        message_window,
        before_sequence,
        None,
        deadline_elapsed,
    )
}

/// `conversation.get`, optionally windowed around one main-lane Turn.
///
/// An anchor at main-lane sequence S selects the ordinary window ending at
/// `S + 1 + message_window / 2`; an anchor that is not a main-lane Turn of
/// this conversation selects the empty window ending at 0. Either way the
/// page reports `anchor_sequence` (S or null), exactly like the SQL authority.
#[allow(clippy::too_many_arguments)]
pub(crate) fn get_anchored(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    include_messages: bool,
    message_window: usize,
    before_sequence: Option<i64>,
    anchor_turn_id: Option<&str>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    Ok(get_anchored_encoded(
        database,
        transaction,
        conversation_id,
        include_messages,
        message_window,
        before_sequence,
        anchor_turn_id,
        deadline_elapsed,
    )?
    .map(crate::response_json::EncodedResponse::into_bytes))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn get_anchored_encoded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    include_messages: bool,
    message_window: usize,
    before_sequence: Option<i64>,
    anchor_turn_id: Option<&str>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<crate::response_json::EncodedResponse>> {
    let Some((mut metadata, _physical_version)) =
        load_header(database, transaction, conversation_id)?
    else {
        return Ok(None);
    };
    for field in ["id", "title"] {
        if metadata.get(field).and_then(Value::as_str).is_none() {
            return Err(invalid_data("conversation header text field is malformed"));
        }
    }
    for field in ["user_id", "created_at", "updated_at", "msg_count", "rev"] {
        if metadata.get(field).and_then(Value::as_u64).is_none() {
            return Err(invalid_data(
                "conversation header integer field is malformed",
            ));
        }
    }
    if metadata
        .get("settings")
        .and_then(Value::as_object)
        .is_none()
        || metadata.get("id").and_then(Value::as_str) != Some(conversation_id)
        || metadata.get("user_id").and_then(Value::as_u64) != Some(transaction.owner_user_id())
    {
        return Err(invalid_data("conversation header identity is malformed"));
    }
    metadata.insert("search_text".to_owned(), Value::String(String::new()));
    let anchor_sequence = match anchor_turn_id {
        Some(anchor) if include_messages && message_window != 0 => {
            Some(crate::turn::main_lane_sequence(
                database,
                transaction,
                conversation_id,
                anchor,
                deadline_elapsed,
            )?)
        }
        Some(_) => {
            return Err(invalid_input(
                "conversation anchor requires a message window",
            ))
        }
        None => None,
    };
    let before_sequence = match anchor_sequence {
        Some(Some(sequence)) => Some(
            i64::try_from(sequence.saturating_add(1 + message_window as u64 / 2))
                .unwrap_or(i64::MAX),
        ),
        Some(None) => Some(0),
        None => before_sequence,
    };
    let (messages, total_count, start, end) = if include_messages {
        crate::turn::legacy_messages(
            database,
            transaction,
            conversation_id,
            message_window,
            before_sequence,
            deadline_elapsed,
        )?
    } else {
        (
            Vec::new(),
            metadata
                .get("msg_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            0,
            0,
        )
    };
    if include_messages {
        metadata.insert("msg_count".to_owned(), Value::from(total_count as u64));
    }
    let mut response = json!({
        "metadata": metadata,
        "messages": messages,
        "source": "sidecar"
    });
    if include_messages && message_window != 0 {
        let mut page = json!({"total_count": total_count, "start": start, "end": end});
        if let Some(sequence) = anchor_sequence {
            page["anchor_sequence"] = json!(sequence);
        }
        if let Some(object) = response.as_object_mut() {
            object.insert("message_page".to_owned(), page);
        }
    }
    crate::response_json::EncodedResponse::from_value(response)
        .map(Some)
        .map_err(|_| invalid_data("conversation document cannot be encoded"))
}

pub(crate) fn update_settings(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &SettingsUpdateRequest,
) -> io::Result<Vec<u8>> {
    let Some((mut header, physical_version)) =
        load_header(database, transaction, &request.conversation_id)?
    else {
        return serde_json::to_vec(&json!({"applied": false, "missing": true, "rev": null}))
            .map_err(|_| invalid_data("conversation result cannot be encoded"));
    };
    let revision = header
        .get("rev")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation revision is malformed"))?;
    let updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    if request
        .expected_revision
        .is_some_and(|expected| expected != revision)
    {
        return serde_json::to_vec(&json!({"applied": false, "missing": false, "rev": revision}))
            .map_err(|_| invalid_data("conversation result cannot be encoded"));
    }
    let current = header
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
    let previous_folder_id = header_folder_id(&header).map(str::to_owned);
    let updates = serde_json::from_slice::<Value>(&request.updates_json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("conversation settings update is malformed"))?;
    let mut merged = if request.replace {
        let expected = request
            .expected_settings_json
            .as_ref()
            .and_then(|value| serde_json::from_slice::<Value>(value).ok())
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("expected conversation settings are malformed"))?;
        if current != expected {
            return serde_json::to_vec(&json!({
                "applied": false,
                "missing": false,
                "conflict": true,
                "rev": revision
            }))
            .map_err(|_| invalid_data("conversation result cannot be encoded"));
        }
        updates.clone()
    } else {
        let mut merged = current;
        merged.extend(
            updates
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        merged
    };
    tofu_contracts::conversation_settings::normalize_conversation_model_choice(
        &mut merged,
        Some(&updates),
    );
    header.insert("settings".to_owned(), Value::Object(merged));
    let folder_id = header_folder_id(&header).map(str::to_owned);
    let index_value = store_header(
        database,
        transaction,
        &request.conversation_id,
        header,
        physical_version,
        request.committed_at_ms,
    )?;
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    database.entity_put(
        transaction,
        updated_index_key(
            tenant_id,
            owner_user_id,
            updated_at_ms,
            &request.conversation_id,
        )?,
        index_value,
    )?;
    if folder_id != previous_folder_id {
        put_folder_membership_value(
            database,
            transaction,
            &request.conversation_id,
            folder_id.as_deref(),
        )?;
    }
    serde_json::to_vec(&json!({
        "applied": true,
        "missing": false,
        "conflict": false,
        "rev": revision
    }))
    .map_err(|_| invalid_data("conversation result cannot be encoded"))
}

pub(crate) fn update_metadata(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &MetadataUpdateRequest,
) -> io::Result<Vec<u8>> {
    let Some((mut header, physical_version)) =
        load_header(database, transaction, &request.conversation_id)?
    else {
        return serde_json::to_vec(&json!({"applied": false, "missing": true, "rev": null}))
            .map_err(|_| invalid_data("conversation result cannot be encoded"));
    };
    let revision = header
        .get("rev")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation revision is malformed"))?;
    if request
        .expected_title
        .as_deref()
        .is_some_and(|expected| header.get("title").and_then(Value::as_str) != Some(expected))
    {
        return serde_json::to_vec(&json!({
            "applied": false, "missing": false, "conflict": true, "rev": revision
        }))
        .map_err(|_| invalid_data("conversation result cannot be encoded"));
    }
    let previous_updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let created_at_ms = header
        .get("created_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
    if let Some(title) = &request.title {
        header.insert("title".to_owned(), Value::String(title.clone()));
    }
    if let Some(updated_at_ms) = request.updated_at_ms {
        header.insert("updated_at".to_owned(), Value::from(updated_at_ms));
    }
    let index_value = store_header(
        database,
        transaction,
        &request.conversation_id,
        header,
        physical_version,
        request.committed_at_ms,
    )?;
    if request.updated_at_ms.is_some() {
        let tenant_id = transaction.tenant_id();
        let owner_user_id = transaction.owner_user_id();
        database.entity_delete(
            transaction,
            updated_index_key(
                tenant_id,
                owner_user_id,
                previous_updated_at_ms,
                &request.conversation_id,
            )?,
        )?;
    }
    let effective_updated_at_ms = request.updated_at_ms.unwrap_or(previous_updated_at_ms);
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    database.entity_put(
        transaction,
        updated_index_key(
            tenant_id,
            owner_user_id,
            effective_updated_at_ms,
            &request.conversation_id,
        )?,
        index_value,
    )?;
    rekey_activity_candidate_if_maintained(
        database,
        transaction,
        &request.conversation_id,
        created_at_ms,
        previous_updated_at_ms,
        effective_updated_at_ms,
    )?;
    crate::search_dirty::mark(
        database,
        transaction,
        CONVERSATION_SEARCH_DIRTY_NAMESPACE,
        &request.conversation_id,
    )?;
    serde_json::to_vec(&json!({"applied": true, "missing": false, "rev": revision}))
        .map_err(|_| invalid_data("conversation result cannot be encoded"))
}

// Ordered reads past the recency directory select their rows from stable-keyed
// catalogs: the compact activity candidates once complete, otherwise the
// conversation documents. The `(updated_at DESC, id DESC)` index is rekeyed by
// every header update and keeps an OCC tombstone at each vacated key, so a scan
// of it costs update history instead of live cardinality; one sidebar page
// could outlive every caller deadline. No owner size selects that index
// (docs/STORAGE_TOFUDB.md, "Stable recency selection").

/// The `capacity` newest rows by `(updated_at, id)`, both descending.
struct NewestRows<T> {
    capacity: usize,
    rows: BTreeMap<(u64, String), T>,
}

impl<T> NewestRows<T> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            rows: BTreeMap::new(),
        }
    }

    fn offer(&mut self, updated_at_ms: u64, conversation_id: String, row: T) {
        if self.rows.len() == self.capacity {
            let Some((oldest_at, oldest_id)) = self.rows.keys().next() else {
                return;
            };
            if (updated_at_ms, conversation_id.as_str()) <= (*oldest_at, oldest_id.as_str()) {
                return;
            }
            self.rows.pop_first();
        }
        self.rows.insert((updated_at_ms, conversation_id), row);
    }

    fn len(&self) -> usize {
        self.rows.len()
    }

    fn newest_first(self) -> impl Iterator<Item = ((u64, String), T)> {
        self.rows.into_iter().rev()
    }
}

/// A live header with the fields every ordered plan validates per row.
struct CatalogRow {
    conversation_id: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    header: Map<String, Value>,
}

fn catalog_row(conversation_id: String, header: Map<String, Value>) -> io::Result<CatalogRow> {
    header
        .get("settings")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
    header
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("conversation title is malformed"))?;
    let updated_at_ms = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
    let created_at_ms = header
        .get("created_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
    Ok(CatalogRow {
        conversation_id,
        created_at_ms,
        updated_at_ms,
        header,
    })
}

/// Visit one stable-keyed owner namespace in key order, one bounded page at a
/// time. Returns the visited row count, or `Break` once the visitor stops.
type CatalogVisit<'v> = dyn FnMut(&EntityKey, &[u8]) -> io::Result<ControlFlow<()>> + 'v;

fn scan_stable_catalog(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    deadline_elapsed: &mut dyn FnMut() -> bool,
    visit: &mut CatalogVisit<'_>,
) -> io::Result<ControlFlow<(), u64>> {
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let (mut start, end) = EntityKey::prefix_range(tenant_id, owner_user_id, namespace, b"")?;
    let mut visited = 0_u64;
    for page_number in 0..MAX_INDEX_SCAN_PAGES {
        if deadline_elapsed() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "conversation catalog deadline elapsed",
            ));
        }
        let rows = database.entity_scan(transaction, &start, &end, INDEX_SCAN_PAGE_ROWS)?;
        for (key, stored) in &rows {
            if visit(key, stored)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        visited += rows.len() as u64;
        let Some((last, _)) = rows.last() else {
            break;
        };
        if rows.len() < INDEX_SCAN_PAGE_ROWS {
            break;
        }
        if page_number + 1 == MAX_INDEX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "conversation catalog scan exceeds its bounded page budget",
            ));
        }
        start = after_index_key(last, tenant_id, owner_user_id, namespace)?;
    }
    Ok(ControlFlow::Continue(visited))
}

/// Visit every compact candidate when that index is complete, well formed and
/// agrees with the owner count. `None` sends the caller to the exact document
/// plan, which never depends on this derived index.
fn scan_complete_candidates(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    deadline_elapsed: &mut dyn FnMut() -> bool,
    visit: &mut dyn FnMut(String, u64, u64),
) -> io::Result<Option<u64>> {
    if !activity_candidate_index_is_complete(database, transaction)? {
        return Ok(None);
    }
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let scanned = scan_stable_catalog(
        database,
        transaction,
        CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE,
        deadline_elapsed,
        &mut |key, stored| {
            let Ok((conversation_id, created_at_ms, updated_at_ms)) =
                decode_activity_candidate(stored)
            else {
                return Ok(ControlFlow::Break(()));
            };
            if activity_candidate_key(tenant_id, owner_user_id, updated_at_ms, &conversation_id)?
                != *key
            {
                return Ok(ControlFlow::Break(()));
            }
            visit(conversation_id, created_at_ms, updated_at_ms);
            Ok(ControlFlow::Continue(()))
        },
    )?;
    let count_key = key(
        tenant_id,
        owner_user_id,
        CONVERSATION_COUNT_NAMESPACE,
        COUNT_KEY,
    )?;
    let owner_count = read_count(database, transaction, &count_key)?;
    Ok((scanned == ControlFlow::Continue(owner_count)).then_some(owner_count))
}

/// Hydrate one selected candidate, or `None` when its header disagrees.
fn hydrate_candidate(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: String,
    created_at_ms: u64,
    updated_at_ms: u64,
) -> io::Result<Option<CatalogRow>> {
    let Some((header, _)) = load_header(database, transaction, &conversation_id)? else {
        return Ok(None);
    };
    if header.get("id").and_then(Value::as_str) != Some(conversation_id.as_str()) {
        return Ok(None);
    }
    let row = catalog_row(conversation_id, header)?;
    Ok((row.created_at_ms == created_at_ms && row.updated_at_ms == updated_at_ms).then_some(row))
}

fn follows_cursor(
    updated_at_ms: u64,
    conversation_id: &str,
    before_updated_at_ms: Option<u64>,
    before_id: &str,
) -> bool {
    before_updated_at_ms.is_none_or(|before_updated_at_ms| {
        updated_at_ms < before_updated_at_ms
            || updated_at_ms == before_updated_at_ms && conversation_id < before_id
    })
}

/// Unfolded pages choose their rows among the compact candidates and hydrate
/// only those headers; any disagreement keeps the exact document plan.
fn candidate_catalog_page(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CatalogPageRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    if request.folder_id.is_some() {
        return Ok(None);
    }
    let mut newest = NewestRows::new(request.limit.saturating_add(1));
    let mut matched_count = 0_u64;
    let Some(owner_count) = scan_complete_candidates(
        database,
        transaction,
        deadline_elapsed,
        &mut |conversation_id, created_at_ms, updated_at_ms| {
            if request.exclude_workers && is_delegated_worker_id(&conversation_id) {
                return;
            }
            matched_count += 1;
            if follows_cursor(
                updated_at_ms,
                &conversation_id,
                request.before_updated_at_ms,
                &request.before_id,
            ) {
                newest.offer(updated_at_ms, conversation_id, created_at_ms);
            }
        },
    )?
    else {
        return Ok(None);
    };
    let has_more = newest.len() > request.limit;
    let mut items = Vec::with_capacity(newest.len().min(request.limit));
    for ((updated_at_ms, conversation_id), created_at_ms) in
        newest.newest_first().take(request.limit)
    {
        let Some(row) = hydrate_candidate(
            database,
            transaction,
            conversation_id,
            created_at_ms,
            updated_at_ms,
        )?
        else {
            return Ok(None);
        };
        items.push(project_header(
            row.header,
            request.settings_keys.as_deref(),
        )?);
    }
    let total_count = if request.exclude_workers {
        matched_count
    } else {
        owner_count
    };
    encode_catalog_page(items, total_count, has_more).map(Some)
}

/// The exact plan: every live header in stable key order. Folder pages count
/// their matches here, and the owner count must equal the documents read.
fn document_catalog_page(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CatalogPageRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let count_key = key(
        tenant_id,
        owner_user_id,
        CONVERSATION_COUNT_NAMESPACE,
        COUNT_KEY,
    )?;
    let owner_count = read_count(database, transaction, &count_key)?;
    let mut total_count = 0_u64;
    let mut newest = NewestRows::new(request.limit.saturating_add(1));
    let scanned = scan_stable_catalog(
        database,
        transaction,
        CONVERSATION_DOCUMENT_NAMESPACE,
        deadline_elapsed,
        &mut |_, stored| {
            let (conversation_id, header) =
                header_from_index_value(database, tenant_id, owner_user_id, stored)?;
            let row = catalog_row(conversation_id, header)?;
            let in_folder = request.folder_id.as_ref().is_none_or(|folder_id| {
                row.header
                    .get("settings")
                    .and_then(|settings| settings.get("folderId"))
                    .and_then(Value::as_str)
                    == Some(folder_id.as_str())
            });
            let matches_worker_filter =
                !request.exclude_workers || !is_delegated_worker_id(&row.conversation_id);
            if in_folder && matches_worker_filter {
                total_count += 1;
                if follows_cursor(
                    row.updated_at_ms,
                    &row.conversation_id,
                    request.before_updated_at_ms,
                    &request.before_id,
                ) {
                    newest.offer(row.updated_at_ms, row.conversation_id, row.header);
                }
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    if scanned != ControlFlow::Continue(owner_count) {
        return Err(invalid_data("conversation primary catalog count mismatch"));
    }
    let has_more = newest.len() > request.limit;
    let items = newest
        .newest_first()
        .take(request.limit)
        .map(|(_, header)| project_header(header, request.settings_keys.as_deref()))
        .collect::<io::Result<Vec<_>>>()?;
    encode_catalog_page(items, total_count, has_more)
}

/// Encode one catalog page inside the legacy document byte budget.
///
/// A page is bounded by bytes, not only by its requested row limit: when the
/// requested rows would exceed the budget the page returns the newest whole
/// rows that fit and reports `has_more` (the same page contract as
/// `queueBackgroundPages` in `contracts/tofudb_ir_v1.json`), so callers page
/// forward with the last returned row's cursor instead of failing outright
/// as the owner's history grows. Only a single row that cannot fit in an
/// otherwise empty page is refused, with no cursor advancement.
fn encode_catalog_page(items: Vec<Value>, total_count: u64, has_more: bool) -> io::Result<Vec<u8>> {
    let maximum_bytes = crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
    let cannot_encode = || invalid_data("conversation catalog cannot be encoded");
    // Encode each row once and admit a prefix of whole rows against the
    // budget; the empty-page envelope (widest `has_more` spelling) keeps the
    // accounting conservative by a few bytes.
    let mut encoded_items = Vec::with_capacity(items.len());
    for item in &items {
        encoded_items.push(serde_json::to_vec(item).map_err(|_| cannot_encode())?);
    }
    let envelope_len = serde_json::to_vec(&json!({
        "items": Vec::<Value>::new(), "total_count": total_count, "has_more": true,
    }))
    .map_err(|_| cannot_encode())?
    .len();
    let mut used_bytes = envelope_len;
    let mut kept = 0_usize;
    for encoded in &encoded_items {
        let extra = encoded.len() + usize::from(kept > 0);
        if used_bytes + extra > maximum_bytes {
            break;
        }
        used_bytes += extra;
        kept += 1;
    }
    if kept == 0 && !items.is_empty() {
        return Err(crate::resource_exhaustion::domain_bound(
            "conversation catalog response exceeds 8 MiB",
        ));
    }
    let offered = items.len();
    let page_items: Vec<Value> = items.into_iter().take(kept).collect();
    let response = serde_json::to_vec(&json!({
        "items": page_items,
        "total_count": total_count,
        "has_more": has_more || kept < offered,
    }))
    .map_err(|_| cannot_encode())?;
    debug_assert!(response.len() <= maximum_bytes);
    Ok(response)
}

// Unfolded catalog pages inside the recency directory window hydrate only
// their own rows instead of every owner header. The directory's coverage gates
// and per-row checks decide; any disagreement keeps the exact legacy plans.
// Conversations beyond a truncated directory are older than all its entries,
// so every one of them follows a cursor that some entry still follows. A
// cursor past the last entry of a truncated directory has an unknown position.
fn directory_catalog_page(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CatalogPageRequest,
) -> io::Result<Option<Vec<u8>>> {
    if request.folder_id.is_some() {
        return Ok(None);
    }
    let Some((live_count, entries)) = recency::covered_entries(database, transaction)? else {
        return Ok(None);
    };
    let live_count_rows = usize::try_from(live_count)
        .map_err(|_| invalid_data("conversation count exceeds address space"))?;
    if request.exclude_workers {
        // A truncated directory cannot report the exact non-worker total or rows
        // pushed behind recent workers; fall back to the compact candidate index.
        if entries.len() < live_count_rows {
            return Ok(None);
        }
        let filtered: Vec<&(u64, Vec<u8>)> = entries
            .iter()
            .filter(|(_, conversation_id)| !is_delegated_worker_id_bytes(conversation_id))
            .collect();
        let filtered_total = u64::try_from(filtered.len())
            .map_err(|_| invalid_data("conversation count exceeds u64"))?;
        let start = request
            .before_updated_at_ms
            .map_or(0, |before_updated_at_ms| {
                filtered.partition_point(|(updated_at_ms, conversation_id)| {
                    *updated_at_ms > before_updated_at_ms
                        || *updated_at_ms == before_updated_at_ms
                            && conversation_id.as_slice() >= request.before_id.as_bytes()
                })
            });
        let following = filtered.len() - start;
        let page_rows = following.min(request.limit);
        let mut items = Vec::with_capacity(page_rows);
        for (updated_at_ms, conversation_id) in &filtered[start..start + page_rows] {
            let Ok(conversation_id) = std::str::from_utf8(conversation_id) else {
                return Ok(None);
            };
            let Some((header, _)) = load_header(database, transaction, conversation_id)? else {
                return Ok(None);
            };
            if header.get("updated_at").and_then(Value::as_u64) != Some(*updated_at_ms)
                || header.get("id").and_then(Value::as_str) != Some(conversation_id)
            {
                return Ok(None);
            }
            items.push(project_header(header, request.settings_keys.as_deref())?);
        }
        return encode_catalog_page(items, filtered_total, following > request.limit).map(Some);
    }
    let start = request
        .before_updated_at_ms
        .map_or(0, |before_updated_at_ms| {
            entries.partition_point(|(updated_at_ms, conversation_id)| {
                *updated_at_ms > before_updated_at_ms
                    || *updated_at_ms == before_updated_at_ms
                        && conversation_id.as_slice() >= request.before_id.as_bytes()
            })
        });
    if start == entries.len() && entries.len() < live_count_rows {
        return Ok(None);
    }
    let following = live_count_rows - start;
    let page_rows = following.min(request.limit);
    let Some(rows) = entries.get(start..start + page_rows) else {
        return Ok(None);
    };
    let mut items = Vec::with_capacity(page_rows);
    for (updated_at_ms, conversation_id) in rows {
        let Ok(conversation_id) = std::str::from_utf8(conversation_id) else {
            return Ok(None);
        };
        let Some((header, _)) = load_header(database, transaction, conversation_id)? else {
            return Ok(None);
        };
        if header.get("updated_at").and_then(Value::as_u64) != Some(*updated_at_ms)
            || header.get("id").and_then(Value::as_str) != Some(conversation_id)
        {
            return Ok(None);
        }
        items.push(project_header(header, request.settings_keys.as_deref())?);
    }
    encode_catalog_page(items, live_count, following > request.limit).map(Some)
}

/// Folder-scoped catalog pages use the additive folder-membership index
/// joined in conversation-ID order with the compact activity candidate index.
/// The owner count, key agreement, per-row candidate identity and the selected
/// header's folder/timestamps all validate before returning; any disagreement
/// sends the caller to the exact stable-catalog document plan.
fn folder_catalog_page(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CatalogPageRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    let Some(folder_id) = request.folder_id.as_deref() else {
        return Ok(None);
    };
    if !activity_candidate_index_is_complete(database, transaction)?
        || !matches!(
            folder_index_state(database, transaction)?,
            FolderIndexState::Complete
        )
    {
        return Ok(None);
    }
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let count_key = key(
        tenant_id,
        owner_user_id,
        CONVERSATION_COUNT_NAMESPACE,
        COUNT_KEY,
    )?;
    let owner_count = read_count(database, transaction, &count_key)?;
    let (mut candidate_start, candidate_end) = EntityKey::prefix_range(
        tenant_id,
        owner_user_id,
        CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE,
        b"",
    )?;
    let (mut folder_start, folder_end) = EntityKey::prefix_range(
        tenant_id,
        owner_user_id,
        CONVERSATION_FOLDER_INDEX_NAMESPACE,
        b"",
    )?;
    let mut newest = NewestRows::new(request.limit.saturating_add(1));
    let mut total_count = 0_u64;
    let mut scanned = 0_u64;
    for page_number in 0..MAX_INDEX_SCAN_PAGES {
        if deadline_elapsed() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "conversation folder catalog deadline elapsed",
            ));
        }
        let candidates = database.entity_scan(
            transaction,
            &candidate_start,
            &candidate_end,
            INDEX_SCAN_PAGE_ROWS,
        )?;
        let memberships = database.entity_scan(
            transaction,
            &folder_start,
            &folder_end,
            INDEX_SCAN_PAGE_ROWS,
        )?;
        if candidates.len() != memberships.len() {
            return Ok(None);
        }
        if candidates.is_empty() {
            break;
        }
        for ((candidate_key, candidate_value), (membership_key, membership_value)) in
            candidates.iter().zip(memberships.iter())
        {
            if candidate_key.key_bytes() != membership_key.key_bytes() {
                return Ok(None);
            }
            let (conversation_id, created_at_ms, updated_at_ms) =
                decode_activity_candidate(candidate_value)?;
            if activity_candidate_key(tenant_id, owner_user_id, updated_at_ms, &conversation_id)?
                != *candidate_key
                || folder_index_key(tenant_id, owner_user_id, &conversation_id)? != *membership_key
            {
                return Err(invalid_data(
                    "conversation folder membership identity is inconsistent",
                ));
            }
            let folder = decode_folder_membership(membership_value)?;
            scanned = scanned
                .checked_add(1)
                .ok_or_else(|| invalid_data("conversation folder scan count overflow"))?;
            if folder.as_deref() != Some(folder_id) {
                continue;
            }
            if request.exclude_workers && is_delegated_worker_id(&conversation_id) {
                continue;
            }
            total_count = total_count
                .checked_add(1)
                .ok_or_else(|| invalid_data("conversation folder count overflow"))?;
            if follows_cursor(
                updated_at_ms,
                &conversation_id,
                request.before_updated_at_ms,
                &request.before_id,
            ) {
                newest.offer(updated_at_ms, conversation_id, created_at_ms);
            }
        }
        if candidates.len() < INDEX_SCAN_PAGE_ROWS {
            break;
        }
        if page_number + 1 == MAX_INDEX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "conversation folder catalog scan exceeds its bounded page budget",
            ));
        }
        let last_candidate = candidates
            .last()
            .ok_or_else(|| invalid_data("conversation candidate scan page is empty"))?
            .0
            .clone();
        let last_membership = memberships
            .last()
            .ok_or_else(|| invalid_data("conversation membership scan page is empty"))?
            .0
            .clone();
        candidate_start = after_index_key(
            &last_candidate,
            tenant_id,
            owner_user_id,
            CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE,
        )?;
        folder_start = after_index_key(
            &last_membership,
            tenant_id,
            owner_user_id,
            CONVERSATION_FOLDER_INDEX_NAMESPACE,
        )?;
    }
    if scanned != owner_count {
        return Ok(None);
    }
    let has_more = newest.len() > request.limit;
    let mut items = Vec::with_capacity(newest.len().min(request.limit));
    for ((updated_at_ms, conversation_id), created_at_ms) in
        newest.newest_first().take(request.limit)
    {
        let Some((header, _)) = load_header(database, transaction, &conversation_id)? else {
            return Ok(None);
        };
        if header.get("id").and_then(Value::as_str) != Some(conversation_id.as_str())
            || header.get("updated_at").and_then(Value::as_u64) != Some(updated_at_ms)
            || header.get("created_at").and_then(Value::as_u64) != Some(created_at_ms)
            || header_folder_id(&header) != Some(folder_id)
        {
            return Ok(None);
        }
        items.push(project_header(header, request.settings_keys.as_deref())?);
    }
    encode_catalog_page(items, total_count, has_more).map(Some)
}

pub(crate) fn catalog_page(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &CatalogPageRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    if let Some(page) = directory_catalog_page(database, transaction, request)? {
        return Ok(page);
    }
    if request.folder_id.is_some() {
        if let Some(page) = folder_catalog_page(database, transaction, request, deadline_elapsed)? {
            return Ok(page);
        }
    } else if let Some(page) =
        candidate_catalog_page(database, transaction, request, deadline_elapsed)?
    {
        return Ok(page);
    }
    document_catalog_page(database, transaction, request, deadline_elapsed)
}

/// Row filters decidable from a candidate's identity and timestamps alone.
fn list_identity_and_times_match(
    request: &ListRequest,
    conversation_id: &str,
    created_at_ms: u64,
    updated_at_ms: u64,
) -> bool {
    request
        .ids
        .as_ref()
        .is_none_or(|ids| ids.contains(conversation_id))
        && request
            .updated_at_gte
            .is_none_or(|bound| i128::from(updated_at_ms) >= i128::from(bound))
        && request
            .updated_at_gt
            .is_none_or(|bound| i128::from(updated_at_ms) > i128::from(bound))
        && request
            .created_at_lt
            .is_none_or(|bound| i128::from(created_at_ms) < i128::from(bound))
}

fn list_header_matches(
    request: &ListRequest,
    title_needle: Option<&str>,
    header: &Map<String, Value>,
) -> bool {
    request.project_path.as_ref().is_none_or(|project_path| {
        header
            .get("settings")
            .and_then(|settings| settings.get("projectPath"))
            .and_then(Value::as_str)
            == Some(project_path.as_str())
    }) && title_needle.is_none_or(|needle| {
        header
            .get("title")
            .and_then(Value::as_str)
            .is_some_and(|title| title.to_lowercase().contains(needle))
    })
}

/// Updated-descending lists the directory does not cover: compact candidates
/// when every filter is decidable from them, otherwise the document plan.
fn newest_list_encoded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ListRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<crate::response_json::EncodedResponse> {
    if let Some(rows) = candidate_list_rows(database, transaction, request, deadline_elapsed)? {
        return encode_newest_list_encoded(database, transaction, request, rows, deadline_elapsed);
    }
    document_list_encoded(database, transaction, request, deadline_elapsed)
}

/// Conversation id and header document of each list candidate.
type CandidateRows = Vec<(String, Map<String, Value>)>;

fn candidate_list_rows(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ListRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<CandidateRows>> {
    if request.project_path.is_some() || request.title_contains.is_some() {
        return Ok(None);
    }
    let mut newest = NewestRows::new(request.limit);
    let complete = scan_complete_candidates(
        database,
        transaction,
        deadline_elapsed,
        &mut |conversation_id, created_at_ms, updated_at_ms| {
            if list_identity_and_times_match(
                request,
                &conversation_id,
                created_at_ms,
                updated_at_ms,
            ) {
                newest.offer(updated_at_ms, conversation_id, created_at_ms);
            }
        },
    )?;
    if complete.is_none() {
        return Ok(None);
    }
    let mut rows = Vec::with_capacity(newest.len());
    for ((updated_at_ms, conversation_id), created_at_ms) in newest.newest_first() {
        let Some(row) = hydrate_candidate(
            database,
            transaction,
            conversation_id,
            created_at_ms,
            updated_at_ms,
        )?
        else {
            return Ok(None);
        };
        rows.push((row.conversation_id, row.header));
    }
    Ok(Some(rows))
}

/// The exact plan: every live header in stable key order, filtered, newest
/// first.
#[cfg(test)]
fn document_list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ListRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    Ok(document_list_encoded(database, transaction, request, deadline_elapsed)?.into_bytes())
}

fn document_list_encoded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ListRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<crate::response_json::EncodedResponse> {
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let title_needle = request
        .title_contains
        .as_ref()
        .map(|value| value.to_lowercase());
    let mut newest = NewestRows::new(request.limit);
    // The visitor never breaks, so the visited count is the only result.
    let _visited = scan_stable_catalog(
        database,
        transaction,
        CONVERSATION_DOCUMENT_NAMESPACE,
        deadline_elapsed,
        &mut |_, stored| {
            let (conversation_id, header) =
                header_from_index_value(database, tenant_id, owner_user_id, stored)?;
            let row = catalog_row(conversation_id, header)?;
            if list_identity_and_times_match(
                request,
                &row.conversation_id,
                row.created_at_ms,
                row.updated_at_ms,
            ) && list_header_matches(request, title_needle.as_deref(), &row.header)
            {
                newest.offer(row.updated_at_ms, row.conversation_id, row.header);
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    let rows = newest
        .newest_first()
        .map(|((_, conversation_id), header)| (conversation_id, header))
        .collect();
    encode_newest_list_encoded(database, transaction, request, rows, deadline_elapsed)
}

fn encode_newest_list_encoded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ListRequest,
    rows: Vec<(String, Map<String, Value>)>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<crate::response_json::EncodedResponse> {
    let maximum_bytes = if request.include_messages {
        crate::generated_tofudb_ir::MAX_FROZEN_TRANSCRIPT_PAGE_BYTES
    } else {
        crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES
    };
    let mut builder = crate::response_json::EncodedArrayBuilder::new(
        maximum_bytes,
        rows.len().saturating_mul(256).min(64 * 1024),
    );
    for (id, header) in rows {
        let mut document = project_header(header, request.settings_keys.as_deref())?;
        if request.include_messages {
            if deadline_elapsed() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "conversation list message hydration deadline elapsed",
                ));
            }
            let (messages, count, _, _) = crate::turn::legacy_messages(
                database,
                transaction,
                &id,
                0,
                None,
                deadline_elapsed,
            )?;
            document["messages"] = Value::Array(messages);
            document["metadata"]["msg_count"] = Value::from(count as u64);
        }
        let fits = builder
            .push_value(&document)
            .map_err(|_| invalid_data("conversation list cannot be encoded"))?;
        if !fits {
            return Err(crate::resource_exhaustion::domain_bound(
                "conversation list response exceeds its byte budget",
            ));
        }
    }
    Ok(builder.finish())
}

#[cfg(test)]
pub(crate) fn list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ListRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    Ok(list_encoded(database, transaction, request, deadline_elapsed)?.into_bytes())
}

pub(crate) fn list_encoded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &ListRequest,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<crate::response_json::EncodedResponse> {
    let maximum_response_bytes = if request.include_messages {
        crate::generated_tofudb_ir::MAX_FROZEN_TRANSCRIPT_PAGE_BYTES
    } else {
        crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES
    };

    if request.limit == 0 {
        return Ok(
            crate::response_json::EncodedArrayBuilder::new(maximum_response_bytes, 2).finish(),
        );
    }
    if matches!(request.order, ListOrder::UpdatedDescending) {
        // Covered requests are served from the per-owner recency directory
        // (docs/TOFUDB_RECENCY_DIRECTORY.md); every other one selects its rows
        // from the stable-keyed catalogs.
        if let Some(encoded) =
            recency::try_directory_list_encoded(database, transaction, request, deadline_elapsed)?
        {
            return Ok(encoded);
        }
        return newest_list_encoded(database, transaction, request, deadline_elapsed);
    }
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let namespace = CONVERSATION_DOCUMENT_NAMESPACE;
    let (mut start, end) = EntityKey::prefix_range(tenant_id, owner_user_id, namespace, b"")?;
    let needle = request
        .title_contains
        .as_ref()
        .map(|value| value.to_lowercase());
    let mut builder = crate::response_json::EncodedArrayBuilder::new(
        maximum_response_bytes,
        request.limit.min(256).saturating_mul(256),
    );
    // Projection and ordering do not discard rows. Every row filter must be
    // absent before limiting scan work to the requested result count; filtered
    // queries keep their existing page size and total scan allowance.
    let unfiltered = request.project_path.is_none()
        && request.title_contains.is_none()
        && request.ids.is_none()
        && request.updated_at_gte.is_none()
        && request.updated_at_gt.is_none()
        && request.created_at_lt.is_none();

    'pages: for page_number in 0..MAX_INDEX_SCAN_PAGES {
        let page_rows = if unfiltered {
            (request.limit - builder.len()).min(INDEX_SCAN_PAGE_ROWS)
        } else {
            INDEX_SCAN_PAGE_ROWS
        };
        let rows = database.entity_scan(transaction, &start, &end, page_rows)?;
        if rows.is_empty() {
            break;
        }
        let row_count = rows.len();
        let continuation = after_index_key(
            &rows.last().expect("nonempty conversation page").0,
            tenant_id,
            owner_user_id,
            namespace,
        )?;
        for (_, stored) in rows {
            let (conversation_id, header) =
                header_from_index_value(database, tenant_id, owner_user_id, &stored)?;
            if request
                .ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(&conversation_id))
            {
                continue;
            }
            let settings = header
                .get("settings")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_data("conversation settings are malformed"))?;
            if request.project_path.as_ref().is_some_and(|project_path| {
                settings.get("projectPath").and_then(Value::as_str) != Some(project_path)
            }) {
                continue;
            }
            let title = header
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_data("conversation title is malformed"))?;
            if needle
                .as_ref()
                .is_some_and(|needle| !title.to_lowercase().contains(needle))
            {
                continue;
            }
            let updated_at_ms = header
                .get("updated_at")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid_data("conversation update timestamp is malformed"))?;
            let created_at_ms = header
                .get("created_at")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid_data("conversation create timestamp is malformed"))?;
            if request
                .updated_at_gte
                .is_some_and(|bound| i128::from(updated_at_ms) < i128::from(bound))
                || request
                    .updated_at_gt
                    .is_some_and(|bound| i128::from(updated_at_ms) <= i128::from(bound))
                || request
                    .created_at_lt
                    .is_some_and(|bound| i128::from(created_at_ms) >= i128::from(bound))
            {
                continue;
            }
            let mut document = project_header(header, request.settings_keys.as_deref())?;
            if request.include_messages {
                // Message hydration materializes the conversation's full
                // main lane; there is no per-conversation resumption cursor
                // inside a list response, so exhaustion fails the operation
                // instead of silently degrading one entry's history.
                if deadline_elapsed() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "conversation list message hydration deadline elapsed",
                    ));
                }
                let (messages, total_count, _, _) = crate::turn::legacy_messages(
                    database,
                    transaction,
                    &conversation_id,
                    0,
                    None,
                    deadline_elapsed,
                )?;
                document["messages"] = Value::Array(messages);
                document["metadata"]["msg_count"] = Value::from(total_count as u64);
            }
            let fits = builder
                .push_value(&document)
                .map_err(|_| invalid_data("conversation list cannot be encoded"))?;
            if !fits {
                return Err(crate::resource_exhaustion::domain_bound(
                    "conversation list response exceeds its byte budget",
                ));
            }
            if builder.len() == request.limit {
                break 'pages;
            }
        }
        if row_count < page_rows {
            break;
        }
        if page_number + 1 == MAX_INDEX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "conversation list scan exceeds its bounded page budget",
            ));
        }
        start = continuation;
    }
    Ok(builder.finish())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn set_frozen_message_count(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    count: u64,
) -> io::Result<()> {
    require_active(database, transaction, conversation_id)?;
    if crate::turn::main_turn_count(database, transaction, conversation_id)? != 0 {
        return Ok(());
    }
    set_imported_message_count(database, transaction, conversation_id, count)
}

/// Reconstructs the derived sidebar count without inventing a source revision
/// or moving the source header clock during offline Turn/page import.
#[cfg(test)]
pub(crate) fn set_imported_message_count(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    count: u64,
) -> io::Result<()> {
    let (mut header, version) = load_header(database, transaction, conversation_id)?
        .ok_or_else(|| invalid_data("imported transcript parent missing"))?;
    let at = header
        .get("updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("frozen transcript parent timestamp missing"))?;
    header.insert("msg_count".to_owned(), Value::from(count));
    let envelope = store_header(database, transaction, conversation_id, header, version, at)?;
    database.entity_put(
        transaction,
        updated_index_key(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            at,
            conversation_id,
        )?,
        envelope,
    )?;
    crate::search_dirty::mark(
        database,
        transaction,
        CONVERSATION_SEARCH_DIRTY_NAMESPACE,
        conversation_id,
    )?;
    Ok(())
}

#[cfg(test)]
mod relink_demand_tests {
    use super::*;

    #[test]
    fn relink_updates_more_than_former_candidate_limit_and_reopens_without_partial_pins() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for first in (0..10001).step_by(64) {
            let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
            for ordinal in first..(first + 64).min(10001) {
                create(
                    &database,
                    &mut tx,
                    &CreateRequest {
                        conversation_id: format!("relink-{ordinal:05}"),
                        title: String::new(),
                        settings_json: serde_json::to_vec(
                            &json!({"projectPath":"/old/project","keep":ordinal}),
                        )
                        .unwrap(),
                        created_at_ms: 1000,
                        updated_at_ms: 1000,
                        committed_at_ms: 1000,
                    },
                )
                .unwrap();
            }
            database.commit(tx).unwrap();
        }
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        assert_eq!(
            relink_project_settings(&database, &mut tx, "/old/project", "/new/project", 2000)
                .unwrap(),
            (10001, 0)
        );
        database.commit(tx).unwrap();
        drop(database);
        let reopened = AuthorityDatabase::open(directory.path()).unwrap();
        let mut tx = reopened.begin_with_identity_claim_scopes(7, 11).unwrap();
        for ordinal in [0, 9999, 10000] {
            let (header, _) = load_header(&reopened, &mut tx, &format!("relink-{ordinal:05}"))
                .unwrap()
                .unwrap();
            assert_eq!(header["settings"]["projectPath"], "/new/project");
            assert_eq!(header["settings"]["keep"], ordinal);
        }
        assert_eq!(
            relink_project_settings(&reopened, &mut tx, "/old/project", "/new/project", 2001)
                .unwrap(),
            (0, 0)
        );
    }
}
