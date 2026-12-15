use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::codec::{self, STORAGE_PROJECTION_CODEC_KEY};
use crate::error::StorageError;
use crate::ops::conversations::legacy::{
    decode_archived_sequence, encode_archived_sequence_with_metrics, ARCHIVED_MESSAGE_CODEC_KEY,
};

use super::sqlite_ops::*;

pub(super) fn compact_turn_projection_document(raw: &[u8]) -> Result<(Vec<u8>, bool), ()> {
    let stored = crate::json::loads(raw).map_err(|_| ())?;
    let already_encoded = stored.as_object().is_some_and(|m| m.contains_key(STORAGE_PROJECTION_CODEC_KEY));
    let public = codec::decode_projection(stored).map_err(|_| ())?;
    if !public.is_object() {
        return Err(());
    }
    let public_doc = crate::json::dumps_sorted(&public);
    let encoded_val = match codec::encode_projection(&public) {
        Ok(Some(enc)) => enc,
        Ok(None) => public,
        Err(_) => return Err(()),
    };
    let encoded_doc = crate::json::dumps_sorted(&encoded_val);
    let hydrated = codec::decode_projection(crate::json::loads(&encoded_doc).map_err(|_| ())?).map_err(|_| ())?;
    if crate::json::dumps_sorted(&hydrated) != public_doc {
        return Err(());
    }
    Ok((encoded_doc, already_encoded))
}

pub(super) fn maintain_turn_projection_rows(conn: &Connection) -> Result<Value, StorageError> {
    let cols = table_columns(conn, "storage_conversation_turns")?;
    for req in ["turn_id", "conversation_id", "user_id", "projection_revision", "projection_json"] {
        if !cols.contains(req) {
            return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
        }
    }
    let mut guards = Vec::new();
    let mut guard_cols = Vec::new();
    for col in ["projection_checkpoint_revision", "projection_materialized_revision"] {
        if cols.contains(col) {
            guards.push(format!("{col} IS NULL"));
            guard_cols.push(col);
        }
    }
    for col in ["projection_patch_count", "projection_patch_bytes"] {
        if cols.contains(col) {
            guards.push(format!("{col}=0"));
            guard_cols.push(col);
        }
    }
    let guard_sql: String = guards.iter().map(|g| format!(" AND {g}")).collect();

    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut already_encoded_rows = 0usize;
    let mut unchanged_rows = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut updated_input_bytes = 0usize;
    let mut updated_stored_bytes = 0usize;
    let mut saved_bytes = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_turn_id = String::new();
    let select_sql = format!(
        "SELECT turn_id,conversation_id,user_id,projection_revision,length(CAST(projection_json AS BLOB)) \
         FROM storage_conversation_turns WHERE turn_id>? AND length(CAST(projection_json AS BLOB))>=?{guard_sql} \
         ORDER BY turn_id LIMIT ?"
    );
    let fetch_sql = format!(
        "SELECT CAST(projection_json AS BLOB) FROM storage_conversation_turns \
         WHERE turn_id=? AND conversation_id=? AND user_id=? AND projection_revision=?{guard_sql}"
    );
    let update_sql = format!(
        "UPDATE storage_conversation_turns SET projection_json=? \
         WHERE turn_id=? AND conversation_id=? AND user_id=? AND projection_revision=? \
         AND length(CAST(projection_json AS BLOB))=?{guard_sql}"
    );

    loop {
        let rows: Vec<(String, String, i64, i64, usize)> = {
            let mut stmt = conn.prepare(&select_sql).map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_turn_id.as_str(),
                        TURN_PROJECTION_CODEC_MIN_BYTES as i64,
                        TURN_PROJECTION_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.4 > TURN_PROJECTION_DOCUMENT_BYTES {
                last_turn_id = cand.0;
                oversize_rows += 1;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.4 > TURN_PROJECTION_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.4;
            last_turn_id = cand.0.clone();
            selected.push(cand);
            if page_bytes >= TURN_PROJECTION_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        let mut updates: Vec<(Vec<u8>, String, String, i64, i64, usize)> = Vec::new();
        for (turn_id, conv_id, user_id, rev, proj_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(&fetch_sql, params![&turn_id, &conv_id, user_id, rev], |r| Ok(sql_bytes(r.get_ref(0)?)))
                .map_err(sq_err)??;
            if raw.len() != proj_bytes {
                return Err(StorageError::new(
                    "database_conflict",
                    "Turn projection length changed during maintenance",
                ));
            }
            let Ok((stored, already)) = compact_turn_projection_document(&raw) else {
                invalid_rows += 1;
                continue;
            };
            if already {
                already_encoded_rows += 1;
            }
            if stored.len() >= raw.len() {
                unchanged_rows += 1;
                continue;
            }
            updates.push((stored, turn_id, conv_id, user_id, rev, raw.len()));
        }
        if updates.is_empty() {
            continue;
        }
        let count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for (stored, turn_id, conv_id, user_id, rev, in_bytes) in &updates {
                let changed = c
                    .execute(&update_sql, params![stored.as_slice(), turn_id, conv_id, user_id, rev, *in_bytes as i64])
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new(
                        "database_conflict",
                        "Turn projection codec update count mismatched",
                    ));
                }
                n += 1;
            }
            Ok(n)
        })?;
        let in_b: usize = updates.iter().map(|u| u.5).sum();
        let st_b: usize = updates.iter().map(|u| u.0.len()).sum();
        updated_rows += count;
        updated_input_bytes += in_b;
        updated_stored_bytes += st_b;
        saved_bytes += in_b.saturating_sub(st_b);
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    Ok(json!({
        "mode": "lossless_existing_turn_projection_codec",
        "minimum_projection_bytes": TURN_PROJECTION_CODEC_MIN_BYTES,
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "already_encoded_rows": already_encoded_rows,
        "unchanged_rows": unchanged_rows,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "updated_rows": updated_rows,
        "updated_input_bytes": updated_input_bytes,
        "updated_stored_bytes": updated_stored_bytes,
        "saved_bytes": saved_bytes,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": TURN_PROJECTION_SELECT_ROWS,
        "page_payload_budget_bytes": TURN_PROJECTION_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": TURN_PROJECTION_DOCUMENT_BYTES,
        "chain_guard_columns": guard_cols,
    }))
}

pub(super) type CompactedArchivedMessageDoc = (Vec<u8>, bool, usize, usize, usize, usize);

pub(super) fn compact_archived_message_document(raw: &[u8]) -> Result<CompactedArchivedMessageDoc, ()> {
    let stored = crate::json::loads(raw).map_err(|_| ())?;
    let already_encoded = stored.as_array().is_some_and(|arr| {
        arr.iter().any(|m| {
            m.as_object().is_some_and(|o| {
                o.contains_key(STORAGE_PROJECTION_CODEC_KEY) || o.contains_key(ARCHIVED_MESSAGE_CODEC_KEY)
            })
        })
    });
    let public = decode_archived_sequence(&stored)?;
    let public_val = Value::Array(public);
    let public_bytes = crate::json::dumps_sorted(&public_val);
    let enc = encode_archived_sequence_with_metrics(&public_val)?;
    let hydrated = decode_archived_sequence(&crate::json::loads(&enc.stored_document).map_err(|_| ())?)?;
    if crate::json::dumps_sorted(&Value::Array(hydrated)) != public_bytes {
        return Err(());
    }
    Ok((
        enc.stored_document,
        already_encoded,
        enc.projection_encoded_messages,
        enc.compressed_messages,
        public_bytes.len(),
        enc.projected_document_bytes,
    ))
}

pub(super) fn maintain_archived_conversation_rows(conn: &Connection) -> Result<Value, StorageError> {
    if !table_has_columns(
        conn,
        "storage_conversations",
        &["id", "user_id", "messages_json", "msg_count", "search_text"],
    )? {
        return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
    }
    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut scanned_search_text_bytes = 0usize;
    let mut already_encoded_rows = 0usize;
    let mut unchanged_rows = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut projection_encoded_messages = 0usize;
    let mut compressed_messages = 0usize;
    let mut updated_input_bytes = 0usize;
    let mut updated_public_bytes = 0usize;
    let mut updated_projected_bytes = 0usize;
    let mut updated_stored_bytes = 0usize;
    let mut compression_saved_bytes = 0usize;
    let mut compacted_message_rows = 0usize;
    let mut cleared_search_text_rows = 0usize;
    let mut cleared_search_text_bytes = 0usize;
    let mut message_saved_bytes = 0usize;
    let mut saved_bytes = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_id: Option<String> = None;
    let mut last_user_id: i64 = -1;

    loop {
        let rows: Vec<(String, i64, usize, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id,user_id,length(CAST(messages_json AS BLOB)),length(CAST(search_text AS BLOB)) \
                     FROM storage_conversations WHERE (msg_count>0 OR search_text<>'') \
                     AND (? IS NULL OR id>? OR (id=? AND user_id>?)) ORDER BY id,user_id LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_user_id,
                        ARCHIVED_CONVERSATION_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.2 > ARCHIVED_CONVERSATION_DOCUMENT_BYTES {
                last_id = Some(cand.0);
                last_user_id = cand.1;
                oversize_rows += 1;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.2 > ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.2;
            last_id = Some(cand.0.clone());
            last_user_id = cand.1;
            selected.push(cand);
            if page_bytes >= ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        scanned_search_text_bytes += selected.iter().map(|c| c.3).sum::<usize>();
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        struct ArchUpd {
            stored: Vec<u8>,
            conv_id: String,
            user_id: i64,
            in_bytes: usize,
            search_bytes: usize,
            proj_msgs: usize,
            comp_msgs: usize,
            pub_bytes: usize,
            proj_bytes: usize,
            msg_compacted: bool,
        }
        let mut updates: Vec<ArchUpd> = Vec::new();
        for (conv_id, user_id, msg_bytes, search_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages_json AS BLOB) FROM storage_conversations WHERE id=? AND user_id=?",
                    params![&conv_id, user_id],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != msg_bytes {
                return Err(StorageError::new(
                    "database_conflict",
                    "conversation archive length changed during maintenance",
                ));
            }
            let Ok((stored, already, p_msgs, c_msgs, pub_b, proj_b)) = compact_archived_message_document(&raw) else {
                invalid_rows += 1;
                continue;
            };
            if already {
                already_encoded_rows += 1;
            }
            let compacted = stored.len() < raw.len();
            if !compacted && search_bytes == 0 {
                unchanged_rows += 1;
                continue;
            }
            updates.push(ArchUpd {
                stored: if compacted { stored } else { raw.clone() },
                conv_id,
                user_id,
                in_bytes: raw.len(),
                search_bytes,
                proj_msgs: if compacted { p_msgs } else { 0 },
                comp_msgs: if compacted { c_msgs } else { 0 },
                pub_bytes: if compacted { pub_b } else { raw.len() },
                proj_bytes: if compacted { proj_b } else { raw.len() },
                msg_compacted: compacted,
            });
        }
        if updates.is_empty() {
            continue;
        }
        let changed_count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for u in &updates {
                let changed = c
                    .execute(
                        "UPDATE storage_conversations SET messages_json=?,search_text='' \
                         WHERE id=? AND user_id=? AND length(CAST(messages_json AS BLOB))=? \
                         AND length(CAST(search_text AS BLOB))=?",
                        params![u.stored.as_slice(), &u.conv_id, u.user_id, u.in_bytes as i64, u.search_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new("database_conflict", "conversation archive update count mismatched"));
                }
                n += 1;
            }
            Ok(n)
        })?;
        updated_rows += changed_count;
        let in_b: usize = updates.iter().map(|u| u.in_bytes).sum();
        let st_b: usize = updates.iter().map(|u| u.stored.len()).sum();
        let pub_b: usize = updates.iter().map(|u| u.pub_bytes).sum();
        let proj_b: usize = updates.iter().map(|u| u.proj_bytes).sum();
        let srch_b: usize = updates.iter().map(|u| u.search_bytes).sum();
        projection_encoded_messages += updates.iter().map(|u| u.proj_msgs).sum::<usize>();
        compressed_messages += updates.iter().map(|u| u.comp_msgs).sum::<usize>();
        updated_input_bytes += in_b;
        updated_public_bytes += pub_b;
        updated_projected_bytes += proj_b;
        updated_stored_bytes += st_b;
        compression_saved_bytes += proj_b.saturating_sub(st_b);
        compacted_message_rows += updates.iter().filter(|u| u.msg_compacted).count();
        cleared_search_text_rows += updates.iter().filter(|u| u.search_bytes > 0).count();
        cleared_search_text_bytes += srch_b;
        let msg_saved = in_b.saturating_sub(st_b);
        message_saved_bytes += msg_saved;
        saved_bytes += msg_saved + srch_b;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    let retained_archive_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_conversations WHERE msg_count>0", [], |r| r.get(0))
        .map_err(sq_err)?;
    let retained_search_text_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_conversations WHERE search_text<>''", [], |r| r.get(0))
        .map_err(sq_err)?;

    Ok(json!({
        "mode": "lossless_archive_codec_and_search_retirement",
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "scanned_search_text_bytes": scanned_search_text_bytes,
        "already_encoded_rows": already_encoded_rows,
        "unchanged_rows": unchanged_rows,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "updated_rows": updated_rows,
        "projection_encoded_messages": projection_encoded_messages,
        "compressed_messages": compressed_messages,
        "updated_input_bytes": updated_input_bytes,
        "updated_public_bytes": updated_public_bytes,
        "updated_projected_bytes": updated_projected_bytes,
        "updated_stored_bytes": updated_stored_bytes,
        "compression_saved_bytes": compression_saved_bytes,
        "compacted_message_rows": compacted_message_rows,
        "cleared_search_text_rows": cleared_search_text_rows,
        "cleared_search_text_bytes": cleared_search_text_bytes,
        "message_saved_bytes": message_saved_bytes,
        "saved_bytes": saved_bytes,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": ARCHIVED_CONVERSATION_SELECT_ROWS,
        "page_payload_budget_bytes": ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": ARCHIVED_CONVERSATION_DOCUMENT_BYTES,
        "retained_archive_rows": retained_archive_rows,
        "retained_search_text_rows": retained_search_text_rows,
    }))
}
