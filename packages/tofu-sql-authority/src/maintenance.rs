//! Offline and single-shot SQLite maintenance CLI commands
//! (`lib/storage_authority_sql/cli.py`), reusing the Rust authority's
//! `ProjectLease`, `Backend`, `backup`, `fastpath`, and `mount` owners.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::backend::{Backend, Config};
use crate::backup;
use crate::error::{map_failure, Failure, OpResult, StorageError};
use crate::fastpath;
use crate::lease::{hostname, ProjectLease};
use crate::session::{Session, SqlValue};

fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn io_err(error: std::io::Error) -> StorageError {
    StorageError::new("database_unavailable", format!("Storage maintenance I/O failed: {error}"))
}

fn map_op<T>(result: OpResult<T>, timed_out: bool) -> Result<T, StorageError> {
    result.map_err(|failure| map_failure(failure, timed_out))
}

fn relative_to_root(path: &Path, project_root: &Path) -> Result<String, StorageError> {
    path.strip_prefix(project_root)
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|error| StorageError::new("database_internal", format!("relative path failed: {error}")))
}

fn prepare_project_root(root: &Path) -> Result<(PathBuf, PathBuf), StorageError> {
    fs::create_dir_all(root).map_err(|e| StorageError::new("database_unavailable", format!("project root: {e}")))?;
    let project_root =
        fs::canonicalize(root).map_err(|e| StorageError::new("database_unavailable", format!("project root: {e}")))?;
    let data_dir = project_root.join("data");
    fs::create_dir_all(&data_dir).map_err(|e| StorageError::new("database_unavailable", format!("data dir: {e}")))?;
    fs::create_dir_all(project_root.join("logs"))
        .map_err(|e| StorageError::new("database_unavailable", format!("logs dir: {e}")))?;
    Ok((project_root, data_dir))
}

/// Share the bounded backup timeout across online and offline maintenance
/// (`runtime_guards.storage_backup_timeout_seconds`).
fn maintenance_timeout_seconds(command: &str) -> u64 {
    if command != "backup" {
        return 3600;
    }
    std::env::var("TOFU_STORAGE_SQLITE_BACKUP_TIMEOUT_SECONDS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|seconds| seconds.clamp(1800, 86_400))
        .unwrap_or(3600)
}

pub(crate) fn refuse_if_fastpath_shadowed_pub(data_dir: &Path, command: &str) -> Result<(), StorageError> {
    refuse_if_fastpath_shadowed(data_dir, command)
}

fn refuse_if_fastpath_shadowed(data_dir: &Path, command: &str) -> Result<(), StorageError> {
    let shadow_dir = data_dir.join(fastpath::SHADOW_DIRNAME);
    if let Some(manifest) = map_op(fastpath::read_shadow_manifest(&shadow_dir), false)? {
        let generation = match &manifest["generation"] {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            Value::Null => "None".into(),
            other => other.to_string(),
        };
        return Err(StorageError::new(
            "database_unavailable",
            format!(
                "fastpath shadow present (generation={generation}); \
                 the classic data/tofu.db is stale — refusing raw-file \
                 {command}; see docs/contracts/TRB-fastpath.md"
            ),
        ));
    }
    Ok(())
}

fn open_offline_sqlite(sqlite_path: &Path, deadline_at: Instant) -> Result<Connection, StorageError> {
    if !sqlite_path.is_file() {
        return Err(StorageError::new("database_unavailable", "SQLite authority does not exist"));
    }
    let connection = Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
    connection.execute_batch("PRAGMA query_only=ON").map_err(|e| map_failure(Failure::Sqlite(e), false))?;
    connection.progress_handler(10_000, Some(move || Instant::now() >= deadline_at));
    Ok(connection)
}

fn start_and_read_health(project_root: &Path) -> Result<Value, StorageError> {
    let (_root, data_dir) = prepare_project_root(project_root)?;
    let mut lease = ProjectLease::acquire(&data_dir, None)?;
    let config = Config::from_environment(data_dir)
        .map_err(|diagnostic| StorageError::new("database_unavailable", diagnostic))?;
    let backend = Backend::start(config)?;
    let mut health = backend.health();
    if let Some(pipeline) = backend.logical_outbox.get() {
        health["logical_outbox"] = pipeline.status();
        if !pipeline.health_ready() {
            health["ready"] = Value::Bool(false);
        }
    }
    backend.close();
    lease.release();
    Ok(health)
}

/// `storagectl status` for SQLite.
pub fn status(project_root: &Path) -> Result<Value, StorageError> {
    start_and_read_health(project_root)
}

/// `storagectl preflight` for SQLite.
pub fn preflight(project_root: &Path) -> Result<Value, StorageError> {
    let health = start_and_read_health(project_root)?;
    Ok(health["preflight"].clone())
}

/// `storagectl backup` (offline, non-migrating) for SQLite.
pub fn backup(project_root: &Path) -> Result<Value, StorageError> {
    let (project_root, data_dir) = prepare_project_root(project_root)?;
    refuse_if_fastpath_shadowed(&data_dir, "backup")?;
    let mut lease = ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "Storage backup")?;
    let deadline_at = Instant::now() + Duration::from_secs(maintenance_timeout_seconds("backup"));
    let sqlite_path = data_dir.join("tofu.db");
    let source = open_offline_sqlite(&sqlite_path, deadline_at)?;
    let result = backup::backup_from_connection_with_mode(
        &source,
        &sqlite_path,
        &data_dir,
        &project_root,
        deadline_at,
        Some("offline-exclusive"),
    );
    drop(source);
    lease.release();
    map_op(result, Instant::now() >= deadline_at)
}

fn offline_sqlite_baseline(sqlite_path: &Path, deadline_at: Instant) -> Result<Value, StorageError> {
    let connection = open_offline_sqlite(sqlite_path, deadline_at)?;
    let result = (|| -> OpResult<Value> {
        connection.execute_batch("BEGIN")?;
        let objects: Vec<(String, String, String, String)> = {
            let mut stmt = connection.prepare(
                "SELECT name, type, tbl_name, sql FROM sqlite_master \
                 WHERE type IN ('table', 'index') AND name NOT LIKE 'sqlite_%' \
                 ORDER BY type, name",
            )?;
            let rows = stmt.query_map([], |row| {
                let name: String = row.get(0)?;
                let kind: String = row.get(1)?;
                let tbl_name: String = row.get(2)?;
                let sql: Option<String> = row.get(3)?;
                Ok((name, kind, tbl_name, sql.unwrap_or_default()))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let table_names: BTreeSet<String> =
            objects.iter().filter(|(_, kind, _, _)| kind == "table").map(|(name, _, _, _)| name.clone()).collect();
        let mut tables = Vec::with_capacity(table_names.len());
        for name in &table_names {
            if Instant::now() >= deadline_at {
                return Err(StorageError::retryable("database_timeout", "SQLite baseline deadline expired", 100).into());
            }
            let identifier = name.replace('"', "\"\"");
            let count: i64 =
                connection.query_row(&format!("SELECT COUNT(*) AS count FROM \"{identifier}\""), [], |r| r.get(0))?;
            tables.push(json!({"name": name, "rows": count}));
        }

        let mut application_version: Option<i64> = None;
        let mut storage_version: Option<i64> = None;
        if table_names.contains("schema_meta") {
            let row: Option<rusqlite::types::Value> = connection
                .query_row("SELECT value FROM schema_meta WHERE key = ?", ["_schema_version"], |r| r.get(0))
                .ok();
            if let Some(val) = row {
                application_version = match val {
                    rusqlite::types::Value::Integer(n) => Some(n),
                    rusqlite::types::Value::Text(s) => s.trim().parse().ok(),
                    rusqlite::types::Value::Real(f) => Some(f as i64),
                    _ => None,
                };
            }
        }
        if table_names.contains("storage_meta") {
            let row: Option<rusqlite::types::Value> = connection
                .query_row("SELECT meta_value FROM storage_meta WHERE meta_key = ?", ["schema_version"], |r| r.get(0))
                .ok();
            if let Some(val) = row {
                storage_version = match val {
                    rusqlite::types::Value::Integer(n) => Some(n),
                    rusqlite::types::Value::Text(s) => s.trim().parse().ok(),
                    rusqlite::types::Value::Real(f) => Some(f as i64),
                    _ => None,
                };
            }
        }

        let mut schema_objects = Vec::with_capacity(objects.len());
        let mut indexes = Vec::new();
        for (name, kind, tbl_name, sql) in &objects {
            if kind == "index" {
                indexes.push(Value::String(name.clone()));
            }
            let mut item = Map::new();
            item.insert("name".into(), Value::String(name.clone()));
            item.insert("type".into(), Value::String(kind.clone()));
            item.insert("table".into(), Value::String(tbl_name.clone()));
            item.insert("sql".into(), Value::String(sql.clone()));
            if kind == "table" {
                let identifier = name.replace('"', "\"\"");
                let columns: Vec<Value> = {
                    let mut stmt = connection.prepare(&format!("PRAGMA table_info(\"{identifier}\")"))?;
                    let rows = stmt.query_map([], |row| {
                        let cid: i64 = row.get(0)?;
                        let col_name: String = row.get(1)?;
                        let col_type: Option<String> = row.get(2)?;
                        let notnull: i64 = row.get(3)?;
                        let dflt = SqlValue::from(row.get_ref(4)?);
                        let pk: i64 = row.get(5)?;
                        Ok((cid, col_name, col_type.unwrap_or_default(), notnull != 0, dflt, pk))
                    })?;
                    let mut out = Vec::new();
                    for row in rows {
                        let (cid, col_name, col_type, not_null, dflt, pk) = row?;
                        out.push(json!({
                            "position": cid,
                            "name": col_name,
                            "type": col_type,
                            "not_null": not_null,
                            "default": dflt.to_json()?,
                            "primary_key_position": pk,
                        }));
                    }
                    out
                };
                let foreign_keys: Vec<Value> = {
                    let mut stmt = connection.prepare(&format!("PRAGMA foreign_key_list(\"{identifier}\")"))?;
                    let col_names: Vec<String> = stmt.column_names().iter().map(|s| (*s).to_owned()).collect();
                    let mut rows = stmt.query([])?;
                    let mut out = Vec::new();
                    while let Some(row) = rows.next()? {
                        let mut fk = Map::new();
                        for (idx, col_name) in col_names.iter().enumerate() {
                            let val = SqlValue::from(row.get_ref(idx)?);
                            fk.insert(col_name.clone(), val.to_json()?);
                        }
                        out.push(Value::Object(fk));
                    }
                    out
                };
                item.insert("columns".into(), Value::Array(columns));
                item.insert("foreign_keys".into(), Value::Array(foreign_keys));
            }
            schema_objects.push(Value::Object(item));
        }

        let schema_encoded = crate::json::dumps_sorted(&Value::Array(schema_objects.clone()));
        let schema_sha256 = hex::encode(Sha256::digest(&schema_encoded));
        let _ = connection.execute_batch("ROLLBACK");

        let database_bytes = fs::metadata(sqlite_path).map_err(|e| Failure::Internal(e.to_string()))?.len();
        let wal = appended(sqlite_path, "-wal");
        let wal_bytes = fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        let (_, captured_at) = backup::timestamps();

        Ok(json!({
            "backend": "sqlite",
            "schema_version": storage_version,
            "schema_versions": {
                "application": application_version,
                "storage": storage_version,
            },
            "tables": tables,
            "indexes": indexes,
            "schema_objects": schema_objects,
            "schema_sha256": schema_sha256,
            "database_bytes": database_bytes,
            "wal_bytes": wal_bytes,
            "captured_at": captured_at,
        }))
    })();
    drop(connection);
    map_op(result, Instant::now() >= deadline_at)
}

/// `storagectl baseline` (offline, non-migrating) for SQLite.
pub fn baseline(project_root: &Path) -> Result<Value, StorageError> {
    let (project_root, data_dir) = prepare_project_root(project_root)?;
    refuse_if_fastpath_shadowed(&data_dir, "baseline")?;
    let mut lease = ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "Storage baseline")?;
    let deadline_at = Instant::now() + Duration::from_secs(maintenance_timeout_seconds("baseline"));
    let sqlite_path = data_dir.join("tofu.db");
    let full = offline_sqlite_baseline(&sqlite_path, deadline_at)?;
    let reports = data_dir.join("storage-maintenance");
    fs::create_dir_all(&reports).map_err(io_err)?;
    let (stamp, _) = backup::timestamps();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let report_path = reports.join(format!("baseline-sqlite-{stamp}-{}.json", &id[..8]));
    map_op(backup::write_json(&report_path, &full), false)?;
    lease.release();

    let tables = full["tables"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let indexes = full["indexes"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let row_count: i64 = tables.iter().map(|t| t["rows"].as_i64().unwrap_or(0)).sum();
    Ok(json!({
        "backend": full["backend"],
        "captured_at": full["captured_at"],
        "database_bytes": full["database_bytes"],
        "index_count": indexes.len(),
        "report": relative_to_root(&report_path, &project_root)?,
        "row_count": row_count,
        "schema_sha256": full["schema_sha256"],
        "schema_version": full["schema_version"],
        "schema_versions": full["schema_versions"],
        "table_count": tables.len(),
        "wal_bytes": full["wal_bytes"],
    }))
}

/// `storagectl integrity-check` (offline, non-migrating) for SQLite.
pub fn integrity_check(project_root: &Path) -> Result<Value, StorageError> {
    let (project_root, data_dir) = prepare_project_root(project_root)?;
    refuse_if_fastpath_shadowed(&data_dir, "integrity-check")?;
    let mut lease =
        ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "Storage integrity-check")?;
    let deadline_at = Instant::now() + Duration::from_secs(maintenance_timeout_seconds("integrity-check"));
    let sqlite_path = data_dir.join("tofu.db");
    let connection = open_offline_sqlite(&sqlite_path, deadline_at)?;
    let check_result: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|e| map_failure(Failure::Sqlite(e), Instant::now() >= deadline_at))?;
    drop(connection);

    let mut payload = json!({
        "ok": check_result == "ok",
        "result": check_result,
        "backend": "sqlite",
    });
    let reports = data_dir.join("storage-maintenance");
    fs::create_dir_all(&reports).map_err(io_err)?;
    let (stamp, _) = backup::timestamps();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let report_path = reports.join(format!("integrity-sqlite-{stamp}-{}.json", &id[..8]));
    map_op(backup::write_json(&report_path, &payload), false)?;
    lease.release();

    payload["report"] = Value::String(relative_to_root(&report_path, &project_root)?);
    Ok(payload)
}

fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    // Canonicalize the deepest existing ancestor so symlinks like /var -> /private/var resolve cleanly.
    let mut existing = abs.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else { break };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else { break };
        existing = parent;
    }
    let base = fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    let mut out = PathBuf::new();
    for comp in base.components() {
        out.push(comp);
    }
    for segment in tail.into_iter().rev() {
        out.push(segment);
    }
    // Collapse any remaining lexical `..` / `.` components.
    let mut clean = PathBuf::new();
    for comp in out.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    clean
}

fn validated_backup(data_dir: &Path, requested: &Path) -> Result<PathBuf, StorageError> {
    let backup_root = normalize_path(&data_dir.join("backups"));
    let resolved = normalize_path(requested);
    if !resolved.starts_with(&backup_root) {
        return Err(StorageError::new(
            "database_protocol_error",
            "backup must be inside the project data/backups directory",
        ));
    }
    if !resolved.exists() {
        return Err(StorageError::new("database_unavailable", "backup does not exist"));
    }
    Ok(resolved)
}

/// `storagectl restore --backup PATH --confirm` for SQLite.
pub fn restore(project_root: &Path, requested_backup: &Path) -> Result<Value, StorageError> {
    let (project_root, data_dir) = prepare_project_root(project_root)?;
    refuse_if_fastpath_shadowed(&data_dir, "restore")?;
    let backup_path = validated_backup(&data_dir, requested_backup)?;
    let mut lease = ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "Storage restore")?;

    let deadline_at = Instant::now() + Duration::from_secs(3600);
    if let Some(manifest) = map_op(backup::load_manifest(&backup_path), false)? {
        if manifest["backend"].as_str() != Some("sqlite") {
            return Err(StorageError::new("database_integrity", "backup manifest backend does not match SQLite"));
        }
        let actual_size = fs::metadata(&backup_path).map_err(io_err)?.len();
        let expected_size = manifest["bytes"].as_u64();
        if expected_size != Some(actual_size) {
            return Err(StorageError::new("database_integrity", "backup size does not match checksum manifest"));
        }
        let actual_hash = map_op(backup::checksum(&backup_path, deadline_at), Instant::now() >= deadline_at)?;
        if manifest["sha256"].as_str() != Some(actual_hash.as_str()) {
            return Err(StorageError::new("database_integrity", "backup checksum does not match manifest"));
        }
    }

    {
        let source = Connection::open_with_flags(&backup_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
        let check: String = source
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
        drop(source);
        if check != "ok" {
            return Err(StorageError::new("database_integrity", "backup failed SQLite integrity_check"));
        }
    }

    let (stamp, _) = backup::timestamps();
    let sqlite_path = data_dir.join("tofu.db");
    let candidate = data_dir.join(format!(".tofu-restore-{stamp}.new"));
    let backups = data_dir.join("backups");
    fs::create_dir_all(&backups).map_err(io_err)?;
    let previous = backups.join(format!("pre-restore-{stamp}.sqlite3"));

    fs::copy(&backup_path, &candidate).map_err(io_err)?;
    map_op(backup::sync_file(&candidate), false)?;

    let mut moved_current = false;
    let mut moved_sidecars: Vec<(PathBuf, PathBuf)> = Vec::new();
    let install = (|| -> Result<(), StorageError> {
        if sqlite_path.exists() {
            fs::rename(&sqlite_path, &previous).map_err(io_err)?;
            moved_current = true;
        }
        for suffix in ["-wal", "-shm"] {
            let active = appended(&sqlite_path, suffix);
            let archived = appended(&previous, suffix);
            if active.exists() {
                fs::rename(&active, &archived).map_err(io_err)?;
                moved_sidecars.push((active, archived));
            }
        }
        fs::rename(&candidate, &sqlite_path).map_err(io_err)?;
        map_op(backup::sync_file(&sqlite_path), false)?;
        map_op(backup::sync_directory(&data_dir), false)?;
        map_op(backup::sync_directory(&backups), false)?;
        Ok(())
    })();

    if let Err(error) = install {
        let _ = fs::remove_file(&candidate);
        if moved_current && previous.exists() && !sqlite_path.exists() {
            let _ = fs::rename(&previous, &sqlite_path);
        }
        for (active, archived) in &moved_sidecars {
            if archived.exists() && !active.exists() {
                let _ = fs::rename(archived, active);
            }
        }
        lease.release();
        return Err(error);
    }

    lease.release();
    Ok(json!({
        "ok": true,
        "restored": relative_to_root(&backup_path, &project_root)?,
        "previous": if moved_current { Some(relative_to_root(&previous, &project_root)?) } else { None },
    }))
}

/// `storagectl retire-fastpath --confirm` for SQLite.
pub fn retire_fastpath(project_root: &Path) -> Result<Value, StorageError> {
    let (project_root, data_dir) = prepare_project_root(project_root)?;
    let mut lease = ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "Fastpath retirement")?;

    let shadow_dir = data_dir.join(fastpath::SHADOW_DIRNAME);
    let Some(manifest) = map_op(fastpath::read_shadow_manifest(&shadow_dir), false)? else {
        lease.release();
        return Err(StorageError::new("database_unavailable", "no fastpath durable shadow exists to retire"));
    };
    let shadow_meta = fs::symlink_metadata(&shadow_dir).map_err(io_err)?;
    if shadow_meta.file_type().is_symlink() || !shadow_meta.file_type().is_dir() {
        lease.release();
        return Err(StorageError::new("database_integrity", "fastpath shadow must be a real project directory"));
    }
    let (snapshot, shadow_wal) = map_op(fastpath::shadow_paths(&shadow_dir, &manifest), false)?;
    if !snapshot.is_file() {
        lease.release();
        return Err(StorageError::new("database_integrity", "fastpath shadow snapshot is missing"));
    }
    let matching_fronts = map_op(fastpath::matching_local_fronts(&data_dir), false)?;
    if matching_fronts.len() > 1 {
        let choices = matching_fronts.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        lease.release();
        return Err(StorageError::new(
            "database_conflict",
            format!("multiple verified fastpath fronts exist; refusing to choose: {choices}"),
        ));
    }
    let (source_database, source_wal, source_kind) = if let Some(front) = matching_fronts.first() {
        (front.clone(), appended(front, "-wal"), "verified_local_front")
    } else {
        (snapshot, shadow_wal, "durable_shadow")
    };

    let (stamp, _) = backup::timestamps();
    let sqlite_path = data_dir.join("tofu.db");
    let candidate = data_dir.join(format!(".tofu-fastpath-retire-{stamp}.new"));
    let backups = data_dir.join("backups");
    fs::create_dir_all(&backups).map_err(io_err)?;
    let previous = backups.join(format!("pre-fastpath-retire-{stamp}.sqlite3"));
    let retired_shadow = backups.join(format!("fastpath-shadow-retired-{stamp}"));
    let restore_temporary = appended(&candidate, ".restore-tmp");

    let owned_paths = [
        candidate.clone(),
        appended(&candidate, "-wal"),
        appended(&candidate, "-shm"),
        restore_temporary.clone(),
        appended(&restore_temporary, "-wal"),
        previous.clone(),
        appended(&previous, "-wal"),
        appended(&previous, "-shm"),
        retired_shadow.clone(),
    ];
    let collisions: Vec<String> = owned_paths
        .iter()
        .filter(|path| path.exists())
        .filter_map(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    if !collisions.is_empty() {
        lease.release();
        return Err(StorageError::new(
            "database_conflict",
            format!("fastpath retirement artifact collision: {}", collisions.join(", ")),
        ));
    }

    let expected_uuid = manifest["authority_uuid"].as_str().unwrap_or("").to_owned();
    let prepare_candidate = (|| -> Result<(), StorageError> {
        map_op(fastpath::restore_from_shadow(&candidate, &source_database, &source_wal), false)?;
        {
            let connection = Connection::open(&candidate).map_err(|e| map_failure(Failure::Sqlite(e), false))?;
            connection
                .busy_timeout(Duration::from_millis(30_000))
                .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
            let (busy, _log, _ckpt): (i64, i64, i64) = connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
            if busy != 0 {
                return Err(StorageError::new("database_busy", "fastpath retirement WAL checkpoint was busy"));
            }
            let integrity: String = connection
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
            if integrity != "ok" {
                return Err(StorageError::new(
                    "database_integrity",
                    format!("fastpath retirement candidate failed integrity_check: {integrity}"),
                ));
            }
            if !expected_uuid.is_empty() {
                let actual: Option<String> = connection
                    .query_row("SELECT meta_value FROM storage_meta WHERE meta_key = ?", ["authority_uuid"], |r| {
                        r.get(0)
                    })
                    .ok();
                if actual.as_deref() != Some(expected_uuid.as_str()) {
                    return Err(StorageError::new(
                        "database_integrity",
                        "fastpath retirement candidate authority UUID mismatch",
                    ));
                }
            }
            connection.close().map_err(|(_, e)| map_failure(Failure::Sqlite(e), false))?;
        }
        for suffix in ["-wal", "-shm"] {
            let sidecar = appended(&candidate, suffix);
            if sidecar.exists() {
                let size = fs::metadata(&sidecar).map_err(io_err)?.len();
                if size > 0 {
                    let name = sidecar.file_name().unwrap_or_default().to_string_lossy();
                    return Err(StorageError::new(
                        "database_integrity",
                        format!("fastpath retirement left non-empty {name}"),
                    ));
                }
                let _ = fs::remove_file(&sidecar);
            }
        }
        map_op(backup::sync_file(&candidate), false)?;
        Ok(())
    })();

    if let Err(error) = prepare_candidate {
        for path in [
            &candidate,
            &appended(&candidate, "-wal"),
            &appended(&candidate, "-shm"),
            &restore_temporary,
            &appended(&restore_temporary, "-wal"),
        ] {
            let _ = fs::remove_file(path);
        }
        lease.release();
        return Err(error);
    }

    let mut moved_previous = false;
    let mut installed_candidate = false;
    let mut moved_shadow = false;
    let mut moved_classic_sidecars: Vec<(PathBuf, PathBuf)> = Vec::new();
    let publish = (|| -> Result<(), StorageError> {
        if sqlite_path.exists() {
            fs::rename(&sqlite_path, &previous).map_err(io_err)?;
            moved_previous = true;
        }
        for suffix in ["-wal", "-shm"] {
            let stale = appended(&sqlite_path, suffix);
            if stale.exists() {
                let archived = appended(&previous, suffix);
                fs::rename(&stale, &archived).map_err(io_err)?;
                moved_classic_sidecars.push((stale, archived));
            }
        }
        fs::rename(&candidate, &sqlite_path).map_err(io_err)?;
        installed_candidate = true;
        fs::rename(&shadow_dir, &retired_shadow).map_err(io_err)?;
        moved_shadow = true;
        map_op(backup::sync_file(&sqlite_path), false)?;
        map_op(backup::sync_directory(&data_dir), false)?;
        map_op(backup::sync_directory(&backups), false)?;
        Ok(())
    })();

    if let Err(error) = publish {
        if moved_shadow && retired_shadow.exists() && !shadow_dir.exists() {
            let _ = fs::rename(&retired_shadow, &shadow_dir);
        }
        if installed_candidate && sqlite_path.exists() {
            let _ = fs::rename(&sqlite_path, &candidate);
        }
        if moved_previous && previous.exists() && !sqlite_path.exists() {
            let _ = fs::rename(&previous, &sqlite_path);
        }
        for (active, archived) in &moved_classic_sidecars {
            if archived.exists() && !active.exists() {
                let _ = fs::rename(archived, active);
            }
        }
        let _ = backup::sync_directory(&data_dir);
        let _ = backup::sync_directory(&backups);
        lease.release();
        return Err(error);
    }

    let mut reclaimed_private_bytes: u64 = 0;
    let mut reclaimed_private_files: Vec<String> = Vec::new();
    for private_name in [
        format!("{}.rebase-tmp", fastpath::SNAPSHOT_NAME),
        format!("{}.rebase-state.json", fastpath::SNAPSHOT_NAME),
        format!("{}.rebase-state.json.new", fastpath::SNAPSHOT_NAME),
    ] {
        let private_path = retired_shadow.join(&private_name);
        let meta = match fs::symlink_metadata(&private_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_err(e)),
        };
        if !meta.file_type().is_file() {
            continue;
        }
        fs::remove_file(&private_path).map_err(io_err)?;
        reclaimed_private_bytes += meta.len();
        reclaimed_private_files.push(private_name);
    }
    if !reclaimed_private_files.is_empty() {
        map_op(backup::sync_directory(&retired_shadow), false)?;
    }

    lease.release();
    Ok(json!({
        "ok": true,
        "authority": relative_to_root(&sqlite_path, &project_root)?,
        "authority_uuid": expected_uuid,
        "generation": manifest["generation"],
        "source": source_kind,
        "previous": if moved_previous { Some(relative_to_root(&previous, &project_root)?) } else { None },
        "retired_shadow": relative_to_root(&retired_shadow, &project_root)?,
        "reclaimed_private_bytes": reclaimed_private_bytes,
        "reclaimed_private_files": reclaimed_private_files,
        "next_step": "set TOFU_STORAGE_FASTPATH=off before starting Tofu",
    }))
}

fn read_small_json_object(path: &Path) -> Option<Map<String, Value>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn lease_pid(lease: &Map<String, Value>) -> Option<i32> {
    let raw = lease.get("pid")?;
    let pid = match raw {
        Value::Number(n) => n.as_i64()?,
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    if pid > 0 {
        i32::try_from(pid).ok()
    } else {
        None
    }
}

fn lease_is_live(data_dir: &Path, lease: &Map<String, Value>) -> bool {
    if lease.get("status").and_then(Value::as_str) != Some("running") {
        return false;
    }
    if lease.get("host").and_then(Value::as_str).unwrap_or("") != hostname() {
        return false;
    }
    let Some(pid) = lease_pid(lease) else {
        return false;
    };
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    let lock_path = data_dir.join(".storage-sidecar.lock");
    let Ok(handle) = File::open(&lock_path) else {
        return false;
    };
    if unsafe { libc::flock(handle.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return true;
    }
    unsafe { libc::flock(handle.as_raw_fd(), libc::LOCK_UN) };
    false
}

/// Credential-free result of fail-closed read-only SQLite authority discovery.
#[derive(Debug, Clone)]
pub struct ResolvedReadonlyAuthority {
    pub path: PathBuf,
    pub source: &'static str,
    pub fastpath_active: bool,
}

fn location_from_live_lease(
    data_dir: &Path,
    lease: &Map<String, Value>,
) -> Result<Option<ResolvedReadonlyAuthority>, StorageError> {
    let Some(locator) = lease.get("storage_locator").and_then(Value::as_object) else {
        return Ok(None);
    };
    if locator.get("format").and_then(Value::as_str) != Some("tofu.storage-locator/v1") {
        return Ok(None);
    }
    let backend = locator.get("backend").and_then(Value::as_str).unwrap_or("");
    if backend != "sqlite" {
        let label = if backend.is_empty() { "unknown" } else { backend };
        return Err(StorageError::new(
            "database_forbidden",
            format!("active storage backend is {label}, not SQLite; use a backend-neutral Sidecar diagnostic"),
        ));
    }
    let raw_path = locator.get("authority_path").and_then(Value::as_str).unwrap_or("").trim();
    if raw_path.is_empty() {
        return Err(StorageError::new("database_forbidden", "active SQLite lease has no authority_path"));
    }
    let candidate = PathBuf::from(raw_path);
    let resolved = fs::canonicalize(&candidate).unwrap_or(candidate);
    if !resolved.is_file() {
        return Err(StorageError::new(
            "database_forbidden",
            format!("active SQLite lease names a missing authority: {}", resolved.display()),
        ));
    }
    let fastpath_active = locator.get("fastpath_active").is_some_and(crate::json::truthy);
    if fastpath_active && !map_op(fastpath::local_front_matches_shadow(&resolved, data_dir), false)? {
        return Err(StorageError::new(
            "database_forbidden",
            "active lease locator does not match this deployment's fastpath shadow lineage",
        ));
    }
    Ok(Some(ResolvedReadonlyAuthority { path: resolved, source: "live_lease_locator", fastpath_active }))
}

fn locations_from_process_fds(data_dir: &Path, lease: &Map<String, Value>) -> Vec<ResolvedReadonlyAuthority> {
    let Some(pid) = lease_pid(lease) else {
        return Vec::new();
    };
    let fd_dir = PathBuf::from(format!("/proc/{pid}/fd"));
    let Ok(entries) = fs::read_dir(&fd_dir) else {
        return Vec::new();
    };
    let classic = fs::canonicalize(data_dir.join("tofu.db")).unwrap_or_else(|_| data_dir.join("tofu.db"));
    let mut found: BTreeMap<String, ResolvedReadonlyAuthority> = BTreeMap::new();
    for entry in entries.take(4096).flatten() {
        let Ok(raw_target) = fs::read_link(entry.path()) else {
            continue;
        };
        if raw_target.to_string_lossy().ends_with(" (deleted)") {
            continue;
        }
        let Ok(target) = fs::canonicalize(&raw_target) else {
            continue;
        };
        if target.file_name().and_then(|n| n.to_str()) != Some("tofu.db") || !target.is_file() {
            continue;
        }
        if target == classic {
            found.insert(
                target.display().to_string(),
                ResolvedReadonlyAuthority { path: target, source: "live_sidecar_open_file", fastpath_active: false },
            );
        } else if fastpath::local_front_matches_shadow(&target, data_dir).unwrap_or(false) {
            found.insert(
                target.display().to_string(),
                ResolvedReadonlyAuthority { path: target, source: "live_sidecar_open_fastpath", fastpath_active: true },
            );
        }
    }
    found.into_values().collect()
}

/// Fail-closed read-only SQLite authority discovery with discovery metadata.
pub fn resolve_readonly_sqlite_authority_info(data_dir: &Path) -> Result<ResolvedReadonlyAuthority, StorageError> {
    let resolved_root = match fs::canonicalize(data_dir) {
        Ok(root) if root.is_dir() => root,
        _ => {
            return Err(StorageError::new(
                "database_not_found",
                format!("SQLite authority does not exist under: {}", data_dir.display()),
            ));
        }
    };
    if let Some(lease) = read_small_json_object(&resolved_root.join(".storage-sidecar-lease.json")) {
        if lease_is_live(&resolved_root, &lease) {
            if let Some(located) = location_from_live_lease(&resolved_root, &lease)? {
                return Ok(located);
            }
            let open_locations = locations_from_process_fds(&resolved_root, &lease);
            if open_locations.len() == 1 {
                return Ok(open_locations.into_iter().next().expect("one location"));
            }
            if open_locations.len() > 1 {
                let choices =
                    open_locations.iter().map(|item| item.path.display().to_string()).collect::<Vec<_>>().join(", ");
                return Err(StorageError::new(
                    "database_forbidden",
                    format!("live Sidecar has multiple plausible SQLite authorities: {choices}"),
                ));
            }
        }
    }
    let fronts = map_op(fastpath::matching_local_fronts(&resolved_root), false)?;
    if fronts.len() == 1 {
        let front = fronts.into_iter().next().expect("one front");
        return Ok(ResolvedReadonlyAuthority {
            path: fs::canonicalize(&front).unwrap_or(front),
            source: "fastpath_manifest_lineage",
            fastpath_active: true,
        });
    }
    if fronts.len() > 1 {
        let choices = fronts.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        return Err(StorageError::new(
            "database_forbidden",
            format!("multiple fastpath fronts match this deployment: {choices}"),
        ));
    }
    if resolved_root.join(fastpath::SHADOW_DIRNAME).join("manifest.json").exists() {
        return Err(StorageError::new(
            "database_forbidden",
            "a fastpath shadow exists but no unique live write front can be proven; \
             refusing to inspect possibly stale data/tofu.db. Start the Sidecar or \
             pass an explicitly verified --db path.",
        ));
    }
    let classic = resolved_root.join("tofu.db");
    if classic.is_file() {
        return Ok(ResolvedReadonlyAuthority {
            path: fs::canonicalize(&classic).unwrap_or(classic),
            source: "classic_data_path",
            fastpath_active: false,
        });
    }
    Err(StorageError::new(
        "database_not_found",
        format!("SQLite authority does not exist under: {}", resolved_root.display()),
    ))
}

/// Fail-closed read-only SQLite authority discovery
/// (`lib/storage_authority_sql/offline.py::resolve_readonly_sqlite_authority`).
/// Never writes and never creates any directory or database file.
pub fn resolve_readonly_sqlite_authority(data_dir: &Path) -> Result<PathBuf, StorageError> {
    resolve_readonly_sqlite_authority_info(data_dir).map(|resolved| resolved.path)
}

/// `storagectl handoff --target-host HOST [--force --reason TEXT]` for SQLite.
pub fn handoff(project_root: &Path, target_host: &str, force: bool, reason: &str) -> Result<Value, StorageError> {
    let (_project_root, data_dir) = prepare_project_root(project_root)?;
    refuse_if_fastpath_shadowed(&data_dir, "handoff")?;
    if force && reason.trim().is_empty() {
        return Err(StorageError::new("database_protocol_error", "forced handoff requires an audit reason"));
    }
    let mut lease = ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "Storage handoff")?;
    let (_, iso_at) = backup::timestamps();
    let record = json!({
        "at": iso_at,
        "from_host": hostname(),
        "target_host": target_host,
        "backend": "sqlite",
        "forced": force,
        "reason": if force { reason.trim() } else { "" },
        "actor_pid": std::process::id(),
    });
    let audit = data_dir.join("storage-handoff-audit.jsonl");
    let write_outcome = (|| -> Result<(), StorageError> {
        use std::io::Write;
        let mut file = fs::OpenOptions::new().create(true).append(true).open(&audit).map_err(io_err)?;
        let encoded = crate::json::dumps(&record);
        file.write_all(&encoded).map_err(io_err)?;
        file.write_all(b"\n").map_err(io_err)?;
        file.flush().map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
        Ok(())
    })();
    lease.release();
    write_outcome?;
    Ok(json!({
        "ok": true,
        "handoff": record,
    }))
}

pub use crate::maintenance_cutover::cutover_check;
pub use crate::maintenance_deep_clean::{
    analyze as deep_clean_analyze, offline_compact as deep_clean_offline, retire_rollback as deep_clean_retire_rollback,
};
pub use crate::maintenance_import_source::{
    preflight_import_conversation, preflight_import_record, preflight_import_source, preflight_import_turn,
};
pub use crate::maintenance_inspect::inspect_conversation;

/// Read-only `integration.status` projection from the persisted SQLite
/// authority (`lib/project_mod/offline_integration.py::readonly_status`).
/// Never writes, never runs migrations, and never creates a database.
pub fn integration_status(data_dir: &Path, user_id: i64, project_root: &str) -> Result<Value, StorageError> {
    if user_id < 1 {
        return Err(StorageError::protocol("Invalid user_id in integration storage request"));
    }
    if project_root.is_empty() {
        return Err(StorageError::protocol("Missing project_root in integration storage request"));
    }
    let db_path = resolve_readonly_sqlite_authority(data_dir)?;
    let connection = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| map_failure(Failure::Sqlite(error), false))?;
    connection
        .execute_batch("PRAGMA busy_timeout=30000; PRAGMA query_only=ON;")
        .map_err(|error| map_failure(Failure::Sqlite(error), false))?;
    let session = Session::new(&connection, "", None, false);
    map_op(crate::ops::integration::status_documents(&session, user_id, project_root), false)
}

/// Initialize a fresh SQLite authority database file with the canonical schema
/// from `contracts/sql_authority_schema_v1.json`.
pub fn init_sqlite(db_path: &Path) -> Result<Value, StorageError> {
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(io_err)?;
        }
    }
    let connection =
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE)
            .map_err(|error| map_failure(Failure::Sqlite(error), false))?;
    connection
        .execute_batch("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE;")
        .map_err(|error| map_failure(Failure::Sqlite(error), false))?;
    let outcome = (|| -> Result<i64, StorageError> {
        let session = Session::new(&connection, "", None, false);
        map_op(crate::schema::initialize_schema(&session), false)?;
        connection.execute_batch("COMMIT;").map_err(|error| map_failure(Failure::Sqlite(error), false))?;
        crate::schema::validate_schema_version(&session)
    })();
    match outcome {
        Ok(version) => Ok(json!({
            "ok": true,
            "path": db_path.to_string_lossy(),
            "schema_version": version,
        })),
        Err(error) => {
            let _ = connection.execute_batch("ROLLBACK;");
            Err(error)
        }
    }
}

pub(crate) fn settlement_counts(connection: &Connection) -> Result<Value, StorageError> {
    let count = |sql: &str| -> Result<i64, StorageError> {
        connection
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .map_err(|error| map_failure(Failure::Sqlite(error), false))
    };
    Ok(json!({
        "runningAttempts": count(
            "SELECT COUNT(*) FROM storage_generation_attempts WHERE status IN ('pending','running')"
        )?,
        "runningConversationAttempts": count(
            "SELECT COUNT(*) FROM storage_generation_attempts \
             WHERE status IN ('pending','running') \
             AND COALESCE(task_id,'') LIKE 'conversation-attempt:%'"
        )?,
        "runningTurns": count(
            "SELECT COUNT(*) FROM storage_conversation_turns WHERE status IN ('pending','running')"
        )?,
        "projectionCheckpoints": count(
            "SELECT COUNT(*) FROM storage_turn_projection_checkpoints"
        )?,
    }))
}

/// Settle in-flight Turns in a stopped SQLite authority before offline Tofu-DB
/// import (`lib/storage/tofudb_migration/source_settlement.py`).
pub fn settle_source(db_path: &Path, execute: bool, max_rows: i64) -> Result<Value, StorageError> {
    if !db_path.is_absolute() {
        return Err(StorageError::new("database_invalid_payload", "--db requires an absolute path"));
    }
    if max_rows < 1 {
        return Err(StorageError::new("database_invalid_payload", "--max-rows must be a positive integer"));
    }
    if !db_path.is_file() {
        return Err(StorageError::new("database_not_found", format!("no SQLite authority at {}", db_path.display())));
    }
    if let Some(parent) = db_path.parent() {
        let server_lock = parent.join(".server.lock");
        if server_lock.is_file() {
            return Err(StorageError::new(
                "database_forbidden",
                format!("{} exists; stop the server before settling a source", server_lock.display()),
            ));
        }
    }
    let connection = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| map_failure(Failure::Sqlite(error), false))?;
    connection.busy_timeout(Duration::from_secs(2)).map_err(|error| map_failure(Failure::Sqlite(error), false))?;
    if let Err(error) = connection.execute_batch("BEGIN IMMEDIATE;") {
        return Err(StorageError::new(
            "database_unavailable",
            format!("another writer owns {}: {error}", db_path.display()),
        ));
    }
    let mut in_tx = true;
    let outcome = (|| -> Result<Value, StorageError> {
        let before = settlement_counts(&connection)?;
        if !execute {
            connection.execute_batch("ROLLBACK;").map_err(|error| map_failure(Failure::Sqlite(error), false))?;
            in_tx = false;
            return Ok(json!({
                "ok": true,
                "executed": false,
                "before": before,
                "after": before,
                "settled": 0,
            }));
        }
        let mut settled: i64 = 0;
        let mut previous_remaining: Option<i64> = None;
        loop {
            let mut payload = crate::payload::Payload::new();
            payload.insert("include_conversation_attempts".into(), Value::Bool(true));
            payload.insert("max_rows".into(), Value::Number(max_rows.into()));
            payload.insert("max_bytes".into(), Value::Number((8 * 1024 * 1024_i64).into()));
            let result = {
                let session = Session::new(&connection, "", None, false);
                map_op(crate::ops::turns::recover::turn_recover(&session, &payload), false)?
            };
            let recovered = result.get("recovered").and_then(Value::as_i64).unwrap_or(0);
            let remaining = result.get("remaining").and_then(Value::as_i64).unwrap_or(0);
            connection.execute_batch("COMMIT;").map_err(|error| map_failure(Failure::Sqlite(error), false))?;
            in_tx = false;
            settled += recovered;
            if remaining <= 0 {
                break;
            }
            if recovered <= 0 || previous_remaining.is_some_and(|prev| remaining >= prev) {
                return Err(StorageError::new(
                    "database_unavailable",
                    format!("no durable progress; {remaining} attempt(s) remain"),
                ));
            }
            previous_remaining = Some(remaining);
            connection.execute_batch("BEGIN IMMEDIATE;").map_err(|error| map_failure(Failure::Sqlite(error), false))?;
            in_tx = true;
        }
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|error| map_failure(Failure::Sqlite(error), false))?;
        let after = settlement_counts(&connection)?;
        let ok = after["runningAttempts"].as_i64() == Some(0) && after["projectionCheckpoints"].as_i64() == Some(0);
        Ok(json!({
            "ok": ok,
            "executed": true,
            "before": before,
            "after": after,
            "settled": settled,
        }))
    })();
    if outcome.is_err() && in_tx {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    outcome
}
