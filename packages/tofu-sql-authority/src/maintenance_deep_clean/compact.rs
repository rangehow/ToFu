use std::collections::BTreeMap;
use std::fs::{self};
use std::path::Path;
use std::time::Instant;

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::backup::{self, policy};
use crate::error::StorageError;
use crate::lease::ProjectLease;
use crate::schema;

use super::compaction_archives::*;
use super::conversations::*;
use super::legacy_mirrors::*;
use super::sqlite_ops::*;
use super::transport_and_events::*;

pub(super) fn retire_obsolete_deferred_indexes(
    conn: &Connection,
    checkpoint: bool,
) -> Result<Vec<String>, StorageError> {
    let mut retired = Vec::new();
    for name in OBSOLETE_DEFERRED_INDEX_NAMES {
        if !index_exists(conn, name)? {
            continue;
        }
        run_write_tx(conn, |c| {
            c.execute(&format!("DROP INDEX {}", quote_ident(name)), []).map_err(sq_err)?;
            Ok(())
        })?;
        if checkpoint {
            checkpoint_wal(conn)?;
        }
        retired.push((*name).to_owned());
    }
    Ok(retired)
}

pub(super) fn install_deferred_indexes(conn: &Connection, checkpoint: bool) -> Result<Vec<String>, StorageError> {
    let existing = schema_names(conn, "table")?;
    let mut installed = Vec::new();
    for raw_stmt in &schema::contract().deferred_indexes {
        let statement = schema::render_sqlite(raw_stmt);
        let (index_name, table_name) = deferred_index_identity(&statement)?;
        if !existing.contains(&table_name) || index_exists(conn, &index_name)? {
            continue;
        }
        run_write_tx(conn, |c| {
            c.execute(&statement, []).map_err(sq_err)?;
            Ok(())
        })?;
        if checkpoint {
            checkpoint_wal(conn)?;
        }
        installed.push(index_name);
    }
    Ok(installed)
}

pub(super) fn incremental_reclaim_all(conn: &Connection, batch_pages: i64) -> Result<Value, StorageError> {
    let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).map_err(sq_err)?;
    if mode != 2 {
        return Err(StorageError::new(
            "database_integrity",
            format!("low-space reclaim requires auto_vacuum=INCREMENTAL; authority mode is {mode}"),
        ));
    }
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).map_err(sq_err)?;
    let initial: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).map_err(sq_err)?;
    let mut remaining = initial;
    let mut reclaimed = 0i64;
    while remaining > 0 {
        let requested = batch_pages.max(1).min(remaining);
        {
            let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({requested})")).map_err(sq_err)?;
            let mut rows = stmt.query([]).map_err(sq_err)?;
            while rows.next().map_err(sq_err)?.is_some() {}
        }
        checkpoint_wal(conn)?;
        let current: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).map_err(sq_err)?;
        if current >= remaining {
            return Err(StorageError::new(
                "database_unavailable",
                format!("incremental_vacuum made no progress; refusing an unbounded cleanup loop with {remaining} free pages remaining"),
            ));
        }
        reclaimed += remaining - current;
        remaining = current;
    }
    Ok(json!({
        "initial_free_pages": initial,
        "reclaimed_pages": reclaimed,
        "reclaimed_bytes": reclaimed * page_size,
        "batch_pages": batch_pages,
    }))
}

pub(super) fn table_count(conn: &Connection, table: &str) -> Result<Option<i64>, StorageError> {
    let exists: Option<i64> =
        conn.query_row("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?", [table], |r| r.get(0)).ok();
    if exists.is_none() {
        return Ok(None);
    }
    let count: i64 =
        conn.query_row(&format!("SELECT count(*) FROM {}", quote_ident(table)), [], |r| r.get(0)).map_err(sq_err)?;
    Ok(Some(count))
}

pub(super) fn verify_authority(
    candidate: &Path,
    parity_before: &BTreeMap<String, Option<i64>>,
) -> Result<Value, StorageError> {
    let conn = open_ro(candidate)?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).map_err(sq_err)?;
    if integrity != "ok" {
        return Err(StorageError::new(
            "database_integrity",
            format!("compacted authority failed integrity_check: {integrity}"),
        ));
    }
    let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).map_err(sq_err)?;
    if mode != 2 {
        return Err(StorageError::new(
            "database_integrity",
            format!("compacted authority lost auto_vacuum=INCREMENTAL (mode={mode}); refusing publication"),
        ));
    }
    let mut parity_after = Map::new();
    let mut mismatches = Vec::new();
    for (table, before) in parity_before {
        let after = table_count(&conn, table)?;
        if after != *before {
            mismatches.push(table.clone());
        }
        parity_after.insert(
            table.clone(),
            match after {
                Some(n) => json!(n),
                None => Value::Null,
            },
        );
    }
    if !mismatches.is_empty() {
        return Err(StorageError::new(
            "database_integrity",
            format!("row-count parity mismatch on {mismatches:?}; refusing publication"),
        ));
    }
    Ok(Value::Object(parity_after))
}

/// `storage_deep_clean --offline --confirm`.
pub fn offline_compact(
    project_root: &Path,
    ttl_days: f64,
    vacuum: bool,
    low_space: bool,
    retire_legacy_conversation_mirrors_flag: bool,
) -> Result<Value, StorageError> {
    if !ttl_days.is_finite() || ttl_days <= 0.0 {
        return Err(StorageError::new("database_invalid_payload", "ttl_days must be a positive finite number"));
    }
    let data_dir = project_root.join("data");
    let live = data_dir.join("tofu.db");
    if !live.is_file() {
        return Err(StorageError::new("database_unavailable", format!("no SQLite authority at {}", live.display())));
    }
    if low_space && !vacuum {
        return Err(StorageError::new(
            "database_protocol_error",
            "low-space reclaim cannot be combined with no-vacuum",
        ));
    }
    if retire_legacy_conversation_mirrors_flag && !vacuum {
        return Err(StorageError::new(
            "database_protocol_error",
            "legacy conversation mirror retirement requires physical reclaim",
        ));
    }
    crate::maintenance::refuse_if_fastpath_shadowed_pub(&data_dir, "deep-clean")?;

    let mut lease = ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "SQLite deep clean")?;
    let (stamp, _) = backup::timestamps();
    let compact = data_dir.join(format!(".tofu.db.compact-{stamp}"));
    let retained = data_dir.join(format!("tofu.db.pre-compact-{stamp}"));
    if vacuum && !low_space {
        let artifacts = [
            compact.clone(),
            appended(&compact, "-wal"),
            appended(&compact, "-shm"),
            retained.clone(),
            appended(&retained, "-wal"),
            appended(&retained, "-shm"),
        ];
        let collisions: Vec<String> = artifacts
            .iter()
            .filter(|p| fs::symlink_metadata(p).is_ok())
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        if !collisions.is_empty() {
            lease.release();
            return Err(StorageError::new(
                "database_conflict",
                format!("refusing offline-maintenance artifact collision: {}", collisions.join(", ")),
            ));
        }
    }

    let cleanup_compact = |c: &Path| {
        if vacuum && !low_space {
            for p in [c.to_path_buf(), appended(c, "-wal"), appended(c, "-shm")] {
                let _ = fs::remove_file(p);
            }
        }
    };

    let outcome = (|| -> Result<Value, StorageError> {
        let now_ms = now_unix_ms();
        let cutoff_ms = (now_ms as f64 - ttl_days * 86_400_000.0) as i64;
        let before = parse_header(&live)?;
        let started = Instant::now();

        let (
            deleted,
            task_event_maint,
            legacy_transport,
            legacy_mirrors,
            compaction_arch_maint,
            task_result_maint,
            turn_proj_maint,
            archived_conv_maint,
            parity_before,
            incremental,
            mut retired_indexes,
            mut installed_indexes,
        ) = {
            let conn = open_rw(&live)?;
            let deleted = delete_eligible_transport_rows(&conn, cutoff_ms)?;
            let skipped = json!({"mode": "skipped_without_physical_reclaim"});
            let task_event_maint = if vacuum { maintain_task_event_rows(&conn, now_ms)? } else { skipped.clone() };
            let legacy_transport =
                if vacuum { delete_expired_legacy_transport_rows(&conn, cutoff_ms, now_ms)? } else { skipped.clone() };
            let legacy_mirrors = if retire_legacy_conversation_mirrors_flag {
                retire_legacy_conversation_mirrors(&conn)?
            } else {
                json!({"mode": "not_requested"})
            };
            let compaction_arch_maint =
                if vacuum { maintain_compaction_archive_storage(&conn)? } else { skipped.clone() };
            let task_result_maint = if vacuum { maintain_task_result_storage(&conn)? } else { skipped.clone() };
            let turn_proj_maint = if vacuum { maintain_turn_projection_rows(&conn)? } else { skipped.clone() };
            let archived_conv_maint = if vacuum { maintain_archived_conversation_rows(&conn)? } else { skipped };

            let mut parity_before = BTreeMap::new();
            for t in PARITY_TABLES {
                parity_before.insert((*t).to_owned(), table_count(&conn, t)?);
            }

            let mut incremental = Value::Null;
            let mut retired_indexes = Vec::new();
            let mut installed_indexes = Vec::new();
            if !vacuum {
                retired_indexes = retire_obsolete_deferred_indexes(&conn, true)?;
                installed_indexes = install_deferred_indexes(&conn, true)?;
            } else if low_space {
                incremental = incremental_reclaim_all(&conn, 32_768)?;
                retired_indexes = retire_obsolete_deferred_indexes(&conn, true)?;
                installed_indexes = install_deferred_indexes(&conn, true)?;
            } else {
                let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).map_err(sq_err)?;
                let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).map_err(sq_err)?;
                let free_pages: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).map_err(sq_err)?;
                let estimated = (pages - free_pages).max(0) as u64 * page_size.max(0) as u64;
                let (_, _, required_free) = copy_capacity_requirement(estimated, 0);
                let available = free_disk_bytes(&data_dir)?;
                if available < required_free {
                    return Err(StorageError::new(
                        "database_unavailable",
                        format!(
                            "insufficient free space for verified copy compaction: need {required_free} bytes, \
                             have {available}; make an independent backup and rerun with --low-space"
                        ),
                    ));
                }
                let escaped = compact.to_string_lossy().replace('\'', "''");
                conn.execute_batch(&format!("VACUUM INTO '{escaped}'")).map_err(sq_err)?;
            }
            (
                deleted,
                task_event_maint,
                legacy_transport,
                legacy_mirrors,
                compaction_arch_maint,
                task_result_maint,
                turn_proj_maint,
                archived_conv_maint,
                parity_before,
                incremental,
                retired_indexes,
                installed_indexes,
            )
        };

        if vacuum && !low_space {
            let candidate = open_rw(&compact)?;
            let mode: String = candidate.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0)).map_err(sq_err)?;
            if !mode.eq_ignore_ascii_case("delete") {
                return Err(StorageError::new(
                    "database_integrity",
                    "SQLite compaction candidate rejected DELETE mode",
                ));
            }
            candidate.execute_batch("PRAGMA synchronous=FULL").map_err(sq_err)?;
            retired_indexes = retire_obsolete_deferred_indexes(&candidate, false)?;
            installed_indexes = install_deferred_indexes(&candidate, false)?;
            drop(candidate);
        }

        let elapsed = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;

        if !vacuum {
            return Ok(json!({
                "ok": true,
                "vacuum": false,
                "deleted_rows": deleted,
                "elapsed_s": elapsed,
                "before": before,
                "task_event_maintenance": task_event_maint,
                "legacy_transport": legacy_transport,
                "legacy_conversation_mirrors": legacy_mirrors,
                "compaction_archive_maintenance": compaction_arch_maint,
                "task_result_maintenance": task_result_maint,
                "turn_projection_maintenance": turn_proj_maint,
                "archived_conversation_maintenance": archived_conv_maint,
                "installed_indexes": installed_indexes,
                "retired_indexes": retired_indexes,
            }));
        }

        if low_space {
            map_op(backup::sync_file(&live))?;
            map_op(backup::sync_directory(&data_dir))?;
            let parity = verify_authority(&live, &parity_before)?;
            let after = parse_header(&live)?;
            return Ok(json!({
                "ok": true,
                "vacuum": true,
                "reclaim_mode": "incremental-low-space",
                "deleted_rows": deleted,
                "elapsed_s": elapsed,
                "before": before,
                "after": after,
                "incremental": incremental,
                "task_event_maintenance": task_event_maint,
                "legacy_transport": legacy_transport,
                "legacy_conversation_mirrors": legacy_mirrors,
                "compaction_archive_maintenance": compaction_arch_maint,
                "task_result_maintenance": task_result_maint,
                "turn_projection_maintenance": turn_proj_maint,
                "archived_conversation_maintenance": archived_conv_maint,
                "installed_indexes": installed_indexes,
                "retired_indexes": retired_indexes,
                "parity": parity,
                "note": "no on-volume rollback copy was retained; start the server and verify the independent backup remains usable",
            }));
        }

        let parity = verify_authority(&compact, &parity_before)?;
        map_op(backup::sync_file(&compact))?;
        fs::rename(&live, &retained).map_err(io_err)?;
        if let Err(err) = fs::rename(&compact, &live) {
            let _ = fs::rename(&retained, &live);
            return Err(io_err(err));
        }
        map_op(backup::sync_directory(&data_dir))?;
        let after = parse_header(&live)?;
        let rollback_retention = policy::prune_retained_rollbacks(&data_dir, &retained);
        Ok(json!({
            "ok": true,
            "vacuum": true,
            "deleted_rows": deleted,
            "elapsed_s": elapsed,
            "before": before,
            "after": after,
            "retained": retained.to_string_lossy(),
            "task_event_maintenance": task_event_maint,
            "legacy_transport": legacy_transport,
            "legacy_conversation_mirrors": legacy_mirrors,
            "compaction_archive_maintenance": compaction_arch_maint,
            "task_result_maintenance": task_result_maint,
            "turn_projection_maintenance": turn_proj_maint,
            "archived_conversation_maintenance": archived_conv_maint,
            "rollback_retention": rollback_retention,
            "reclaim_mode": "verified-copy",
            "installed_indexes": installed_indexes,
            "retired_indexes": retired_indexes,
            "parity": parity,
            "note": "start the server; after the deployment is verified healthy, retire the exact retained basename with the --retire-rollback confirmation command",
        }))
    })();

    cleanup_compact(&compact);
    lease.release();
    outcome
}

/// `storage_deep_clean --retire-rollback BASENAME --confirm`.
pub fn retire_rollback(project_root: &Path, basename: &str) -> Result<Value, StorageError> {
    let data_dir = project_root.join("data");
    let live = data_dir.join("tofu.db");
    let live_id = match fs::symlink_metadata(&live) {
        Ok(m) if m.file_type().is_file() => crate::platform::symlink_file_identity(&live).map_err(io_err)?,
        _ => {
            return Err(StorageError::new(
                "database_unavailable",
                format!("no safe SQLite authority at {}", live.display()),
            ));
        }
    };
    let mut lease =
        ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "SQLite rollback retirement")?;
    let outcome = (|| -> Result<Value, StorageError> {
        let target = policy::resolve_rollback_artifact(&data_dir, basename)?;
        let target_meta = fs::metadata(&target).map_err(io_err)?;
        let target_id = crate::platform::file_identity(&target).map_err(io_err)?;
        if live_id == target_id {
            return Err(StorageError::new("database_integrity", "rollback target aliases the live authority"));
        }
        if appended(&target, "-wal").exists() || appended(&target, "-shm").exists() {
            return Err(StorageError::new("database_integrity", "rollback target has an unexpected WAL/SHM companion"));
        }
        let _ = parse_header(&live)?;
        let _ = parse_header(&target)?;
        {
            let conn = open_ro(&live)?;
            let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0)).map_err(sq_err)?;
            if check != "ok" {
                return Err(StorageError::new(
                    "database_integrity",
                    format!("live authority quick_check failed: {check}"),
                ));
            }
        }
        let logical = target_meta.len();
        let alloc = allocated_bytes(&target_meta);
        fs::remove_file(&target).map_err(io_err)?;
        map_op(backup::sync_directory(&data_dir))?;
        if target.exists() {
            return Err(StorageError::new("database_internal", "rollback retirement postcondition failed"));
        }
        Ok(json!({
            "ok": true,
            "retired": target.file_name().unwrap_or_default().to_string_lossy(),
            "reclaimed_logical_bytes": logical,
            "reclaimed_allocated_bytes": alloc,
            "remaining": policy::rollback_artifact_inventory(&data_dir),
        }))
    })();
    lease.release();
    outcome
}
