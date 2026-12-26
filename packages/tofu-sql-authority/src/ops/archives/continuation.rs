//! `operations_pkg/_model_continuation`: durable derived model context
//! over `storage_records` (single authority owner across `archives`,
//! `conversations`, and `turns`).
//!
//! Format v2 (WRITE-AMP R5): splits live continuations into an immutable base
//! document (`model.continuation.v1`), a tiny mutable head overlay
//! (`model.continuation.v1.head`), and per-append message delta rows
//! (`model.continuation.v1.delta`). Pure tail appends write only the new delta
//! slice and tiny head instead of rewriting up to 8 MiB of JSON per turn,
//! while legacy v1 rows remain transparently readable and upgrade on advance.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::codec;
use crate::error::{fail, internal, OpResult};
use crate::json;
use crate::ops::conversations::continuation_prefix;
use crate::ops::conversations::support::{load, now_ms, py_int, turn_public};
use crate::params;
use crate::payload::{get, integer, required_text, Payload};
use crate::session::{Session, SqlValue};

pub(crate) const NAMESPACE: &str = "model.continuation.v1";
pub(crate) const HEAD_NAMESPACE: &str = "model.continuation.v1.head";
pub(crate) const DELTA_NAMESPACE: &str = "model.continuation.v1.delta";
const MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
const MAX_MESSAGES: usize = 16384;
const MAX_TURN_WITNESSES: usize = 4096;
const MAX_JSON_SAFE_INTEGER: i64 = (1 << 53) - 1;
const DISPLAY_ONLY_FIELDS: &[&str] = &[
    "timingTrace",
    "translation",
    "apiRounds",
    "usage",
    "cost",
    "lastRoundUsage",
    "activityTimeline",
    "modifiedFiles",
    "modifiedFileList",
    "fileChanges",
    "provenance",
    "translatedContent",
    "_showingTranslation",
    "_translateDone",
    "_translateFailed",
    "_translateModel",
];
const ROUND_DISPLAY_ONLY_FIELDS: &[&str] = &["_swarmSnapshot", "_swarm", "timingTrace", "translation", "usage"];
const SEGMENT_DISPLAY_ONLY_FIELDS: &[&str] = &["translatedText"];
const TRANSLATED_SEGMENT_TYPES: &[&str] = &["text", "thinking"];

/// Python `json.JSONEncoder(ensure_ascii=False, separators=(',', ':'))`.
fn python_json(value: &Value, sort_keys: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => {
            if number.is_f64() {
                out.push_str(&json::python_float_repr(number.as_f64().unwrap_or(0.0)));
            } else {
                out.push_str(&number.to_string());
            }
        }
        Value::String(text) => out.push_str(&serde_json::to_string(text).expect("string encoding")),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                python_json(item, sort_keys, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if sort_keys {
                entries.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
            }
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("key encoding"));
                out.push(':');
                python_json(item, sort_keys, out);
            }
            out.push('}');
        }
    }
}

fn encode_python_json_array(items: &[Value]) -> String {
    let mut out = String::from("[");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        python_json(item, false, &mut out);
    }
    out.push(']');
    out
}

fn is_lower_hex_64(value: &Value) -> bool {
    matches!(value, Value::String(text) if text.len() == 64 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
}

/// Validates projection structure without re-encoding up to 8 MiB of JSON.
pub(crate) fn validate_projection_structure(projection: &Value) -> bool {
    let Value::Object(map) = projection else { return false };
    let witnesses_allowed = if map.contains_key("historyProof") { 1 } else { MAX_TURN_WITNESSES };
    let Some(Value::Array(messages)) = map.get("messages") else { return false };
    if messages.is_empty() || messages.len() > MAX_MESSAGES || !messages.iter().all(Value::is_object) {
        return false;
    }
    if messages.last().and_then(|message| message.get("role")) != Some(&Value::String("assistant".into())) {
        return false;
    }
    let Some(Value::Array(turns)) = map.get("turns") else { return false };
    if turns.is_empty() || turns.len() > witnesses_allowed {
        return false;
    }
    if let Some(proof) = map.get("historyProof") {
        let Value::Object(proof) = proof else { return false };
        let keys_ok = proof.len() == 3 && ["version", "count", "digest"].iter().all(|key| proof.contains_key(*key));
        let version_ok = matches!(json::as_strict_int(&proof["version"]), Some(1 | 2)) && keys_ok;
        if !keys_ok
            || !version_ok
            || !json::as_strict_int(&proof["count"]).is_some_and(|count| (0..=MAX_JSON_SAFE_INTEGER).contains(&count))
            || !is_lower_hex_64(&proof["digest"])
        {
            return false;
        }
    }
    for witness in turns {
        let Value::Array(pair) = witness else { return false };
        if pair.len() != 2 {
            return false;
        }
        let Value::String(turn_id) = &pair[0] else { return false };
        if turn_id.is_empty() || turn_id.chars().count() > 256 || !is_lower_hex_64(&pair[1]) {
            return false;
        }
    }
    true
}

/// `encode_projection(projection)`: bounded JSON text or `None`.
pub fn encode_projection(projection: &Value) -> Option<String> {
    if !validate_projection_structure(projection) {
        return None;
    }
    let mut encoded = String::new();
    python_json(projection, false, &mut encoded);
    if encoded.len() > MAX_ENTRY_BYTES {
        return None;
    }
    Some(encoded)
}

fn messages_chain_digest(seed: &[u8; 32], messages: &[Value]) -> [u8; 32] {
    let mut state = *seed;
    let mut scratch = String::new();
    for msg in messages {
        scratch.clear();
        python_json(msg, true, &mut scratch);
        let mut hasher = Sha256::new();
        hasher.update(state);
        hasher.update((scratch.len() as u64).to_le_bytes());
        hasher.update(scratch.as_bytes());
        state.copy_from_slice(&hasher.finalize());
    }
    state
}

fn hex_decode_32(hex_str: &str) -> Option<[u8; 32]> {
    let bytes = hex::decode(hex_str).ok()?;
    bytes.try_into().ok()
}

pub(crate) fn continuation_record_key(user_id: i64, conversation_id: &str, lane_id: &str) -> String {
    continuation_prefix(user_id, conversation_id) + &hex::encode(Sha256::digest(lane_id.as_bytes()))
}

fn delta_record_key(key: &str, base_id: i64, seq: i64) -> String {
    format!("{key}:{base_id:016x}:{seq:016x}")
}

fn range_upper_bound(colon_terminated_prefix: &str) -> String {
    let mut upper = colon_terminated_prefix.to_owned();
    if upper.ends_with(':') {
        upper.pop();
        upper.push(';');
    } else {
        upper.push(';');
    }
    upper
}

/// Remove all base, head, and delta continuation rows for one conversation.
pub(crate) fn delete_conversation_continuations(
    session: &Session<'_>,
    conversation_id: &str,
    user_id: i64,
) -> OpResult<()> {
    let lower = continuation_prefix(user_id, conversation_id);
    let upper = range_upper_bound(&lower);
    session.execute(
        "DELETE FROM storage_records WHERE namespace IN (?,?,?) AND record_key>=? AND record_key<?",
        &params![NAMESPACE, HEAD_NAMESPACE, DELTA_NAMESPACE, lower, upper],
    )?;
    Ok(())
}

fn delete_key_deltas(session: &Session<'_>, key: &str) -> OpResult<()> {
    let lower = format!("{key}:");
    let upper = format!("{key};");
    session.execute(
        "DELETE FROM storage_records WHERE namespace=? AND record_key>=? AND record_key<?",
        &params![DELTA_NAMESPACE, lower, upper],
    )?;
    Ok(())
}

fn model_round(round_entry: &Value) -> Value {
    match round_entry {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !ROUND_DISPLAY_ONLY_FIELDS.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `model_projection_for_context(projection)`.
fn model_projection_for_context(projection: &serde_json::Map<String, Value>) -> Value {
    let mut result: serde_json::Map<String, Value> = projection
        .iter()
        .filter(|(key, _)| !DISPLAY_ONLY_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(Value::Array(rounds)) = result.get("toolRounds") {
        let rounds = rounds.iter().map(model_round).collect();
        result.insert("toolRounds".into(), Value::Array(rounds));
    }
    if let Some(Value::Array(segments)) = result.get("segments") {
        let mut projected_segments = Vec::with_capacity(segments.len());
        for segment in segments {
            let Value::Object(segment) = segment else {
                projected_segments.push(segment.clone());
                continue;
            };
            let translated = matches!(segment.get("type"), Some(Value::String(kind)) if TRANSLATED_SEGMENT_TYPES.contains(&kind.as_str()));
            let mut projected: serde_json::Map<String, Value> = segment
                .iter()
                .filter(|(key, _)| !(translated && SEGMENT_DISPLAY_ONLY_FIELDS.contains(&key.as_str())))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if let Some(round) = projected.get("_round") {
                let round = model_round(round);
                projected.insert("_round".into(), round);
            }
            projected_segments.push(Value::Object(projected));
        }
        result.insert("segments".into(), Value::Array(projected_segments));
    }
    Value::Object(result)
}

/// `settled_witness(row)` for one public turn.
pub(crate) fn settled_witness(row: &serde_json::Map<String, Value>) -> OpResult<Value> {
    let mut source = serde_json::Map::new();
    for key in ["actor", "laneId", "parentTurnId", "status", "currentAttemptId"] {
        source.insert(key.into(), row.get(key).cloned().unwrap_or(Value::Null));
    }
    if row.contains_key("modelContextRevision") || row.contains_key("projectionRevision") {
        let revision = match row.get("modelContextRevision") {
            Some(value) => value.clone(),
            None => Value::from(row.get("projectionRevision").and_then(Value::as_i64).unwrap_or(0)),
        };
        source.insert("modelContextRevision".into(), revision);
    }
    let projection = match row.get("projection") {
        Some(Value::Object(map)) => map.clone(),
        Some(value) if json::truthy(value) => return internal("projection.items() of a non-mapping"),
        _ => serde_json::Map::new(),
    };
    source.insert("projection".into(), model_projection_for_context(&projection));
    let mut encoded = String::new();
    python_json(&Value::Object(source), true, &mut encoded);
    let Some(turn_id) = row.get("turnId") else { return internal("KeyError: turnId") };
    Ok(Value::Array(vec![turn_id.clone(), Value::String(hex::encode(Sha256::digest(encoded.as_bytes())))]))
}

struct SegmentedHead {
    base_id: i64,
    message_count: usize,
    messages_digest: [u8; 32],
    messages_json_bytes: usize,
    delta_seq: i64,
    meta: Map<String, Value>,
}

fn parse_segmented_head(raw: &SqlValue) -> OpResult<Option<SegmentedHead>> {
    let decoded = load(raw)?;
    let Value::Object(obj) = decoded else { return Ok(None) };
    if json::as_strict_int(obj.get("format").unwrap_or(&Value::Null)) != Some(2) {
        return Ok(None);
    }
    let Some(base_id) = json::as_strict_int(obj.get("baseId").unwrap_or(&Value::Null)).filter(|v| *v >= 1) else {
        return Ok(None);
    };
    let Some(message_count) = json::as_strict_int(obj.get("messageCount").unwrap_or(&Value::Null))
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v > 0 && *v <= MAX_MESSAGES)
    else {
        return Ok(None);
    };
    let Some(messages_digest) = obj.get("messagesDigest").and_then(Value::as_str).and_then(hex_decode_32) else {
        return Ok(None);
    };
    let Some(messages_json_bytes) =
        json::as_strict_int(obj.get("messagesJsonBytes").unwrap_or(&Value::Null)).and_then(|v| usize::try_from(v).ok())
    else {
        return Ok(None);
    };
    let Some(delta_seq) = json::as_strict_int(obj.get("deltaSeq").unwrap_or(&Value::Null)).filter(|v| *v >= 0) else {
        return Ok(None);
    };
    let Some(Value::Object(meta)) = obj.get("meta") else { return Ok(None) };
    Ok(Some(SegmentedHead {
        base_id,
        message_count,
        messages_digest,
        messages_json_bytes,
        delta_seq,
        meta: meta.clone(),
    }))
}

fn encode_segmented_head(
    base_id: i64,
    message_count: usize,
    messages_digest: &[u8; 32],
    messages_json_bytes: usize,
    delta_seq: i64,
    meta: &Map<String, Value>,
) -> String {
    let mut head = Map::new();
    head.insert("format".into(), Value::from(2_i64));
    head.insert("baseId".into(), Value::from(base_id));
    head.insert("messageCount".into(), Value::from(message_count as i64));
    head.insert("messagesDigest".into(), Value::String(hex::encode(messages_digest)));
    head.insert("messagesJsonBytes".into(), Value::from(messages_json_bytes as i64));
    head.insert("deltaSeq".into(), Value::from(delta_seq));
    head.insert("meta".into(), Value::Object(meta.clone()));
    let mut out = String::new();
    python_json(&Value::Object(head), false, &mut out);
    out
}

fn load_segmented_projection(session: &Session<'_>, key: &str, head: SegmentedHead) -> OpResult<Option<Value>> {
    let Some(base_row) = session.fetch_one(
        "SELECT value_json FROM storage_records WHERE namespace=? AND record_key=?",
        &params![NAMESPACE, key],
    )?
    else {
        return Ok(None);
    };
    let Value::Object(mut base_obj) = load(base_row.get("value_json"))? else { return Ok(None) };
    let Some(Value::Array(mut messages)) = base_obj.shift_remove("messages") else { return Ok(None) };
    if head.delta_seq > 0 {
        let lower = format!("{key}:{:016x}:", head.base_id);
        let upper = format!("{key}:{:016x};", head.base_id);
        let delta_rows = session.fetch_all(
            "SELECT value_json FROM storage_records WHERE namespace=? AND record_key>=? AND record_key<? ORDER BY record_key ASC",
            &params![DELTA_NAMESPACE, lower, upper],
        )?;
        if delta_rows.len() as i64 != head.delta_seq {
            return Ok(None);
        }
        for row in delta_rows {
            let Value::Array(slice) = load(row.get("value_json"))? else { return Ok(None) };
            messages.extend(slice);
            if messages.len() > MAX_MESSAGES {
                return Ok(None);
            }
        }
    }
    if messages.len() != head.message_count {
        return Ok(None);
    }
    let mut hydrated = head.meta;
    hydrated.insert("messages".into(), Value::Array(messages));
    let projection = Value::Object(hydrated);
    Ok(validate_projection_structure(&projection).then_some(projection))
}

fn read_continuation_for_key(session: &Session<'_>, key: &str, selection: bool) -> OpResult<Value> {
    if let Some(head_row) = session.fetch_one(
        "SELECT value_json,version FROM storage_records WHERE namespace=? AND record_key=?",
        &params![HEAD_NAMESPACE, key],
    )? {
        let _frontier = py_int(head_row.get("version"))?;
        let parsed = match parse_segmented_head(head_row.get("value_json")) {
            Ok(head) => head,
            Err(crate::error::Failure::Storage(ref err)) if selection && err.code == "database_integrity" => {
                return Ok(Value::Null);
            }
            Err(other) => return Err(other),
        };
        if let Some(head) = parsed {
            let hydrated = match load_segmented_projection(session, key, head) {
                Ok(value) => value,
                Err(crate::error::Failure::Storage(ref err)) if selection && err.code == "database_integrity" => {
                    return Ok(Value::Null);
                }
                Err(other) => return Err(other),
            };
            return Ok(hydrated.unwrap_or(Value::Null));
        }
        return Ok(Value::Null);
    }
    let Some(row) = session.fetch_one(
        "SELECT value_json FROM storage_records WHERE namespace=? AND record_key=?",
        &params![NAMESPACE, key],
    )?
    else {
        return Ok(Value::Null);
    };
    let projection = match load(row.get("value_json")) {
        Ok(value) => value,
        Err(crate::error::Failure::Storage(ref err)) if selection && err.code == "database_integrity" => {
            return Ok(Value::Null);
        }
        Err(other) => return Err(other),
    };
    Ok(if validate_projection_structure(&projection) { projection } else { Value::Null })
}

/// `continuation_observe(session, {...}, selection=...)` for `lane_id`.
pub(crate) fn continuation_observe_lane(
    session: &Session<'_>,
    conversation_id: &str,
    user_id: i64,
    lane_id: &str,
    selection: bool,
) -> OpResult<(bool, Value)> {
    let owned = session
        .fetch_one(
            "SELECT 1 AS present FROM storage_conversations WHERE id=? AND user_id=?",
            &params![conversation_id, user_id],
        )?
        .is_some();
    if !owned {
        return Ok((false, Value::Null));
    }
    let key = continuation_record_key(user_id, conversation_id, lane_id);
    Ok((true, read_continuation_for_key(session, &key, selection)?))
}

/// `_identity(session, payload, lock=)`.
fn identity(session: &Session<'_>, payload: &Payload, lock: bool) -> OpResult<(i64, String, String, String, bool)> {
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let conversation_id = required_text(payload, "conversation_id", 256)?;
    let lane_id = required_text(payload, "lane_id", 256)?;
    if lock {
        session.lock_key("conversation", &format!("{user_id}:{conversation_id}"))?;
        session.lock_key("turn_conversation", &format!("{user_id}:{conversation_id}"))?;
    }
    let owned = session.fetch_one(
        "SELECT 1 AS present FROM storage_conversations WHERE id=? AND user_id=?",
        &params![conversation_id.as_str(), user_id],
    )?;
    let key = continuation_record_key(user_id, &conversation_id, &lane_id);
    Ok((user_id, conversation_id, lane_id, key, owned.is_some()))
}

pub fn continuation_get(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let (_, _, _, key, owned) = identity(session, payload, false)?;
    if !owned {
        return Ok(Value::Null);
    }
    read_continuation_for_key(session, &key, false)
}

/// Shared continuation write boundary used by both `model_continuation.put`
/// and terminal turn settlement (`ops::turns::events::settle_continuation`).
pub(crate) fn continuation_put_for_lane(
    session: &Session<'_>,
    user_id: i64,
    conversation_id: &str,
    lane_id: &str,
    key: &str,
    projection: &Value,
    lock_turn_attempt: bool,
) -> OpResult<bool> {
    if !validate_projection_structure(projection) {
        return Ok(false);
    }
    let Value::Object(proj_map) = projection else { return Ok(false) };
    let Some(Value::Array(next_messages)) = proj_map.get("messages") else { return Ok(false) };
    let witness =
        proj_map.get("turns").and_then(Value::as_array).and_then(|turns| turns.last()).cloned().unwrap_or(Value::Null);
    let witness_turn = witness[0].as_str().unwrap_or_default().to_owned();
    if lock_turn_attempt {
        session.lock_key("turn_attempt", &witness_turn)?;
    }
    let row = session.fetch_one(
        "SELECT * FROM storage_conversation_turns WHERE conversation_id=? \
         AND user_id=? AND lane_id=? AND turn_id=?",
        &params![conversation_id, user_id, lane_id, witness_turn.as_str()],
    )?;
    let Some(row) = row else { return Ok(false) };
    if !matches!(row.get("status"), SqlValue::Text(status) if status == "completed" || status == "truncated") {
        return Ok(false);
    }
    if !codec::py_eq(&settled_witness(&turn_public(session, &row)?)?, &witness) {
        return Ok(false);
    }
    let frontier = py_int(row.get("ordinal"))? + 1;
    let now = now_ms();

    let mut next_meta = Map::with_capacity(proj_map.len().saturating_sub(1));
    for (k, v) in proj_map {
        if k != "messages" {
            next_meta.insert(k.clone(), v.clone());
        }
    }

    // Fast path: check tiny v2 head overlay first (0 multi-MB base reads/writes).
    if let Some(head_row) = session.fetch_one(
        "SELECT value_json,version FROM storage_records WHERE namespace=? AND record_key=?",
        &params![HEAD_NAMESPACE, key],
    )? {
        let actual = py_int(head_row.get("version"))?;
        if frontier < actual {
            return Ok(false);
        }
        if let Some(head) = parse_segmented_head(head_row.get("value_json"))? {
            if frontier == actual {
                let same = next_messages.len() == head.message_count
                    && codec::py_eq_obj(&head.meta, &next_meta)
                    && messages_chain_digest(&[0u8; 32], next_messages) == head.messages_digest;
                return Ok(same);
            }
            // Check pure tail append against previous prefix digest.
            if next_messages.len() >= head.message_count
                && messages_chain_digest(&[0u8; 32], &next_messages[..head.message_count]) == head.messages_digest
            {
                let delta_slice = &next_messages[head.message_count..];
                let delta_json =
                    if delta_slice.is_empty() { String::new() } else { encode_python_json_array(delta_slice) };
                let new_messages_json_bytes = if delta_slice.is_empty() {
                    head.messages_json_bytes
                } else {
                    head.messages_json_bytes + 1 + delta_json.len().saturating_sub(2)
                };
                let mut meta_encoded = String::new();
                python_json(&Value::Object(next_meta.clone()), false, &mut meta_encoded);
                // Total encoded projection: `{<meta_inner>,"messages":[<messages_inner>]}`.
                let total_encoded_bytes = meta_encoded.len() + 14 + new_messages_json_bytes;
                if total_encoded_bytes > MAX_ENTRY_BYTES {
                    return Ok(false);
                }
                let new_digest = messages_chain_digest(&head.messages_digest, delta_slice);
                let new_delta_seq = if delta_slice.is_empty() {
                    head.delta_seq
                } else {
                    let seq = head.delta_seq + 1;
                    let d_key = delta_record_key(key, head.base_id, seq);
                    session.execute(
                        "INSERT INTO storage_records(namespace,record_key,value_json,version,updated_at_ms) \
                         VALUES (?,?,?,?,?)",
                        &params![DELTA_NAMESPACE, d_key, delta_json, seq, now],
                    )?;
                    seq
                };
                let next_head_json = encode_segmented_head(
                    head.base_id,
                    next_messages.len(),
                    &new_digest,
                    new_messages_json_bytes,
                    new_delta_seq,
                    &next_meta,
                );
                let changed = session.execute(
                    "UPDATE storage_records SET value_json=?,version=?,updated_at_ms=? \
                     WHERE namespace=? AND record_key=? AND version=?",
                    &params![next_head_json, frontier, now, HEAD_NAMESPACE, key, actual],
                )?;
                return Ok(changed == 1);
            }

            // Prefix changed (compaction/rewrite): write a fresh v2 base and clear old deltas.
            let Some(encoded_base) = encode_projection(projection) else { return Ok(false) };
            let new_base_id = head.base_id + 1;
            let new_digest = messages_chain_digest(&[0u8; 32], next_messages);
            let messages_json_bytes = encode_python_json_array(next_messages).len().saturating_sub(2);
            let next_head_json = encode_segmented_head(
                new_base_id,
                next_messages.len(),
                &new_digest,
                messages_json_bytes,
                0,
                &next_meta,
            );
            delete_key_deltas(session, key)?;
            let updated_base = session.execute(
                "UPDATE storage_records SET value_json=?,version=?,updated_at_ms=? \
                 WHERE namespace=? AND record_key=?",
                &params![encoded_base.as_str(), frontier, now, NAMESPACE, key],
            )?;
            if updated_base == 0 {
                session.execute(
                    "INSERT INTO storage_records(namespace,record_key,value_json,version,updated_at_ms) \
                     VALUES (?,?,?,?,?)",
                    &params![NAMESPACE, key, encoded_base, frontier, now],
                )?;
            }
            let changed = session.execute(
                "UPDATE storage_records SET value_json=?,version=?,updated_at_ms=? \
                 WHERE namespace=? AND record_key=? AND version=?",
                &params![next_head_json, frontier, now, HEAD_NAMESPACE, key, actual],
            )?;
            return Ok(changed == 1);
        }
        return fail("database_integrity", "Model continuation head is malformed");
    }

    // Legacy v1 row or brand-new lane.
    let current = session.fetch_one(
        "SELECT value_json,version FROM storage_records WHERE namespace=? AND record_key=?",
        &params![NAMESPACE, key],
    )?;
    if let Some(current) = current {
        let actual = py_int(current.get("version"))?;
        if frontier < actual {
            return Ok(false);
        }
        if frontier == actual {
            return Ok(codec::py_eq(&load(current.get("value_json"))?, projection));
        }
        let Some(encoded) = encode_projection(projection) else { return Ok(false) };
        let changed = session.execute(
            "UPDATE storage_records SET value_json=?,version=?,updated_at_ms=? \
             WHERE namespace=? AND record_key=? AND version=?",
            &params![encoded, frontier, now, NAMESPACE, key, actual],
        )?;
        if changed != 1 {
            return Ok(false);
        }
        let digest = messages_chain_digest(&[0u8; 32], next_messages);
        let messages_json_bytes = encode_python_json_array(next_messages).len().saturating_sub(2);
        let head_json = encode_segmented_head(1, next_messages.len(), &digest, messages_json_bytes, 0, &next_meta);
        session.execute(
            "INSERT INTO storage_records(namespace,record_key,value_json,version,updated_at_ms) \
             VALUES (?,?,?,?,?)",
            &params![HEAD_NAMESPACE, key, head_json, frontier, now],
        )?;
        return Ok(true);
    }

    let Some(encoded) = encode_projection(projection) else { return Ok(false) };
    let digest = messages_chain_digest(&[0u8; 32], next_messages);
    let messages_json_bytes = encode_python_json_array(next_messages).len().saturating_sub(2);
    let head_json = encode_segmented_head(1, next_messages.len(), &digest, messages_json_bytes, 0, &next_meta);
    session.execute(
        "INSERT INTO storage_records(namespace,record_key,value_json,version,updated_at_ms) \
         VALUES (?,?,?,?,?)",
        &params![NAMESPACE, key, encoded, frontier, now],
    )?;
    session.execute(
        "INSERT INTO storage_records(namespace,record_key,value_json,version,updated_at_ms) \
         VALUES (?,?,?,?,?)",
        &params![HEAD_NAMESPACE, key, head_json, frontier, now],
    )?;
    Ok(true)
}

pub fn continuation_put(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let (user_id, conversation_id, lane_id, key, owned) = identity(session, payload, true)?;
    if !owned {
        return Ok(Value::Bool(false));
    }
    let projection = get(payload, "projection");
    Ok(Value::Bool(continuation_put_for_lane(session, user_id, &conversation_id, &lane_id, &key, projection, true)?))
}

pub fn continuation_delete(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let (_, _, _, key, owned) = identity(session, payload, true)?;
    if !owned {
        return Ok(Value::Bool(false));
    }
    let deleted_base = session
        .execute("DELETE FROM storage_records WHERE namespace=? AND record_key=?", &params![NAMESPACE, key.as_str()])?;
    let deleted_head = session.execute(
        "DELETE FROM storage_records WHERE namespace=? AND record_key=?",
        &params![HEAD_NAMESPACE, key.as_str()],
    )?;
    delete_key_deltas(session, &key)?;
    Ok(Value::Bool(deleted_base != 0 || deleted_head != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_json_text_matches_the_stdlib_encoder() {
        let mut out = String::new();
        python_json(&json!({"b": [1.0, 1e16, "é\n"], "a": null}), true, &mut out);
        assert_eq!(out, "{\"a\":null,\"b\":[1.0,1e+16,\"é\\n\"]}");
        let projection = json!({"messages": [{"role": "assistant"}], "turns": [["t", "a".repeat(64)]]});
        assert!(encode_projection(&projection).is_some());
        assert!(encode_projection(&json!({"messages": [{"role": "user"}], "turns": [["t", "a".repeat(64)]]})).is_none());
    }
}
