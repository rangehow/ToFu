//! Fail-closed PG→SQLite candidate cutover validation, atomic activation,
//! authority marker attestation, and PG history detection
//! (ported from `lib/storage_authority_sql/cutover.py`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::StorageError;

pub const AUTHORITY_FILE: &str = ".tofu_sqlite_authority.json";
pub const CUTOVER_LOCK_DIR: &str = ".tofu_sqlite_cutover.lock";
const LOCK_STALE_SECS: u64 = 60 * 60;

fn cutover_err(msg: impl Into<String>) -> StorageError {
    StorageError::new("database_conflict", msg)
}

fn canonicalize_soft(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(resolved_parent) = fs::canonicalize(parent) {
            return resolved_parent.join(name);
        }
    }
    path.to_path_buf()
}

fn resolved_within(path: &Path, root: &Path) -> bool {
    let resolved = canonicalize_soft(path);
    let resolved_root = canonicalize_soft(root);
    resolved.starts_with(&resolved_root)
}

fn read_json_object(path: &Path) -> Result<Value, StorageError> {
    let text = fs::read_to_string(path)
        .map_err(|e| cutover_err(format!("cannot read JSON evidence {}: {e}", path.display())))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| cutover_err(format!("cannot read JSON evidence {}: {e}", path.display())))?;
    if !value.is_object() {
        return Err(cutover_err(format!("JSON evidence is not an object: {}", path.display())));
    }
    Ok(value)
}

fn sha256_file(path: &Path) -> Result<String, StorageError> {
    let mut handle = File::open(path).map_err(|e| cutover_err(format!("cannot hash {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = handle.read(&mut buf).map_err(|e| cutover_err(format!("cannot read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn fsync_file_and_dir(path: &Path) -> Result<(), StorageError> {
    let file = File::open(path).map_err(|e| cutover_err(format!("fsync open failed: {e}")))?;
    file.sync_all().map_err(|e| cutover_err(format!("fsync failed: {e}")))?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn atomic_json(path: &Path, value: &Value) -> Result<(), StorageError> {
    let pid = std::process::id();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("marker");
    let temp = path.with_file_name(format!("{file_name}.tmp-{pid}-{suffix}"));
    let encoded = crate::json::dumps_sorted(value);
    let write_res = (|| -> Result<(), StorageError> {
        let mut handle = File::create(&temp).map_err(|e| cutover_err(format!("cannot create marker temp: {e}")))?;
        handle.write_all(&encoded).map_err(|e| cutover_err(format!("cannot write marker temp: {e}")))?;
        handle.write_all(b"\n").map_err(|e| cutover_err(format!("cannot write marker temp: {e}")))?;
        handle.sync_all().map_err(|e| cutover_err(format!("cannot fsync marker temp: {e}")))?;
        drop(handle);
        fs::rename(&temp, path).map_err(|e| cutover_err(format!("cannot publish marker: {e}")))?;
        fsync_file_and_dir(path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_res
}

fn utc_compact_stamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (year, month, day, hour, min, sec) = unix_secs_to_ymdhms(secs);
    format!("{year:04}{month:02}{day:02}T{hour:02}{min:02}{sec:02}Z")
}

fn utc_iso_timestamp() -> String {
    let dur = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let (year, month, day, hour, min, sec) = unix_secs_to_ymdhms(dur.as_secs());
    let micros = dur.subsec_micros();
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{micros:06}+00:00")
}

fn unix_secs_to_ymdhms(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d, hour, min, sec)
}

/// Return whether falling into an old canonical SQLite file is unsafe.
pub fn pg_history_exists(pgdata: &Path, data_dir: &Path) -> bool {
    let probes = [
        pgdata.join("PG_VERSION"),
        pgdata.join("postgresql.conf"),
        data_dir.join("pgdata").join("PG_VERSION"),
        data_dir.join("pgdata").join("postgresql.conf"),
    ];
    if probes.iter().any(|p| p.is_file()) {
        return true;
    }
    for name in ["pg_backup.sql", "chatui_pre_rename_backup.sql"] {
        let artifact = data_dir.join(name);
        if artifact.is_file() && fs::metadata(&artifact).is_ok_and(|m| m.len() > 0) {
            return true;
        }
    }
    for name in ["pg_backups", "pg_emergency_backup"] {
        let artifact_dir = data_dir.join(name);
        if artifact_dir.is_dir() {
            match fs::read_dir(&artifact_dir) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_file() && fs::metadata(&p).is_ok_and(|m| m.len() > 0) {
                            return true;
                        }
                    }
                }
                Err(_) => return true, // fail closed on unreadable history
            }
        }
    }
    false
}

fn table_evidence_ok(entry: &Value) -> bool {
    if entry.get("status").and_then(Value::as_str) != Some("verified") {
        return false;
    }
    let Some(source) = entry.get("source").and_then(Value::as_object) else {
        return false;
    };
    let Some(target) = entry.get("target").and_then(Value::as_object) else {
        return false;
    };
    ["rows", "xor_sha256", "sum_sha256"].iter().all(|k| source.get(*k) == target.get(*k))
}

fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Validate immutable PG→SQLite migration evidence without changing either engine.
pub fn validate_candidate(candidate: &Path, report_path: &Path, data_dir: &Path) -> Result<Value, StorageError> {
    let candidate = canonicalize_soft(candidate);
    let report_path = canonicalize_soft(report_path);
    let data_dir = canonicalize_soft(data_dir);
    for (label, path) in [("candidate", &candidate), ("report", &report_path)] {
        if !resolved_within(path, &data_dir) {
            return Err(cutover_err(format!(
                "{label} must stay inside the project data directory: {}",
                path.display()
            )));
        }
    }
    if !candidate.is_file() {
        return Err(cutover_err(format!("candidate database does not exist: {}", candidate.display())));
    }
    let report = read_json_object(&report_path)?;
    if report.get("status").and_then(Value::as_str) != Some("verified")
        || report.get("cutover_ready") != Some(&Value::Bool(true))
    {
        return Err(cutover_err(
            "migration report is not cutover-ready; a live writable-source snapshot must never be promoted",
        ));
    }
    if report.get("selected_tables").and_then(Value::as_str) != Some("all") {
        return Err(cutover_err("partial-table migration cannot be activated"));
    }
    let reported_target_str = report
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| cutover_err("migration report has no valid target path"))?;
    let reported_target = canonicalize_soft(Path::new(reported_target_str));
    if reported_target != candidate {
        return Err(cutover_err(format!(
            "report target {} does not match candidate {}",
            reported_target.display(),
            candidate.display()
        )));
    }
    if report.get("integrity_check").and_then(Value::as_str) != Some("ok") {
        return Err(cutover_err("migration integrity_check is not ok"));
    }
    if report.get("cross_reopen_check").and_then(Value::as_str) != Some("ok") {
        return Err(cutover_err("migration cross-reopen check is not ok"));
    }
    if report.get("foreign_key_check").and_then(Value::as_str) != Some("ok") {
        return Err(cutover_err("migration foreign_key_check is not ok"));
    }
    let Some(tables) = report.get("tables").and_then(Value::as_object) else {
        return Err(cutover_err("migration report contains no table evidence"));
    };
    if tables.is_empty() {
        return Err(cutover_err("migration report contains no table evidence"));
    }
    let mut bad_tables: Vec<String> =
        tables.iter().filter(|(_, entry)| !table_evidence_ok(entry)).map(|(name, _)| name.clone()).collect();
    bad_tables.sort();
    if !bad_tables.is_empty() {
        return Err(cutover_err(format!(
            "table digest evidence is incomplete: {:?}",
            &bad_tables[..bad_tables.len().min(10)]
        )));
    }
    let stat = fs::metadata(&candidate).map_err(|e| cutover_err(format!("cannot stat candidate: {e}")))?;
    let reported_size = report.get("target_size_bytes").and_then(Value::as_i64).unwrap_or(-1);
    if reported_size != stat.len() as i64 {
        return Err(cutover_err("candidate size changed after verification"));
    }
    let mtime_ns: i128 = (stat.mtime() as i128) * 1_000_000_000 + (stat.mtime_nsec() as i128);
    let reported_mtime = report
        .get("target_mtime_ns")
        .and_then(|v| v.as_i64().map(|n| n as i128).or_else(|| v.as_u64().map(|n| n as i128)));
    if reported_mtime != Some(mtime_ns) {
        return Err(cutover_err("candidate mtime changed after verification"));
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = appended(&candidate, suffix);
        if sidecar.exists() && fs::metadata(&sidecar).is_ok_and(|m| m.len() > 0) {
            return Err(cutover_err(format!(
                "candidate still depends on non-empty SQLite sidecar: {}",
                sidecar.display()
            )));
        }
    }

    // Independent read-only header reopen check.
    let conn = Connection::open_with_flags(&candidate, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| cutover_err("candidate SQLite header is unreadable"))?;
    let sv: Result<i64, _> = conn.query_row("PRAGMA schema_version", [], |r| r.get(0));
    drop(conn);
    if sv.is_err() {
        return Err(cutover_err("candidate SQLite header is unreadable"));
    }

    let total_rows: i64 =
        tables.values().map(|e| e.get("source").and_then(|s| s.get("rows")).and_then(Value::as_i64).unwrap_or(0)).sum();
    Ok(json!({
        "ok": true,
        "candidate": candidate.to_string_lossy(),
        "report": report_path.to_string_lossy(),
        "tables": tables.len(),
        "rows": total_rows,
        "size_bytes": stat.len(),
        "report_sha256": sha256_file(&report_path)?,
        "source_snapshot": report.get("source_snapshot").cloned().unwrap_or(Value::Null),
    }))
}

/// Validate the persistent `.tofu_sqlite_authority.json` attestation.
pub fn validate_authority_marker(db_path: &Path, data_dir: &Path) -> Result<Value, StorageError> {
    let db_path = canonicalize_soft(db_path);
    let data_dir = canonicalize_soft(data_dir);
    let marker_path = data_dir.join(AUTHORITY_FILE);
    let marker = read_json_object(&marker_path)?;
    if marker.get("version").and_then(Value::as_i64) != Some(1)
        || marker.get("status").and_then(Value::as_str) != Some("active")
    {
        return Err(cutover_err("SQLite authority marker is not active"));
    }
    let marked_db_str = marker
        .get("canonical_path")
        .and_then(Value::as_str)
        .ok_or_else(|| cutover_err("SQLite authority marker paths are invalid"))?;
    let report_path_str = marker
        .get("report_path")
        .and_then(Value::as_str)
        .ok_or_else(|| cutover_err("SQLite authority marker paths are invalid"))?;
    let marked_db = canonicalize_soft(Path::new(marked_db_str));
    let report_path = canonicalize_soft(Path::new(report_path_str));
    if marked_db != db_path {
        return Err(cutover_err(format!(
            "authority marker points to {}, not {}",
            marked_db.display(),
            db_path.display()
        )));
    }
    if !resolved_within(&marked_db, &data_dir) || !resolved_within(&report_path, &data_dir) {
        return Err(cutover_err("authority evidence escapes project data directory"));
    }
    if !db_path.is_file() {
        return Err(cutover_err(format!("canonical SQLite authority is missing: {}", db_path.display())));
    }
    let actual_hash = sha256_file(&report_path)?;
    if marker.get("report_sha256").and_then(Value::as_str) != Some(actual_hash.as_str()) {
        return Err(cutover_err("migration report changed after activation"));
    }
    let report = read_json_object(&report_path)?;
    if report.get("status").and_then(Value::as_str) != Some("verified")
        || report.get("cutover_ready") != Some(&Value::Bool(true))
    {
        return Err(cutover_err("authority report is no longer cutover-ready"));
    }
    Ok(marker)
}

struct CutoverLockGuard {
    path: PathBuf,
}

impl CutoverLockGuard {
    fn acquire(data_dir: &Path) -> Result<Self, StorageError> {
        let lock = data_dir.join(CUTOVER_LOCK_DIR);
        if let Err(err) = fs::create_dir(&lock) {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                let age = fs::metadata(&lock)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let hint = if age > LOCK_STALE_SECS { "; lock is stale and may be reviewed manually" } else { "" };
                return Err(cutover_err(format!("another SQLite cutover holds {}{hint}", lock.display())));
            }
            return Err(cutover_err(format!("cannot acquire cutover lock {}: {err}", lock.display())));
        }
        Ok(Self { path: lock })
    }
}

impl Drop for CutoverLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

/// Atomically promote a verified candidate, preserving rollback material.
pub fn activate_candidate(
    candidate: &Path,
    report_path: &Path,
    canonical_path: &Path,
    data_dir: &Path,
    owner_approved: bool,
    source_still_read_only: bool,
) -> Result<Value, StorageError> {
    if !owner_approved {
        return Err(cutover_err("explicit owner approval is required"));
    }
    if !source_still_read_only {
        return Err(cutover_err("PostgreSQL is not still quiesced/read-only at activation time"));
    }
    let candidate = canonicalize_soft(candidate);
    let report_path = canonicalize_soft(report_path);
    let canonical = canonicalize_soft(canonical_path);
    let data_dir = canonicalize_soft(data_dir);
    if canonical.parent() != Some(data_dir.as_path())
        || canonical.file_name().and_then(|n| n.to_str()) != Some("tofu.db")
    {
        return Err(cutover_err(format!("canonical path must be exactly {}", data_dir.join("tofu.db").display())));
    }
    let evidence = validate_candidate(&candidate, &report_path, &data_dir)?;
    if candidate == canonical {
        return Err(cutover_err("candidate is already the canonical path"));
    }
    if candidate.parent() != Some(data_dir.as_path()) {
        return Err(cutover_err("candidate and canonical DB must share data/ for atomic rename"));
    }

    let _lock = CutoverLockGuard::acquire(&data_dir)?;
    let live_owner = data_dir.join(".tofu_db_owner");
    if live_owner.exists() {
        let age = fs::metadata(&live_owner)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age <= 120 {
            return Err(cutover_err("a live SQLite owner marker exists; stop that process first"));
        }
    }
    for path in [&canonical, &candidate] {
        for suffix in ["-wal", "-shm"] {
            let sidecar = appended(path, suffix);
            if sidecar.exists() && fs::metadata(&sidecar).is_ok_and(|m| m.len() > 0) {
                return Err(cutover_err(format!(
                    "non-empty SQLite sidecar prevents safe rename: {}",
                    sidecar.display()
                )));
            }
        }
    }

    let stamp = utc_compact_stamp();
    let archive = data_dir.join(format!("tofu.db.pre-pg-archive-{stamp}"));
    if archive.exists() {
        return Err(cutover_err(format!("archive collision: {}", archive.display())));
    }

    let mut old_moved = false;
    let mut candidate_moved = false;
    let marker_path = data_dir.join(AUTHORITY_FILE);

    let publish = (|| -> Result<Value, StorageError> {
        if canonical.exists() {
            fs::rename(&canonical, &archive).map_err(|e| cutover_err(format!("cannot archive canonical DB: {e}")))?;
            old_moved = true;
        }
        fs::rename(&candidate, &canonical).map_err(|e| cutover_err(format!("cannot promote candidate DB: {e}")))?;
        candidate_moved = true;
        fsync_file_and_dir(&canonical)?;
        let marker = json!({
            "version": 1,
            "status": "active",
            "activated_at": utc_iso_timestamp(),
            "canonical_path": canonical.to_string_lossy(),
            "report_path": report_path.to_string_lossy(),
            "report_sha256": evidence["report_sha256"],
            "source_snapshot": evidence["source_snapshot"],
            "tables": evidence["tables"],
            "rows": evidence["rows"],
            "size_bytes_at_activation": evidence["size_bytes"],
            "previous_sqlite_archive": if old_moved { Value::String(archive.to_string_lossy().into_owned()) } else { Value::Null },
            "postgresql_retained_for_rollback": true,
        });
        atomic_json(&marker_path, &marker)?;
        Ok(marker)
    })();

    match publish {
        Ok(marker) => Ok(marker),
        Err(activation_err) => {
            let mut rollback_errors = Vec::new();
            let mut marker_removed = true;
            if marker_path.exists() {
                if let Err(e) = fs::remove_file(&marker_path) {
                    rollback_errors.push(format!("marker cleanup: {e}"));
                    marker_removed = false;
                }
            }
            let mut candidate_restored = !candidate_moved;
            if marker_removed && candidate_moved && canonical.exists() {
                match fs::rename(&canonical, &candidate) {
                    Ok(()) => candidate_restored = true,
                    Err(e) => rollback_errors.push(format!("candidate restore: {e}")),
                }
            }
            if marker_removed && old_moved && archive.exists() && candidate_restored {
                if let Err(e) = fs::rename(&archive, &canonical) {
                    rollback_errors.push(format!("old authority restore: {e}"));
                }
            }
            if !rollback_errors.is_empty() {
                return Err(cutover_err(format!(
                    "activation failed and rollback was incomplete; inspect {}, {}, and {}: {}",
                    canonical.display(),
                    candidate.display(),
                    archive.display(),
                    rollback_errors.join("; ")
                )));
            }
            Err(activation_err)
        }
    }
}
