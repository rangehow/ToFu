//! Turn reads submodule.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io;

use serde_json::json;
use serde_json::value::RawValue;
use serde_json::Map;
use serde_json::Value;

use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_EVENT_NAMESPACE;
use crate::generated_tofudb_ir::CONVERSATION_SYNC_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::TURN_ACTIVITY_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_COMPACTION_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_HEAD_NAMESPACE;
use crate::generated_tofudb_ir::TURN_LANE_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::TURN_TOMBSTONE_NAMESPACE;
use crate::generated_tofudb_ir::TURN_UPDATED_INDEX_NAMESPACE;

use super::attempts::attempt_get;
use super::keys_and_indexes::{
    after_key, conversation_prefix, decode_activity_index_value, decode_tombstone_turn_id,
    decode_u64, decode_updated_index_value, effective_activity_timestamp, encode_response_raw,
    entity_key, insert_sync_lineage, invalid_data, invalid_input, lane_compaction_index_key,
    lane_compaction_index_value, lane_count_key, lane_count_of, lane_index_key, lane_prefix,
    read_lane_state, sync_change_digest, sync_change_digest_at, sync_lineage_hex,
    tombstone_index_key, turn_key, turn_logical_key, updated_index_key, DELTA_OVERLAP_MS,
    DOCUMENT_IDENTITY, INDEX_PAGE_ROWS, MAX_DELTA_ROWS, MAX_LIST_ROWS, MAX_SCAN_PAGES,
    PROJECTION_HEAD_DOCUMENT_IDENTITY, SEARCH_PROJECTION_PAGE_BYTES,
};
use super::projection::{
    encode_response, materialize_turn, materialize_turn_at, projection_checkpoint_key,
    projection_head_from_document, public_turn,
};
use super::{metadata_read, metadata_summary, snapshot_phase, sync_attempt_reference};

pub(crate) fn exists(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Vec<u8>> {
    let prefix = conversation_prefix(conversation_id)?;
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_DOCUMENT_NAMESPACE,
        &prefix,
    )?;
    encode_response(&Value::Bool(
        !database
            .entity_scan(transaction, &start, &end, 1)?
            .is_empty(),
    ))
}

pub(crate) fn get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<Option<Vec<u8>>> {
    get_public_value(database, transaction, conversation_id, turn_id)?
        .map(|value| encode_response(&value))
        .transpose()
}

/// Select metadata-only delivery without changing the default full read port.
/// Both paths retain the original scoped transaction and public normalization.
pub(crate) fn get_with_projection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    include_projection: bool,
    content_preview_chars: Option<usize>,
) -> io::Result<Option<Vec<u8>>> {
    if let Some(chars) = content_preview_chars {
        content_preview(database, transaction, conversation_id, turn_id, chars)
    } else if include_projection {
        get(database, transaction, conversation_id, turn_id)
    } else {
        metadata_read::get(database, transaction, conversation_id, turn_id)
    }
}

/// Metadata plus `contentPreview`: the first `chars` Unicode scalar values of
/// the public projection's string `content` (null otherwise). A history page
/// shows only this prefix of a multi-MB Worker projection; reading it here
/// keeps the projection in the authority instead of every client decoding it.
fn content_preview(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    chars: usize,
) -> io::Result<Option<Vec<u8>>> {
    let Some(metadata) = metadata_read::get(database, transaction, conversation_id, turn_id)?
    else {
        return Ok(None);
    };
    let Some(turn) = get_public_value(database, transaction, conversation_id, turn_id)? else {
        return Ok(None);
    };
    let preview = turn
        .get("projection")
        .and_then(|projection| projection.get("content"))
        .and_then(Value::as_str)
        .map(|content| Value::String(content.chars().take(chars).collect()))
        .unwrap_or(Value::Null);
    let mut value: Value = serde_json::from_slice(&metadata)
        .map_err(|_| invalid_data("turn metadata response is malformed"))?;
    value
        .as_object_mut()
        .ok_or_else(|| invalid_data("turn metadata response is malformed"))?
        .insert("contentPreview".to_owned(), preview);
    encode_response(&value).map(Some)
}

/// The caller owns this freshly materialized public projection. Byte-oriented
/// callers still use get; context composition can retain the parsed tree.
pub(super) fn get_public_value(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<Option<Value>> {
    let key = turn_key(transaction, conversation_id, turn_id)?;
    let Some(stored) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)?;
    public_turn(
        materialize_turn_at(database, transaction, Some(&key), &stored)?,
        execution_epoch,
    )
    .map(Some)
}

fn supported_legacy_image_media_type(value: &str) -> Option<String> {
    let normalized = value.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
    .then_some(normalized)
}

fn legacy_data_uri(value: &str) -> Option<(String, &str)> {
    let body = value.strip_prefix("data:")?;
    let marker = body.find(";base64,")?;
    let media_type = supported_legacy_image_media_type(&body[..marker])?;
    let encoded = &body[marker + ";base64,".len()..];
    let maximum_encoded_characters =
        crate::generated_tofudb_ir::MAX_LEGACY_TURN_IMAGE_BYTES.div_ceil(3) * 4;
    (!encoded.is_empty()
        && encoded.len() <= maximum_encoded_characters
        && encoded.len().is_multiple_of(4))
    .then_some((media_type, encoded))
}

pub(crate) fn image_get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    expected_projection_revision: u64,
    image_index: usize,
) -> io::Result<Option<Vec<u8>>> {
    let key = turn_key(transaction, conversation_id, turn_id)?;
    let Some(stored) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)?;
    let mut turn = public_turn(
        materialize_turn_at(database, transaction, Some(&key), &stored)?,
        execution_epoch,
    )?;
    let turn = turn
        .as_object_mut()
        .ok_or_else(|| invalid_data("public Turn is malformed"))?;
    if !matches!(
        turn.get("status").and_then(Value::as_str),
        Some("completed" | "interrupted" | "truncated" | "failed" | "superseded")
    ) {
        return Ok(None);
    }
    let current_revision = turn
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn projection revision is malformed"))?;
    if current_revision != expected_projection_revision {
        return encode_response(&json!({
            "stale": true,
            "projectionRevision": current_revision
        }))
        .map(Some);
    }
    let Some(image) = turn
        .get_mut("projection")
        .and_then(Value::as_object_mut)
        .and_then(|projection| projection.get_mut("images"))
        .and_then(Value::as_array_mut)
        .and_then(|images| images.get_mut(image_index))
        .and_then(Value::as_object_mut)
    else {
        return Ok(None);
    };
    let maximum_encoded_characters =
        crate::generated_tofudb_ir::MAX_LEGACY_TURN_IMAGE_BYTES.div_ceil(3) * 4;
    let preview = image
        .get("preview")
        .and_then(Value::as_str)
        .and_then(legacy_data_uri);
    let direct_media_type = image
        .get("mediaType")
        .or_else(|| image.get("mimeType"))
        .and_then(Value::as_str)
        .and_then(supported_legacy_image_media_type);
    let direct_is_valid = image
        .get("base64")
        .and_then(Value::as_str)
        .is_some_and(|encoded| {
            !encoded.is_empty()
                && encoded.len() <= maximum_encoded_characters
                && encoded.len().is_multiple_of(4)
        });
    let (media_type, encoded) = if direct_is_valid {
        let media_type = direct_media_type.or_else(|| preview.as_ref().map(|item| item.0.clone()));
        let Some(media_type) = media_type else {
            return Ok(None);
        };
        let encoded = image
            .remove("base64")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| invalid_data("legacy Turn image changed while reading"))?;
        (media_type, encoded)
    } else {
        let Some((media_type, encoded)) = preview else {
            return Ok(None);
        };
        (media_type, encoded.to_owned())
    };
    let encoded = serde_json::to_vec(&json!({
        "stale": false,
        "projectionRevision": current_revision,
        "mediaType": media_type,
        "base64": encoded,
    }))
    .map_err(|_| invalid_data("legacy Turn image response cannot be encoded"))?;
    Ok(Some(encoded))
}

pub(crate) fn list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: Option<&str>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    // Each Turn is encoded exactly once: the bytes that prove the response
    // stays inside MAX_TURN_RESPONSE_BYTES are the bytes that ship. The
    // previous shape serialized every Turn twice (once to measure it, then
    // again inside the response array).
    let mut response_bytes = 2_usize;
    let mut items = 0_usize;
    let encoded = visit_turns_until(
        database,
        transaction,
        conversation_id,
        lane_id,
        deadline_elapsed,
        |turn| {
            let (ordinal, bytes) = encode_turn_item(&turn)?;
            response_bytes = response_bytes
                .checked_add(bytes.len() + usize::from(items > 0))
                .filter(|bytes| *bytes <= crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES)
                .ok_or_else(|| {
                    crate::resource_exhaustion::domain_bound(
                        "turn list exceeds its bounded streamed payload",
                    )
                })?;
            items += 1;
            Ok((ordinal, bytes))
        },
    )?;
    debug_assert_eq!(
        encoded.iter().map(|(_, bytes)| bytes.len()).sum::<usize>()
            + encoded.len().saturating_sub(1)
            + 2,
        response_bytes
    );
    Ok(assemble_turn_array(encoded))
}

/// One Turn's exact JSON encoding and the ordinal the response sorts by.
fn encode_turn_item(turn: &Value) -> io::Result<(u64, Vec<u8>)> {
    let ordinal = turn
        .get("ordinal")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX);
    let bytes =
        serde_json::to_vec(turn).map_err(|_| invalid_data("turn response cannot be encoded"))?;
    Ok((ordinal, bytes))
}

/// Join per-Turn encodings into one JSON array without re-encoding them.
fn assemble_turn_array(mut items: Vec<(u64, Vec<u8>)>) -> Vec<u8> {
    items.sort_by_key(|(ordinal, _)| *ordinal);
    let payload_bytes = items.iter().map(|(_, bytes)| bytes.len()).sum::<usize>();
    let mut response = Vec::with_capacity(payload_bytes + items.len().saturating_sub(1) + 2);
    response.push(b'[');
    for (index, (_, bytes)) in items.into_iter().enumerate() {
        if index > 0 {
            response.push(b',');
        }
        response.extend_from_slice(&bytes);
    }
    response.push(b']');
    response
}

pub(crate) fn list_delta(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    since_ms: u64,
    known_revisions: &BTreeMap<String, u64>,
    server_now_ms: u64,
) -> io::Result<Vec<u8>> {
    let lower_bound_ms = since_ms.saturating_sub(DELTA_OVERLAP_MS);
    let conversation = conversation_prefix(conversation_id)?;
    let (_, updated_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_UPDATED_INDEX_NAMESPACE,
        &conversation,
    )?;
    let mut updated_start = updated_index_key(transaction, conversation_id, lower_bound_ms, "")?;
    let mut candidates = Vec::new();
    while candidates.len() <= MAX_DELTA_ROWS {
        let page_limit = (MAX_DELTA_ROWS + 1 - candidates.len()).min(INDEX_PAGE_ROWS);
        let rows = database.entity_scan(transaction, &updated_start, &updated_end, page_limit)?;
        let Some((last_key, _)) = rows.last() else {
            break;
        };
        let row_count = rows.len();
        let continuation = after_key(last_key, transaction, TURN_UPDATED_INDEX_NAMESPACE)?;
        for (_, value) in rows {
            candidates.push(decode_updated_index_value(&value)?);
        }
        if row_count < page_limit {
            break;
        }
        updated_start = continuation;
    }
    if candidates.len() > MAX_DELTA_ROWS {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn delta exceeds 2000 changed rows",
        ));
    }

    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)?;
    let mut turns: Vec<(u64, Vec<u8>)> = Vec::with_capacity(candidates.len());
    let mut response_bytes = 128_usize;
    for (turn_id, projection_revision) in candidates {
        if known_revisions
            .get(&turn_id)
            .is_some_and(|known| projection_revision <= *known)
        {
            continue;
        }
        let document_key = turn_key(transaction, conversation_id, &turn_id)?;
        let stored = database
            .entity_get(transaction, &document_key)?
            .ok_or_else(|| invalid_data("turn updated index target is missing"))?;
        let turn = public_turn(
            materialize_turn(database, transaction, &stored)?,
            execution_epoch,
        )?;
        if turn.get("projectionRevision").and_then(Value::as_u64) != Some(projection_revision) {
            return Err(invalid_data("turn updated index revision differs"));
        }
        let (ordinal, encoded) = encode_turn_item(&turn)?;
        response_bytes = response_bytes
            .checked_add(encoded.len() + usize::from(!turns.is_empty()))
            .filter(|bytes| *bytes <= crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES)
            .ok_or_else(|| {
                crate::resource_exhaustion::domain_bound(
                    "turn delta exceeds its bounded streamed payload",
                )
            })?;
        turns.push((ordinal, encoded));
    }
    turns.sort_by_key(|(ordinal, _)| *ordinal);

    let (_, tombstone_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_TOMBSTONE_NAMESPACE,
        &conversation,
    )?;
    let mut tombstone_start =
        tombstone_index_key(transaction, conversation_id, lower_bound_ms, "")?;
    let mut deleted_turn_ids = Vec::new();
    while deleted_turn_ids.len() <= MAX_DELTA_ROWS {
        let page_limit = (MAX_DELTA_ROWS + 1 - deleted_turn_ids.len()).min(INDEX_PAGE_ROWS);
        let rows =
            database.entity_scan(transaction, &tombstone_start, &tombstone_end, page_limit)?;
        let Some((last_key, _)) = rows.last() else {
            break;
        };
        let row_count = rows.len();
        let continuation = after_key(last_key, transaction, TURN_TOMBSTONE_NAMESPACE)?;
        for (key, _) in rows {
            let turn_id = decode_tombstone_turn_id(&key, conversation.len())?;
            response_bytes = response_bytes
                .checked_add(turn_id.len() + 3)
                .filter(|bytes| *bytes <= crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES)
                .ok_or_else(|| {
                    crate::resource_exhaustion::domain_bound(
                        "turn delta exceeds its bounded streamed payload",
                    )
                })?;
            deleted_turn_ids.push(turn_id);
        }
        if row_count < page_limit {
            break;
        }
        tombstone_start = continuation;
    }
    if deleted_turn_ids.len() > MAX_DELTA_ROWS {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn delta exceeds 2000 tombstones",
        ));
    }

    // One encoding per Turn: the array is assembled from the bytes that were
    // already counted against the bound, and the envelope is written around
    // it in `serde_json`'s own key order (an object with these names
    // serializes as deletedTurnIds, serverNowMs, turns).
    let turn_array = assemble_turn_array(turns);
    let deleted_turn_ids = serde_json::to_vec(&deleted_turn_ids)
        .map_err(|_| invalid_data("turn delta cannot be encoded"))?;
    let mut response = Vec::with_capacity(turn_array.len() + deleted_turn_ids.len() + 128);
    response.extend_from_slice(b"{\"deletedTurnIds\":");
    response.extend_from_slice(&deleted_turn_ids);
    response.extend_from_slice(b",\"serverNowMs\":");
    response.extend_from_slice(server_now_ms.to_string().as_bytes());
    response.extend_from_slice(b",\"turns\":");
    response.extend_from_slice(&turn_array);
    response.push(b'}');
    if response.len() > crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn response exceeds its bounded streamed payload",
        ));
    }
    Ok(response)
}

pub(crate) fn list_values_until(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: Option<&str>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<Value>> {
    list_values_until_bounded(
        database,
        transaction,
        conversation_id,
        lane_id,
        crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES,
        deadline_elapsed,
    )
}

fn list_values_until_bounded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: Option<&str>,
    max_response_bytes: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<Value>> {
    // The response bound this listing has always enforced stays with it: its
    // other readers (unwindowed sync snapshot, explicit `message_window == 0`
    // transcripts) build a larger document around these values and rely on the
    // refusal here.
    let mut response_bytes = 2_usize;
    let mut collected = 0_usize;
    let mut turns = visit_turns_until(
        database,
        transaction,
        conversation_id,
        lane_id,
        deadline_elapsed,
        |turn| {
            response_bytes = response_bytes
                .checked_add(json_encoded_len(&turn)? + usize::from(collected > 0))
                .filter(|bytes| *bytes <= max_response_bytes)
                .ok_or_else(|| {
                    crate::resource_exhaustion::domain_bound(
                        "turn list exceeds its bounded streamed payload",
                    )
                })?;
            collected += 1;
            Ok(turn)
        },
    )?;
    turns.sort_by_key(|turn| {
        turn.get("ordinal")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX)
    });
    Ok(turns)
}

/// Walk one conversation's Turns in key order, handing each materialized Turn
/// to `visit`. The single owner of the row cap and the per-row deadline check:
/// a reader that needs the Turn value, its exact JSON encoding, or a legacy
/// message walks the same path, so no reader serializes a Turn it then drops.
fn visit_turns_until<T>(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: Option<&str>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
    mut visit: impl FnMut(Value) -> io::Result<T>,
) -> io::Result<Vec<T>> {
    let (namespace, prefix) = if let Some(lane_id) = lane_id {
        (
            TURN_LANE_INDEX_NAMESPACE,
            lane_prefix(conversation_id, lane_id)?,
        )
    } else {
        (
            TURN_DOCUMENT_NAMESPACE,
            conversation_prefix(conversation_id)?,
        )
    };
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        &prefix,
    )?;
    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)?;
    let mut items = Vec::new();
    for page in 0..MAX_SCAN_PAGES {
        let rows = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
        let Some((last_key, _)) = rows.last() else {
            break;
        };
        let row_count = rows.len();
        let continuation = after_key(last_key, transaction, namespace)?;
        for (_, stored) in rows {
            if items.len() == MAX_LIST_ROWS {
                return Err(crate::resource_exhaustion::domain_bound(
                    "turn list exceeds 10000 rows",
                ));
            }
            // A full turn list has no resumption cursor, so deadline
            // exhaustion fails loud (`deadline_elapsed`) rather than handing
            // the caller a silently incomplete history.
            if deadline_elapsed() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "turn list read deadline elapsed",
                ));
            }
            let turn = public_turn(
                materialize_turn(database, transaction, &stored)?,
                execution_epoch,
            )?;
            items.push(visit(turn)?);
        }
        if row_count < INDEX_PAGE_ROWS {
            break;
        }
        if page + 1 == MAX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "turn list scan exceeds page budget",
            ));
        }
        start = continuation;
    }
    Ok(items)
}

pub(super) fn legacy_role(actor: &str) -> &'static str {
    if matches!(actor, "human" | "critic" | "virtual_user") {
        "user"
    } else {
        "assistant"
    }
}

/// One conversation's live Turns and their projection revisions, from the
/// updated index (`turns_by_updated`). Every Turn-document writer moves that
/// row in the same transaction, and every writer that changes what search
/// reads (projection, status, lane, ordinal, actor) advances the revision
/// (`search_projection_revision_tests`), so an equal revision proves
/// unchanged search content and a missing row a deleted Turn. Reads index
/// rows only, never a document.
pub(crate) fn search_projection_revisions(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<BTreeMap<String, u64>> {
    let prefix = conversation_prefix(conversation_id)?;
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_UPDATED_INDEX_NAMESPACE,
        &prefix,
    )?;
    let mut revisions = BTreeMap::new();
    loop {
        let rows = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
        let Some((last, _)) = rows.last() else {
            return Ok(revisions);
        };
        let continuation = after_key(last, transaction, TURN_UPDATED_INDEX_NAMESPACE)?;
        let row_count = rows.len();
        for (_, value) in rows {
            let (turn_id, revision) = decode_updated_index_value(&value)?;
            if revisions.insert(turn_id, revision).is_some() {
                return Err(invalid_data("turn updated index names one Turn twice"));
            }
        }
        if row_count < INDEX_PAGE_ROWS {
            return Ok(revisions);
        }
        start = continuation;
    }
}

/// What one Turn contributes to conversation search.
pub(crate) enum SearchSourceTurn {
    /// Pending or running: no documents until it settles.
    Transient,
    /// Settled outside the main lane: never searchable.
    Hidden,
    /// Larger than one source page: not read, reported as partial coverage.
    Oversized,
    Documents {
        documents: Vec<crate::turn_search_projection::TurnSearchDocument>,
        source_bytes: u64,
    },
}

/// The search documents of one Turn as this snapshot stores it. A Turn's
/// header-bound metadata summary, when it names this exact envelope, answers
/// status and lane, so a pending, running or off-lane Turn costs one summary
/// read and is never materialized. The whole document stays authoritative
/// for every Turn that is materialized. An oversized document is reported
/// whatever its lane or status, and only settled main-lane Turns produce
/// documents.
pub(crate) fn search_projection_turn(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
) -> io::Result<SearchSourceTurn> {
    let document_key = turn_key(transaction, conversation_id, turn_id)?;
    let stored = database
        .entity_get(transaction, &document_key)?
        .ok_or_else(|| invalid_data("turn updated index target is missing"))?;
    let logical_bytes =
        crate::versioned_document::stored_document_logical_bytes(&stored, DOCUMENT_IDENTITY)?;
    if logical_bytes > SEARCH_PROJECTION_PAGE_BYTES {
        return Ok(SearchSourceTurn::Oversized);
    }
    let logical_key = turn_logical_key(conversation_id, turn_id);
    if let Some(summary) =
        metadata_summary::bound(database, transaction, &document_key, &stored, &logical_key)?
    {
        if let Ok(metadata) = serde_json::from_slice::<Map<String, Value>>(&summary) {
            match (
                metadata.get("status").and_then(Value::as_str),
                metadata.get("laneId").and_then(Value::as_str),
            ) {
                (Some("pending" | "running"), _) => return Ok(SearchSourceTurn::Transient),
                (Some(_), Some(lane_id)) if lane_id != "main" => {
                    return Ok(SearchSourceTurn::Hidden)
                }
                _ => {}
            }
        }
    }
    let document = materialize_turn_at(database, transaction, Some(&document_key), &stored)?;
    if document.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || document.get("turnId").and_then(Value::as_str) != Some(turn_id)
    {
        return Err(invalid_data("turn search source identity is inconsistent"));
    }
    let lane_id = document
        .get("laneId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn search source lane is malformed"))?;
    let status = document
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn search source status is malformed"))?;
    if matches!(status, "pending" | "running") {
        return Ok(SearchSourceTurn::Transient);
    }
    if lane_id != "main" {
        return Ok(SearchSourceTurn::Hidden);
    }
    let actor = document
        .get("actor")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn search source actor is malformed"))?;
    let projection = document
        .get("projection")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data("turn search source projection is malformed"))?;
    let ordinal = document
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("turn search source ordinal is malformed"))?;
    let mut documents = Vec::new();
    crate::search_text::chunks_for_turn(turn_id, ordinal, actor, projection, &mut documents);
    Ok(SearchSourceTurn::Documents {
        documents,
        source_bytes: logical_bytes,
    })
}

pub(super) fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// Materializes the lane window `[start, end)` through the exact
/// per-document path — the same chain the bounded window read uses.
pub(crate) fn materialize_lane_range(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    start: u64,
    end: u64,
    execution_epoch: u64,
) -> io::Result<Vec<Value>> {
    materialize_lane_range_with_max_ordinal(
        database,
        transaction,
        conversation_id,
        start,
        end,
        execution_epoch,
    )
    .map(|(messages, _)| messages)
}

pub(crate) fn materialize_lane_range_with_max_ordinal(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    start: u64,
    end: u64,
    execution_epoch: u64,
) -> io::Result<(Vec<Value>, Option<u64>)> {
    let prefix = lane_prefix(conversation_id, "main")?;
    let (scan_start, scan_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    if start > end {
        return Err(invalid_input("lane range starts after its end"));
    }
    if end > MAX_LIST_ROWS as u64 {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn list exceeds 10000 rows",
        ));
    }
    let mut messages = Vec::with_capacity((end - start) as usize);
    let mut max_ordinal: Option<u64> = None;
    let mut cursor = scan_start;
    let mut position = 0_u64;
    while position < end {
        let page_rows = INDEX_PAGE_ROWS.min((end - position) as usize);
        let rows = database.entity_scan(transaction, &cursor, &scan_end, page_rows)?;
        if rows.is_empty() {
            break;
        }
        let last = &rows.last().expect("nonempty lane page").0;
        cursor = after_key(last, transaction, TURN_LANE_INDEX_NAMESPACE)?;
        for (row_key, stored) in rows {
            if position >= start {
                let row_bytes = row_key.key_bytes();
                if row_bytes.len() == prefix.len() + 8 {
                    let ord = u64::from_be_bytes(
                        row_bytes[prefix.len()..prefix.len() + 8]
                            .try_into()
                            .expect("8-byte ordinal"),
                    );
                    max_ordinal = Some(max_ordinal.map_or(ord, |prev| prev.max(ord)));
                }
                let turn = public_turn(
                    materialize_turn(database, transaction, &stored)?,
                    execution_epoch,
                )?;
                messages.push(legacy_message(turn)?);
            }
            position += 1;
        }
    }
    if messages.len() as u64 != end - start {
        return Err(invalid_data("lane window is shorter than its count"));
    }
    Ok((messages, max_ordinal))
}

pub(super) fn legacy_message(turn: Value) -> io::Result<Value> {
    // This is a private materialized Turn, never a shared/cached document.
    // Move its projection and metadata into the compatibility response.
    let Value::Object(mut turn) = turn else {
        return Err(invalid_data("turn projection is malformed"));
    };
    let Some(Value::Object(mut message)) = turn.remove("projection") else {
        return Err(invalid_data("turn projection is malformed"));
    };
    message.remove("role");
    let actor = turn
        .get("actor")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("turn actor is malformed"))?;
    message.insert(
        "role".to_owned(),
        Value::String(legacy_role(actor).to_owned()),
    );
    for (target, source) in [
        ("_turnId", "turnId"),
        ("_attemptId", "currentAttemptId"),
        ("_turnActor", "actor"),
        ("_turnKind", "kind"),
        ("_turnLaneId", "laneId"),
        ("_turnStatus", "status"),
        ("_turnSettlement", "settlement"),
        ("_projectionRevision", "projectionRevision"),
    ] {
        message.insert(
            target.to_owned(),
            turn.remove(source).unwrap_or(Value::Null),
        );
    }
    message.insert("_commandPending".to_owned(), Value::Null);
    if !message.get("timestamp").is_some_and(python_truthy) {
        message.insert(
            "timestamp".to_owned(),
            turn.remove("createdAt").unwrap_or(Value::from(0)),
        );
    }
    Ok(Value::Object(message))
}

/// Main-lane sequence of one Turn: the number of main-lane Turns before it
/// in lane order, the coordinate `legacy_messages` windows by. None when the
/// Turn is absent or belongs to another lane. Counts the compact lane heads,
/// which mirror the lane index one-to-one under the same ordinal keys (the
/// round directory relies on the same invariant), page by page without
/// materializing a Turn body.
pub(crate) fn main_lane_sequence(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_id: &str,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<u64>> {
    let Some(encoded) = metadata_read::get(database, transaction, conversation_id, turn_id)? else {
        return Ok(None);
    };
    let metadata: Value = serde_json::from_slice(&encoded)
        .map_err(|_| invalid_data("Turn metadata response is malformed"))?;
    if metadata.get("laneId").and_then(Value::as_str) != Some("main") {
        return Ok(None);
    }
    let ordinal = metadata
        .get("ordinal")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_data("Turn ordinal is malformed"))?;
    let anchor = lane_compaction_index_key(transaction, conversation_id, "main", ordinal)?;
    if database.entity_get(transaction, &anchor)?.is_none() {
        return Err(invalid_data("main-lane Turn has no compact lane head"));
    }
    let (mut start, _) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_COMPACTION_INDEX_NAMESPACE,
        &lane_prefix(conversation_id, "main")?,
    )?;
    let mut sequence = 0_u64;
    loop {
        if deadline_elapsed() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "turn sequence read deadline elapsed",
            ));
        }
        let page = database.entity_scan(transaction, &start, &anchor, INDEX_PAGE_ROWS)?;
        sequence += page.len() as u64;
        match page.last() {
            Some((last, _)) if page.len() == INDEX_PAGE_ROWS => {
                start = after_key(last, transaction, TURN_LANE_COMPACTION_INDEX_NAMESPACE)?;
            }
            _ => return Ok(Some(sequence)),
        }
    }
}

pub(crate) fn legacy_messages(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    window: usize,
    before_sequence: Option<i64>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<(Vec<Value>, usize, usize, usize)> {
    legacy_messages_bounded(
        database,
        transaction,
        conversation_id,
        window,
        before_sequence,
        crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES,
        deadline_elapsed,
    )
}

fn legacy_messages_bounded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    window: usize,
    before_sequence: Option<i64>,
    max_response_bytes: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<(Vec<Value>, usize, usize, usize)> {
    if window == 0 {
        return legacy_messages_full_bounded(
            database,
            transaction,
            conversation_id,
            window,
            before_sequence,
            max_response_bytes,
            deadline_elapsed,
        );
    }
    // Bounded window: read only the windowed lane-index range and
    // materialize at most `window` turn documents, instead of
    // materializing the full lane and slicing afterwards. The lane's
    // maintained count supplies `total` in O(1); order (never ordinal
    // arithmetic) selects the window, so gaps in ordinal space are
    // irrelevant. Any disagreement between the count and the lane falls
    // back to the exact historical full read.
    let prefix = lane_prefix(conversation_id, "main")?;
    let (scan_start, scan_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    // Fused lane state first; the legacy count key stays the fallback, and
    // only its ABSENCE (predating the maintained count) takes the exact
    // legacy path — the same gate as before the fusion.
    let lane_state = read_lane_state(database, transaction, conversation_id, "main")?;
    let count_value = match lane_state.as_ref().and_then(|state| state.count) {
        Some(count) => Some(count),
        None => database
            .entity_get(
                transaction,
                &lane_count_key(transaction, conversation_id, "main")?,
            )?
            .map(|value| decode_u64(Some(value), "Turn lane count is malformed"))
            .transpose()?,
    };
    let newest = database.entity_scan_reverse(transaction, &scan_start, &scan_end, 1)?;
    if newest.is_empty() {
        return crate::frozen_transcript::messages(
            database,
            transaction,
            conversation_id,
            window,
            before_sequence,
        );
    }
    let Some(lane_total) = count_value else {
        // Lane rows predate the maintained count: exact legacy path.
        return legacy_messages_full_bounded(
            database,
            transaction,
            conversation_id,
            window,
            before_sequence,
            max_response_bytes,
            deadline_elapsed,
        );
    };
    let total =
        usize::try_from(lane_total).map_err(|_| invalid_data("turn lane count overflows usize"))?;
    if total == 0 {
        // A nonempty lane with a zero count disagrees with itself.
        return legacy_messages_full_bounded(
            database,
            transaction,
            conversation_id,
            window,
            before_sequence,
            max_response_bytes,
            deadline_elapsed,
        );
    }
    let end = before_sequence.map_or(total, |before| {
        usize::try_from(before.max(0))
            .unwrap_or(usize::MAX)
            .min(total)
    });
    let start = end.saturating_sub(window);
    let take = end - start;
    if take == 0 {
        return Ok((Vec::new(), total, start, end));
    }
    let skip = total - end;
    if skip
        .checked_add(take)
        .is_none_or(|rows| rows > MAX_LIST_ROWS)
    {
        return Err(crate::resource_exhaustion::domain_bound(
            "turn list exceeds 10000 rows",
        ));
    }
    let lane_ordinal = |key: &EntityKey| -> Option<u64> {
        let bytes = key.key_bytes();
        (bytes.len() == prefix.len() + 8).then(|| {
            u64::from_be_bytes(
                bytes[prefix.len()..prefix.len() + 8]
                    .try_into()
                    .expect("8-byte lane ordinal"),
            )
        })
    };
    // Dense-ordinal O(page) fast path: when `before_sequence` slices deep into
    // a dense 0..total lane, jump straight to `lane_index_key(..., end)` and
    // scan ONLY `take + 1` rows instead of `skip + take + 1` rows (turning
    // O(N^2) backward pagination into O(page)). Any ordinal gap or count
    // disagreement falls through to the exact scan / full-lane authority read.
    let dense_window = if skip > 0 && lane_ordinal(&newest[0].0) == Some((total - 1) as u64) {
        let window_end = lane_index_key(transaction, conversation_id, "main", end as u64)?;
        let candidate =
            database.entity_scan_reverse(transaction, &scan_start, &window_end, take + 1)?;
        let aligned = candidate.len() >= take
            && ((start == 0 && candidate.len() == take)
                || (start > 0 && candidate.len() == take + 1))
            && lane_ordinal(&candidate[0].0) == Some((end - 1) as u64)
            && lane_ordinal(&candidate[take - 1].0) == Some(start as u64);
        if aligned {
            let mut entries = candidate;
            entries.truncate(take);
            entries.reverse();
            Some(entries)
        } else {
            None
        }
    } else {
        None
    };
    // Archive fast path: checked BEFORE falling back to an expensive O(skip+take)
    // reverse scan when the maintained lane state already certifies the window.
    if let Some(lane_count) = lane_state.and_then(|state| state.count) {
        if let Some((messages, archived_total, archived_start, archived_end)) =
            crate::transcript_archive::read_window(
                database,
                transaction,
                conversation_id,
                window,
                before_sequence,
                lane_count,
            )?
        {
            if archived_total == total && archived_start == start && archived_end == end {
                if json_encoded_len(&messages)? > max_response_bytes {
                    return Err(crate::resource_exhaustion::domain_bound(
                        "turn list exceeds its bounded streamed payload",
                    ));
                }
                return Ok((messages, total, start, end));
            }
        }
    }
    let window_entries = if let Some(entries) = dense_window {
        entries
    } else {
        let scanned =
            database.entity_scan_reverse(transaction, &scan_start, &scan_end, skip + take + 1)?;
        // Normal outcomes: `start > 0` yields skip+take+1 entries (older rows
        // legitimately exist beyond the window); `start == 0` yields exactly
        // skip+take. Fewer than skip+take means the count overstates the lane
        // beyond the window's need; an extra entry at `start == 0` means it
        // understates the lane. Either disagreement takes the authoritative
        // full read.
        if scanned.len() < skip + take || (start == 0 && scanned.len() > skip + take) {
            return legacy_messages_full_bounded(
                database,
                transaction,
                conversation_id,
                window,
                before_sequence,
                max_response_bytes,
                deadline_elapsed,
            );
        }
        let mut entries = scanned;
        entries.truncate(skip + take);
        entries.drain(..skip);
        entries.reverse();
        entries
    };
    let messages = materialize_bounded_legacy_messages(
        database,
        transaction,
        conversation_id,
        window_entries.into_iter().map(|(_, stored)| stored),
        max_response_bytes,
        deadline_elapsed,
    )?;
    Ok((messages, total, start, end))
}

fn materialize_bounded_legacy_messages(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    entries: impl ExactSizeIterator<Item = Vec<u8>>,
    max_response_bytes: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<Value>> {
    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)?;
    let mut messages = Vec::with_capacity(entries.len());
    let mut response_bytes = 2_usize;
    for stored in entries {
        // Windowed reads resume through `before_sequence`; deadline
        // exhaustion still fails loud rather than truncating the window.
        if deadline_elapsed() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "turn list read deadline elapsed",
            ));
        }
        let turn = public_turn(
            materialize_turn(database, transaction, &stored)?,
            execution_epoch,
        )?;
        response_bytes = response_bytes
            .checked_add(json_encoded_len(&turn)? + usize::from(!messages.is_empty()))
            .filter(|bytes| *bytes <= max_response_bytes)
            .ok_or_else(|| {
                crate::resource_exhaustion::domain_bound(
                    "turn list exceeds its bounded streamed payload",
                )
            })?;
        messages.push(legacy_message(turn)?);
    }
    Ok(messages)
}

struct JsonByteCounter(usize);

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_encoded_len<T: serde::Serialize + ?Sized>(value: &T) -> io::Result<usize> {
    let mut counter = JsonByteCounter(0);
    serde_json::to_writer(&mut counter, value)
        .map_err(|_| invalid_data("turn response cannot be encoded"))?;
    Ok(counter.0)
}

#[cfg(test)]
pub(super) fn legacy_messages_full(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    window: usize,
    before_sequence: Option<i64>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<(Vec<Value>, usize, usize, usize)> {
    legacy_messages_full_bounded(
        database,
        transaction,
        conversation_id,
        window,
        before_sequence,
        crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES,
        deadline_elapsed,
    )
}

fn legacy_messages_full_bounded(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    window: usize,
    before_sequence: Option<i64>,
    max_response_bytes: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<(Vec<Value>, usize, usize, usize)> {
    if deadline_elapsed() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "turn list read deadline elapsed",
        ));
    }
    let lane_count = read_lane_state(database, transaction, conversation_id, "main")?
        .and_then(|state| state.count);
    if let Some(lane_count) = lane_count.filter(|count| *count <= MAX_LIST_ROWS as u64) {
        let total = lane_count as usize;
        let end = before_sequence.map_or(total, |before| {
            usize::try_from(before.max(0))
                .unwrap_or(usize::MAX)
                .min(total)
        });
        // Zero is the public full-history sentinel, not an empty window.
        let start = if window == 0 {
            0
        } else {
            end.saturating_sub(window)
        };
        if let Some((mut turns, sealed)) = crate::transcript_archive::read_sealed_range(
            database,
            transaction,
            conversation_id,
            lane_count,
            start,
            end,
        )? {
            if end as u64 > sealed {
                let execution_epoch = crate::conversation_header::execution_epoch(
                    database,
                    transaction,
                    conversation_id,
                )?;
                let mut tail = materialize_lane_range(
                    database,
                    transaction,
                    conversation_id,
                    sealed,
                    end as u64,
                    execution_epoch,
                )?;
                turns.append(&mut tail);
            }
            if deadline_elapsed() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "turn list read deadline elapsed",
                ));
            }
            if json_encoded_len(&turns)? > max_response_bytes {
                return Err(crate::resource_exhaustion::domain_bound(
                    "turn list exceeds its bounded streamed payload",
                ));
            }
            return Ok((turns, total, start, end));
        }
    }
    if window > 0 {
        return legacy_messages_lane_window(
            database,
            transaction,
            conversation_id,
            window,
            before_sequence,
            max_response_bytes,
            deadline_elapsed,
        );
    }
    let turns = list_values_until_bounded(
        database,
        transaction,
        conversation_id,
        Some("main"),
        max_response_bytes,
        deadline_elapsed,
    )?;
    if turns.is_empty() {
        return crate::frozen_transcript::messages(
            database,
            transaction,
            conversation_id,
            window,
            before_sequence,
        );
    }
    let total = turns.len();
    let end = before_sequence.map_or(total, |before| {
        usize::try_from(before.max(0))
            .unwrap_or(usize::MAX)
            .min(total)
    });
    let start = 0;
    let messages = turns
        .into_iter()
        .take(end)
        .map(legacy_message)
        .collect::<io::Result<Vec<_>>>()?;
    Ok((messages, total, start, end))
}

/// Authoritative windowed scan of the main lane when the maintained count is
/// absent or disagrees with the lane. Keeps only the target `[start, end)`
/// entries in a bounded ring buffer (main-lane keys are ordered by big-endian
/// ordinal) and enforces `max_response_bytes` strictly on the materialized
/// slice rather than the full lane.
fn legacy_messages_lane_window(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    window: usize,
    before_sequence: Option<i64>,
    max_response_bytes: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<(Vec<Value>, usize, usize, usize)> {
    let prefix = lane_prefix(conversation_id, "main")?;
    let (mut cursor, scan_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    let before_cap = before_sequence.map_or(usize::MAX, |before| {
        usize::try_from(before.max(0)).unwrap_or(usize::MAX)
    });
    let mut ring: VecDeque<Vec<u8>> = VecDeque::with_capacity(window.min(MAX_LIST_ROWS));
    let mut total = 0_usize;
    for page in 0..MAX_SCAN_PAGES {
        let rows = database.entity_scan(transaction, &cursor, &scan_end, INDEX_PAGE_ROWS)?;
        let Some((last_key, _)) = rows.last() else {
            break;
        };
        let row_count = rows.len();
        let continuation = after_key(last_key, transaction, TURN_LANE_INDEX_NAMESPACE)?;
        for (_, stored) in rows {
            if total == MAX_LIST_ROWS {
                return Err(crate::resource_exhaustion::domain_bound(
                    "turn list exceeds 10000 rows",
                ));
            }
            if deadline_elapsed() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "turn list read deadline elapsed",
                ));
            }
            if total < before_cap {
                if ring.len() == window {
                    ring.pop_front();
                }
                ring.push_back(stored);
            }
            total += 1;
        }
        if row_count < INDEX_PAGE_ROWS {
            break;
        }
        if page + 1 == MAX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "turn list scan exceeds page budget",
            ));
        }
        cursor = continuation;
    }
    if total == 0 {
        return crate::frozen_transcript::messages(
            database,
            transaction,
            conversation_id,
            window,
            before_sequence,
        );
    }
    let end = before_cap.min(total);
    let start = end.saturating_sub(window);
    let messages = materialize_bounded_legacy_messages(
        database,
        transaction,
        conversation_id,
        ring.into_iter(),
        max_response_bytes,
        deadline_elapsed,
    )?;
    Ok((messages, total, start, end))
}

pub(super) fn tolerant_activity_timestamp(value: Option<&Value>) -> i128 {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(value)) => i128::from(*value),
        Some(Value::Number(value)) => value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from))
            .or_else(|| {
                value
                    .as_f64()
                    .and_then(|number| number.is_finite().then(|| number.trunc() as i128))
            })
            .unwrap_or(0),
        Some(Value::String(value)) => value.trim().parse::<i128>().unwrap_or(0),
        Some(Value::Array(_) | Value::Object(_)) => 0,
    }
}

fn insert_activity_interval(
    intervals: &mut BTreeSet<usize>,
    timestamp: i128,
    fallback_timestamp_ms: u64,
    boundaries_ms: &[i64],
) {
    let timestamp = if timestamp == 0 {
        i128::from(fallback_timestamp_ms)
    } else {
        timestamp
    };
    let upper = boundaries_ms.partition_point(|boundary| i128::from(*boundary) <= timestamp);
    if upper > 0 && upper < boundaries_ms.len() {
        intervals.insert(upper - 1);
    }
}

pub(crate) fn activity_intervals(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    fallback_timestamp_ms: u64,
    boundaries_ms: &[i64],
    remaining_turn_rows: &mut usize,
) -> io::Result<BTreeSet<usize>> {
    let prefix = lane_prefix(conversation_id, "main")?;
    let lane_state = read_lane_state(database, transaction, conversation_id, "main")?;
    let lane_count = lane_count_of(
        database,
        transaction,
        conversation_id,
        "main",
        lane_state.as_ref(),
    )?;
    if lane_count > MAX_LIST_ROWS as u64 {
        return Err(crate::resource_exhaustion::domain_bound(
            "Turn activity scan exceeds 10000 rows per conversation",
        ));
    }
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_ACTIVITY_INDEX_NAMESPACE,
        &prefix,
    )?;
    let mut intervals = BTreeSet::new();
    let mut indexed_rows = 0_u64;
    for page in 0..MAX_SCAN_PAGES {
        let rows = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
        if rows.is_empty() {
            break;
        }
        let row_count = rows.len();
        let continuation = after_key(
            &rows.last().expect("nonempty Turn activity page").0,
            transaction,
            TURN_ACTIVITY_INDEX_NAMESPACE,
        )?;
        for (_, encoded) in rows {
            if *remaining_turn_rows == 0 {
                return Err(crate::resource_exhaustion::domain_bound(
                    "Turn activity scan exceeds its aggregate row budget",
                ));
            }
            *remaining_turn_rows -= 1;
            indexed_rows += 1;
            insert_activity_interval(
                &mut intervals,
                decode_activity_index_value(&encoded)?,
                fallback_timestamp_ms,
                boundaries_ms,
            );
        }
        if row_count < INDEX_PAGE_ROWS {
            break;
        }
        if page + 1 == MAX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "Turn activity scan exceeds its page budget",
            ));
        }
        start = continuation;
    }
    if indexed_rows == lane_count {
        return Ok(intervals);
    }
    if indexed_rows != 0 {
        return Err(invalid_data(
            "Turn activity timestamp index count is inconsistent",
        ));
    }

    // Authorities created before the compact index was introduced have no
    // partial rows. Read each legacy Turn once without retaining projections;
    // all new writes maintain the scalar index transactionally.
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    let mut legacy_rows = 0_u64;
    for page in 0..MAX_SCAN_PAGES {
        let rows = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
        if rows.is_empty() {
            break;
        }
        let row_count = rows.len();
        let continuation = after_key(
            &rows.last().expect("nonempty legacy Turn activity page").0,
            transaction,
            TURN_LANE_INDEX_NAMESPACE,
        )?;
        for (_, stored) in rows {
            if *remaining_turn_rows == 0 {
                return Err(crate::resource_exhaustion::domain_bound(
                    "Turn activity scan exceeds its aggregate row budget",
                ));
            }
            *remaining_turn_rows -= 1;
            legacy_rows += 1;
            let turn = materialize_turn(database, transaction, &stored)?;
            if turn.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
                || turn.get("laneId").and_then(Value::as_str) != Some("main")
            {
                return Err(invalid_data("Turn activity index identity is inconsistent"));
            }
            let timestamp = effective_activity_timestamp(
                turn.get("projection")
                    .and_then(Value::as_object)
                    .and_then(|projection| projection.get("timestamp")),
                turn.get("createdAt").and_then(Value::as_u64).unwrap_or(0),
            );
            insert_activity_interval(
                &mut intervals,
                timestamp,
                fallback_timestamp_ms,
                boundaries_ms,
            );
        }
        if row_count < INDEX_PAGE_ROWS {
            break;
        }
        if page + 1 == MAX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "legacy Turn activity scan exceeds its page budget",
            ));
        }
        start = continuation;
    }
    if legacy_rows != lane_count {
        return Err(invalid_data("Turn lane count is inconsistent"));
    }
    Ok(intervals)
}

pub(super) fn sync_head(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<u64> {
    let key = entity_key(
        transaction,
        CONVERSATION_SYNC_HEAD_NAMESPACE,
        &conversation_prefix(conversation_id)?,
    )?;
    decode_u64(
        database.entity_get(transaction, &key)?,
        "conversation sync head is malformed",
    )
}

/// Sort keys lifted from one stored attempt document without materializing
/// its full `Value` tree: the response embeds the stored bytes verbatim
/// (canonical JSON round-trips byte-identically through `RawValue`), so the
/// full parse would only serve the (createdAt, attemptId) ordering below.
/// `RawValue::from_string` re-validates the document, so malformed stored
/// bytes fail closed exactly like the previous full `Value` parse.
#[derive(serde::Deserialize)]
struct AttemptSortKey<'a> {
    #[serde(rename = "createdAt", default)]
    created_at: u64,
    #[serde(rename = "attemptId", default)]
    attempt_id: &'a str,
}

fn attempts_for_turns(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    turns: &[Value],
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<Box<RawValue>>> {
    let _profile =
        crate::request_profile::Probe::new(crate::request_profile::TURN_SNAPSHOT_ATTEMPTS);
    let mut attempts: Vec<(u64, String, Box<RawValue>)> = Vec::new();
    for turn in turns {
        // Attempts must stay complete for the turns a snapshot/page already
        // returned — a silently partial attempt map would corrupt the client
        // view, so exhaustion here fails the operation instead of truncating.
        if deadline_elapsed() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "turn attempt materialization deadline elapsed",
            ));
        }
        let Some(attempt_id) = turn.get("currentAttemptId").and_then(Value::as_str) else {
            continue;
        };
        let encoded = attempt_get(database, transaction, attempt_id)?
            .ok_or_else(|| invalid_data("turn current attempt is missing"))?;
        let sort_key: AttemptSortKey = serde_json::from_slice(&encoded)
            .map_err(|_| invalid_data("attempt response is malformed"))?;
        let (created_at, attempt_id) = (sort_key.created_at, sort_key.attempt_id.to_owned());
        let raw = RawValue::from_string(
            String::from_utf8(encoded)
                .map_err(|_| invalid_data("attempt response is malformed"))?,
        )
        .map_err(|_| invalid_data("attempt response is malformed"))?;
        attempts.push((created_at, attempt_id, raw));
    }
    attempts.sort_by(|left, right| (left.0, left.1.as_str()).cmp(&(right.0, right.1.as_str())));
    Ok(attempts.into_iter().map(|(_, _, raw)| raw).collect())
}

fn lane_total(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
) -> io::Result<usize> {
    let lane_state = read_lane_state(database, transaction, conversation_id, lane_id)?;
    usize::try_from(lane_count_of(
        database,
        transaction,
        conversation_id,
        lane_id,
        lane_state.as_ref(),
    )?)
    .map_err(|_| invalid_data("turn lane count exceeds platform bounds"))
}

fn conversation_is_linear(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<bool> {
    let conversation = conversation_prefix(conversation_id)?;
    let (start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_HEAD_NAMESPACE,
        &conversation,
    )?;
    let lanes = database.entity_scan(transaction, &start, &end, 2)?;
    if lanes.is_empty() {
        return Ok(true);
    }
    Ok(lanes.len() == 1 && lanes[0].0.key_bytes() == lane_prefix(conversation_id, "main")?)
}

/// Conservative serialized UTF-8 estimate without hydrating omitted blob bodies.
/// Inline documents already came from the index; external heads contribute only
/// checkpoint lengths, patch byte witnesses and the exact text-tail size.
fn tail_projection_estimate(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    stored: &[u8],
) -> io::Result<u64> {
    let bytes =
        crate::versioned_document::stored_document_logical_bytes(stored, DOCUMENT_IDENTITY)?;
    if crate::versioned_document::stored_blob_reference(stored)?.is_some() {
        return Ok(bytes);
    }
    let (_, value, _) = crate::versioned_document::materialize_stored_document_value_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        stored,
        DOCUMENT_IDENTITY,
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let document = value
        .as_object()
        .ok_or_else(|| invalid_data("turn document is malformed"))?;
    let Some(head) = projection_head_from_document(document)? else {
        return Ok(bytes);
    };
    if let Some(tail) = &head.text_tail {
        return Ok(bytes.saturating_add(tail.projection_bytes as u64));
    }
    let conversation_id = document
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("Turn head conversation is malformed"))?;
    let turn_id = document
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("Turn head identity is malformed"))?;
    let key = projection_checkpoint_key(transaction, conversation_id, turn_id, &head.head_id)?;
    let checkpoint = database
        .entity_get(transaction, &key)?
        .ok_or_else(|| invalid_data("Turn projection checkpoint is missing"))?;
    let checkpoint_bytes = crate::versioned_document::stored_document_logical_bytes(
        &checkpoint,
        PROJECTION_HEAD_DOCUMENT_IDENTITY,
    )?;
    Ok(bytes
        .saturating_add(checkpoint_bytes)
        .saturating_add(head.patch_bytes as u64))
}

#[allow(clippy::too_many_arguments)]
fn lane_tail_before(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    before_ordinal: u64,
    limit: usize,
    max_projection_bytes: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<(Vec<Value>, bool)> {
    let _profile = crate::request_profile::Probe::new(crate::request_profile::TURN_SNAPSHOT_WINDOW);
    let prefix = lane_prefix(conversation_id, lane_id)?;
    let (start, namespace_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    let end = if before_ordinal == u64::MAX {
        namespace_end
    } else {
        lane_index_key(transaction, conversation_id, lane_id, before_ordinal)?
    };
    let rows = database.entity_scan_reverse(transaction, &start, &end, limit + 1)?;
    let mut has_more = rows.len() > limit;
    let execution_epoch =
        crate::conversation_header::execution_epoch(database, transaction, conversation_id)?;
    let mut turns = Vec::new();
    let mut projection_bytes = 0_u64;
    for (_, stored) in rows.into_iter().take(limit) {
        if max_projection_bytes != 0 {
            let estimate = tail_projection_estimate(database, transaction, &stored)?;
            if !turns.is_empty()
                && projection_bytes.saturating_add(estimate) > max_projection_bytes as u64
            {
                has_more = true;
                break;
            }
            projection_bytes = projection_bytes.saturating_add(estimate);
        }
        // Every turn materialization is a payload read behind the single
        // authority mutex. On deadline exhaustion keep the newest turns
        // already read and mark the window resumable (`has_more` forces
        // `nextBeforeOrdinal` at the oldest retained turn); with zero turns
        // the honest answer is `deadline_elapsed`, never a silent tail page.
        if deadline_elapsed() {
            if turns.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "lane tail read deadline elapsed",
                ));
            }
            has_more = true;
            break;
        }
        turns.push(
            materialize_turn(database, transaction, &stored)
                .and_then(|turn| public_turn(turn, execution_epoch))?,
        );
    }
    turns.reverse();
    Ok((turns, has_more))
}

/// Private snapshot trees move into the canonical response exactly once. The
/// generic IR slot owns the resulting bytes and their validation evidence.
pub(super) struct SyncSnapshotResponse {
    pub(super) active_attempt_phase: Option<Value>,
    pub(super) attempts: Value,
    pub(super) authority_epoch: String,
    pub(super) conversation_id: String,
    pub(super) conversation_revision: u64,
    pub(super) has_artifacts: Option<bool>,
    pub(super) head_digest: Value,
    pub(super) queue_items: Vec<Value>,
    pub(super) settings: Map<String, Value>,
    pub(super) sync_sequence: u64,
    pub(super) turn_window: Option<Value>,
    pub(super) turns: Vec<Value>,
}

impl SyncSnapshotResponse {
    pub(super) fn into_encoded(self) -> io::Result<crate::response_json::EncodedResponse> {
        let _profile =
            crate::request_profile::Probe::new(crate::request_profile::TURN_SNAPSHOT_ENCODE);
        let mut response = Map::new();
        if let Some(phase) = self.active_attempt_phase {
            response.insert("activeAttemptPhase".into(), phase);
        }
        response.insert("attempts".into(), self.attempts);
        response.insert(
            crate::generated_storage_v2::CONVERSATION_SYNC_EPOCH_FIELD.into(),
            Value::String(self.authority_epoch),
        );
        response.insert(
            crate::generated_storage_v2::CONVERSATION_SYNC_HEAD_DIGEST_FIELD.into(),
            self.head_digest,
        );
        response.insert("conversationId".into(), Value::String(self.conversation_id));
        response.insert(
            "conversationRevision".into(),
            Value::from(self.conversation_revision),
        );
        if let Some(hint) = self.has_artifacts {
            response.insert("hasArtifacts".into(), Value::Bool(hint));
        }
        response.insert("queueItems".into(), Value::Array(self.queue_items));
        response.insert("settings".into(), Value::Object(self.settings));
        response.insert("syncSequence".into(), Value::from(self.sync_sequence));
        if let Some(window) = self.turn_window {
            response.insert("turnWindow".into(), window);
        }
        response.insert("turns".into(), Value::Array(self.turns));
        let encoded = crate::response_json::EncodedResponse::from_value(Value::Object(response))
            .map_err(|_| invalid_data("turn response cannot be encoded"))?;
        if encoded.len() > crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES {
            return Err(crate::resource_exhaustion::domain_bound(
                "turn response exceeds its bounded streamed payload",
            ));
        }
        Ok(encoded)
    }
}

#[cfg(test)]
pub(crate) fn sync_snapshot(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_limit: usize,
    max_projection_bytes: usize,
    include_artifact_hint: bool,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    sync_snapshot_with_proof(
        database,
        transaction,
        conversation_id,
        turn_limit,
        max_projection_bytes,
        include_artifact_hint,
        deadline_elapsed,
    )
    .map(|response| response.map(crate::response_json::EncodedResponse::into_bytes))
}

pub(crate) fn sync_snapshot_with_proof(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    turn_limit: usize,
    max_projection_bytes: usize,
    include_artifact_hint: bool,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<crate::response_json::EncodedResponse>> {
    let Some((revision, settings)) =
        crate::conversation_header::sync_header(database, transaction, conversation_id)?
    else {
        return Ok(None);
    };
    let turns;
    let mut turn_window = None;
    if turn_limit != 0 && conversation_is_linear(database, transaction, conversation_id)? {
        let total = lane_total(database, transaction, conversation_id, "main")?;
        let (window, has_more) = lane_tail_before(
            database,
            transaction,
            conversation_id,
            "main",
            u64::MAX,
            turn_limit,
            max_projection_bytes,
            deadline_elapsed,
        )?;
        turns = window;
        turn_window = Some(json!({
            "laneId": "main",
            "nextBeforeOrdinal": if has_more { turns.first().and_then(|turn| turn.get("ordinal")).cloned().unwrap_or(Value::Null) } else { Value::Null },
            "hasMore": has_more,
            "totalTurns": total
        }));
    } else {
        turns = list_values_until(
            database,
            transaction,
            conversation_id,
            None,
            deadline_elapsed,
        )?;
    }
    let attempts = json!(attempts_for_turns(
        database,
        transaction,
        &turns,
        deadline_elapsed
    )?);
    // A queued Turn pair is durable before its attempt starts, so its only
    // browser-visible explanation is the queue row. Omitting it leaves the
    // pending output Turn with no block at all; the snapshot must carry the
    // same owner-scoped projection `queue.list` serves, read in this same
    // transaction so the response stays a function of one entity snapshot.
    let queue_items =
        crate::queue::snapshot_items(database, transaction, conversation_id, deadline_elapsed)?;
    let active_attempt_phase = snapshot_phase::active_attempt_phase(
        database,
        transaction,
        conversation_id,
        &turns,
        &attempts,
    )?;
    let sync_sequence = sync_head(database, transaction, conversation_id)?;
    let head_digest = sync_change_digest_at(database, transaction, conversation_id, sync_sequence)?;
    let has_artifacts = if include_artifact_hint {
        crate::artifact::conversation_empty_hint(database, transaction, conversation_id)?
    } else {
        None
    };
    // Keep the previous RawValue-to-Value conversion for attempts: raw source
    // bytes may be noncanonical, and response serialization must normalize them.
    // Move the private trees into one canonical Value; json! on the complete
    // response would clone them. No parsed cache or escaped mutable view exists.
    SyncSnapshotResponse {
        active_attempt_phase,
        attempts,
        authority_epoch: sync_lineage_hex(database.sync_lineage_epoch()),
        conversation_id: conversation_id.to_owned(),
        conversation_revision: revision,
        has_artifacts,
        head_digest,
        queue_items,
        settings,
        sync_sequence,
        turn_window,
        turns,
    }
    .into_encoded()
    .map(Some)
}

/// Resolve the legacy compact head from its canonical owner-scoped document.
/// External projection payloads are deliberately never hydrated by navigation.
fn round_directory_actor<'a>(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    ordinal: u64,
    metadata: &'a Value,
) -> io::Result<std::borrow::Cow<'a, str>> {
    if let Some(actor) = metadata.get("actor") {
        return actor
            .as_str()
            .map(std::borrow::Cow::Borrowed)
            .ok_or_else(|| invalid_data("Turn directory actor malformed"));
    }
    let turn_id = metadata
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("Turn directory identity malformed"))?;
    let stored = database
        .entity_get(
            transaction,
            &turn_key(transaction, conversation_id, turn_id)?,
        )?
        .ok_or_else(|| invalid_data("Turn directory legacy target missing"))?;
    let (_, value, _) = crate::versioned_document::materialize_stored_document_value_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        &stored,
        DOCUMENT_IDENTITY,
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let document = value
        .as_object()
        .ok_or_else(|| invalid_data("Turn directory legacy target malformed"))?;
    if document.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || document.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || document.get("laneId").and_then(Value::as_str) != Some(lane_id)
        || document.get("ordinal").and_then(Value::as_u64) != Some(ordinal)
    {
        return Err(invalid_data(
            "Turn directory legacy target identity differs",
        ));
    }
    let mut expected: Value = serde_json::from_slice(&lane_compaction_index_value(document)?)
        .map_err(|_| invalid_data("Turn directory legacy head malformed"))?;
    let actor = expected
        .as_object_mut()
        .and_then(|object| object.remove("actor"))
        .ok_or_else(|| invalid_data("Turn directory legacy actor malformed"))?;
    if &expected != metadata {
        return Err(invalid_data(
            "Turn directory legacy head differs from target",
        ));
    }
    Ok(std::borrow::Cow::Owned(
        actor
            .as_str()
            .ok_or_else(|| invalid_data("Turn directory legacy actor malformed"))?
            .to_owned(),
    ))
}

/// Exact owner/lane input ranks, retaining bounded compact metadata only.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_round_directory(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    offset: u64,
    limit: usize,
    expected: u64,
    anchor: &str,
    deadline: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    if crate::conversation_header::sync_header(database, transaction, conversation_id)?.is_none() {
        return Ok(None);
    }
    let head = sync_head(database, transaction, conversation_id)?;
    let mut result = json!({"ownerId": transaction.owner_user_id(), "conversationId": conversation_id, "laneId": lane_id,
        "syncSeq": head, "stale": head != expected, "totalRounds": 0,
        "offset": offset, "entries": []});
    if head == expected {
        let prefix = lane_prefix(conversation_id, lane_id)?;
        let (mut start, end) = EntityKey::prefix_range(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            TURN_LANE_COMPACTION_INDEX_NAMESPACE,
            &prefix,
        )?;
        let mut count = 0_u64;
        let mut seen = 0_u64;
        let mut entries = Vec::new();
        loop {
            if deadline() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Turn directory deadline elapsed",
                ));
            }
            let page = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
            if page.is_empty() {
                break;
            }
            start = after_key(
                &page.last().expect("nonempty directory page").0,
                transaction,
                TURN_LANE_COMPACTION_INDEX_NAMESPACE,
            )?;
            for (key, encoded) in page {
                seen += 1;
                let metadata: Value = serde_json::from_slice(&encoded)
                    .map_err(|_| invalid_data("Turn directory head malformed"))?;
                let ordinal = u64::from_be_bytes(
                    key.key_bytes()
                        .get(prefix.len()..prefix.len() + 8)
                        .filter(|_| key.key_bytes().len() == prefix.len() + 8)
                        .ok_or_else(|| invalid_data("Turn directory key malformed"))?
                        .try_into()
                        .map_err(|_| invalid_data("Turn directory key malformed"))?,
                );
                let actor = round_directory_actor(
                    database,
                    transaction,
                    conversation_id,
                    lane_id,
                    ordinal,
                    &metadata,
                )?;
                let turn_id = metadata
                    .get("turnId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_data("Turn directory identity malformed"))?;
                if matches!(actor.as_ref(), "human" | "critic" | "virtual_user") {
                    count += 1;
                    if count > offset && entries.len() < limit {
                        entries.push(json!({"turnId": turn_id,
                            "ordinal": ordinal,
                            "actor": actor, "roundNumber": count}));
                    }
                }
                if turn_id == anchor && count > 0 {
                    result["activeRound"] = json!(count);
                }
            }
        }
        let lane_state = read_lane_state(database, transaction, conversation_id, lane_id)?;
        if seen
            != lane_count_of(
                database,
                transaction,
                conversation_id,
                lane_id,
                lane_state.as_ref(),
            )?
        {
            return Err(invalid_data("Turn directory compact head count differs"));
        }
        result["totalRounds"] = json!(count);
        if offset.saturating_add(entries.len() as u64) < count {
            result["nextOffset"] = json!(offset + entries.len() as u64);
        }
        result["entries"] = json!(entries);
    }
    serde_json::to_vec(&result)
        .map(Some)
        .map_err(|_| invalid_data("Turn directory encoding failed"))
}

/// One lane-history page at exactly `expected_sync_sequence`. A positive
/// `anchor_sequence` (the reader's applied head) adds `anchorDigest`, the
/// digest of the change now at it, read with the page, so the reader's
/// lineage fences the page as it fences a change page.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_page(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    lane_id: &str,
    before_ordinal: u64,
    limit: usize,
    expected_sync_sequence: u64,
    anchor_sequence: u64,
    max_projection_bytes: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    let Some((revision, _)) =
        crate::conversation_header::sync_header(database, transaction, conversation_id)?
    else {
        return Ok(None);
    };
    let head = sync_head(database, transaction, conversation_id)?;
    if head != expected_sync_sequence {
        return encode_response(&json!({"stale": true, "syncSequence": head})).map(Some);
    }
    let total = lane_total(database, transaction, conversation_id, lane_id)?;
    let (turns, has_more) = lane_tail_before(
        database,
        transaction,
        conversation_id,
        lane_id,
        before_ordinal,
        limit,
        max_projection_bytes,
        deadline_elapsed,
    )?;
    let next_before_ordinal = turns
        .first()
        .and_then(|turn| turn.get("ordinal"))
        .cloned()
        .unwrap_or(Value::Null);
    let attempts = attempts_for_turns(database, transaction, &turns, deadline_elapsed)?;
    let mut response = json!({
        "conversationId": conversation_id,
        "conversationRevision": revision,
        "syncSequence": head,
        "laneId": lane_id,
        "beforeOrdinal": before_ordinal,
        "nextBeforeOrdinal": next_before_ordinal,
        "hasMore": has_more,
        "totalTurns": total,
        "turns": turns,
        "attempts": attempts
    });
    insert_sync_lineage(
        &mut response,
        database,
        transaction,
        conversation_id,
        head,
        None,
    )?;
    if anchor_sequence > 0 {
        response[crate::generated_storage_v2::CONVERSATION_SYNC_ANCHOR_DIGEST_FIELD] =
            if anchor_sequence == head {
                response[crate::generated_storage_v2::CONVERSATION_SYNC_HEAD_DIGEST_FIELD].clone()
            } else {
                sync_change_digest_at(database, transaction, conversation_id, anchor_sequence)?
            };
    }
    encode_response(&response).map(Some)
}

#[cfg(test)]
pub(crate) fn sync_changes(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    after: u64,
    limit: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    sync_change_page(
        database,
        transaction,
        conversation_id,
        after,
        limit,
        None,
        deadline_elapsed,
    )
}

/// One contiguous ordered change page after `after`: at most `limit` changes
/// and, with `max_bytes`, at most that many bytes of changes. A change's bytes
/// are its compact JSON encoding (the materialized document the response
/// carries); one larger change is admitted alone so the page progresses, and
/// the response then says `maxBytesApplied`. A settled `turn.upsert` carries
/// its whole TurnRecord, so a row-limited page could reach hundreds of MB.
pub(crate) fn sync_change_page(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    after: u64,
    limit: usize,
    max_bytes: Option<usize>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    if crate::conversation_header::sync_header(database, transaction, conversation_id)?.is_none() {
        return Ok(None);
    }
    let head = sync_head(database, transaction, conversation_id)?;
    if after > head {
        let mut response = json!({
            "head": head, "events": [], "resetRequired": true, "resetReason": "cursor_invalid"
        });
        insert_sync_lineage(
            &mut response,
            database,
            transaction,
            conversation_id,
            head,
            None,
        )?;
        return encode_response(&response).map(Some);
    }
    let mut prefix = conversation_prefix(conversation_id)?;
    prefix.extend_from_slice(&after.saturating_add(1).to_be_bytes());
    let start = entity_key(transaction, CONVERSATION_SYNC_EVENT_NAMESPACE, &prefix)?;
    let (_, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        CONVERSATION_SYNC_EVENT_NAMESPACE,
        &conversation_prefix(conversation_id)?,
    )?;
    let mut events = Vec::with_capacity(limit.min(INDEX_PAGE_ROWS));
    let mut digests = Vec::with_capacity(limit.min(INDEX_PAGE_ROWS));
    let mut page_bytes = 0_usize;
    let mut cursor = start;
    'pages: while events.len() < limit {
        let page_limit = (limit - events.len()).min(INDEX_PAGE_ROWS);
        let rows = database.entity_scan(transaction, &cursor, &end, page_limit)?;
        let Some((last_key, _)) = rows.last() else {
            break;
        };
        let row_count = rows.len();
        let continuation = after_key(last_key, transaction, CONVERSATION_SYNC_EVENT_NAMESPACE)?;
        for (key, stored) in rows {
            // Same mid-loop deadline contract as `events_list`: replaying a
            // long imported history materializes one payload document per
            // event behind the single authority mutex, so on a network mount
            // one unbounded replay starves every other request past its
            // deadline (2026-09-18 incident). A deadline-truncated page keeps
            // `hasMore` honest through `last < head` below and lets the caller
            // resume from the last delivered sequence; zero events is only
            // answered as `deadline_elapsed`, never as a silent caught-up page.
            if deadline_elapsed() {
                if events.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "conversation sync changes deadline elapsed",
                    ));
                }
                break 'pages;
            }
            let digest = sync_change_digest(database, transaction, &stored)?;
            let (_, value) = sync_attempt_reference::materialize(
                database,
                transaction,
                &key,
                &stored,
                usize::MAX,
                true,
            )?;
            let mut event = serde_json::from_slice::<Value>(&value)
                .map_err(|_| invalid_data("conversation sync event is malformed"))?;
            // Row limits, the caller's deadline and its byte bound provide
            // resumable pages. storage.v2 chunks the complete response; no
            // event inherits a legacy document byte quota or is truncated.
            if let Some(max_bytes) = max_bytes {
                // The contract measures a change as this response encodes it
                // (encode_response), never its stored spelling.
                let (counted, size) =
                    crate::response_json::normalize_value_with_size(event, usize::MAX)
                        .map_err(|_| invalid_data("conversation sync event is malformed"))?;
                event = counted;
                if !events.is_empty() && page_bytes.saturating_add(size) > max_bytes {
                    break 'pages;
                }
                page_bytes = page_bytes.saturating_add(size);
            }
            events.push(event);
            digests.push(digest);
        }
        if row_count < page_limit {
            break;
        }
        cursor = continuation;
    }
    let contiguous = events.iter().enumerate().all(|(index, event)| {
        event.get("syncSeq").and_then(Value::as_u64) == Some(after + index as u64 + 1)
    });
    if head > after && (events.is_empty() || !contiguous) {
        let mut response = json!({
            "head": head, "events": [], "resetRequired": true, "resetReason": "cursor_expired"
        });
        insert_sync_lineage(
            &mut response,
            database,
            transaction,
            conversation_id,
            head,
            None,
        )?;
        return encode_response(&response).map(Some);
    }
    let last = events
        .last()
        .and_then(|event| event.get("syncSeq"))
        .and_then(Value::as_u64)
        .unwrap_or(after);
    let anchor_digest = sync_change_digest_at(database, transaction, conversation_id, after)?;
    let head_digest = if after == head {
        anchor_digest.as_str().map(str::to_owned)
    } else if last == head {
        digests.last().cloned()
    } else {
        None
    };
    let mut response = json!({
        "head": head,
        "events": events,
        "resetRequired": false,
        "hasMore": last < head
    });
    insert_sync_lineage(
        &mut response,
        database,
        transaction,
        conversation_id,
        head,
        head_digest,
    )?;
    response[crate::generated_storage_v2::CONVERSATION_SYNC_CHANGE_DIGESTS_FIELD] = json!(digests);
    if after > 0 {
        response[crate::generated_storage_v2::CONVERSATION_SYNC_ANCHOR_DIGEST_FIELD] =
            anchor_digest;
    }
    if max_bytes.is_some() {
        // Readers detect an engine that predates the bound by its absence.
        response["maxBytesApplied"] = Value::Bool(true);
    }
    encode_response_raw(&response).map(Some)
}

pub(crate) fn revision(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
) -> io::Result<Vec<u8>> {
    encode_response(&Value::from(crate::conversation_header::revision(
        database,
        transaction,
        conversation_id,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::AppendSettledRequest;

    fn seed_settled(
        database: &mut AuthorityDatabase,
        conversation_id: &str,
        count: u64,
        pad: usize,
    ) {
        let body_pad = "x".repeat(pad);
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        for index in 0..count {
            crate::turn::append_settled(
                database,
                &mut tx,
                &AppendSettledRequest {
                    conversation_id: conversation_id.to_owned(),
                    actor: if index % 2 == 0 {
                        "human".to_owned()
                    } else {
                        "assistant".to_owned()
                    },
                    status: "completed".to_owned(),
                    projection_json: serde_json::to_vec(
                        &json!({"content": format!("msg-{index}-{body_pad}")}),
                    )
                    .unwrap(),
                    projection_timestamp: None,
                    settlement_json: b"{}".to_vec(),
                    lane_id: "main".to_owned(),
                    command_id: format!("{conversation_id}-cmd-{index}"),
                    kind: "ingested".to_owned(),
                    run_id: String::new(),
                    turn_id: format!("{conversation_id}-turn-{index}"),
                    attempt_id: None,
                    created_at_ms: 1_000 + index,
                    committed_at_ms: 1_000 + index,
                    defaults: crate::conversation_header::TurnDefaults {
                        allow_create: index == 0,
                        title: conversation_id.to_owned(),
                        settings_json: b"{}".to_vec(),
                        created_at_ms: 1_000,
                    },
                },
            )
            .unwrap();
        }
        database.commit(tx).unwrap();
    }

    fn seal_prefix(
        database: &mut AuthorityDatabase,
        conversation_id: &str,
        lane_count: u64,
        seal: u64,
    ) {
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        let epoch = crate::conversation_header::execution_epoch(database, &mut tx, conversation_id)
            .unwrap();
        let pending =
            materialize_lane_range(database, &mut tx, conversation_id, 0, seal, epoch).unwrap();
        crate::transcript_archive::maybe_seal(
            database,
            &mut tx,
            conversation_id,
            lane_count,
            pending,
            2_000,
        )
        .unwrap();
        database.commit(tx).unwrap();
    }

    #[test]
    fn legacy_messages_full_slices_before_byte_bound_on_sealed_and_unsealed_lanes() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();

        // Sealed prefix (3) + unsealed tail (1), total exceeds `small_bound`, 1 message fits.
        seed_settled(&mut db, "sealed-over", 4, 400);
        seal_prefix(&mut db, "sealed-over", 4, 3);
        let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let (all, _, _, _) = legacy_messages_full_bounded(
            &db,
            &mut tx,
            "sealed-over",
            0,
            None,
            usize::MAX,
            &mut || false,
        )
        .unwrap();
        let one_len = json_encoded_len(&all[1..2]).unwrap();
        let all_len = json_encoded_len(&all).unwrap();
        let small_bound = one_len + 16;
        assert!(small_bound < all_len);

        // Explicit unwindowed `window == 0` refuses when total exceeds the bound.
        let err = legacy_messages_full_bounded(
            &db,
            &mut tx,
            "sealed-over",
            0,
            None,
            small_bound,
            &mut || false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("bounded streamed payload"),
            "{err}"
        );

        // Window of 1 inside the sealed prefix succeeds and returns only `[1, 2)`.
        let (msgs, total, start, end) = legacy_messages_full_bounded(
            &db,
            &mut tx,
            "sealed-over",
            1,
            Some(2),
            small_bound,
            &mut || false,
        )
        .unwrap();
        assert_eq!((total, start, end, msgs.len()), (4, 1, 2, 1));
        assert!(msgs[0]["content"].as_str().unwrap().starts_with("msg-1-"));

        // A single-message slice that itself exceeds the bound is still refused.
        let too_tight =
            legacy_messages_full_bounded(&db, &mut tx, "sealed-over", 1, Some(2), 16, &mut || {
                false
            })
            .unwrap_err();
        assert!(
            too_tight.to_string().contains("bounded streamed payload"),
            "{too_tight}"
        );

        // Unsealed lane fallback (no archive): `window == 0` refuses, `window == 1` succeeds.
        seed_settled(&mut db, "lane-over", 4, 400);
        let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let raw_turns = list_values_until_bounded(
            &db,
            &mut tx,
            "lane-over",
            Some("main"),
            usize::MAX,
            &mut || false,
        )
        .unwrap();
        let one_turn_bound = json_encoded_len(&raw_turns[1]).unwrap() + 16;
        assert!(one_turn_bound < json_encoded_len(&raw_turns).unwrap());

        let err = legacy_messages_full_bounded(
            &db,
            &mut tx,
            "lane-over",
            0,
            None,
            one_turn_bound,
            &mut || false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("bounded streamed payload"),
            "{err}"
        );

        let (tail_msgs, total, start, end) = legacy_messages_full_bounded(
            &db,
            &mut tx,
            "lane-over",
            1,
            None,
            one_turn_bound,
            &mut || false,
        )
        .unwrap();
        assert_eq!((total, start, end, tail_msgs.len()), (4, 3, 4, 1));
        assert!(tail_msgs[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("msg-3-"));

        let (mid_msgs, total, start, end) = legacy_messages_full_bounded(
            &db,
            &mut tx,
            "lane-over",
            1,
            Some(2),
            one_turn_bound,
            &mut || false,
        )
        .unwrap();
        assert_eq!((total, start, end, mid_msgs.len()), (4, 1, 2, 1));
        assert!(mid_msgs[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("msg-1-"));

        let (empty_msgs, total, start, end) =
            legacy_messages_full_bounded(&db, &mut tx, "lane-over", 1, Some(0), 16, &mut || false)
                .unwrap();
        assert_eq!((total, start, end, empty_msgs.len()), (4, 0, 0, 0));

        let too_tight =
            legacy_messages_full_bounded(&db, &mut tx, "lane-over", 1, None, 16, &mut || false)
                .unwrap_err();
        assert!(
            too_tight.to_string().contains("bounded streamed payload"),
            "{too_tight}"
        );
    }

    #[test]
    fn legacy_messages_archive_fast_path_hits_with_unsealed_tail_and_checks_bound() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        seed_settled(&mut db, "partial-seal", 5, 32);
        seal_prefix(&mut db, "partial-seal", 5, 3);

        let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let served_before = crate::transcript_archive::stats().served;
        let (msgs, total, start, end) = legacy_messages_bounded(
            &db,
            &mut tx,
            "partial-seal",
            2,
            Some(3),
            crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES,
            &mut || false,
        )
        .unwrap();
        assert!(
            crate::transcript_archive::stats().served > served_before,
            "expected read_window archive hit for [1, 3) when sealed=3, lane=5"
        );
        assert_eq!((total, start, end, msgs.len()), (5, 1, 3, 2));
        assert!(msgs[0]["content"].as_str().unwrap().starts_with("msg-1-"));
        assert!(msgs[1]["content"].as_str().unwrap().starts_with("msg-2-"));

        // Archive fast path still enforces `max_response_bytes` on the returned slice.
        let refused =
            legacy_messages_bounded(&db, &mut tx, "partial-seal", 2, Some(3), 16, &mut || false)
                .unwrap_err();
        assert!(
            refused.to_string().contains("bounded streamed payload"),
            "{refused}"
        );

        // Tail and straddling windows stay exact and never clamp to `sealed_messages`.
        let (tail, total, start, end) = legacy_messages_bounded(
            &db,
            &mut tx,
            "partial-seal",
            2,
            None,
            crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES,
            &mut || false,
        )
        .unwrap();
        assert_eq!((total, start, end, tail.len()), (5, 3, 5, 2));
        assert!(tail[0]["content"].as_str().unwrap().starts_with("msg-3-"));

        let (straddle, total, start, end) = legacy_messages_bounded(
            &db,
            &mut tx,
            "partial-seal",
            2,
            Some(4),
            crate::generated_tofudb_ir::MAX_TURN_RESPONSE_BYTES,
            &mut || false,
        )
        .unwrap();
        assert_eq!((total, start, end, straddle.len()), (5, 2, 4, 2));
        assert!(straddle[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("msg-2-"));
        assert!(straddle[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("msg-3-"));
    }
}
