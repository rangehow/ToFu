use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::StorageError;
use crate::ops::conversations::legacy::decode_archived_sequence;

use super::sqlite_ops::*;

pub(super) fn canonical_message_document_digest(raw: &[u8]) -> Result<[u8; 32], ()> {
    let doc = crate::json::loads(raw).map_err(|_| ())?;
    let public = decode_archived_sequence(&doc)?;
    let canonical = crate::json::dumps_sorted(&Value::Array(public));
    Ok(Sha256::digest(&canonical).into())
}

pub(super) fn apply_legacy_translation_overlay(mut message: Value, raw_state: Option<&[u8]>) -> Result<Value, ()> {
    let Some(bytes) = raw_state else { return Ok(message) };
    let state = crate::json::loads(bytes).map_err(|_| ())?;
    let (Some(msg_obj), Some(state_obj)) = (message.as_object_mut(), state.as_object()) else {
        return Ok(message);
    };
    if state_obj.get("v").and_then(crate::json::as_strict_int) != Some(1) {
        return Ok(message);
    }
    for key in LEGACY_TRANSLATION_MESSAGE_KEYS {
        msg_obj.shift_remove(*key);
        if let Some(v) = state_obj.get(*key) {
            msg_obj.insert((*key).into(), v.clone());
        }
    }
    if let Some(Value::Array(segments)) = msg_obj.get_mut("segments") {
        for seg in segments.iter_mut() {
            if let Some(obj) = seg.as_object_mut() {
                obj.shift_remove("translatedText");
            }
        }
        if let Some(Value::Object(trans_map)) = state_obj.get("segmentTranslatedText") {
            for (raw_idx, val) in trans_map {
                if let Ok(idx) = raw_idx.parse::<usize>() {
                    if let Some(Some(obj)) = segments.get_mut(idx).map(Value::as_object_mut) {
                        obj.insert("translatedText".into(), val.clone());
                    }
                }
            }
        }
    }
    Ok(message)
}

pub(super) fn legacy_message_rows_digest(
    conn: &Connection,
    conv_id: &str,
    expected_rows: usize,
) -> Result<[u8; 32], ()> {
    let mut hasher = Sha256::new();
    hasher.update(b"[");
    let mut seen = 0usize;
    let mut stmt = conn
        .prepare("SELECT seq,CAST(meta AS BLOB),CAST(translation_state AS BLOB) FROM conversation_messages WHERE conv_id=? ORDER BY seq")
        .map_err(|_| ())?;
    let mut rows = stmt.query([conv_id]).map_err(|_| ())?;
    while let Some(row) = rows.next().map_err(|_| ())? {
        let seq: i64 = row.get(0).map_err(|_| ())?;
        if seq != seen as i64 {
            return Err(());
        }
        let meta_raw = sql_bytes(row.get_ref(1).map_err(|_| ())?).map_err(|_| ())?;
        let state_raw = match row.get_ref(2).map_err(|_| ())? {
            rusqlite::types::ValueRef::Null => None,
            other => Some(sql_bytes(other).map_err(|_| ())?),
        };
        let msg = crate::json::loads(&meta_raw).map_err(|_| ())?;
        let msg = apply_legacy_translation_overlay(msg, state_raw.as_deref())?;
        if seen > 0 {
            hasher.update(b",");
        }
        hasher.update(crate::json::dumps_sorted(&msg));
        seen += 1;
    }
    if seen != expected_rows {
        return Err(());
    }
    hasher.update(b"]");
    Ok(hasher.finalize().into())
}

pub(super) fn retire_legacy_conversation_mirrors(conn: &Connection) -> Result<Value, StorageError> {
    let existing = schema_names(conn, "table")?;
    let legacy_tables = ["conversations", "conversation_messages", "conversation_turns"];
    if !legacy_tables.iter().any(|t| existing.contains(*t)) {
        return Ok(json!({
            "mode": "not_present",
            "deleted_conversations": 0,
            "deleted_message_rows": 0,
            "missing_columns": {},
        }));
    }
    let mut msg_cols_req: Vec<&str> = vec!["conv_id"];
    msg_cols_req.extend_from_slice(LEGACY_MESSAGE_MIRROR_PAYLOAD_COLUMNS);
    let required_spec: Vec<(&str, Vec<&str>)> = vec![
        ("conversations", vec!["id", "user_id", "messages"]),
        ("conversation_messages", msg_cols_req),
        ("conversation_turns", vec!["conversation_id", "user_id"]),
        ("storage_conversations", vec!["id", "user_id", "messages_json"]),
    ];
    let mut missing = Map::new();
    for (t, cols) in required_spec {
        if !existing.contains(t) {
            let mut sorted: Vec<String> = cols.into_iter().map(Into::into).collect();
            sorted.sort();
            missing.insert(t.into(), json!(sorted));
        } else {
            let actual = table_columns(conn, t)?;
            let mut absent: Vec<String> = cols.into_iter().filter(|c| !actual.contains(*c)).map(Into::into).collect();
            absent.sort();
            if !absent.is_empty() {
                missing.insert(t.into(), json!(absent));
            }
        }
    }
    if !missing.is_empty() {
        return Ok(json!({
            "mode": "unsupported_schema",
            "deleted_conversations": 0,
            "deleted_message_rows": 0,
            "missing_columns": Value::Object(missing),
        }));
    }

    let legacy_rows: i64 = conn.query_row("SELECT count(*) FROM conversations", [], |r| r.get(0)).map_err(sq_err)?;
    let message_rows: i64 =
        conn.query_row("SELECT count(*) FROM conversation_messages", [], |r| r.get(0)).map_err(sq_err)?;
    let ambiguous_global_ids: i64 = conn
        .query_row("SELECT count(*) FROM (SELECT id FROM conversations GROUP BY id HAVING count(*)<>1)", [], |r| {
            r.get(0)
        })
        .map_err(sq_err)?;
    if ambiguous_global_ids > 0 {
        return Ok(json!({
            "mode": "ambiguous_legacy_conversation_ids",
            "initial_conversations": legacy_rows,
            "initial_message_rows": message_rows,
            "ambiguous_global_ids": ambiguous_global_ids,
            "deleted_conversations": 0,
            "deleted_message_rows": 0,
        }));
    }

    let legacy_turn_conversations: i64 = conn
        .query_row("SELECT count(DISTINCT conversation_id) FROM conversation_turns", [], |r| r.get(0))
        .map_err(sq_err)?;
    let missing_current_authority: i64 = conn
        .query_row(
            "SELECT count(*) FROM conversations AS l WHERE NOT EXISTS \
             (SELECT 1 FROM storage_conversations AS s WHERE s.id=l.id AND s.user_id=l.user_id)",
            [],
            |r| r.get(0),
        )
        .map_err(sq_err)?;
    let orphan_message_conversations: i64 = conn
        .query_row(
            "SELECT count(*) FROM (SELECT DISTINCT m.conv_id FROM conversation_messages AS m \
             WHERE NOT EXISTS (SELECT 1 FROM conversations AS l WHERE l.id=m.conv_id))",
            [],
            |r| r.get(0),
        )
        .map_err(sq_err)?;

    let mirror_expr = LEGACY_MESSAGE_MIRROR_PAYLOAD_COLUMNS
        .iter()
        .map(|c| format!("length(CAST(COALESCE(m.{},'') AS BLOB))", quote_ident(c)))
        .collect::<Vec<_>>()
        .join("+");
    let select_sql = format!(
        "SELECT l.id,l.user_id,length(CAST(l.messages AS BLOB)),length(CAST(s.messages_json AS BLOB)),\
         (SELECT count(*) FROM conversation_messages AS m WHERE m.conv_id=l.id),\
         (SELECT COALESCE(SUM({mirror_expr}),0) FROM conversation_messages AS m WHERE m.conv_id=l.id) \
         FROM conversations AS l JOIN storage_conversations AS s ON s.id=l.id AND s.user_id=l.user_id \
         WHERE (? IS NULL OR l.id>? OR (l.id=? AND l.user_id>?)) \
         AND NOT EXISTS (SELECT 1 FROM conversation_turns AS t WHERE t.conversation_id=l.id AND t.user_id=l.user_id) \
         ORDER BY l.id,l.user_id LIMIT ?"
    );

    let mut checked = 0usize;
    let mut verified = 0usize;
    let mut semantic_mismatches = 0usize;
    let mut mirror_mismatches = 0usize;
    let mut invalid_legacy = 0usize;
    let mut invalid_current = 0usize;
    let mut invalid_mirror = 0usize;
    let mut oversize_docs = 0usize;
    let mut oversize_retire = 0usize;
    let mut deleted_convs = 0usize;
    let mut deleted_msgs = 0usize;
    let mut deleted_payload = 0usize;
    let mut batches = 0usize;
    let mut max_batch_payload = 0usize;

    let mut last_id: Option<String> = None;
    let mut last_user_id = -1i64;
    loop {
        let rows: Vec<(String, i64, usize, usize, usize, usize)> = {
            let mut stmt = conn.prepare(&select_sql).map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_user_id,
                        LEGACY_CONVERSATION_MIRROR_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(5)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        let mut selected: Vec<(String, i64, usize, usize)> = Vec::new();
        let mut batch_bytes = 0usize;
        for (cid, uid, leg_b, cur_b, m_rows, m_bytes) in rows {
            let retire_b = leg_b + m_bytes;
            if !selected.is_empty() && batch_bytes + retire_b > LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES {
                break;
            }
            last_id = Some(cid.clone());
            last_user_id = uid;
            if retire_b > LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES {
                oversize_retire += 1;
                continue;
            }
            if leg_b.max(cur_b) > LEGACY_CONVERSATION_MIRROR_DOCUMENT_BYTES {
                oversize_docs += 1;
                continue;
            }
            checked += 1;
            let leg_raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages AS BLOB) FROM conversations WHERE id=? AND user_id=?",
                    params![&cid, uid],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            let Ok(leg_digest) = canonical_message_document_digest(&leg_raw) else {
                invalid_legacy += 1;
                continue;
            };
            let cur_raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages_json AS BLOB) FROM storage_conversations WHERE id=? AND user_id=?",
                    params![&cid, uid],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            let Ok(cur_digest) = canonical_message_document_digest(&cur_raw) else {
                invalid_current += 1;
                continue;
            };
            if leg_digest != cur_digest {
                semantic_mismatches += 1;
                continue;
            }
            let Ok(mir_digest) = legacy_message_rows_digest(conn, &cid, m_rows) else {
                invalid_mirror += 1;
                continue;
            };
            if mir_digest != cur_digest {
                mirror_mismatches += 1;
                continue;
            }
            selected.push((cid, uid, m_rows, retire_b));
            batch_bytes += retire_b;
            if batch_bytes >= LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        let (dc, dm) = run_write_tx(conn, |c| {
            let (mut dc, mut dm) = (0usize, 0usize);
            for (cid, uid, exp_rows, _) in &selected {
                let rm = c.execute("DELETE FROM conversation_messages WHERE conv_id=?", [cid]).map_err(sq_err)?;
                if rm != *exp_rows {
                    return Err(StorageError::new(
                        "database_conflict",
                        "legacy conversation-message delete count mismatched",
                    ));
                }
                let rc = c
                    .execute(
                        "DELETE FROM conversations WHERE id=? AND user_id=? \
                         AND NOT EXISTS (SELECT 1 FROM conversation_turns AS t WHERE t.conversation_id=? AND t.user_id=?)",
                        params![cid, uid, cid, uid],
                    )
                    .map_err(sq_err)?;
                if rc != 1 {
                    return Err(StorageError::new(
                        "database_conflict",
                        "legacy conversation mirror delete count mismatched",
                    ));
                }
                dc += rc;
                dm += rm;
            }
            Ok((dc, dm))
        })?;
        verified += dc;
        deleted_convs += dc;
        deleted_msgs += dm;
        deleted_payload += batch_bytes;
        batches += 1;
        max_batch_payload = max_batch_payload.max(batch_bytes);
        checkpoint_wal(conn)?;
    }

    let retained_convs: i64 = conn.query_row("SELECT count(*) FROM conversations", [], |r| r.get(0)).map_err(sq_err)?;
    let retained_msgs: i64 =
        conn.query_row("SELECT count(*) FROM conversation_messages", [], |r| r.get(0)).map_err(sq_err)?;

    Ok(json!({
        "mode": "verified_semantic_mirror_retirement",
        "initial_conversations": legacy_rows,
        "initial_message_rows": message_rows,
        "ambiguous_global_ids": 0,
        "legacy_turn_conversations": legacy_turn_conversations,
        "missing_current_authority": missing_current_authority,
        "orphan_message_conversations": orphan_message_conversations,
        "checked_conversations": checked,
        "verified_conversations": verified,
        "semantic_mismatches": semantic_mismatches,
        "mirror_mismatches": mirror_mismatches,
        "invalid_legacy_documents": invalid_legacy,
        "invalid_current_documents": invalid_current,
        "invalid_mirror_documents": invalid_mirror,
        "oversize_documents": oversize_docs,
        "oversize_retire_candidates": oversize_retire,
        "deleted_conversations": deleted_convs,
        "deleted_message_rows": deleted_msgs,
        "deleted_payload_bytes": deleted_payload,
        "batches": batches,
        "max_batch_payload_bytes": max_batch_payload,
        "selection_row_limit": LEGACY_CONVERSATION_MIRROR_SELECT_ROWS,
        "batch_payload_budget_bytes": LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES,
        "document_budget_bytes": LEGACY_CONVERSATION_MIRROR_DOCUMENT_BYTES,
        "semantic_witness": "sha256_canonical_json",
        "retained_conversations": retained_convs,
        "retained_message_rows": retained_msgs,
    }))
}
