use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::backup::policy;
use crate::error::StorageError;
use crate::mount::requires_offline_compaction;
use crate::ops::core::codecs::TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES;
use crate::schema;

use super::sqlite_ops::*;

pub(super) fn exact_table_measurement(
    row_count: i64,
    payload_bytes: i64,
    min_rowid: Option<i64>,
    max_rowid: Option<i64>,
) -> Value {
    let rows = row_count.max(0);
    let encoded = payload_bytes.max(0);
    let minimum = min_rowid.unwrap_or(0);
    let maximum = max_rowid.unwrap_or(0);
    let span = if rows > 0 { maximum - minimum + 1 } else { 0 };
    let avg = if rows > 0 { ((encoded as f64) / (rows as f64)).round() as i64 } else { 0 };
    json!({
        "measurement": "exact_encoded_payload",
        "row_count": rows,
        "min_rowid": minimum,
        "max_rowid": maximum,
        "rowid_span": span,
        "rowid_holes": (span - rows).max(0),
        "payload_bytes": encoded,
        "avg_payload_bytes": avg,
        "estimated_bytes": encoded,
        "estimated_bytes_is_exact": true,
    })
}

pub(super) fn payload_length_expr(columns: &[&str]) -> String {
    columns
        .iter()
        .map(|col| format!("length(CAST(COALESCE({},'') AS BLOB))", quote_ident(col)))
        .collect::<Vec<_>>()
        .join("+")
}

pub(super) fn is_budget_error(err: &rusqlite::Error, deadline: Instant) -> bool {
    err.to_string().to_ascii_lowercase().contains("interrupted") && Instant::now() >= deadline
}

pub(super) fn measure_table(
    conn: &Connection,
    table: &str,
    columns: &[&str],
    deadline: Instant,
) -> Result<Value, rusqlite::Error> {
    let sql = format!(
        "SELECT count(*), COALESCE(sum({}), 0), min(rowid), max(rowid) FROM {}",
        payload_length_expr(columns),
        quote_ident(table)
    );
    let (rows, bytes, min_id, max_id): (i64, i64, Option<i64>, Option<i64>) =
        conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let _ = deadline;
    Ok(exact_table_measurement(rows, bytes, min_id, max_id))
}

pub(super) fn measure_storage_conversation_turns(conn: &Connection, min_bytes: i64) -> Result<Value, rusqlite::Error> {
    let sql = "SELECT count(*), COALESCE(sum(projection_bytes+settlement_bytes),0), \
               min(rowid), max(rowid), \
               COALESCE(sum(CASE WHEN projection_bytes>=? THEN 1 ELSE 0 END),0), \
               COALESCE(sum(CASE WHEN projection_bytes>=? THEN projection_bytes ELSE 0 END),0) \
               FROM (SELECT rowid, length(CAST(projection_json AS BLOB)) AS projection_bytes, \
               length(CAST(settlement_json AS BLOB)) AS settlement_bytes FROM storage_conversation_turns)";
    let (rows, bytes, min_id, max_id, cand_rows, cand_bytes): (i64, i64, Option<i64>, Option<i64>, i64, i64) = conn
        .query_row(sql, params![min_bytes, min_bytes], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?;
    let mut m = exact_table_measurement(rows, bytes, min_id, max_id);
    m["turn_projection_codec_candidates"] = json!({
        "measurement": "exact_threshold_source_payload",
        "minimum_projection_bytes": min_bytes,
        "row_count": cand_rows.max(0),
        "projection_bytes": cand_bytes.max(0),
        "semantic_savings_require_offline_validation": true,
    });
    Ok(m)
}

pub(super) fn measure_storage_records(conn: &Connection) -> Result<Value, rusqlite::Error> {
    let min_bytes = TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES as i64;
    let sql = "SELECT count(*), COALESCE(sum(payload_bytes),0), min(rowid), max(rowid), \
               COALESCE(sum(CASE WHEN namespace='task_results' AND payload_bytes>=? THEN 1 ELSE 0 END),0), \
               COALESCE(sum(CASE WHEN namespace='task_results' AND payload_bytes>=? THEN payload_bytes ELSE 0 END),0) \
               FROM (SELECT rowid, namespace, length(CAST(value_json AS BLOB)) AS payload_bytes FROM storage_records)";
    let (rows, bytes, min_id, max_id, cand_rows, cand_bytes): (i64, i64, Option<i64>, Option<i64>, i64, i64) = conn
        .query_row(sql, params![min_bytes, min_bytes], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?;
    let mut m = exact_table_measurement(rows, bytes, min_id, max_id);
    m["task_result_field_codec_candidates"] = json!({
        "measurement": "exact_threshold_source_payload",
        "minimum_document_bytes": min_bytes,
        "row_count": cand_rows.max(0),
        "source_document_bytes": cand_bytes.max(0),
        "semantic_savings_require_offline_validation": true,
    });
    Ok(m)
}

pub(super) fn measure_storage_events(conn: &Connection, deadline: Instant) -> Result<Value, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT stream_kind, event_type, count(*), COALESCE(sum(length(CAST(event_json AS BLOB))), 0), \
         min(rowid), max(rowid), min(created_at_ms), max(created_at_ms) \
         FROM storage_events GROUP BY stream_kind, event_type ORDER BY stream_kind, event_type LIMIT ?",
    )?;
    let rows_iter = stmt.query_map(params![(ANALYZE_EVENT_GROUP_LIMIT + 1) as i64], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<i64>>(6)?.unwrap_or(0),
            r.get::<_, Option<i64>>(7)?.unwrap_or(0),
        ))
    })?;
    let rows: Vec<_> = rows_iter.collect::<Result<Vec<_>, _>>()?;
    let truncated = rows.len() > ANALYZE_EVENT_GROUP_LIMIT;
    let visible = &rows[..rows.len().min(ANALYZE_EVENT_GROUP_LIMIT)];
    let mut m = if truncated {
        measure_table(conn, "storage_events", &["event_json"], deadline)?
    } else {
        let total_rows: i64 = rows.iter().map(|r| r.2).sum();
        let total_bytes: i64 = rows.iter().map(|r| r.3).sum();
        let min_id = rows.iter().filter_map(|r| r.4).min();
        let max_id = rows.iter().filter_map(|r| r.5).max();
        exact_table_measurement(total_rows, total_bytes, min_id, max_id)
    };
    let groups: Vec<Value> = visible
        .iter()
        .map(|r| {
            let avg = ((r.3 as f64) / (r.2.max(1) as f64)).round() as i64;
            json!({
                "stream_kind": r.0,
                "event_type": r.1,
                "row_count": r.2,
                "payload_bytes": r.3,
                "avg_payload_bytes": avg,
                "oldest_created_at_ms": r.6,
                "newest_created_at_ms": r.7,
            })
        })
        .collect();
    m["groups"] = Value::Array(groups);
    m["group_limit"] = json!(ANALYZE_EVENT_GROUP_LIMIT);
    m["groups_truncated"] = json!(truncated);
    Ok(m)
}

pub(super) fn measure_storage_conversations(conn: &Connection) -> Result<(Value, Value), rusqlite::Error> {
    let sql = "SELECT count(*), COALESCE(sum(length(CAST(messages_json AS BLOB))),0), \
               COALESCE(sum(length(CAST(search_text AS BLOB))),0), min(rowid), max(rowid), \
               COALESCE(sum(CASE WHEN search_text<>'' THEN 1 ELSE 0 END),0) FROM storage_conversations";
    let (rows, msg_bytes, search_bytes, min_id, max_id, cand_rows): (i64, i64, i64, Option<i64>, Option<i64>, i64) =
        conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
    let m = exact_table_measurement(rows, msg_bytes.max(0) + search_bytes.max(0), min_id, max_id);
    let retirement = json!({
        "mode": "rebuildable_header_projection_retirement",
        "measurement": "exact_encoded_payload",
        "measurement_complete": true,
        "candidate_rows": cand_rows.max(0),
        "payload_bytes": search_bytes.max(0),
    });
    Ok((m, retirement))
}

pub(super) fn measure_transport_retention(
    conn: &Connection,
    existing_tables: &BTreeSet<String>,
    ttl_days: f64,
    now_ms: i64,
    deadline: Instant,
) -> Value {
    let attempt_cutoff_ms = (now_ms as f64 - ttl_days * 86_400_000.0) as i64;
    let placeholders = vec!["?"; STRUCTURAL_EVENT_TYPES.len()].join(",");
    let sidecar_sql = "SELECT count(*), COALESCE(sum(length(CAST(events.payload_json AS BLOB))), 0) \
         FROM storage_attempt_events AS events \
         JOIN storage_generation_attempts AS attempts ON attempts.attempt_id = events.attempt_id \
         WHERE attempts.status NOT IN ('pending','running') \
         AND attempts.settled_at IS NOT NULL AND attempts.settled_at < ? \
         AND NOT EXISTS (SELECT 1 FROM storage_conversation_changes AS changes \
         WHERE changes.attempt_id=attempts.attempt_id AND changes.attempt_sequence IS NOT NULL)";
    let attempt_sql = "SELECT count(*), COALESCE(sum(length(CAST(old.payload AS BLOB))), 0) \
         FROM attempt_events AS old WHERE old.created_at < ? \
         AND EXISTS (SELECT 1 FROM attempt_events AS newer WHERE newer.attempt_id = old.attempt_id AND newer.seq > old.seq)";
    let task_stream_sql = format!(
        "SELECT count(*), COALESCE(sum(length(CAST(payload AS BLOB))), 0) \
         FROM task_events WHERE ts_ms < ? AND type NOT IN ({placeholders})"
    );
    let task_struct_sql = format!(
        "SELECT count(*), COALESCE(sum(length(CAST(payload AS BLOB))), 0) \
         FROM task_events WHERE ts_ms < ? AND type IN ({placeholders})"
    );

    let specs: Vec<(&str, &[&str], String, Vec<rusqlite::types::Value>)> = vec![
        (
            "storage_attempt_events",
            &["storage_attempt_events", "storage_generation_attempts", "storage_conversation_changes"],
            sidecar_sql.to_owned(),
            vec![rusqlite::types::Value::Integer(attempt_cutoff_ms)],
        ),
        (
            "attempt_events",
            &["attempt_events"],
            attempt_sql.to_owned(),
            vec![rusqlite::types::Value::Integer(attempt_cutoff_ms)],
        ),
        (
            "task_events_streaming",
            &["task_events"],
            task_stream_sql,
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STREAMING_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect(),
        ),
        (
            "task_events_structural",
            &["task_events"],
            task_struct_sql,
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STRUCTURAL_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect(),
        ),
    ];

    let mut sources = Map::new();
    let mut complete = true;
    let mut timed_out = false;
    let mut candidate_rows = 0i64;
    let mut candidate_payload_bytes = 0i64;
    let mut completed_sources = 0usize;

    for (name, required, sql, bind) in specs {
        if !required.iter().all(|t| existing_tables.contains(*t)) {
            sources.insert(name.into(), json!({"measurement": "not_applicable", "row_count": 0, "payload_bytes": 0}));
            continue;
        }
        if timed_out || Instant::now() >= deadline {
            complete = false;
            timed_out = true;
            sources.insert(name.into(), json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}));
            continue;
        }
        let res: Result<(i64, i64), rusqlite::Error> =
            conn.query_row(&sql, rusqlite::params_from_iter(bind.iter()), |r| Ok((r.get(0)?, r.get(1)?)));
        match res {
            Ok((rows, bytes)) => {
                let rows = rows.max(0);
                let bytes = bytes.max(0);
                candidate_rows += rows;
                candidate_payload_bytes += bytes;
                completed_sources += 1;
                sources.insert(
                    name.into(),
                    json!({
                        "measurement": "exact_expired_payload",
                        "row_count": rows,
                        "payload_bytes": bytes,
                    }),
                );
            }
            Err(err) => {
                complete = false;
                if is_budget_error(&err, deadline) {
                    timed_out = true;
                    sources.insert(
                        name.into(),
                        json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}),
                    );
                } else {
                    sources.insert(name.into(), json!({"error": err.to_string(), "measurement": "not_completed"}));
                }
            }
        }
    }

    json!({
        "measurement": "exact_expired_payload",
        "measurement_complete": complete,
        "timed_out": timed_out,
        "ttl_days": ttl_days,
        "candidate_rows": candidate_rows,
        "candidate_payload_bytes": candidate_payload_bytes,
        "completed_sources": completed_sources,
        "sources": Value::Object(sources),
    })
}

pub(super) fn operator_managed_large_file_inventory(
    data_dir: &Path,
    excluded: &HashSet<String>,
    min_bytes: u64,
) -> Value {
    let mut entries: Vec<PathBuf> =
        fs::read_dir(data_dir).map(|it| it.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut rows = Vec::new();
    let mut scanned = 0usize;
    let mut capped = false;
    let mut total_logical = 0u64;
    let mut total_allocated = 0u64;
    for path in entries {
        if scanned >= OPERATOR_MANAGED_FILE_SCAN_LIMIT {
            capped = true;
            break;
        }
        scanned += 1;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if excluded.contains(&name) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() || meta.len() < min_bytes {
            continue;
        }
        let alloc = allocated_bytes(&meta);
        let mtime = meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9;
        total_logical += meta.len();
        total_allocated += alloc;
        rows.push(json!({
            "name": name,
            "path": path.to_string_lossy(),
            "logical_bytes": meta.len(),
            "allocated_bytes": alloc,
            "modified_at_unix_s": (mtime * 1000.0).round() / 1000.0,
            "lifecycle": "owner_signoff_required",
        }));
    }
    json!({
        "minimum_logical_bytes": min_bytes,
        "entry_scan_limit": OPERATOR_MANAGED_FILE_SCAN_LIMIT,
        "scanned_entries": scanned,
        "capped": capped,
        "count": rows.len(),
        "total_logical_bytes": total_logical,
        "total_allocated_bytes": total_allocated,
        "artifacts": rows,
    })
}

pub(super) fn operator_managed_directory_inventory(data_dir: &Path) -> Value {
    let mut selected: BTreeMap<String, (PathBuf, &'static str)> = BTreeMap::new();
    for (name, lifecycle) in
        [("db_snapshots", "retired_sqlite_backup_owner_review"), ("pg_backups", "postgres_backup_owner_review")]
    {
        let p = data_dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_dir() {
                selected.insert(name.to_owned(), (p, lifecycle));
            }
        }
    }
    let mut root_scanned = 0usize;
    let mut root_capped = false;
    if let Ok(entries) = fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            if root_scanned >= OPERATOR_MANAGED_DIRECTORY_SCAN_LIMIT {
                root_capped = true;
                break;
            }
            root_scanned += 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("retired_migration_artifacts-") && !selected.contains_key(&name) {
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    if meta.file_type().is_dir() {
                        selected.insert(name, (entry.path(), "retired_migration_owner_review"));
                    }
                }
            }
        }
    }

    let mut directories = Vec::new();
    let mut total_count = 0usize;
    let mut total_logical = 0u64;
    let mut total_allocated = 0u64;
    for (name, (dir, lifecycle)) in selected {
        let mut artifacts: Vec<(u64, String, Value, u64)> = Vec::new();
        let mut scanned = 0usize;
        let mut capped = false;
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if scanned >= OPERATOR_MANAGED_DIRECTORY_ENTRY_SCAN_LIMIT {
                    capped = true;
                    break;
                }
                scanned += 1;
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if !meta.file_type().is_file() {
                    continue;
                }
                let entry_name = entry.file_name().to_string_lossy().into_owned();
                let logical = meta.len();
                let alloc = allocated_bytes(&meta);
                let mtime = meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9;
                let item = json!({
                    "name": entry_name,
                    "path": path.to_string_lossy(),
                    "logical_bytes": logical,
                    "allocated_bytes": alloc,
                    "modified_at_unix_s": (mtime * 1000.0).round() / 1000.0,
                    "hard_link_count": meta.nlink().max(1),
                });
                artifacts.push((alloc, entry_name, item, logical));
            }
        }
        artifacts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let dir_logical: u64 = artifacts.iter().map(|a| a.3).sum();
        let dir_allocated: u64 = artifacts.iter().map(|a| a.0).sum();
        let dir_count = artifacts.len();
        total_count += dir_count;
        total_logical += dir_logical;
        total_allocated += dir_allocated;
        let rows: Vec<Value> = artifacts.into_iter().map(|a| a.2).collect();
        directories.push(json!({
            "name": name,
            "path": dir.to_string_lossy(),
            "lifecycle": lifecycle,
            "entry_scan_limit": OPERATOR_MANAGED_DIRECTORY_ENTRY_SCAN_LIMIT,
            "scanned_entries": scanned,
            "capped": capped,
            "count": dir_count,
            "total_logical_bytes": dir_logical,
            "total_allocated_bytes": dir_allocated,
            "artifacts": rows,
        }));
    }
    json!({
        "root_entry_scan_limit": OPERATOR_MANAGED_DIRECTORY_SCAN_LIMIT,
        "root_scanned_entries": root_scanned,
        "root_capped": root_capped,
        "directory_count": directories.len(),
        "count": total_count,
        "total_logical_bytes": total_logical,
        "total_allocated_bytes": total_allocated,
        "directories": directories,
    })
}

pub(super) fn format_ttl_g(ttl_days: f64) -> String {
    if ttl_days.fract() == 0.0 && ttl_days.abs() < 1e12 {
        format!("{}", ttl_days as i64)
    } else {
        format!("{ttl_days}")
    }
}

pub(super) fn offline_maintenance_plan(compaction_plan: &Value) -> Value {
    let physical_freelist = compaction_plan["offline_compaction_recommended"].as_bool().unwrap_or(false);
    let index_work = compaction_plan["offline_index_maintenance_required"].as_bool().unwrap_or(false);
    let expired_payload_bytes = compaction_plan["transport_retention"]["candidate_payload_bytes"].as_i64().unwrap_or(0);
    let mirror = &compaction_plan["legacy_conversation_mirror_retirement"];
    let mirror_payload_bytes = if mirror["measurement_complete"].as_bool().unwrap_or(false) {
        mirror["measured_payload_bytes"].as_i64().unwrap_or(0)
    } else {
        0
    };
    let header_search = &compaction_plan["conversation_search_text_retirement"];
    let header_search_payload_bytes = if header_search["measurement_complete"].as_bool().unwrap_or(false) {
        header_search["payload_bytes"].as_i64().unwrap_or(0)
    } else {
        0
    };

    let mut reasons = Vec::new();
    if physical_freelist {
        reasons.push("bulk_freelist");
    }
    if expired_payload_bytes > 0 {
        reasons.push("expired_transport");
    }
    if mirror_payload_bytes > 0 {
        reasons.push("conditional_legacy_conversation_mirrors");
    }
    if header_search_payload_bytes > 0 {
        reasons.push("rebuildable_conversation_search_text");
    }
    if index_work {
        reasons.push("deferred_index_maintenance");
    }

    let requires_physical_reclaim =
        physical_freelist || expired_payload_bytes > 0 || mirror_payload_bytes > 0 || header_search_payload_bytes > 0;
    let mut mode = "none";
    let mut command = String::new();
    let mut blocked_reason = "";
    if requires_physical_reclaim {
        if compaction_plan["verified_copy_capacity_ok"].as_bool().unwrap_or(false) {
            mode = "verified_copy";
            let mut parts = vec!["tofu-sql-authority deep-clean".to_owned(), "--offline".to_owned()];
            if mirror_payload_bytes > 0 {
                parts.push("--retire-legacy-conversation-mirrors".to_owned());
            }
            let ttl_days = compaction_plan["transport_retention"]["ttl_days"].as_f64().unwrap_or(1.0);
            parts.push("--ttl-days".to_owned());
            parts.push(format_ttl_g(ttl_days));
            parts.push("--confirm".to_owned());
            command = parts.join(" ");
        } else {
            mode = "verified_copy_capacity_blocked";
            blocked_reason = "insufficient_free_bytes_for_verified_copy";
        }
    } else if index_work {
        mode = "index_only";
        command = "tofu-sql-authority deep-clean --offline --no-vacuum --confirm".to_owned();
    }

    json!({
        "recommended": !reasons.is_empty(),
        "mode": mode,
        "reasons": reasons,
        "requires_stopped_server": !reasons.is_empty(),
        "requires_physical_reclaim": requires_physical_reclaim,
        "expired_transport_payload_bytes": expired_payload_bytes,
        "conditional_legacy_mirror_payload_bytes": mirror_payload_bytes,
        "rebuildable_conversation_search_text_bytes": header_search_payload_bytes,
        "recommended_command": command,
        "blocked_reason": blocked_reason,
    })
}

/// `storage_deep_clean --analyze`.
pub fn analyze(project_root: &Path, ttl_days: f64) -> Result<Value, StorageError> {
    if !ttl_days.is_finite() || ttl_days <= 0.0 {
        return Err(StorageError::new("database_invalid_payload", "ttl_days must be a positive finite number"));
    }
    let data_dir = project_root.join("data");
    let path = data_dir.join("tofu.db");
    let header = parse_header(&path)?;
    let live_bytes = header["live_bytes"].as_u64().unwrap_or(0);
    let (src_bytes, reserve_bytes, required_free) = copy_capacity_requirement(live_bytes, 0);
    let available = free_disk_bytes(&data_dir)?;
    let freelist_pages = header["freelist_pages"].as_u64().unwrap_or(0) as i64;
    let page_count = header["page_count"].as_u64().unwrap_or(0) as i64;

    let mut rollback_inventory = policy::rollback_artifact_inventory(&data_dir);
    let mut excluded: HashSet<String> = ["tofu.db", "tofu.db-wal", "tofu.db-shm"].into_iter().map(Into::into).collect();
    if let Some(items) = rollback_inventory["artifacts"].as_array_mut() {
        for artifact in items {
            if let Some(name) = artifact["name"].as_str().map(ToOwned::to_owned) {
                artifact["retire_command"] =
                    json!(format!("tofu-sql-authority deep-clean --retire-rollback {name} --confirm"));
                excluded.insert(name);
            }
        }
    }
    let sqlite_backups = policy::verified_backup_inventory(&data_dir.join("backups"));
    let operator_managed =
        operator_managed_large_file_inventory(&data_dir, &excluded, OPERATOR_MANAGED_LARGE_FILE_MIN_BYTES);
    let operator_directories = operator_managed_directory_inventory(&data_dir);
    let total_recovery_alloc = rollback_inventory["total_allocated_bytes"].as_u64().unwrap_or(0)
        + sqlite_backups["total_allocated_bytes"].as_u64().unwrap_or(0)
        + operator_managed["total_allocated_bytes"].as_u64().unwrap_or(0)
        + operator_directories["total_allocated_bytes"].as_u64().unwrap_or(0);

    let mut compaction_plan = json!({
        "source_bytes": src_bytes,
        "reserve_bytes": reserve_bytes,
        "required_free_bytes": required_free,
        "available_free_bytes": available,
        "verified_copy_capacity_ok": available >= required_free,
        "offline_compaction_recommended": requires_offline_compaction(freelist_pages, page_count),
    });

    let conn = open_ro(&path)?;
    let existing = schema_names(&conn, "table")?;
    let existing_indexes = schema_names(&conn, "index")?;
    let mut applicable_indexes = Vec::new();
    for statement in &schema::contract().deferred_indexes {
        let (index_name, table_name) = deferred_index_identity(&schema::render_sqlite(statement))?;
        if existing.contains(&table_name) {
            applicable_indexes.push(index_name);
        }
    }
    let missing_indexes: Vec<String> =
        applicable_indexes.into_iter().filter(|n| !existing_indexes.contains(n)).collect();
    let obsolete_indexes: Vec<String> = OBSOLETE_DEFERRED_INDEX_NAMES
        .iter()
        .filter(|n| existing_indexes.contains(**n))
        .map(|s| (*s).to_owned())
        .collect();
    compaction_plan["missing_deferred_indexes"] = json!(missing_indexes);
    compaction_plan["obsolete_deferred_indexes"] = json!(obsolete_indexes);
    compaction_plan["offline_index_maintenance_required"] =
        json!(!missing_indexes.is_empty() || !obsolete_indexes.is_empty());

    let retention_mode = if TASK_EVENT_RETENTION_INDEX_NAMES.iter().all(|n| existing_indexes.contains(*n)) {
        "tier_partial_v2"
    } else if existing_indexes.contains(LEGACY_TASK_EVENT_RETENTION_INDEX_NAME) {
        "legacy_exact_type"
    } else {
        "disabled_missing_index"
    };
    compaction_plan["online_event_retention"] = json!({
        "mode": retention_mode,
        "legacy_event_type_limit": if retention_mode == "legacy_exact_type" { LEGACY_TASK_EVENT_RETENTION_TYPE_LIMIT } else { 0 },
    });

    let mirror_tables = ["conversation_messages", "conversation_turns", "conversations", "storage_conversations"];
    let mut mirror_presence = Map::new();
    let mut mirror_available = true;
    for t in mirror_tables {
        let present = existing.contains(t);
        if !present {
            mirror_available = false;
        }
        mirror_presence.insert(t.into(), Value::Bool(present));
    }
    compaction_plan["legacy_conversation_mirror_retirement"] = json!({
        "available": mirror_available,
        "table_presence": Value::Object(mirror_presence),
        "mode": if mirror_available { "explicit_offline_semantic_verification" } else { "not_applicable" },
        "command": if mirror_available {
            "tofu-sql-authority deep-clean --offline --retire-legacy-conversation-mirrors --confirm"
        } else { "" },
        "measured_payload_bytes": 0,
        "measurement_complete": false,
    });

    let search_retirement_available = table_has_columns(&conn, "storage_conversations", &["search_text"])?;
    let mut search_retirement = json!({
        "available": search_retirement_available,
        "mode": if search_retirement_available { "rebuildable_header_projection_retirement" } else { "not_applicable" },
        "measurement": "not_completed",
        "measurement_complete": false,
        "candidate_rows": 0,
        "payload_bytes": 0,
    });

    let scan_started = Instant::now();
    let deadline = scan_started + Duration::from_secs_f64(ANALYZE_SQL_BUDGET_SECONDS);
    conn.progress_handler(ANALYZE_SQL_PROGRESS_STEPS, Some(move || Instant::now() >= deadline));

    let mut tables = Map::new();
    let mut completed_tables = 0usize;
    let mut timed_out = false;

    for (table, columns) in ANALYZE_TABLES {
        if !existing.contains(*table) {
            continue;
        }
        if timed_out || Instant::now() >= deadline {
            timed_out = true;
            tables
                .insert((*table).into(), json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}));
            continue;
        }
        let result = match *table {
            "storage_events" => measure_storage_events(&conn, deadline),
            "storage_conversation_turns" => {
                measure_storage_conversation_turns(&conn, TURN_PROJECTION_CODEC_MIN_BYTES as i64)
            }
            "storage_records" => measure_storage_records(&conn),
            "storage_conversations" => match measure_storage_conversations(&conn) {
                Ok((m, ret)) => {
                    if let (Some(dst), Some(src)) = (search_retirement.as_object_mut(), ret.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    Ok(m)
                }
                Err(e) => Err(e),
            },
            _ => measure_table(&conn, table, columns, deadline),
        };
        match result {
            Ok(m) => {
                tables.insert((*table).into(), m);
                completed_tables += 1;
            }
            Err(err) => {
                if is_budget_error(&err, deadline) {
                    timed_out = true;
                    tables.insert(
                        (*table).into(),
                        json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}),
                    );
                } else {
                    tables.insert((*table).into(), json!({"error": err.to_string()}));
                }
            }
        }
    }

    if search_retirement_available && !search_retirement["measurement_complete"].as_bool().unwrap_or(false) {
        if let Some(err) = tables.get("storage_conversations").and_then(|v| v.get("error")).cloned() {
            search_retirement["error"] = err;
        }
    }
    compaction_plan["conversation_search_text_retirement"] = search_retirement;

    let retention = measure_transport_retention(&conn, &existing, ttl_days, now_unix_ms(), deadline);
    timed_out = timed_out || retention["timed_out"].as_bool().unwrap_or(false);
    let completed_retention = retention["completed_sources"].as_u64().unwrap_or(0);
    compaction_plan["transport_retention"] = retention;

    conn.progress_handler(0, None::<fn() -> bool>);
    drop(conn);

    let mirror_tables_only = ["conversations", "conversation_messages", "conversation_turns"];
    let mirror_complete = mirror_available
        && mirror_tables_only.iter().all(|t| {
            tables.get(*t).and_then(|m| m.get("measurement")).and_then(Value::as_str) == Some("exact_encoded_payload")
        });
    compaction_plan["legacy_conversation_mirror_retirement"]["measurement_complete"] = json!(mirror_complete);
    if mirror_complete {
        let sum: i64 = mirror_tables_only
            .iter()
            .map(|t| tables.get(*t).and_then(|m| m.get("payload_bytes")).and_then(Value::as_i64).unwrap_or(0))
            .sum();
        compaction_plan["legacy_conversation_mirror_retirement"]["measured_payload_bytes"] = json!(sum);
    }

    compaction_plan["offline_maintenance"] = offline_maintenance_plan(&compaction_plan);
    let elapsed_s = (scan_started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;

    Ok(json!({
        "authority": path.to_string_lossy(),
        "header": header,
        "compaction_plan": compaction_plan,
        "recovery_artifacts": {
            "deep_clean_rollbacks": rollback_inventory,
            "verified_sqlite_backups": sqlite_backups,
            "operator_managed_large_files": operator_managed,
            "operator_managed_directories": operator_directories,
            "total_allocated_bytes": total_recovery_alloc,
        },
        "tables": Value::Object(tables),
        "table_scan": {
            "method": "exact_encoded_payload",
            "budget_seconds": ANALYZE_SQL_BUDGET_SECONDS,
            "progress_steps": ANALYZE_SQL_PROGRESS_STEPS,
            "completed_tables": completed_tables,
            "completed_retention_sources": completed_retention,
            "timed_out": timed_out,
            "elapsed_seconds": elapsed_s,
        },
    }))
}
