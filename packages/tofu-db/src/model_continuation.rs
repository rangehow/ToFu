//! Native durable model continuation state, never transcript authority.
//!
//! One latest checkpoint per owner/conversation/lane survives process and cache
//! loss. A settled Turn ordinal is the monotonic CAS frontier, and its
//! model-visible witness fences edited or foreign writers. Equal-frontier
//! retries are read-only: no command stores a second payload. At most one
//! 8 MiB record plus at most 1 KiB in its existing lane-directory value; every
//! read-modify-write happens inside one authority
//! transaction so the frontier CAS is atomic with settlement.

use std::io;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::versioned_document::{
    materialize_stored_document_bounded, put_with_blob_owner_bounded, PutRequest,
};

pub(crate) mod migration;

pub(crate) const CONTINUATION_NAMESPACE: &str = "model.continuation.v1";
/// Tiny mutable frontier/meta overlay for delta-segmented live checkpoints so
/// pure tail appends never rewrite the multi-MB base document at
/// `CONTINUATION_NAMESPACE`.
pub(crate) const CONTINUATION_HEAD_NAMESPACE: &str = "model.continuation.v1.head";
/// Per-append delta slices appended after the base document stored at
/// `CONTINUATION_NAMESPACE`.
pub(crate) const CONTINUATION_DELTA_NAMESPACE: &str = "model.continuation.v1.delta";
/// Conversation-prefixed lane directory for lifecycle cleanup: one tiny entry
/// per stored continuation lets conversation/turn deletion find and remove
/// the hash-keyed derived records, matching the legacy authority's
/// `delete_conversation_continuations` (which prefix-deletes the SQL rows).
/// Its optional value is an authority-certified context prefix (empty on legacy
/// or invalidated state); model_context owns that codec and invalidation.
pub(crate) const LANE_INDEX_NAMESPACE: &str = "model.continuation.v1.lanes";
/// Hard bound for one conversation's lane directory. Conversations have a
/// handful of branch lanes; beyond this the directory is corrupt, so
/// lifecycle cleanup fails closed instead of running an unbounded scan. The
/// cleanup probes one row past the bound inside the platform's canonical
/// single-scan row budget (1,000).
pub(crate) const MAX_CONTINUATION_LANES_PER_CONVERSATION: usize = 999;
pub(crate) const MAX_PROJECTION_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_MESSAGES: usize = 16_384;
/// Bounds only legacy per-Turn witness lists (no `historyProof`). A proof
/// checkpoint carries one terminal witness whatever the lane length.
pub(crate) const MAX_TURN_WITNESSES: usize = 4_096;
/// Largest integer every JSON peer represents exactly (RFC 7493, I-JSON).
/// A history-proof count is a plain counter; this is its only bound.
pub(crate) const MAX_JSON_SAFE_INTEGER: u64 = (1 << 53) - 1;

use crate::generated_model_context_projection::{
    DISPLAY_ONLY_FIELDS, ROUND_DISPLAY_ONLY_FIELDS, SEGMENT_DISPLAY_ONLY_FIELDS,
    TRANSLATED_SEGMENT_TYPES,
};

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(crate) fn continuation_raw_key(conversation_id: &str, lane_id: &str) -> String {
    // The owner component of the entity key already scopes the record; the raw
    // key carries collision-resistant conversation/lane identities only.
    let conversation_digest = Sha256::digest(conversation_id.as_bytes());
    let lane_digest = Sha256::digest(lane_id.as_bytes());
    let mut raw = String::with_capacity(130);
    for byte in conversation_digest {
        use std::fmt::Write as _;
        write!(&mut raw, "{byte:02x}").expect("writing to String cannot fail");
    }
    raw.push(':');
    for byte in lane_digest {
        use std::fmt::Write as _;
        write!(&mut raw, "{byte:02x}").expect("writing to String cannot fail");
    }
    raw
}

fn continuation_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONTINUATION_NAMESPACE,
        continuation_raw_key(conversation_id, lane_id).as_bytes(),
    )
}

pub(crate) fn lane_index_key(
    transaction: &AuthorityTransaction,
    raw_key: &str,
) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        LANE_INDEX_NAMESPACE,
        raw_key.as_bytes(),
    )
}

/// Remove every derived continuation of one conversation, in the caller's
/// transaction. The legacy authority performs the same cleanup inside the
/// conversation delete/purge and turn-deletion transactions.
pub(crate) fn delete_conversation(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<()> {
    let mut prefix = String::with_capacity(65);
    for byte in Sha256::digest(conversation_id.as_bytes()) {
        use std::fmt::Write as _;
        write!(&mut prefix, "{byte:02x}").expect("writing to String cannot fail");
    }
    prefix.push(':');
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        LANE_INDEX_NAMESPACE,
        prefix.as_bytes(),
    )?;
    let entries = database.entity_scan(
        transaction,
        &start,
        &end,
        MAX_CONTINUATION_LANES_PER_CONVERSATION + 1,
    )?;
    if entries.len() == MAX_CONTINUATION_LANES_PER_CONVERSATION + 1 {
        return Err(crate::resource_exhaustion::domain_bound(
            "model continuation lane directory exceeds its bound",
        ));
    }
    for (index_key, _) in entries {
        if let Ok(raw_key) = std::str::from_utf8(index_key.key_bytes()) {
            delete_segmented_chunks(database, transaction, raw_key)?;
        }
        let continuation_key = EntityKey::new(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            CONTINUATION_NAMESPACE,
            index_key.key_bytes(),
        )?;
        database.entity_delete(transaction, continuation_key)?;
        database.entity_delete(transaction, index_key)?;
    }
    Ok(())
}

fn valid_witness(witness: &Value) -> bool {
    witness.as_array().is_some_and(|witness| {
        witness.len() == 2
            && witness[0]
                .as_str()
                .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
            && witness[1].as_str().is_some_and(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
    })
}

/// Bounded canonical encoding; malformed or oversized input never replaces
/// state. Returns None for anything the legacy authority would reject.
pub(crate) fn encode_projection(projection: &Value) -> Option<Vec<u8>> {
    let object = projection.as_object()?;
    let messages_valid = object
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            !messages.is_empty()
                && messages.len() <= MAX_MESSAGES
                && messages.iter().all(Value::is_object)
                && messages
                    .last()
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
        });
    let proof = object.get("historyProof");
    // A proof binds the whole prefix and carries only its terminal witness.
    let witnesses_allowed = if proof.is_some() {
        1
    } else {
        MAX_TURN_WITNESSES
    };
    let turns_valid = object
        .get("turns")
        .and_then(Value::as_array)
        .is_some_and(|turns| {
            !turns.is_empty() && turns.len() <= witnesses_allowed && turns.iter().all(valid_witness)
        });
    if let Some(proof) = proof {
        let valid = proof.as_object().is_some_and(|proof| {
            proof.len() == 3
                && matches!(proof.get("version").and_then(Value::as_u64), Some(1 | 2))
                && proof
                    .get("count")
                    .and_then(Value::as_u64)
                    .is_some_and(|count| count <= MAX_JSON_SAFE_INTEGER)
                && proof
                    .get("digest")
                    .and_then(Value::as_str)
                    .is_some_and(|digest| {
                        digest.len() == 64
                            && digest
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    })
        });
        if !valid {
            return None;
        }
    }
    if !messages_valid || !turns_valid {
        return None;
    }
    let mut encoded = Vec::new();
    if serde_json::to_writer(&mut encoded, projection).is_err()
        || encoded.len() > MAX_PROJECTION_BYTES
    {
        return None;
    }
    Some(encoded)
}

fn normalized_round(value: &Value) -> Value {
    match value.as_object() {
        Some(round) => Value::Object(
            round
                .iter()
                .filter(|(key, _)| !ROUND_DISPLAY_ONLY_FIELDS.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        None => value.clone(),
    }
}

fn normalized_projection(projection: &Map<String, Value>) -> Map<String, Value> {
    projection
        .iter()
        .filter(|(key, _)| !DISPLAY_ONLY_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| {
            let value = match (key.as_str(), value) {
                ("toolRounds", Value::Array(rounds)) => {
                    Value::Array(rounds.iter().map(normalized_round).collect())
                }
                ("segments", Value::Array(segments)) => Value::Array(
                    segments
                        .iter()
                        .map(|segment| {
                            let mut segment = segment.clone();
                            let translated = segment
                                .get("type")
                                .and_then(Value::as_str)
                                .is_some_and(|kind| TRANSLATED_SEGMENT_TYPES.contains(&kind));
                            if translated {
                                if let Some(object) = segment.as_object_mut() {
                                    for field in SEGMENT_DISPLAY_ONLY_FIELDS {
                                        object.remove(*field);
                                    }
                                }
                            }
                            if let Some(round) = segment.get_mut("_round") {
                                *round = normalized_round(round);
                            }
                            segment
                        })
                        .collect(),
                ),
                _ => value.clone(),
            };
            (key.clone(), value)
        })
        .collect()
}

fn same_entries<F>(
    left: &Map<String, Value>,
    right: &Map<String, Value>,
    excluded: &[&str],
    compare: F,
) -> bool
where
    F: Fn(&str, &Value, &Value) -> bool,
{
    let visible = |key: &str| !excluded.contains(&key);
    left.keys().filter(|key| visible(key)).count()
        == right.keys().filter(|key| visible(key)).count()
        && left
            .iter()
            .filter(|(key, _)| visible(key))
            .all(|(key, value)| {
                right
                    .get(key)
                    .is_some_and(|other| compare(key, value, other))
            })
}

fn same_round(left: &Value, right: &Value) -> bool {
    match (left.as_object(), right.as_object()) {
        (Some(left), Some(right)) => {
            same_entries(left, right, ROUND_DISPLAY_ONLY_FIELDS, |_, left, right| {
                left == right
            })
        }
        _ => left == right,
    }
}

fn same_array<F>(left: &Value, right: &Value, compare: F) -> bool
where
    F: Fn(&Value, &Value) -> bool,
{
    match (left.as_array(), right.as_array()) {
        (Some(left), Some(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| compare(left, right))
        }
        _ => left == right,
    }
}

/// Borrow evidence text while comparing: never clone/serialize large results
/// merely to decide whether an edit is display-only.
pub(crate) fn model_projections_equal(
    left: &Map<String, Value>,
    right: &Map<String, Value>,
) -> bool {
    same_entries(
        left,
        right,
        DISPLAY_ONLY_FIELDS,
        |key, left, right| match key {
            "toolRounds" => same_array(left, right, same_round),
            "segments" => same_array(left, right, |left, right| {
                match (left.as_object(), right.as_object()) {
                    (Some(left), Some(right)) => {
                        let translated = left
                            .get("type")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| TRANSLATED_SEGMENT_TYPES.contains(&kind));
                        let excluded = if translated {
                            SEGMENT_DISPLAY_ONLY_FIELDS
                        } else {
                            &[]
                        };
                        same_entries(left, right, excluded, |key, left, right| {
                            if key == "_round" {
                                same_round(left, right)
                            } else {
                                left == right
                            }
                        })
                    }
                    _ => left == right,
                }
            }),
            _ => left == right,
        },
    )
}

/// Model-visible Turn witness; declared display-only locations are excluded.
pub(crate) fn settled_witness(turn: &Map<String, Value>) -> Value {
    let mut source = Map::new();
    for field in [
        "actor",
        "laneId",
        "parentTurnId",
        "status",
        "currentAttemptId",
    ] {
        source.insert(
            field.to_owned(),
            turn.get(field).cloned().unwrap_or(Value::Null),
        );
    }
    if turn.contains_key("modelContextRevision") || turn.contains_key("projectionRevision") {
        let revision = turn.get("modelContextRevision").cloned().or_else(|| {
            crate::turn::model_context_revision(turn)
                .ok()
                .map(Value::from)
        });
        source.insert(
            "modelContextRevision".to_owned(),
            revision.unwrap_or(Value::Null),
        );
    }
    let projection = turn
        .get("projection")
        .and_then(Value::as_object)
        .map(normalized_projection)
        .unwrap_or_default();
    source.insert("projection".to_owned(), Value::Object(projection));
    // serde_json maps sort keys, matching the legacy sort_keys digest.
    let canonical = serde_json::to_string(&Value::Object(source))
        .expect("JSON values always encode to a string");
    let digest = Sha256::digest(canonical.as_bytes());
    let turn_id = turn
        .get("turnId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut hex, "{byte:02x}").expect("writing to String cannot fail");
    }
    Value::Array(vec![Value::String(turn_id), Value::String(hex)])
}

// Legacy records are canonical JSON objects. New records use the shared
// document codec so GC sees their owner-bound blob references.
fn materialize_record(
    database: &AuthorityDatabase,
    transaction: &AuthorityTransaction,
    key: &EntityKey,
    stored: &[u8],
) -> io::Result<Vec<u8>> {
    if stored.starts_with(b"{") {
        if stored.len() > MAX_PROJECTION_BYTES + 4 * 1024 {
            return Err(invalid_data("model continuation record exceeds its bound"));
        }
        return Ok(stored.to_vec());
    }
    let (logical_key, raw) = materialize_stored_document_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        stored,
        CONTINUATION_NAMESPACE,
        MAX_PROJECTION_BYTES + 4 * 1024,
    )?;
    if logical_key.as_bytes() != key.key_bytes() {
        return Err(invalid_data("model continuation document identity differs"));
    }
    Ok(raw)
}

// Shared bounded materialization remains the codec owner; this adapter adds
// the optional lookup needed by migration and the derived lane directory.
fn read_record_bytes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &EntityKey,
) -> io::Result<Option<Vec<u8>>> {
    database
        .entity_get(transaction, key)?
        .map(|stored| materialize_record(database, transaction, key, &stored))
        .transpose()
}

fn head_key(transaction: &AuthorityTransaction, raw_key: &str) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONTINUATION_HEAD_NAMESPACE,
        raw_key.as_bytes(),
    )
}

fn delta_key(
    transaction: &AuthorityTransaction,
    raw_key: &str,
    base_id: u64,
    seq: u64,
) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONTINUATION_DELTA_NAMESPACE,
        format!("{raw_key}:{base_id:016x}:{seq:016x}").as_bytes(),
    )
}

fn delete_segmented_chunks(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    raw_key: &str,
) -> io::Result<()> {
    let h_key = head_key(transaction, raw_key)?;
    if database.entity_get(transaction, &h_key)?.is_some() {
        database.entity_delete(transaction, h_key)?;
    }
    let prefix = format!("{raw_key}:");
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONTINUATION_DELTA_NAMESPACE,
        prefix.as_bytes(),
    )?;
    loop {
        let page = database.entity_scan(transaction, &start, &end, 512)?;
        if page.is_empty() {
            break;
        }
        let last_bytes = page.last().expect("nonempty chunk page").0.key_bytes().to_vec();
        for (chunk_key, _) in page {
            database.entity_delete(transaction, chunk_key)?;
        }
        let mut next = last_bytes;
        next.push(0);
        start = EntityKey::new(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            CONTINUATION_DELTA_NAMESPACE,
            &next,
        )?;
        if start >= end {
            break;
        }
    }
    Ok(())
}

fn messages_chain_digest(seed: &[u8; 32], messages: &[Value]) -> io::Result<[u8; 32]> {
    let mut state = *seed;
    for msg in messages {
        let encoded = serde_json::to_vec(msg)
            .map_err(|_| invalid_data("model continuation message cannot be encoded"))?;
        let mut hasher = Sha256::new();
        hasher.update(state);
        hasher.update((encoded.len() as u64).to_le_bytes());
        hasher.update(&encoded);
        state.copy_from_slice(&hasher.finalize());
    }
    Ok(state)
}

fn hex_encode_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").expect("writing to String cannot fail");
    }
    out
}

fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

enum StoredHead {
    LegacyV1 {
        frontier: u64,
        projection: Map<String, Value>,
    },
    SegmentedV2 {
        frontier: u64,
        base_id: u64,
        message_count: usize,
        messages_digest: [u8; 32],
        delta_seq: u64,
        meta: Map<String, Value>,
    },
}

impl StoredHead {
    fn frontier(&self) -> u64 {
        match self {
            Self::LegacyV1 { frontier, .. } | Self::SegmentedV2 { frontier, .. } => *frontier,
        }
    }
}

pub(super) fn read_updated_at_ms(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &EntityKey,
) -> io::Result<Option<u64>> {
    let raw_key = std::str::from_utf8(key.key_bytes())
        .map_err(|_| invalid_data("model continuation key is malformed"))?;
    let h_key = head_key(transaction, raw_key)?;
    if let Some(stored_head) = database.entity_get(transaction, &h_key)? {
        let (_, raw) = materialize_stored_document_bounded(
            database,
            transaction.tenant_id(),
            transaction.owner_user_id(),
            &stored_head,
            CONTINUATION_HEAD_NAMESPACE,
            MAX_PROJECTION_BYTES + 4 * 1024,
        )?;
        let ts = serde_json::from_slice::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("updatedAtMs").and_then(Value::as_u64))
            .ok_or_else(|| invalid_data("model continuation head timestamp is malformed"))?;
        return Ok(Some(ts));
    }
    let Some(raw) = read_record_bytes(database, transaction, key)? else {
        return Ok(None);
    };
    let ts = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("updatedAtMs").and_then(Value::as_u64))
        .ok_or_else(|| invalid_data("model continuation timestamp is malformed"))?;
    Ok(Some(ts))
}

fn read_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &EntityKey,
) -> io::Result<Option<StoredHead>> {
    let raw_key = std::str::from_utf8(key.key_bytes())
        .map_err(|_| invalid_data("model continuation key is malformed"))?;
    // Fast path: check tiny mutable head overlay first (0 multi-MB blob reads).
    let h_key = head_key(transaction, raw_key)?;
    if let Some(stored_head) = database.entity_get(transaction, &h_key)? {
        let (logical_key, raw) = materialize_stored_document_bounded(
            database,
            transaction.tenant_id(),
            transaction.owner_user_id(),
            &stored_head,
            CONTINUATION_HEAD_NAMESPACE,
            MAX_PROJECTION_BYTES + 4 * 1024,
        )?;
        if logical_key != raw_key {
            return Err(invalid_data("model continuation head identity differs"));
        }
        let record = serde_json::from_slice::<Value>(&raw)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| invalid_data("model continuation head is malformed"))?;
        let frontier = record
            .get("frontier")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("model continuation frontier is malformed"))?;
        let base_id = record
            .get("baseId")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("model continuation baseId is malformed"))?;
        let message_count = record
            .get("messageCount")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| invalid_data("model continuation messageCount is malformed"))?;
        let messages_digest = record
            .get("messagesDigest")
            .and_then(Value::as_str)
            .and_then(hex_decode_32)
            .ok_or_else(|| invalid_data("model continuation messagesDigest is malformed"))?;
        let delta_seq = record
            .get("deltaSeq")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("model continuation deltaSeq is malformed"))?;
        let meta = record
            .get("meta")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| invalid_data("model continuation meta is malformed"))?;
        return Ok(Some(StoredHead::SegmentedV2 {
            frontier,
            base_id,
            message_count,
            messages_digest,
            delta_seq,
            meta,
        }));
    }
    let Some(raw) = read_record_bytes(database, transaction, key)? else {
        return Ok(None);
    };
    let record = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| invalid_data("model continuation record is malformed"))?;
    let frontier = record
        .get("frontier")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("model continuation frontier is malformed"))?;
    let projection = record
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid_data("model continuation projection is malformed"))?;
    Ok(Some(StoredHead::LegacyV1 {
        frontier,
        projection,
    }))
}

fn hydrate_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &EntityKey,
    raw_key: &str,
    head: StoredHead,
) -> io::Result<(u64, Map<String, Value>)> {
    match head {
        StoredHead::LegacyV1 {
            frontier,
            projection,
        } => Ok((frontier, projection)),
        StoredHead::SegmentedV2 {
            frontier,
            base_id,
            message_count,
            delta_seq,
            mut meta,
            ..
        } => {
            let base_raw = read_record_bytes(database, transaction, key)?
                .ok_or_else(|| invalid_data("model continuation base record is missing"))?;
            let base_doc = serde_json::from_slice::<Value>(&base_raw)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .ok_or_else(|| invalid_data("model continuation base record is malformed"))?;
            let mut messages = base_doc
                .get("projection")
                .and_then(|p| p.get("messages"))
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| invalid_data("model continuation base messages are malformed"))?;
            if delta_seq > 0 {
                let delta_prefix = format!("{raw_key}:{base_id:016x}:");
                let (mut scan_start, scan_end) = EntityKey::prefix_range(
                    transaction.tenant_id(),
                    transaction.owner_user_id(),
                    CONTINUATION_DELTA_NAMESPACE,
                    delta_prefix.as_bytes(),
                )?;
                let mut loaded_deltas = 0_u64;
                loop {
                    let page = database.entity_scan(transaction, &scan_start, &scan_end, 512)?;
                    if page.is_empty() {
                        break;
                    }
                    let last_bytes = page.last().expect("nonempty delta page").0.key_bytes().to_vec();
                    for (d_key, d_stored) in page {
                        let d_logical = std::str::from_utf8(d_key.key_bytes())
                            .map_err(|_| invalid_data("model continuation delta key malformed"))?;
                        let slice = read_chunk_messages(
                            database,
                            transaction,
                            CONTINUATION_DELTA_NAMESPACE,
                            d_logical,
                            &d_stored,
                        )?;
                        messages.extend(slice);
                        loaded_deltas += 1;
                        if messages.len() > MAX_MESSAGES {
                            return Err(invalid_data("model continuation exceeds message bound"));
                        }
                    }
                    let mut next = last_bytes;
                    next.push(0);
                    scan_start = EntityKey::new(
                        transaction.tenant_id(),
                        transaction.owner_user_id(),
                        CONTINUATION_DELTA_NAMESPACE,
                        &next,
                    )?;
                    if scan_start >= scan_end {
                        break;
                    }
                }
                if loaded_deltas != delta_seq {
                    return Err(invalid_data("model continuation delta count differs"));
                }
            }
            if messages.len() != message_count {
                return Err(invalid_data("model continuation message count differs"));
            }
            meta.insert("messages".to_owned(), Value::Array(messages));
            Ok((frontier, meta))
        }
    }
}

fn read_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: &EntityKey,
) -> io::Result<Option<(u64, Map<String, Value>)>> {
    let Some(head) = read_head(database, transaction, key)? else {
        return Ok(None);
    };
    let raw_key = std::str::from_utf8(key.key_bytes())
        .map_err(|_| invalid_data("model continuation key is malformed"))?;
    hydrate_head(database, transaction, key, raw_key, head).map(Some)
}

fn read_chunk_messages(
    database: &AuthorityDatabase,
    transaction: &AuthorityTransaction,
    namespace: &str,
    expected_logical_key: &str,
    stored: &[u8],
) -> io::Result<Vec<Value>> {
    let (logical_key, raw) = materialize_stored_document_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        stored,
        namespace,
        MAX_PROJECTION_BYTES + 4 * 1024,
    )?;
    if logical_key != expected_logical_key {
        return Err(invalid_data("model continuation chunk identity differs"));
    }
    let Value::Array(items) = serde_json::from_slice::<Value>(&raw)
        .map_err(|_| invalid_data("model continuation chunk is malformed"))?
    else {
        return Err(invalid_data("model continuation chunk is not an array"));
    };
    Ok(items)
}

fn write_chunk(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: EntityKey,
    namespace: &str,
    messages: &[Value],
    updated_at_ms: u64,
) -> io::Result<()> {
    let encoded = serde_json::to_vec(messages)
        .map_err(|_| invalid_data("model continuation chunk cannot be encoded"))?;
    if encoded.len() > MAX_PROJECTION_BYTES + 4 * 1024 {
        return Err(invalid_input("model continuation chunk exceeds its bound"));
    }
    let logical_key = std::str::from_utf8(key.key_bytes())
        .map_err(|_| invalid_data("model continuation chunk key is malformed"))?
        .to_owned();
    let owner = transaction.owner_user_id();
    put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key,
            namespace: namespace.to_owned(),
            logical_key,
            value_json: encoded,
            expected_version: None,
            updated_at_ms,
        },
        owner,
        MAX_PROJECTION_BYTES + 4 * 1024,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_segmented_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    raw_key: &str,
    frontier: u64,
    base_id: u64,
    message_count: usize,
    messages_digest: &[u8; 32],
    delta_seq: u64,
    meta: &Map<String, Value>,
    updated_at_ms: u64,
) -> io::Result<()> {
    let head = Value::Object(Map::from_iter([
        ("format".to_owned(), Value::from(2_u64)),
        ("frontier".to_owned(), Value::from(frontier)),
        ("updatedAtMs".to_owned(), Value::from(updated_at_ms)),
        ("baseId".to_owned(), Value::from(base_id)),
        ("messageCount".to_owned(), Value::from(message_count as u64)),
        (
            "messagesDigest".to_owned(),
            Value::String(hex_encode_32(messages_digest)),
        ),
        ("deltaSeq".to_owned(), Value::from(delta_seq)),
        ("meta".to_owned(), Value::Object(meta.clone())),
    ]));
    let encoded = serde_json::to_vec(&head)
        .map_err(|_| invalid_data("model continuation head cannot be encoded"))?;
    if encoded.len() > MAX_PROJECTION_BYTES + 4 * 1024 {
        return Err(invalid_input("model continuation head exceeds its bound"));
    }
    let h_key = head_key(transaction, raw_key)?;
    let owner = transaction.owner_user_id();
    put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: h_key,
            namespace: CONTINUATION_HEAD_NAMESPACE.to_owned(),
            logical_key: raw_key.to_owned(),
            value_json: encoded,
            expected_version: None,
            updated_at_ms,
        },
        owner,
        MAX_PROJECTION_BYTES + 4 * 1024,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_segmented_base(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: EntityKey,
    raw_key: &str,
    frontier: u64,
    base_id: u64,
    projection: &Map<String, Value>,
    updated_at_ms: u64,
) -> io::Result<()> {
    let messages = projection
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_data("model continuation messages are malformed"))?;
    let mut meta = projection.clone();
    meta.remove("messages");
    let digest = messages_chain_digest(&[0u8; 32], messages)?;
    // Store the base document in canonical versioned-document format at `key`
    // (`CONTINUATION_NAMESPACE`) so large continuations remain blob-backed at
    // their canonical key, and pure tail appends never rewrite `key` again.
    write_record(database, transaction, key, frontier, projection, updated_at_ms)?;
    write_segmented_head(
        database,
        transaction,
        raw_key,
        frontier,
        base_id,
        messages.len(),
        &digest,
        0,
        &meta,
        updated_at_ms,
    )
}

fn write_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: EntityKey,
    frontier: u64,
    projection: &Map<String, Value>,
    updated_at_ms: u64,
) -> io::Result<()> {
    let record = json_record(frontier, projection, updated_at_ms);
    let encoded = serde_json::to_vec(&record)
        .map_err(|_| invalid_data("model continuation record cannot be encoded"))?;
    if encoded.len() > MAX_PROJECTION_BYTES + 4 * 1024 {
        return Err(invalid_input("model continuation record exceeds its bound"));
    }
    let logical_key = std::str::from_utf8(key.key_bytes())
        .map_err(|_| invalid_data("model continuation key is malformed"))?
        .to_owned();
    if database
        .entity_get(transaction, &key)?
        .is_some_and(|stored| stored.starts_with(b"{"))
    {
        // Upgrade only on a real frontier advance, within the same transaction.
        // Equal-frontier replay and reads never rewrite legacy state.
        database.entity_delete(transaction, key.clone())?;
    }
    let owner = transaction.owner_user_id();
    put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key,
            namespace: CONTINUATION_NAMESPACE.to_owned(),
            logical_key,
            value_json: encoded,
            expected_version: None,
            updated_at_ms,
        },
        owner,
        MAX_PROJECTION_BYTES + 4 * 1024,
    )?;
    Ok(())
}

fn json_record(frontier: u64, projection: &Map<String, Value>, updated_at_ms: u64) -> Value {
    Value::Object(Map::from_iter([
        ("frontier".to_owned(), Value::from(frontier)),
        ("projection".to_owned(), Value::Object(projection.clone())),
        ("updatedAtMs".to_owned(), Value::from(updated_at_ms)),
    ]))
}

/// Monotonic ordinal-frontier CAS. The frontier comes only from authority
/// ordinals, never an untrusted client counter. An equal-frontier retry is
/// read-only and acknowledges only an identical stored payload.
#[allow(clippy::too_many_arguments)]
fn put_frontier(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    key: EntityKey,
    raw_key: &str,
    frontier: u64,
    projection: &Map<String, Value>,
    updated_at_ms: u64,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<bool> {
    match read_head(database, transaction, &key)? {
        Some(head) => {
            let actual = head.frontier();
            if frontier < actual {
                return Ok(false);
            }
            if frontier == actual {
                let (_, stored) = hydrate_head(database, transaction, &key, raw_key, head)?;
                return Ok(Value::Object(stored) == Value::Object(projection.clone()));
            }
            match head {
                StoredHead::SegmentedV2 {
                    base_id,
                    message_count,
                    messages_digest,
                    delta_seq,
                    ..
                } => {
                    let new_messages = projection
                        .get("messages")
                        .and_then(Value::as_array)
                        .ok_or_else(|| invalid_data("model continuation messages are malformed"))?;
                    let mut appended = false;
                    if new_messages.len() >= message_count {
                        let prefix_digest =
                            messages_chain_digest(&[0u8; 32], &new_messages[..message_count])?;
                        if prefix_digest == messages_digest {
                            let tail = &new_messages[message_count..];
                            let final_digest = messages_chain_digest(&prefix_digest, tail)?;
                            let next_delta_seq = if tail.is_empty() {
                                delta_seq
                            } else {
                                let seq = delta_seq
                                    .checked_add(1)
                                    .ok_or_else(|| invalid_data("continuation delta overflow"))?;
                                let d_key = delta_key(transaction, raw_key, base_id, seq)?;
                                write_chunk(
                                    database,
                                    transaction,
                                    d_key,
                                    CONTINUATION_DELTA_NAMESPACE,
                                    tail,
                                    updated_at_ms,
                                )?;
                                seq
                            };
                            let mut meta = projection.clone();
                            meta.remove("messages");
                            write_segmented_head(
                                database,
                                transaction,
                                raw_key,
                                frontier,
                                base_id,
                                new_messages.len(),
                                &final_digest,
                                next_delta_seq,
                                &meta,
                                updated_at_ms,
                            )?;
                            appended = true;
                        }
                    }
                    if !appended {
                        delete_segmented_chunks(database, transaction, raw_key)?;
                        let next_base_id = base_id.saturating_add(1);
                        write_segmented_base(
                            database,
                            transaction,
                            key,
                            raw_key,
                            frontier,
                            next_base_id,
                            projection,
                            updated_at_ms,
                        )?;
                    }
                }
                StoredHead::LegacyV1 { .. } => {
                    delete_segmented_chunks(database, transaction, raw_key)?;
                    write_segmented_base(
                        database,
                        transaction,
                        key,
                        raw_key,
                        frontier,
                        1,
                        projection,
                        updated_at_ms,
                    )?;
                }
            }
            let certificate = crate::turn::model_context::certify_frontier(
                database,
                transaction,
                conversation_id,
                lane_id,
                frontier - 1,
                projection,
            )?;
            database.entity_put(
                transaction,
                lane_index_key(transaction, raw_key)?,
                certificate,
            )?;
            Ok(true)
        }
        None => {
            write_segmented_base(
                database,
                transaction,
                key,
                raw_key,
                frontier,
                1,
                projection,
                updated_at_ms,
            )?;
            let certificate = crate::turn::model_context::certify_frontier(
                database,
                transaction,
                conversation_id,
                lane_id,
                frontier - 1,
                projection,
            )?;
            database.entity_put(
                transaction,
                lane_index_key(transaction, raw_key)?,
                certificate,
            )?;
            Ok(true)
        }
    }
}

/// Validates the candidate witness against the settled authority Turn and
/// stores the projection when the ordinal frontier admits it. Called in the
/// terminal settlement transaction; failures roll back settlement.
pub(crate) fn settle(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    ordinal: u64,
    settled_turn: &Map<String, Value>,
    candidate_projection: &Map<String, Value>,
    updated_at_ms: u64,
) -> io::Result<&'static str> {
    let lane_id = settled_turn
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("settled Turn lane identity is malformed"))?;
    let witness = settled_witness(settled_turn);
    let mut projection = candidate_projection.clone();
    let mut turns = projection
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| invalid_data("model continuation witnesses are malformed"))?;
    let last = turns
        .last_mut()
        .ok_or_else(|| invalid_data("model continuation witnesses are malformed"))?;
    *last = witness;
    projection.insert("turns".to_owned(), Value::Array(turns));
    let frontier = ordinal
        .checked_add(1)
        .ok_or_else(|| invalid_data("model continuation frontier overflow"))?;
    let key = continuation_key(transaction, conversation_id, lane_id)?;
    let raw_key = continuation_raw_key(conversation_id, lane_id);
    Ok(
        if put_frontier(
            database,
            transaction,
            key,
            &raw_key,
            frontier,
            &projection,
            updated_at_ms,
            conversation_id,
            lane_id,
        )? {
            "stored"
        } else {
            "rejected"
        },
    )
}

#[derive(Clone, Debug)]
pub enum Request {
    Get {
        conversation_id: String,
        lane_id: String,
    },
    Put {
        conversation_id: String,
        lane_id: String,
        projection: Map<String, Value>,
        updated_at_ms: u64,
    },
    Delete {
        conversation_id: String,
        lane_id: String,
    },
}

impl Request {
    pub(crate) fn validate(&self) -> io::Result<usize> {
        let valid_text =
            |value: &str, maximum: usize| !value.is_empty() && value.chars().count() <= maximum;
        let (conversation_id, lane_id) = match self {
            Self::Get {
                conversation_id,
                lane_id,
            }
            | Self::Put {
                conversation_id,
                lane_id,
                ..
            }
            | Self::Delete {
                conversation_id,
                lane_id,
            } => (conversation_id, lane_id),
        };
        if !valid_text(conversation_id, 256) || !valid_text(lane_id, 256) {
            return Err(invalid_input("model continuation identity is invalid"));
        }
        // Projection bodies are bounded blob inputs. Count only routing
        // metadata against the inline IR literal budget.
        let mut literal_bytes = conversation_id.len() + lane_id.len() + 64;
        if let Self::Put { projection, .. } = self {
            // Candidate validity is settled at execution (invalid candidates
            // reject with `false`, matching the legacy authority); the IR only
            // enforces the hard encoding budget.
            let encoded = serde_json::to_vec(projection)
                .map_err(|_| invalid_input("model continuation projection cannot be encoded"))?;
            if encoded.len() > MAX_PROJECTION_BYTES {
                return Err(invalid_input(
                    "model continuation projection exceeds its bound",
                ));
            }
            literal_bytes += MAX_PROJECTION_BYTES.min(1024);
        }
        Ok(literal_bytes)
    }
}

/// Observe the ordinary owner-scoped slot without conflating unusable and missing.
pub(crate) fn observe(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<(bool, Option<Vec<u8>>)> {
    if !crate::conversation_header::active_exists(database, transaction, conversation_id)? {
        return Ok((false, None));
    }
    let key = continuation_key(transaction, conversation_id, lane_id)?;
    let Some((_, projection)) = read_record(database, transaction, &key)? else {
        return Ok((false, None));
    };
    Ok((true, encode_projection(&Value::Object(projection))))
}

pub(crate) fn execute(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    match request {
        Request::Get {
            conversation_id,
            lane_id,
        } => observe(database, transaction, conversation_id, lane_id).map(|(_, bytes)| bytes),
        Request::Put {
            conversation_id,
            lane_id,
            projection,
            updated_at_ms,
        } => {
            let rejected = || Ok(Some(b"false".to_vec()));
            if !crate::conversation_header::active_exists(database, transaction, conversation_id)? {
                return rejected();
            }
            let Some(encoded) = encode_projection(&Value::Object(projection.clone())) else {
                return rejected();
            };
            let candidate: Map<String, Value> = serde_json::from_slice::<Value>(&encoded)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .ok_or_else(|| invalid_data("model continuation projection is malformed"))?;
            let witness = candidate
                .get("turns")
                .and_then(Value::as_array)
                .and_then(|turns| turns.last())
                .cloned()
                .ok_or_else(|| invalid_data("model continuation witnesses are malformed"))?;
            let witness_turn_id = witness
                .get(0)
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_data("model continuation witness is malformed"))?;
            let Some(public) =
                crate::turn::get(database, transaction, conversation_id, witness_turn_id)?
            else {
                return rejected();
            };
            let turn = serde_json::from_slice::<Value>(&public)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .ok_or_else(|| invalid_data("witness Turn document is malformed"))?;
            if turn.get("status").and_then(Value::as_str) != Some("completed")
                || turn.get("laneId").and_then(Value::as_str) != Some(lane_id.as_str())
                || settled_witness(&turn) != witness
            {
                return rejected();
            }
            let ordinal = turn
                .get("ordinal")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid_data("witness Turn ordinal is malformed"))?;
            let frontier = ordinal
                .checked_add(1)
                .ok_or_else(|| invalid_data("model continuation frontier overflow"))?;
            let key = continuation_key(transaction, conversation_id, lane_id)?;
            let stored = put_frontier(
                database,
                transaction,
                key,
                &continuation_raw_key(conversation_id, lane_id),
                frontier,
                &candidate,
                *updated_at_ms,
                conversation_id,
                lane_id,
            )?;
            Ok(Some(if stored {
                b"true".to_vec()
            } else {
                b"false".to_vec()
            }))
        }
        Request::Delete {
            conversation_id,
            lane_id,
        } => {
            if !crate::conversation_header::active_exists(database, transaction, conversation_id)? {
                return Ok(Some(b"false".to_vec()));
            }
            let raw_key = continuation_raw_key(conversation_id, lane_id);
            let key = continuation_key(transaction, conversation_id, lane_id)?;
            let existed = database.entity_get(transaction, &key)?.is_some();
            if existed {
                delete_segmented_chunks(database, transaction, &raw_key)?;
                database.entity_delete(transaction, key)?;
                database.entity_delete(transaction, lane_index_key(transaction, &raw_key)?)?;
            }
            Ok(Some(if existed {
                b"true".to_vec()
            } else {
                b"false".to_vec()
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_round_locations_ignore_ui_but_keep_nested_user_evidence() {
        let before = serde_json::json!({
            "content": "answer", "translation": "display",
            "toolRounds": [{"toolContent": "receipt", "toolArgs": {"_swarmSnapshot": "data"},
                            "_swarmSnapshot": {"status": "running"}}],
            "segments": [{"_round": {"toolCallId": "c1", "usage": 1, "toolContent": "receipt"}}]
        });
        let mut display = before.clone();
        display["translation"] = serde_json::json!("translated");
        display["toolRounds"][0]["_swarmSnapshot"]["status"] = serde_json::json!("completed");
        display["segments"][0]["_round"]["usage"] = serde_json::json!(100);
        let same = |left: &Value, right: &Value| {
            model_projections_equal(left.as_object().unwrap(), right.as_object().unwrap())
        };
        assert!(same(&before, &display));
        assert_eq!(
            normalized_projection(before.as_object().unwrap()),
            normalized_projection(display.as_object().unwrap())
        );
        let mut genuine = display.clone();
        genuine["toolRounds"][0]["toolArgs"]["_swarmSnapshot"] = serde_json::json!("changed data");
        assert!(!same(&before, &genuine));
        genuine = display;

        let numeric = serde_json::json!({"toolRounds": [{"toolArgs": {"value": 1}}]});
        let boolean = serde_json::json!({"toolRounds": [{"toolArgs": {"value": true}}]});
        let floating = serde_json::json!({"toolRounds": [{"toolArgs": {"value": 1.0}}]});
        assert!(!same(&numeric, &boolean));
        assert!(!same(&numeric, &floating));
        genuine["segments"][0]["_round"]["toolContent"] = serde_json::json!("changed receipt");
        assert!(!same(&before, &genuine));
    }

    #[test]
    fn real_translation_locations_preserve_context_but_keep_source_and_nested_evidence() {
        let before = serde_json::json!({"content": "answer", "segments": [
            {"type": "text", "text": "narration"},
            {"type": "thinking", "text": "reasoning"}],
            "toolRounds": [{"toolArgs": {"translatedText": "evidence"}}]});
        let mut after = before.clone();
        after["translatedContent"] = serde_json::json!("display answer");
        after["_translateDone"] = serde_json::json!(true);
        after["_showingTranslation"] = serde_json::json!(true);
        after["segments"][0]["translatedText"] = serde_json::json!("display narration");
        after["segments"][1]["translatedText"] = serde_json::json!("display reasoning");
        let same = |left: &Value, right: &Value| {
            model_projections_equal(left.as_object().unwrap(), right.as_object().unwrap())
        };
        assert!(same(&before, &after));
        assert_eq!(
            normalized_projection(before.as_object().unwrap()),
            normalized_projection(after.as_object().unwrap())
        );
        let mut changed = after.clone();
        changed["segments"][0]["text"] = serde_json::json!("edited narration");
        assert!(!same(&before, &changed));
        changed = after.clone();
        changed["toolRounds"][0]["toolArgs"]["translatedText"] =
            serde_json::json!("edited evidence");
        assert!(!same(&before, &changed));
        after["content"] = serde_json::json!("translated model input");
        assert!(!same(&before, &after));
    }

    #[test]
    fn terminal_revision_binds_public_and_private_documents_identically() {
        let stored = serde_json::json!({"turnId": "a", "actor": "assistant", "laneId": "main",
            "parentTurnId": "u", "status": "completed", "projectionRevision": 9,
            "_modelContextDisplayOffset": 3, "projection": {"content": "answer"}});
        let mut public = stored.clone();
        public
            .as_object_mut()
            .unwrap()
            .remove("_modelContextDisplayOffset");
        public["modelContextRevision"] = serde_json::json!(6);
        assert_eq!(
            settled_witness(stored.as_object().unwrap()),
            settled_witness(public.as_object().unwrap())
        );
        public["projectionRevision"] = serde_json::json!(10);
        assert_eq!(
            settled_witness(stored.as_object().unwrap()),
            settled_witness(public.as_object().unwrap())
        );
        public["modelContextRevision"] = serde_json::json!(7);
        assert_ne!(
            settled_witness(stored.as_object().unwrap()),
            settled_witness(public.as_object().unwrap())
        );

        public["modelContextRevision"] = serde_json::json!(6);
        public["currentAttemptId"] = serde_json::json!("new-attempt");
        assert_ne!(
            settled_witness(stored.as_object().unwrap()),
            settled_witness(public.as_object().unwrap())
        );
    }

    #[test]
    fn history_proof_count_is_a_plain_json_safe_counter_and_needs_no_witness_list() {
        let witness = || serde_json::json!(["turn", "0".repeat(64)]);
        let projection = |count: Value, turns: Vec<Value>| {
            serde_json::json!({
            "messages": [{"role": "assistant", "content": "retained"}],
            "turns": turns,
            "historyProof": {"version": 2, "count": count, "digest": "a".repeat(64)}})
        };
        for count in [0, 9_999, 10_000, 20_000, 1 << 40, MAX_JSON_SAFE_INTEGER] {
            assert!(encode_projection(&projection(count.into(), vec![witness()])).is_some());
        }
        for count in [
            serde_json::json!(MAX_JSON_SAFE_INTEGER + 1),
            serde_json::json!(u64::MAX),
            serde_json::json!(-1),
            serde_json::json!(1.0),
            serde_json::json!(true),
            serde_json::json!("1"),
        ] {
            assert!(encode_projection(&projection(count, vec![witness()])).is_none());
        }
        assert!(encode_projection(&projection(1.into(), vec![witness(), witness()])).is_none());
        let legacy = |len| {
            serde_json::json!({
            "messages": [{"role": "assistant", "content": "retained"}],
            "turns": vec![witness(); len]})
        };
        assert!(encode_projection(&legacy(MAX_TURN_WITNESSES)).is_some());
        assert!(encode_projection(&legacy(MAX_TURN_WITNESSES + 1)).is_none());
    }

    #[test]
    fn legacy_inline_continuation_upgrades_to_durable_bounded_blob() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let small = Map::from_iter([(
            "messages".to_owned(),
            serde_json::json!([
                {"role": "assistant", "content": "old"}
            ]),
        )]);
        let large = Map::from_iter([(
            "messages".to_owned(),
            serde_json::json!([
                {"role": "system", "content": "context".repeat(4096)},
                {"role": "assistant", "content": "new"}
            ]),
        )]);
        let mut transaction = database.begin(7, 11).unwrap();
        let key = continuation_key(&transaction, "legacy", "main").unwrap();
        database
            .entity_put(
                &mut transaction,
                key.clone(),
                serde_json::to_vec(&json_record(1, &small, 100)).unwrap(),
            )
            .unwrap();
        database.commit(transaction).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        assert_eq!(
            read_record(&database, &mut transaction, &key).unwrap(),
            Some((1, small))
        );
        write_record(&database, &mut transaction, key.clone(), 2, &large, 200).unwrap();
        let physical = database
            .entity_get(&mut transaction, &key)
            .unwrap()
            .unwrap();
        assert!(
            physical.len() < 8192,
            "large continuation must not occupy an inline entity"
        );
        assert!(crate::versioned_document::stored_blob_reference(&physical)
            .unwrap()
            .is_some());
        database.commit(transaction).unwrap();
        drop(database);
        let database = AuthorityDatabase::open(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        assert_eq!(
            read_record(&database, &mut transaction, &key).unwrap(),
            Some((2, large))
        );
    }

    #[test]
    fn delete_conversation_removes_only_its_own_lane_directory() {
        let directory = tempfile::tempdir().unwrap();
        let database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        let keys_for = |transaction: &AuthorityTransaction, conv: &str, lane: &str| {
            let continuation = continuation_key(transaction, conv, lane).unwrap();
            let index = lane_index_key(transaction, &continuation_raw_key(conv, lane)).unwrap();
            (continuation, index)
        };
        for lane in ["main", "branch"] {
            let (continuation, index) = keys_for(&transaction, "conv-a", lane);
            database
                .entity_put(&mut transaction, continuation, b"record".to_vec())
                .unwrap();
            database
                .entity_put(&mut transaction, index, Vec::new())
                .unwrap();
        }
        let (other_continuation, other_index) = keys_for(&transaction, "conv-b", "main");
        database
            .entity_put(&mut transaction, other_continuation, b"record".to_vec())
            .unwrap();
        database
            .entity_put(&mut transaction, other_index, Vec::new())
            .unwrap();

        delete_conversation(&database, &mut transaction, "conv-a").unwrap();
        for lane in ["main", "branch"] {
            let (continuation, index) = keys_for(&transaction, "conv-a", lane);
            assert!(database
                .entity_get(&mut transaction, &continuation)
                .unwrap()
                .is_none());
            assert!(database
                .entity_get(&mut transaction, &index)
                .unwrap()
                .is_none());
        }
        let (other_continuation, _) = keys_for(&transaction, "conv-b", "main");
        assert!(database
            .entity_get(&mut transaction, &other_continuation)
            .unwrap()
            .is_some());
        // Idempotent: an empty directory is a no-op.
        delete_conversation(&database, &mut transaction, "conv-a").unwrap();
        delete_conversation(&database, &mut transaction, "conv-missing").unwrap();
    }

    #[test]
    fn segmented_frontier_appends_deltas_without_rewriting_base_and_resets_on_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let database = AuthorityDatabase::initialize(dir.path()).unwrap();
        let mut tx = database.begin(7, 11).unwrap();
        let conv = "conv-seg";
        let lane = "main";
        let key = continuation_key(&tx, conv, lane).unwrap();
        let raw_key = continuation_raw_key(conv, lane);

        let make_proj = |msgs: Vec<Value>, turn_id: &str| {
            serde_json::json!({
                "publisher": "rust-resident-text-v1",
                "model": "test-model",
                "messages": msgs,
                "turns": [[turn_id, "0".repeat(64)]],
            })
            .as_object()
            .unwrap()
            .clone()
        };

        let h_key = head_key(&tx, &raw_key).unwrap();
        let d1 = delta_key(&tx, &raw_key, 1, 1).unwrap();

        let m1 = vec![
            serde_json::json!({"role": "user", "content": "hi"}),
            serde_json::json!({"role": "assistant", "content": "hello"}),
        ];
        let p1 = make_proj(m1.clone(), "t1");
        assert!(put_frontier(&database, &mut tx, key.clone(), &raw_key, 2, &p1, 100, conv, lane).unwrap());
        let base1_before = database
            .entity_get(&mut tx, &key)
            .unwrap()
            .expect("base 1 written at canonical key");

        // Pure append onto unchanged prefix writes only delta 1 + tiny head overlay,
        // leaving the base document at `key` completely untouched.
        let mut m2 = m1.clone();
        m2.push(serde_json::json!({"role": "user", "content": "next"}));
        m2.push(serde_json::json!({"role": "assistant", "content": "reply 2"}));
        let p2 = make_proj(m2.clone(), "t2");
        assert!(put_frontier(&database, &mut tx, key.clone(), &raw_key, 4, &p2, 200, conv, lane).unwrap());
        let base1_after = database
            .entity_get(&mut tx, &key)
            .unwrap()
            .expect("base 1 retained");
        assert_eq!(base1_before, base1_after, "pure append must not rewrite base");
        assert!(database.entity_get(&mut tx, &d1).unwrap().is_some());
        assert!(database.entity_get(&mut tx, &h_key).unwrap().is_some());

        // Hydrating reconstructs exact projection; equal frontier is idempotent, stale rejected.
        let (frontier, hydrated) = read_record(&database, &mut tx, &key).unwrap().unwrap();
        assert_eq!(frontier, 4);
        assert_eq!(hydrated, p2);
        assert!(put_frontier(&database, &mut tx, key.clone(), &raw_key, 4, &p2, 200, conv, lane).unwrap());
        assert!(!put_frontier(&database, &mut tx, key.clone(), &raw_key, 3, &p1, 150, conv, lane).unwrap());

        // Prefix rewrite (compaction) deletes delta 1 and replaces base at `key` with base 2.
        let m3 = vec![
            serde_json::json!({"role": "user", "content": "compacted summary"}),
            serde_json::json!({"role": "assistant", "content": "reply 3"}),
        ];
        let p3 = make_proj(m3, "t3");
        assert!(put_frontier(&database, &mut tx, key.clone(), &raw_key, 6, &p3, 300, conv, lane).unwrap());
        assert!(database.entity_get(&mut tx, &d1).unwrap().is_none());
        let base2 = database.entity_get(&mut tx, &key).unwrap().expect("base 2 written");
        assert_ne!(base1_before, base2);
        let (frontier3, hydrated3) = read_record(&database, &mut tx, &key).unwrap().unwrap();
        assert_eq!(frontier3, 6);
        assert_eq!(hydrated3, p3);

        // Conversation deletion cleans up canonical record, head overlay, and deltas.
        delete_conversation(&database, &mut tx, conv).unwrap();
        assert!(database.entity_get(&mut tx, &key).unwrap().is_none());
        assert!(database.entity_get(&mut tx, &h_key).unwrap().is_none());
    }
}
