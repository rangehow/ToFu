//! Verified backup publication from an immutable checkpointed shadow generation.
use super::{storage, Fastpath};
use crate::backup::{self, policy};
use crate::error::{Failure, OpResult, StorageError};
use crate::sync_util::lock_unpoisoned;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::path::Path;
use std::time::Instant;

impl Fastpath {
    /// The caller owns the writer lock and the backend's nonblocking backup lock.
    pub fn backup(&self, writer: &Connection, data_dir: &Path, project_root: &Path, at: Instant) -> OpResult<Value> {
        let backups = data_dir.join("backups");
        fs::create_dir_all(&backups).map_err(storage::io)?;
        let reclaimed = policy::reclaim(&backups)?;
        let (stamp, _) = backup::timestamps();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let target = backups.join(format!("storage-sqlite-{stamp}-{}.sqlite3", &id[..8]));
        let target_name = target
            .file_name()
            .ok_or_else(|| Failure::Internal("fastpath backup target path has no file name".into()))?
            .to_string_lossy()
            .into_owned();
        let temporary = backups.join(format!(".{target_name}.tmp-{}", uuid::Uuid::new_v4().simple()));
        let manifest = storage::appended(&target, ".manifest.json");
        let result = (|| -> OpResult<Value> {
            let estimate = storage::size(&self.local_db)?;
            let mut capacity = policy::capacity_fastpath(&backups, estimate)?;
            let require_hardlink = capacity["budget_rotation_required"].as_bool().unwrap_or(false);
            let retire: Vec<String> = capacity["retire_verified_artifacts"]
                .as_array()
                .ok_or_else(|| Failure::Internal("fastpath backup retirement list is missing".into()))?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| Failure::Internal("fastpath backup retirement artifact is not a string".into()))
                })
                .collect::<OpResult<Vec<_>>>()?;
            capacity
                .as_object_mut()
                .ok_or_else(|| Failure::Internal("fastpath backup capacity report is not an object".into()))?
                .remove("retire_verified_artifacts");
            backup::job(&temporary, &self.local_db, "copying", estimate, None)?;
            let mut state = lock_unpoisoned(&self.state);
            self.snapshot_locked(&mut state, writer, at)?;
            storage::deadline(at)?;
            let strategy = pin(&state.snapshot, &temporary, require_hardlink, at)?;
            let generation = state.generation;
            let recovery = state.recovery_point;
            drop(state);
            backup::job(&temporary, &self.local_db, "verifying", estimate, None)?;
            // immutable=1 prevents SQLite from creating sidecars or modifying a
            // hard-linked snapshot during verification, even on connection close.
            let uri = crate::platform::sqlite_immutable_uri(&temporary);
            let connection =
                Connection::open_with_flags(uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)?;
            connection.progress_handler(1000, Some(move || Instant::now() >= at));
            let integrity: String = connection.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            if integrity != "ok" {
                return Err(StorageError::new("database_integrity", "SQLite backup verification failed").into());
            }
            drop(connection);
            storage::deadline(at)?;
            File::open(&temporary).map_err(storage::io)?.sync_all().map_err(storage::io)?;
            let bytes = storage::size(&temporary)?;
            let sha256 = backup::checksum(&temporary, at)?;
            let recovery_point_at = iso_timestamp(recovery);
            fs::rename(&temporary, &target).map_err(storage::io)?;
            storage::sync_dir(&backups)?;
            backup::write_json(
                &manifest,
                &json!({"format":"tofu.storage-backup.v1","backend":"sqlite",
                "created_at":backup::timestamps().1,"artifact":target_name,
                "bytes":bytes,"sha256":sha256,"integrity":"ok","source_mode":"fastpath-checkpointed-shadow",
                "snapshot_generation":generation,"copy_strategy":strategy,"recovery_point_at":recovery_point_at}),
            )?;
            let pruned = policy::prune_with_retire(&backups, &target, &retire)?;
            let relative = |p: &Path| {
                if project_root == Path::new(".") && !p.is_absolute() {
                    return Ok(p.strip_prefix(project_root).unwrap_or(p).to_string_lossy().into_owned());
                }
                p.strip_prefix(project_root)
                    .map(|v| v.to_string_lossy().into_owned())
                    .map_err(|e| Failure::Internal(e.to_string()))
            };
            let object = capacity
                .as_object_mut()
                .ok_or_else(|| Failure::Internal("fastpath backup capacity report is not an object".into()))?;
            let fields = json!({"ok":true,"backup":relative(&target)?,"manifest":relative(&manifest)?,
                "bytes":bytes,"sha256":sha256,"reclaimed_temp_artifacts":reclaimed,"pruned":pruned,
                "budget_retired_backups":retire.len(),
                "source_mode":"fastpath-checkpointed-shadow","snapshot_generation":generation,
                "copy_strategy":strategy,"recovery_point_at":recovery_point_at});
            if let Some(entries) = fields.as_object() {
                for (key, value) in entries {
                    object.insert(key.clone(), value.clone());
                }
            }
            Ok(capacity)
        })();
        if result.is_err() {
            backup::cleanup(&temporary)?;
            if target.exists() && !manifest.exists() {
                fs::remove_file(&target).map_err(storage::io)?;
            }
        }
        backup::retire_job(&temporary)?;
        result
    }
}
fn iso_timestamp(seconds: f64) -> String {
    crate::platform::format_utc_iso_from_secs_f64(seconds)
}

fn pin(source: &Path, destination: &Path, require_hardlink: bool, at: Instant) -> OpResult<&'static str> {
    let error = match fs::hard_link(source, destination) {
        Ok(()) => return Ok("hardlink"),
        Err(error) => error,
    };
    if !crate::platform::hard_link_fallback_allowed(&error) {
        return Err(storage::io(error));
    }
    if !crate::platform::is_cross_device_error(&error) {
        let sibling = storage::appended(source, &format!(".backup-link-{}", uuid::Uuid::new_v4().simple()));
        if fs::hard_link(source, &sibling).is_ok() {
            let source_parent = source.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
            storage::sync_dir(source_parent)?;
            if fs::rename(&sibling, destination).is_ok() {
                let destination_parent =
                    destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
                storage::sync_dir(destination_parent)?;
                return Ok("hardlink-rename");
            }
            let _ = fs::remove_file(sibling);
        }
    }
    if require_hardlink {
        return Err(StorageError::new(
            "database_unavailable",
            "SQLite backup budget rotation requires a same-filesystem hard link; refusing full-copy fallback",
        )
        .into());
    }
    storage::copy_durable(source, destination, at)?;
    Ok("sequential-copy")
}
