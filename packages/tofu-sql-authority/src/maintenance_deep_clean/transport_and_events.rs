use std::collections::{BTreeMap, HashMap};

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::error::StorageError;
use crate::ops::core::codecs::{
    decode_task_event_payload, decode_task_result_fields, encode_task_event_payload,
    encode_task_result_document_with_metrics, project_usage_container, COMPRESSED_TASK_EVENT_MAGIC,
    TASK_EVENT_COMPRESSION_MIN_BYTES, TASK_RESULT_COMPRESSIBLE_FIELDS, TASK_RESULT_FIELD_CODEC_KEY,
    TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES,
};
use crate::session::SqlValue;

use super::sqlite_ops::*;

// ── Offline maintenance phases ───────────────────────────────────────────

pub(super) fn delete_eligible_transport_rows(conn: &Connection, cutoff_ms: i64) -> Result<u64, StorageError> {
    let tables = schema_names(conn, "table")?;
    if !tables.contains("storage_attempt_events")
        || !tables.contains("storage_generation_attempts")
        || !tables.contains("storage_conversation_changes")
    {
        return Ok(0);
    }
    let mut total = 0u64;
    let mut last_settled = -1i64;
    let mut last_attempt = String::new();
    let select_sql = "SELECT attempt_id, settled_at FROM storage_generation_attempts \
         WHERE status NOT IN ('pending','running') AND settled_at IS NOT NULL AND settled_at < ? \
         AND NOT EXISTS (SELECT 1 FROM storage_conversation_changes AS changes \
         WHERE changes.attempt_id=storage_generation_attempts.attempt_id AND changes.attempt_sequence IS NOT NULL) \
         AND (settled_at > ? OR (settled_at = ? AND attempt_id > ?)) \
         ORDER BY settled_at, attempt_id LIMIT 64";
    loop {
        let batch: Vec<(String, i64)> = {
            let mut stmt = conn.prepare(select_sql).map_err(sq_err)?;
            let rows = stmt
                .query_map(params![cutoff_ms, last_settled, last_settled, last_attempt.as_str()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(sq_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if batch.is_empty() {
            return Ok(total);
        }
        let deleted = run_write_tx(conn, |c| {
            let mut n = 0u64;
            for (attempt_id, _) in &batch {
                n += c.execute("DELETE FROM storage_attempt_events WHERE attempt_id=?", [attempt_id]).map_err(sq_err)?
                    as u64;
            }
            Ok(n)
        })?;
        total += deleted;
        let last = batch.last().expect("non-empty");
        last_attempt = last.0.clone();
        last_settled = last.1;
        checkpoint_wal(conn)?;
    }
}

pub(super) fn drain_legacy_transport_rows(
    conn: &Connection,
    table: &str,
    candidate_sql: &str,
    bind: &[rusqlite::types::Value],
    purpose: &str,
) -> Result<Value, StorageError> {
    let mut total_rows = 0u64;
    let mut total_bytes = 0usize;
    let mut batches = 0u64;
    let mut max_batch_bytes = 0usize;
    loop {
        let mut full_bind = bind.to_vec();
        full_bind.push(rusqlite::types::Value::Integer(LEGACY_TRANSPORT_SELECT_ROWS as i64));
        let candidates: Vec<(i64, usize)> = {
            let mut stmt = conn.prepare(candidate_sql).map_err(sq_err)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(full_bind.iter()), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as usize))
                })
                .map_err(sq_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        let (rowids, payload_bytes) =
            bounded_payload_batch(&candidates, LEGACY_TRANSPORT_BATCH_PAYLOAD_BYTES, "legacy transport")?;
        if rowids.is_empty() {
            return Ok(json!({
                "deleted_rows": total_rows,
                "deleted_payload_bytes": total_bytes,
                "batches": batches,
                "max_batch_payload_bytes": max_batch_bytes,
                "batch_payload_budget_bytes": LEGACY_TRANSPORT_BATCH_PAYLOAD_BYTES,
                "selection_row_limit": LEGACY_TRANSPORT_SELECT_ROWS,
            }));
        }
        let placeholders = vec!["?"; rowids.len()].join(",");
        let del_sql = format!("DELETE FROM {} WHERE rowid IN ({placeholders})", quote_ident(table));
        let deleted = run_write_tx(conn, |c| {
            let n = c.execute(&del_sql, rusqlite::params_from_iter(rowids.iter())).map_err(sq_err)?;
            if n != rowids.len() {
                return Err(StorageError::new(
                    "database_integrity",
                    format!("{purpose} selected {} rows but deleted {n}", rowids.len()),
                ));
            }
            Ok(n as u64)
        })?;
        total_rows += deleted;
        total_bytes += payload_bytes;
        batches += 1;
        max_batch_bytes = max_batch_bytes.max(payload_bytes);
        checkpoint_wal(conn)?;
    }
}

pub(super) fn delete_expired_legacy_transport_rows(
    conn: &Connection,
    attempt_cutoff_ms: i64,
    now_ms: i64,
) -> Result<Value, StorageError> {
    let mut report = Map::new();
    report.insert("mode".into(), json!("bounded_expired_transport"));

    if table_has_columns(conn, "attempt_events", &["attempt_id", "seq", "payload", "created_at"])? {
        let sql = "SELECT old.rowid, length(CAST(old.payload AS BLOB)) FROM attempt_events AS old \
                   WHERE old.created_at < ? AND EXISTS (SELECT 1 FROM attempt_events AS newer \
                   WHERE newer.attempt_id = old.attempt_id AND newer.seq > old.seq) \
                   ORDER BY old.created_at, old.rowid LIMIT ?";
        let mut res = drain_legacy_transport_rows(
            conn,
            "attempt_events",
            sql,
            &[rusqlite::types::Value::Integer(attempt_cutoff_ms)],
            "legacy attempt transport retention",
        )?;
        let retained: i64 = conn.query_row("SELECT count(*) FROM attempt_events", [], |r| r.get(0)).map_err(sq_err)?;
        res["retained_rows"] = json!(retained);
        report.insert("attempt_events".into(), res);
    } else {
        report.insert("attempt_events".into(), json!({"available": false, "deleted_rows": 0}));
    }

    if table_has_columns(conn, "task_events", &["type", "payload", "ts_ms"])? {
        let placeholders = vec!["?"; STRUCTURAL_EVENT_TYPES.len()].join(",");
        let stream_sql = format!(
            "SELECT rowid, length(CAST(payload AS BLOB)) FROM task_events \
             WHERE ts_ms < ? AND type NOT IN ({placeholders}) ORDER BY ts_ms, rowid LIMIT ?"
        );
        let struct_sql = format!(
            "SELECT rowid, length(CAST(payload AS BLOB)) FROM task_events \
             WHERE ts_ms < ? AND type IN ({placeholders}) ORDER BY ts_ms, rowid LIMIT ?"
        );
        let stream_bind: Vec<rusqlite::types::Value> =
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STREAMING_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect();
        let struct_bind: Vec<rusqlite::types::Value> =
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STRUCTURAL_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect();
        let streaming = drain_legacy_transport_rows(
            conn,
            "task_events",
            &stream_sql,
            &stream_bind,
            "legacy streaming task-event retention",
        )?;
        let structural = drain_legacy_transport_rows(
            conn,
            "task_events",
            &struct_sql,
            &struct_bind,
            "legacy structural task-event retention",
        )?;
        let retained: i64 = conn.query_row("SELECT count(*) FROM task_events", [], |r| r.get(0)).map_err(sq_err)?;
        report.insert(
            "task_events".into(),
            json!({"streaming": streaming, "structural": structural, "retained_rows": retained}),
        );
    } else {
        report.insert("task_events".into(), json!({"available": false, "deleted_rows": 0}));
    }

    Ok(Value::Object(report))
}

pub(super) fn maintain_task_event_rows(conn: &Connection, now_ms: i64) -> Result<Value, StorageError> {
    if !table_has_columns(
        conn,
        "storage_events",
        &["stream_kind", "event_type", "event_kind", "event_json", "created_at_ms"],
    )? {
        return Ok(json!({"available": false, "mode": "missing_storage_events"}));
    }
    let stream_cutoff = now_ms - TASK_EVENT_STREAMING_RETENTION_MS;
    let structural_cutoff = now_ms - TASK_EVENT_STRUCTURAL_RETENTION_MS;
    conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS _deep_clean_task_event_deletes(rowid INTEGER PRIMARY KEY)")
        .map_err(sq_err)?;

    let mut cursor_rowid = 0i64;
    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut scan_batches = 0usize;
    let mut write_batches = 0usize;
    let mut deleted_rows = 0usize;
    let mut deleted_streaming_rows = 0usize;
    let mut deleted_structural_rows = 0usize;
    let mut deleted_payload_bytes = 0usize;
    let mut reclassified_blank_rows = 0usize;
    let mut opaque_blank_rows = 0usize;
    let mut invalid_blank_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut compressed_rows = 0usize;
    let mut compression_saved_bytes = 0usize;
    let mut already_compressed_rows = 0usize;
    let mut usage_projection_candidates = 0usize;
    let mut usage_projected_rows = 0usize;
    let mut usage_projection_input_bytes = 0usize;
    let mut usage_projection_output_bytes = 0usize;
    let mut usage_projection_removed_bytes = 0usize;
    let mut invalid_usage_rows = 0usize;
    let mut non_object_usage_rows = 0usize;
    let mut max_batch_payload_bytes = 0usize;

    loop {
        let candidates: Vec<(i64, String, String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT rowid, event_type, event_kind, created_at_ms, \
                     length(CAST(event_json AS BLOB)) AS payload_bytes \
                     FROM storage_events NOT INDEXED WHERE rowid > ? AND stream_kind = ? \
                     ORDER BY rowid LIMIT ?",
                )
                .map_err(sq_err)?;
            let rows = stmt
                .query_map(params![cursor_rowid, "task", TASK_EVENT_MAINTENANCE_SELECT_ROWS as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize,
                    ))
                })
                .map_err(sq_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        let bounded_in: Vec<(i64, usize)> = candidates.iter().map(|c| (c.0, c.4)).collect();
        let (rowids, batch_bytes) =
            bounded_payload_batch(&bounded_in, TASK_EVENT_MAINTENANCE_BATCH_PAYLOAD_BYTES, "task event")?;
        if rowids.is_empty() {
            break;
        }
        let metadata = &candidates[..rowids.len()];
        cursor_rowid = *rowids.last().expect("non-empty");
        scanned_rows += metadata.len();
        scanned_payload_bytes += batch_bytes;
        scan_batches += 1;
        max_batch_payload_bytes = max_batch_payload_bytes.max(batch_bytes);

        let mut payloads: HashMap<i64, Vec<u8>> = HashMap::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT rowid, event_json FROM storage_events NOT INDEXED \
                     WHERE rowid BETWEEN ? AND ? AND stream_kind = ? AND \
                     (event_type = '' OR event_type = ? OR length(CAST(event_json AS BLOB)) >= ?) \
                     ORDER BY rowid",
                )
                .map_err(sq_err)?;
            let mut rows = stmt
                .query(params![
                    rowids[0],
                    cursor_rowid,
                    "task",
                    TASK_EVENT_USAGE_PROJECTION_TYPE,
                    TASK_EVENT_COMPRESSION_MIN_BYTES as i64
                ])
                .map_err(sq_err)?;
            while let Some(row) = rows.next().map_err(sq_err)? {
                let rid: i64 = row.get(0).map_err(sq_err)?;
                let raw = sql_bytes(row.get_ref(1).map_err(sq_err)?)?;
                payloads.insert(rid, raw);
            }
        }

        let mut delete_rowids: Vec<i64> = Vec::new();
        let mut updates: Vec<(String, String, Vec<u8>, i64)> = Vec::new();

        for (rowid, current_type, current_kind, created_at_ms, payload_bytes) in metadata {
            let mut recovered_type = current_type.clone();
            let mut recovered_kind = current_kind.clone();
            let stored_payload = payloads.get(rowid);
            let mut decoded_payload: Option<Vec<u8>> = None;
            let mut decoded_event: Option<Value> = None;
            let mut decoded_event_loaded = false;

            if current_type.is_empty() {
                let raw = stored_payload.ok_or_else(|| {
                    StorageError::new("database_integrity", "blank task-event row was omitted from payload page")
                })?;
                let decoded = decode_task_event_payload(&SqlValue::Blob(raw.clone()))?;
                match crate::json::loads(&decoded) {
                    Ok(val) => {
                        if let Some(obj) = val.as_object() {
                            if let Some(t) = obj.get("type").filter(|v| crate::json::truthy(v)) {
                                recovered_type = crate::json::python_str(t).chars().take(128).collect();
                            }
                            if let Some(k) = obj.get("kind").filter(|v| crate::json::truthy(v)) {
                                recovered_kind = crate::json::python_str(k).chars().take(128).collect();
                            }
                        }
                        decoded_event = Some(val);
                    }
                    Err(_) => {
                        invalid_blank_rows += 1;
                    }
                }
                decoded_event_loaded = true;
                decoded_payload = Some(decoded);
                if recovered_type.is_empty() {
                    opaque_blank_rows += 1;
                }
            }

            let is_structural = recovered_type.is_empty() || STRUCTURAL_EVENT_TYPES.contains(&recovered_type.as_str());
            let cutoff = if is_structural { structural_cutoff } else { stream_cutoff };
            if *created_at_ms < cutoff {
                delete_rowids.push(*rowid);
                deleted_rows += 1;
                deleted_payload_bytes += *payload_bytes;
                if is_structural {
                    deleted_structural_rows += 1;
                } else {
                    deleted_streaming_rows += 1;
                }
                continue;
            }

            if decoded_payload.is_none()
                && (*payload_bytes >= TASK_EVENT_COMPRESSION_MIN_BYTES
                    || recovered_type == TASK_EVENT_USAGE_PROJECTION_TYPE)
            {
                let raw = stored_payload.ok_or_else(|| {
                    StorageError::new("database_integrity", "selected task-event row was omitted from payload page")
                })?;
                decoded_payload = Some(decode_task_event_payload(&SqlValue::Blob(raw.clone()))?);
            }
            if decoded_payload.is_none() {
                if recovered_type != *current_type || recovered_kind != *current_kind {
                    let raw = stored_payload.ok_or_else(|| {
                        StorageError::new("database_integrity", "reclassified task event has no payload bytes")
                    })?;
                    decoded_payload = Some(decode_task_event_payload(&SqlValue::Blob(raw.clone()))?);
                } else {
                    continue;
                }
            }
            let mut decoded = decoded_payload.expect("decoded payload");

            if recovered_type == TASK_EVENT_USAGE_PROJECTION_TYPE {
                usage_projection_candidates += 1;
                if !decoded_event_loaded {
                    match crate::json::loads(&decoded) {
                        Ok(val) => decoded_event = Some(val),
                        Err(_) => invalid_usage_rows += 1,
                    }
                }
                if let Some(ref ev) = decoded_event {
                    if !ev.is_object() {
                        non_object_usage_rows += 1;
                    } else if let Some(projected) = project_usage_container(ev) {
                        let projected_bytes = crate::json::dumps(&projected);
                        if projected_bytes != decoded {
                            let in_len = decoded.len();
                            let out_len = projected_bytes.len();
                            decoded = projected_bytes;
                            usage_projected_rows += 1;
                            usage_projection_input_bytes += in_len;
                            usage_projection_output_bytes += out_len;
                            usage_projection_removed_bytes += in_len.saturating_sub(out_len);
                        }
                    }
                }
            }

            let encoded = encode_task_event_payload(decoded)?;
            let raw = stored_payload.ok_or_else(|| {
                StorageError::new("database_integrity", "task-event codec update has no stored payload")
            })?;
            let was_compressed = raw.starts_with(COMPRESSED_TASK_EVENT_MAGIC);
            let is_compressed = encoded.starts_with(COMPRESSED_TASK_EVENT_MAGIC);
            if was_compressed {
                already_compressed_rows += 1;
            }
            if is_compressed && !was_compressed {
                compressed_rows += 1;
                compression_saved_bytes += raw.len().saturating_sub(encoded.len());
            }
            if recovered_type != *current_type || recovered_kind != *current_kind || encoded != *raw {
                if current_type.is_empty() && !recovered_type.is_empty() {
                    reclassified_blank_rows += 1;
                }
                updates.push((recovered_type, recovered_kind, encoded, *rowid));
                updated_rows += 1;
            }
        }

        if delete_rowids.is_empty() && updates.is_empty() {
            continue;
        }
        run_write_tx(conn, |c| {
            c.execute("DELETE FROM _deep_clean_task_event_deletes", []).map_err(sq_err)?;
            if !delete_rowids.is_empty() {
                let mut ins =
                    c.prepare("INSERT INTO _deep_clean_task_event_deletes(rowid) VALUES (?)").map_err(sq_err)?;
                for rid in &delete_rowids {
                    ins.execute([rid]).map_err(sq_err)?;
                }
                drop(ins);
                let deleted = c
                    .execute(
                        "DELETE FROM storage_events WHERE rowid IN (SELECT rowid FROM _deep_clean_task_event_deletes)",
                        [],
                    )
                    .map_err(sq_err)?;
                if deleted != delete_rowids.len() {
                    return Err(StorageError::new("database_integrity", "task-event delete count mismatched"));
                }
            }
            if !updates.is_empty() {
                let mut upd = c
                    .prepare("UPDATE storage_events SET event_type=?, event_kind=?, event_json=? WHERE rowid=?")
                    .map_err(sq_err)?;
                for (et, ek, ej, rid) in &updates {
                    let changed = upd.execute(params![et, ek, ej.as_slice(), rid]).map_err(sq_err)?;
                    if changed != 1 {
                        return Err(StorageError::new("database_integrity", "task-event update count mismatched"));
                    }
                }
            }
            Ok(())
        })?;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    let retained_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_events WHERE stream_kind='task'", [], |r| r.get(0))
        .map_err(sq_err)?;
    let retained_blank_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_events WHERE stream_kind='task' AND event_type=''", [], |r| r.get(0))
        .map_err(sq_err)?;

    Ok(json!({
        "available": true,
        "mode": "bounded_ttl_type_recovery_usage_projection_codec_backfill",
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "scan_batches": scan_batches,
        "write_batches": write_batches,
        "deleted_rows": deleted_rows,
        "deleted_streaming_rows": deleted_streaming_rows,
        "deleted_structural_rows": deleted_structural_rows,
        "deleted_payload_bytes": deleted_payload_bytes,
        "reclassified_blank_rows": reclassified_blank_rows,
        "opaque_blank_rows": opaque_blank_rows,
        "invalid_blank_rows": invalid_blank_rows,
        "updated_rows": updated_rows,
        "compressed_rows": compressed_rows,
        "compression_saved_bytes": compression_saved_bytes,
        "already_compressed_rows": already_compressed_rows,
        "usage_projection_candidates": usage_projection_candidates,
        "usage_projected_rows": usage_projected_rows,
        "usage_projection_input_bytes": usage_projection_input_bytes,
        "usage_projection_output_bytes": usage_projection_output_bytes,
        "usage_projection_removed_bytes": usage_projection_removed_bytes,
        "invalid_usage_rows": invalid_usage_rows,
        "non_object_usage_rows": non_object_usage_rows,
        "max_batch_payload_bytes": max_batch_payload_bytes,
        "batch_payload_budget_bytes": TASK_EVENT_MAINTENANCE_BATCH_PAYLOAD_BYTES,
        "selection_row_limit": TASK_EVENT_MAINTENANCE_SELECT_ROWS,
        "retained_rows": retained_rows,
        "retained_blank_rows": retained_blank_rows,
    }))
}

pub(super) fn maintain_task_result_storage(conn: &Connection) -> Result<Value, StorageError> {
    if !table_has_columns(conn, "storage_records", &["namespace", "record_key", "value_json", "version"])? {
        return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
    }
    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut already_encoded_rows = 0usize;
    let mut already_encoded_fields = 0usize;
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
    let mut compressed_field_rows: BTreeMap<&'static str, usize> =
        TASK_RESULT_COMPRESSIBLE_FIELDS.iter().map(|f| (*f, 0usize)).collect();

    let mut last_key = String::new();
    loop {
        let rows: Vec<(String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT record_key,version,length(CAST(value_json AS BLOB)) \
                     FROM storage_records WHERE namespace='task_results' AND record_key>? \
                     AND length(CAST(value_json AS BLOB))>=? ORDER BY record_key LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_key.as_str(),
                        TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES as i64,
                        TASK_RESULT_MAINTENANCE_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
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
            if cand.2 > TASK_RESULT_MAINTENANCE_DOCUMENT_BYTES {
                oversize_rows += 1;
                last_key = cand.0;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.2 > TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.2;
            last_key = cand.0.clone();
            selected.push(cand);
            if page_bytes >= TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        struct TaskResultUpdate {
            key: String,
            version: i64,
            src_bytes: usize,
            stored: Vec<u8>,
            comp_fields: Vec<&'static str>,
        }
        let mut updates: Vec<TaskResultUpdate> = Vec::new();
        for (key, version, src_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(value_json AS BLOB) FROM storage_records WHERE namespace='task_results' AND record_key=? AND version=?",
                    params![&key, version],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != src_bytes {
                return Err(StorageError::new("database_conflict", "task-result length changed during maintenance"));
            }
            let compact = (|| -> Result<(Vec<u8>, Vec<&'static str>, usize), ()> {
                let stored_val = crate::json::loads(&raw).map_err(|_| ())?;
                let prev_fields = stored_val.as_object().map_or(0, |m| {
                    TASK_RESULT_COMPRESSIBLE_FIELDS
                        .iter()
                        .filter(|f| {
                            m.get(**f)
                                .and_then(Value::as_object)
                                .is_some_and(|o| o.contains_key(TASK_RESULT_FIELD_CODEC_KEY))
                        })
                        .count()
                });
                let public_val = decode_task_result_fields(stored_val, None).map_err(|_| ())?;
                let public_doc = crate::json::dumps_sorted(&public_val);
                let (stored_doc, stored_enc_val, comp_fields) =
                    encode_task_result_document_with_metrics(&public_val).map_err(|_| ())?;
                let hydrated = decode_task_result_fields(stored_enc_val, None).map_err(|_| ())?;
                if crate::json::dumps_sorted(&hydrated) != public_doc {
                    return Err(());
                }
                Ok((stored_doc, comp_fields, prev_fields))
            })();
            let Ok((stored_doc, comp_fields, prev_fields)) = compact else {
                invalid_rows += 1;
                continue;
            };
            if prev_fields > 0 {
                already_encoded_rows += 1;
                already_encoded_fields += prev_fields;
            }
            if stored_doc.len() >= raw.len() {
                unchanged_rows += 1;
                continue;
            }
            updates.push(TaskResultUpdate { key, version, src_bytes: raw.len(), stored: stored_doc, comp_fields });
        }
        if updates.is_empty() {
            continue;
        }
        let changed_count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for upd in &updates {
                let changed = c
                    .execute(
                        "UPDATE storage_records SET value_json=? WHERE namespace='task_results' \
                         AND record_key=? AND version=? AND length(CAST(value_json AS BLOB))=?",
                        params![upd.stored.as_slice(), &upd.key, upd.version, upd.src_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new("database_conflict", "task-result update count mismatched"));
                }
                n += 1;
            }
            Ok(n)
        })?;
        for upd in &updates {
            updated_input_bytes += upd.src_bytes;
            updated_stored_bytes += upd.stored.len();
            saved_bytes += upd.src_bytes.saturating_sub(upd.stored.len());
            for f in &upd.comp_fields {
                if let Some(slot) = compressed_field_rows.get_mut(f) {
                    *slot += 1;
                }
            }
        }
        updated_rows += changed_count;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    Ok(json!({
        "mode": "lossless_task_result_field_codec",
        "minimum_document_bytes": TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES,
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "already_encoded_rows": already_encoded_rows,
        "already_encoded_fields": already_encoded_fields,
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
        "selection_row_limit": TASK_RESULT_MAINTENANCE_SELECT_ROWS,
        "page_payload_budget_bytes": TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": TASK_RESULT_MAINTENANCE_DOCUMENT_BYTES,
        "compressed_field_rows": compressed_field_rows,
    }))
}
