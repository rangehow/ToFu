use std::collections::BTreeSet;

use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::StorageError;
use crate::ops::conversations::legacy::{decode_archived_sequence, encode_archived_sequence_with_metrics};

use super::conversations::compact_archived_message_document;
use super::sqlite_ops::*;

pub(super) fn maintain_compaction_archive_storage(conn: &Connection) -> Result<Value, StorageError> {
    let current = maintain_current_compaction_archives(conn)?;
    let legacy = migrate_legacy_compaction_archives(conn)?;
    Ok(json!({
        "mode": "bounded_codec_and_legacy_migration",
        "current_archive_codec": current,
        "legacy_archive_migration": legacy,
    }))
}

pub(super) fn maintain_current_compaction_archives(conn: &Connection) -> Result<Value, StorageError> {
    if !table_has_columns(
        conn,
        "storage_compaction_archives",
        &["archive_id", "conversation_id", "user_id", "messages_json", "payload_size"],
    )? {
        return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
    }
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
    let mut selection_pages = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_id = String::new();
    loop {
        let rows: Vec<(String, String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT archive_id,conversation_id,user_id,length(CAST(messages_json AS BLOB)) \
                     FROM storage_compaction_archives WHERE archive_id>? \
                     AND length(CAST(messages_json AS BLOB))>=? ORDER BY archive_id LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_id.as_str(),
                        ARCHIVE_CODEC_MIN_DOCUMENT_BYTES as i64,
                        ARCHIVE_MAINTENANCE_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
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
        selection_pages += 1;
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.3 > ARCHIVE_MAINTENANCE_DOCUMENT_BYTES {
                oversize_rows += 1;
                last_id = cand.0;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.3 > ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.3;
            last_id = cand.0.clone();
            selected.push(cand);
            if page_bytes >= ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        let mut updates: Vec<(String, String, i64, usize, Vec<u8>)> = Vec::new();
        for (archive_id, conv_id, user_id, src_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages_json AS BLOB) FROM storage_compaction_archives \
                     WHERE archive_id=? AND conversation_id=? AND user_id=?",
                    params![&archive_id, &conv_id, user_id],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != src_bytes {
                return Err(StorageError::new("database_conflict", "compaction archive length changed"));
            }
            let Ok((stored, already, _, _, _, _)) = compact_archived_message_document(&raw) else {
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
            updates.push((archive_id, conv_id, user_id, raw.len(), stored));
        }
        if updates.is_empty() {
            continue;
        }
        let changed_count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for (aid, cid, uid, src_bytes, stored) in &updates {
                let changed = c
                    .execute(
                        "UPDATE storage_compaction_archives SET messages_json=?,payload_size=? \
                         WHERE archive_id=? AND conversation_id=? AND user_id=? \
                         AND length(CAST(messages_json AS BLOB))=?",
                        params![stored.as_slice(), stored.len() as i64, aid, cid, uid, *src_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new("database_conflict", "compaction archive update count mismatched"));
                }
                n += 1;
            }
            Ok(n)
        })?;
        let in_b: usize = updates.iter().map(|u| u.3).sum();
        let st_b: usize = updates.iter().map(|u| u.4.len()).sum();
        updated_rows += changed_count;
        updated_input_bytes += in_b;
        updated_stored_bytes += st_b;
        saved_bytes += in_b.saturating_sub(st_b);
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    Ok(json!({
        "mode": "lossless_per_message_archive_codec",
        "minimum_document_bytes": ARCHIVE_CODEC_MIN_DOCUMENT_BYTES,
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
        "selection_pages": selection_pages,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": ARCHIVE_MAINTENANCE_SELECT_ROWS,
        "page_payload_budget_bytes": ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": ARCHIVE_MAINTENANCE_DOCUMENT_BYTES,
    }))
}

pub(super) struct LegacyArchive {
    pub(super) record_key: String,
    pub(super) archive_id: String,
    pub(super) conversation_id: String,
    pub(super) stored_messages: Vec<u8>,
    pub(super) public_digest: [u8; 32],
    pub(super) summary: String,
    pub(super) trigger: String,
    pub(super) task_id: String,
    pub(super) round_num: i64,
    pub(super) model: String,
    pub(super) tokens_before: i64,
    pub(super) tokens_after: i64,
    pub(super) msgs_before: i64,
    pub(super) msgs_after: i64,
    pub(super) reason: String,
    pub(super) created_at_ms: i64,
}

pub(super) fn decode_legacy_compaction_archive(record_key: &str, raw: &[u8]) -> Result<LegacyArchive, ()> {
    let val = crate::json::loads(raw).map_err(|_| ())?;
    let Some(obj) = val.as_object() else { return Err(()) };
    let expected: [&str; 14] = [
        "archive_id",
        "conv_id",
        "created_at_ms",
        "messages",
        "model",
        "msgs_after",
        "msgs_before",
        "reason",
        "round_num",
        "summary",
        "task_id",
        "tokens_after",
        "tokens_before",
        "trigger",
    ];
    if obj.len() != expected.len() || !expected.iter().all(|k| obj.contains_key(*k)) {
        return Err(());
    }
    let btext = |k: &str, max: usize, req: bool| -> Result<String, ()> {
        let Some(Value::String(s)) = obj.get(k) else { return Err(()) };
        if s.chars().count() > max || (req && s.is_empty()) {
            return Err(());
        }
        Ok(s.clone())
    };
    let nonneg = |k: &str| -> Result<i64, ()> {
        match obj.get(k).and_then(crate::json::as_strict_int) {
            Some(v) if v >= 0 => Ok(v),
            _ => Err(()),
        }
    };
    let archive_id = btext("archive_id", 128, true)?;
    let conv_id = btext("conv_id", 512, true)?;
    if record_key != format!("{conv_id}:{archive_id}") {
        return Err(());
    }
    let messages = obj.get("messages").filter(|v| v.is_array()).ok_or(())?;
    let public = decode_archived_sequence(messages)?;
    let public_val = Value::Array(public);
    let public_doc = crate::json::dumps_sorted(&public_val);
    let enc = encode_archived_sequence_with_metrics(&public_val)?;
    let hydrated = decode_archived_sequence(&crate::json::loads(&enc.stored_document).map_err(|_| ())?)?;
    if crate::json::dumps_sorted(&Value::Array(hydrated)) != public_doc {
        return Err(());
    }
    let public_digest: [u8; 32] = Sha256::digest(&public_doc).into();
    let trigger_raw = btext("trigger", 32, false)?;
    Ok(LegacyArchive {
        record_key: record_key.to_owned(),
        archive_id,
        conversation_id: conv_id,
        stored_messages: enc.stored_document,
        public_digest,
        summary: btext("summary", 200_000, false)?,
        trigger: if trigger_raw.is_empty() { "force".into() } else { trigger_raw },
        task_id: btext("task_id", 512, false)?,
        round_num: nonneg("round_num")?,
        model: btext("model", 256, false)?,
        tokens_before: nonneg("tokens_before")?,
        tokens_after: nonneg("tokens_after")?,
        msgs_before: nonneg("msgs_before")?,
        msgs_after: nonneg("msgs_after")?,
        reason: btext("reason", 500, false)?,
        created_at_ms: nonneg("created_at_ms")?,
    })
}

pub(super) fn current_archive_target_status(
    conn: &Connection,
    archive: &LegacyArchive,
    user_id: i64,
) -> Result<&'static str, StorageError> {
    let length_opt: Option<i64> = conn
        .query_row(
            "SELECT length(CAST(messages_json AS BLOB)) FROM storage_compaction_archives WHERE archive_id=?",
            [archive.archive_id.as_str()],
            |r| r.get(0),
        )
        .ok();
    let Some(len) = length_opt else { return Ok("missing") };
    if len.max(0) as usize > ARCHIVE_MAINTENANCE_DOCUMENT_BYTES {
        return Ok("oversize");
    }
    let row = conn
        .query_row(
            "SELECT archive_id,conversation_id,user_id,CAST(messages_json AS BLOB),summary,CAST(receipt_json AS BLOB),\
             trigger,task_id,round_num,model,tokens_before,tokens_after,msgs_before,msgs_after,reason,created_at_ms \
             FROM storage_compaction_archives WHERE archive_id=?",
            [archive.archive_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    sql_bytes(r.get_ref(3)?),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    sql_bytes(r.get_ref(5)?),
                    r.get::<_, Option<String>>(6)?.unwrap_or_else(|| "force".into()),
                    r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                    r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(12)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(13)?.unwrap_or(0),
                    r.get::<_, Option<String>>(14)?.unwrap_or_default(),
                    r.get::<_, i64>(15)?,
                ))
            },
        )
        .map_err(sq_err)?;
    let matches = (|| -> Result<bool, ()> {
        let msgs_raw = row.3.map_err(|_| ())?;
        let receipt_raw = row.5.map_err(|_| ())?;
        let stored_msgs = crate::json::loads(&msgs_raw).map_err(|_| ())?;
        let public_msgs = decode_archived_sequence(&stored_msgs)?;
        let digest: [u8; 32] = Sha256::digest(crate::json::dumps_sorted(&Value::Array(public_msgs))).into();
        let receipt = crate::json::loads(&receipt_raw).map_err(|_| ())?;
        Ok(row.0 == archive.archive_id
            && row.1 == archive.conversation_id
            && row.2 == user_id
            && digest == archive.public_digest
            && row.4 == archive.summary
            && receipt == json!({})
            && (if row.6.is_empty() { "force" } else { row.6.as_str() }) == archive.trigger
            && row.7 == archive.task_id
            && row.8 == archive.round_num
            && row.9 == archive.model
            && row.10 == archive.tokens_before
            && row.11 == archive.tokens_after
            && row.12 == archive.msgs_before
            && row.13 == archive.msgs_after
            && row.14 == archive.reason
            && row.15 == archive.created_at_ms)
    })()
    .unwrap_or(false);
    Ok(if matches { "matched" } else { "conflict" })
}

pub(super) fn migrate_legacy_compaction_archives(conn: &Connection) -> Result<Value, StorageError> {
    let current_req = [
        "archive_id",
        "conversation_id",
        "user_id",
        "messages_json",
        "summary",
        "receipt_json",
        "trigger",
        "task_id",
        "round_num",
        "model",
        "tokens_before",
        "tokens_after",
        "msgs_before",
        "msgs_after",
        "reason",
        "payload_size",
        "created_at_ms",
    ];
    if !table_has_columns(conn, "storage_records", &["namespace", "record_key", "value_json", "version"])?
        || !table_has_columns(conn, "storage_compaction_archives", &current_req)?
        || !table_has_columns(conn, "storage_conversations", &["id", "user_id"])?
    {
        return Ok(json!({"mode": "unsupported_schema", "migrated_rows": 0}));
    }
    let trash_available = table_has_columns(conn, "storage_conversation_trash", &["conversation_id", "user_id"])?;

    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut missing_owner_rows = 0usize;
    let mut ambiguous_owner_rows = 0usize;
    let mut conflicting_target_rows = 0usize;
    let mut oversize_target_rows = 0usize;
    let mut prepared_rows = 0usize;
    let mut migrated_rows = 0usize;
    let mut inserted_target_rows = 0usize;
    let mut matched_target_rows = 0usize;
    let mut retired_source_bytes = 0usize;
    let mut target_message_bytes = 0usize;
    let mut selection_pages = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_key = String::new();
    loop {
        let rows: Vec<(String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT record_key,version,length(CAST(value_json AS BLOB)) \
                     FROM storage_records WHERE namespace='transcript_archive' AND record_key>? \
                     ORDER BY record_key LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(params![last_key.as_str(), ARCHIVE_MAINTENANCE_SELECT_ROWS as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
                    ))
                })
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        selection_pages += 1;
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.2 > ARCHIVE_MAINTENANCE_DOCUMENT_BYTES {
                oversize_rows += 1;
                last_key = cand.0;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.2 > ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.2;
            last_key = cand.0.clone();
            selected.push(cand);
            if page_bytes >= ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        let mut migrations: Vec<(LegacyArchive, i64, i64, usize)> = Vec::new();
        for (key, version, src_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(value_json AS BLOB) FROM storage_records \
                     WHERE namespace='transcript_archive' AND record_key=? AND version=?",
                    params![&key, version],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != src_bytes {
                return Err(StorageError::new("database_conflict", "legacy compaction archive length changed"));
            }
            let Ok(archive) = decode_legacy_compaction_archive(&key, &raw) else {
                invalid_rows += 1;
                continue;
            };
            let mut owners: BTreeSet<i64> = BTreeSet::new();
            {
                let mut stmt = conn.prepare("SELECT user_id FROM storage_conversations WHERE id=?").map_err(sq_err)?;
                for uid in stmt.query_map([archive.conversation_id.as_str()], |r| r.get::<_, i64>(0)).map_err(sq_err)? {
                    owners.insert(uid.map_err(sq_err)?);
                }
            }
            if trash_available {
                let mut stmt = conn
                    .prepare("SELECT user_id FROM storage_conversation_trash WHERE conversation_id=?")
                    .map_err(sq_err)?;
                for uid in stmt.query_map([archive.conversation_id.as_str()], |r| r.get::<_, i64>(0)).map_err(sq_err)? {
                    owners.insert(uid.map_err(sq_err)?);
                }
            }
            if owners.is_empty() {
                missing_owner_rows += 1;
                continue;
            }
            if owners.len() != 1 {
                ambiguous_owner_rows += 1;
                continue;
            }
            let uid = *owners.iter().next().expect("one owner");
            match current_archive_target_status(conn, &archive, uid)? {
                "oversize" => {
                    oversize_target_rows += 1;
                    continue;
                }
                "conflict" => {
                    conflicting_target_rows += 1;
                    continue;
                }
                _ => {}
            }
            migrations.push((archive, uid, version, src_bytes));
        }
        prepared_rows += migrations.len();
        if migrations.is_empty() {
            continue;
        }
        let batch_stats = run_write_tx(conn, |c| {
            let (mut mig, mut ins, mut mat, mut conf, mut over, mut ret_b, mut tgt_b) =
                (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
            for (archive, uid, version, src_bytes) in &migrations {
                match current_archive_target_status(c, archive, *uid)? {
                    "oversize" => {
                        over += 1;
                        continue;
                    }
                    "conflict" => {
                        conf += 1;
                        continue;
                    }
                    "matched" => {
                        mat += 1;
                    }
                    _ => {
                        let changed = c
                            .execute(
                                "INSERT INTO storage_compaction_archives(\
                                 archive_id,conversation_id,user_id,messages_json,\
                                 summary,receipt_json,trigger,task_id,round_num,model,\
                                 tokens_before,tokens_after,msgs_before,msgs_after,\
                                 reason,payload_size,created_at_ms) \
                                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(archive_id) DO NOTHING",
                                params![
                                    &archive.archive_id,
                                    &archive.conversation_id,
                                    uid,
                                    archive.stored_messages.as_slice(),
                                    &archive.summary,
                                    b"{}".as_slice(),
                                    &archive.trigger,
                                    &archive.task_id,
                                    archive.round_num,
                                    &archive.model,
                                    archive.tokens_before,
                                    archive.tokens_after,
                                    archive.msgs_before,
                                    archive.msgs_after,
                                    &archive.reason,
                                    archive.stored_messages.len() as i64,
                                    archive.created_at_ms,
                                ],
                            )
                            .map_err(sq_err)?;
                        if changed != 1 {
                            return Err(StorageError::new(
                                "database_conflict",
                                "legacy archive target insert mismatched",
                            ));
                        }
                        ins += 1;
                        tgt_b += archive.stored_messages.len();
                    }
                }
                let del = c
                    .execute(
                        "DELETE FROM storage_records WHERE namespace='transcript_archive' \
                         AND record_key=? AND version=? AND length(CAST(value_json AS BLOB))=?",
                        params![&archive.record_key, version, *src_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if del != 1 {
                    return Err(StorageError::new("database_conflict", "legacy archive delete mismatched"));
                }
                mig += 1;
                ret_b += *src_bytes;
            }
            Ok((mig, ins, mat, conf, over, ret_b, tgt_b))
        })?;
        migrated_rows += batch_stats.0;
        inserted_target_rows += batch_stats.1;
        matched_target_rows += batch_stats.2;
        conflicting_target_rows += batch_stats.3;
        oversize_target_rows += batch_stats.4;
        retired_source_bytes += batch_stats.5;
        target_message_bytes += batch_stats.6;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    let retained_source_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_records WHERE namespace='transcript_archive'", [], |r| r.get(0))
        .map_err(sq_err)?;

    Ok(json!({
        "mode": "owner_resolved_semantic_migration",
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "missing_owner_rows": missing_owner_rows,
        "ambiguous_owner_rows": ambiguous_owner_rows,
        "conflicting_target_rows": conflicting_target_rows,
        "oversize_target_rows": oversize_target_rows,
        "prepared_rows": prepared_rows,
        "migrated_rows": migrated_rows,
        "inserted_target_rows": inserted_target_rows,
        "matched_target_rows": matched_target_rows,
        "retired_source_bytes": retired_source_bytes,
        "target_message_bytes": target_message_bytes,
        "selection_pages": selection_pages,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": ARCHIVE_MAINTENANCE_SELECT_ROWS,
        "page_payload_budget_bytes": ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": ARCHIVE_MAINTENANCE_DOCUMENT_BYTES,
        "trash_owner_lookup_available": trash_available,
        "retained_source_rows": retained_source_rows,
    }))
}
