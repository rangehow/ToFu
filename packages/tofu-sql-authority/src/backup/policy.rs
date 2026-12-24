//! Filesystem-only recovery-copy capacity, publication retention and stale jobs.
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::{appended, io, unlink, MAX_MANIFEST_BYTES};
use crate::error::{OpResult, StorageError};
use crate::platform;

// Tighter than `super::MAX_MANIFEST_BYTES` (64 KiB) for single-artifact
// `tofu.storage-backup.v1` publication manifests (`backup.rs:21-22`).
const MAX_PUBLICATION_MANIFEST_BYTES: u64 = 16 * 1024;

fn setting(name: &str, default: u64, minimum: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|v| v.max(minimum as i64) as u64)
        .unwrap_or(default)
}

fn retention() -> usize {
    setting("TOFU_STORAGE_SQLITE_BACKUP_RETENTION", 2, 1) as usize
}

fn regular(path: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file())
}

fn allocated(metadata: &fs::Metadata) -> u64 {
    platform::allocated_bytes(metadata)
}

fn read_regular_manifest_bounded(path: &Path, max_bytes: u64) -> std::io::Result<(Vec<u8>, fs::Metadata)> {
    #[cfg(not(unix))]
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "manifest is a symlink"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    platform::set_open_nofollow(&mut options, true);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "manifest is not a regular file"));
    }
    if metadata.len() > max_bytes {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "manifest exceeds maximum size"));
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "manifest exceeds maximum size"));
    }
    Ok((buf, metadata))
}

fn publication_valid(path: &Path, bytes: u64) -> bool {
    let manifest = appended(path, ".manifest.json");
    let Ok((payload, _)) = read_regular_manifest_bounded(&manifest, MAX_PUBLICATION_MANIFEST_BYTES) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&payload) else {
        return false;
    };
    value["format"] == "tofu.storage-backup.v1"
        && value["backend"] == "sqlite"
        && value["artifact"].as_str() == path.file_name().and_then(|v| v.to_str())
        && value["bytes"].as_u64() == Some(bytes)
        && value["integrity"] == "ok"
        && value["sha256"].as_str().is_some_and(|hash| {
            hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
}

struct Artifact {
    path: PathBuf,
    bytes: u64,
    modified: f64,
    valid: bool,
}

fn inventory(backups: &Path) -> OpResult<Vec<Artifact>> {
    let mut artifacts = Vec::new();
    for entry in fs::read_dir(backups).map_err(io)? {
        let path = entry.map_err(io)?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !name.starts_with("storage-sqlite-") || !name.ends_with(".sqlite3") {
            continue;
        }
        let Some(metadata) = regular(&path) else {
            continue;
        };
        artifacts.push(Artifact {
            bytes: allocated(&metadata),
            modified: (platform::mtime_secs_f64(&metadata) * 1000.0).round() / 1000.0,
            valid: publication_valid(&path, metadata.len()),
            path,
        });
    }
    artifacts.sort_by(|a, b| b.modified.total_cmp(&a.modified).then_with(|| b.path.cmp(&a.path)));
    Ok(artifacts)
}

fn rollback_name(name: &str) -> bool {
    let Some(stamp) = name.strip_prefix("tofu.db.pre-compact-") else {
        return false;
    };
    let bytes = stamp.as_bytes();
    bytes.len() == 16
        && bytes[8] == b'T'
        && bytes[15] == b'Z'
        && bytes.iter().enumerate().all(|(i, b)| i == 8 || i == 15 || b.is_ascii_digit())
}

pub(crate) fn rollback_retention_count() -> usize {
    setting("TOFU_STORAGE_SQLITE_ROLLBACK_RETENTION", 1, 1).min(4) as usize
}

pub(crate) fn resolve_rollback_artifact(data_dir: &Path, basename: &str) -> Result<PathBuf, StorageError> {
    let name = basename;
    if Path::new(name).file_name().and_then(|v| v.to_str()) != Some(name) || !rollback_name(name) {
        return Err(StorageError::new("database_invalid_payload", "invalid SQLite deep-clean rollback basename"));
    }
    let artifact = data_dir.join(name);
    if regular(&artifact).is_none() {
        return Err(StorageError::new("database_invalid_payload", "SQLite deep-clean rollback is missing or unsafe"));
    }
    Ok(artifact)
}

pub(crate) fn retained_rollback_artifacts(data_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(data_dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(i128, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if !rollback_name(&name) {
            continue;
        }
        let Some(meta) = regular(&path) else {
            continue;
        };
        let (mtime_s, mtime_ns_part) = platform::mtime_secs_nanos(&meta);
        let mtime_ns = (mtime_s as i128) * 1_000_000_000 + (mtime_ns_part as i128);
        candidates.push((mtime_ns, name, path));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    candidates.into_iter().map(|(_, _, path)| path).collect()
}

pub(crate) fn rollback_artifact_inventory(data_dir: &Path) -> Value {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let mut artifacts = Vec::new();
    let mut total_logical: u64 = 0;
    let mut total_allocated: u64 = 0;
    for path in retained_rollback_artifacts(data_dir) {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let logical = meta.len();
        let alloc = allocated(&meta);
        let mtime = platform::mtime_secs_f64(&meta);
        let age_s = ((now - mtime).max(0.0)) as u64;
        total_logical += logical;
        total_allocated += alloc;
        artifacts.push(json!({
            "name": path.file_name().unwrap_or_default().to_string_lossy(),
            "path": path.to_string_lossy(),
            "logical_bytes": logical,
            "allocated_bytes": alloc,
            "modified_at_unix_s": (mtime * 1000.0).round() / 1000.0,
            "age_s": age_s,
        }));
    }
    let keep = rollback_retention_count();
    let count = artifacts.len();
    json!({
        "retention_count": keep,
        "count": count,
        "excess_count": count.saturating_sub(keep),
        "total_logical_bytes": total_logical,
        "total_allocated_bytes": total_allocated,
        "artifacts": artifacts,
    })
}

pub(crate) fn verified_backup_inventory(backups: &Path) -> Value {
    let mut artifacts: Vec<(f64, String, Value, u64, u64)> = Vec::new();
    if let Ok(entries) = fs::read_dir(backups) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if !name.starts_with("storage-sqlite-") || !name.ends_with(".sqlite3") {
                continue;
            }
            let Some(meta) = regular(&path) else {
                continue;
            };
            let logical = meta.len();
            let alloc = allocated(&meta);
            let mtime = platform::mtime_secs_f64(&meta);
            let rounded_mtime = (mtime * 1000.0).round() / 1000.0;
            let manifest = appended(&path, ".manifest.json");
            let manifest_present = regular(&manifest).is_some();
            let valid = publication_valid(&path, logical);
            let item = json!({
                "name": name,
                "path": path.to_string_lossy(),
                "logical_bytes": logical,
                "allocated_bytes": alloc,
                "modified_at_unix_s": rounded_mtime,
                "manifest_present": manifest_present,
                "publication_valid": valid,
            });
            artifacts.push((rounded_mtime, name, item, logical, alloc));
        }
    }
    artifacts.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let keep = retention();
    let count = artifacts.len();
    let total_logical: u64 = artifacts.iter().map(|a| a.3).sum();
    let total_allocated: u64 = artifacts.iter().map(|a| a.4).sum();
    let rows: Vec<Value> = artifacts.into_iter().map(|a| a.2).collect();
    json!({
        "retention_count": keep,
        "count": count,
        "excess_count": count.saturating_sub(keep),
        "total_logical_bytes": total_logical,
        "total_allocated_bytes": total_allocated,
        "artifacts": rows,
    })
}

pub(crate) fn prune_retained_rollbacks(data_dir: &Path, preserve: &Path) -> Value {
    let candidates = retained_rollback_artifacts(data_dir);
    let keep_count = rollback_retention_count();
    if !candidates.iter().any(|p| p == preserve) {
        return json!({
            "retention_count": keep_count,
            "removed": [],
            "errors": ["new rollback recovery point is missing or unsafe"],
        });
    }
    let mut keep: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    keep.insert(preserve.to_path_buf());
    for artifact in candidates.iter().filter(|p| p.as_path() != preserve).take(keep_count.saturating_sub(1)) {
        keep.insert(artifact.clone());
    }
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for artifact in candidates {
        if keep.contains(&artifact) {
            continue;
        }
        let name = artifact.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if appended(&artifact, "-wal").exists() || appended(&artifact, "-shm").exists() {
            errors.push(format!("{name}: unexpected WAL/SHM companion"));
            continue;
        }
        match fs::remove_file(&artifact) {
            Ok(()) => removed.push(name),
            Err(error) => errors.push(format!("{name}: OSError: {error}")),
        }
    }
    if !removed.is_empty() {
        if let Err(error) = super::sync_directory(data_dir) {
            errors.push(format!("directory fsync: OSError: {error:?}"));
        }
    }
    json!({
        "retention_count": keep_count,
        "removed": removed,
        "errors": errors,
    })
}

pub(crate) fn capacity(backups: &Path, estimate: u64) -> OpResult<Value> {
    capacity_with_rotation(backups, estimate, false)
}

pub(crate) fn capacity_fastpath(backups: &Path, estimate: u64) -> OpResult<Value> {
    capacity_with_rotation(backups, estimate, true)
}

fn capacity_with_rotation(backups: &Path, estimate: u64, allow_rotation: bool) -> OpResult<Value> {
    let artifacts = inventory(backups)?;
    let retained: u64 = artifacts.iter().map(|a| a.bytes).sum();
    let data = backups.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let same_volume = platform::same_volume(backups, data);
    let mut rollback = 0;
    if same_volume {
        for entry in fs::read_dir(data).map_err(io)? {
            let path = entry.map_err(io)?.path();
            if rollback_name(&path.file_name().unwrap_or_default().to_string_lossy()) {
                if let Some(metadata) = regular(&path) {
                    rollback += allocated(&metadata);
                }
            }
        }
    }
    let retained = retained + rollback;
    let budget = recovery_budget_mib(data) * 1024 * 1024;
    let peak_projected = retained + estimate;
    let mut projected = peak_projected;
    let mut retire = Vec::new();
    if allow_rotation && peak_projected > budget && rollback + estimate <= budget {
        let old_budget = budget - rollback - estimate;
        let mut kept_bytes: u64 = artifacts.iter().filter(|a| !a.valid).map(|a| a.bytes).sum();
        let mut kept_count = 0;
        for artifact in &artifacts {
            if !artifact.valid {
                continue;
            }
            if kept_count < retention().saturating_sub(1) && kept_bytes + artifact.bytes <= old_budget {
                kept_bytes += artifact.bytes;
                kept_count += 1;
            } else {
                let name = artifact
                    .path
                    .file_name()
                    .ok_or_else(|| StorageError::new("database_integrity", "backup artifact path has no file name"))?
                    .to_string_lossy()
                    .into_owned();
                retire.push(name);
            }
        }
        projected = rollback + estimate + kept_bytes;
    }
    let rotation_required = peak_projected > budget && !retire.is_empty() && projected <= budget;
    if peak_projected > budget && !rotation_required {
        return Err(StorageError::new("database_unavailable", format!("SQLite recovery-copy budget exceeded ({peak_projected} > {budget} bytes); use an independent backup volume or raise the explicit bounded budget")).into());
    }
    let reserve = setting("TOFU_STORAGE_SQLITE_BACKUP_RESERVE_BYTES", (64 * 1024 * 1024).max(estimate / 20), 0);
    let free = platform::volume_space(backups).map_err(io)?.available_bytes;
    if free < estimate + reserve {
        return Err(
            StorageError::new("database_unavailable", "Insufficient capacity for a verified SQLite backup").into()
        );
    }
    let mut result = json!({"estimated_bytes":estimate,"recovery_copy_budget_bytes":budget,
        "retained_recovery_bytes":retained,"projected_recovery_bytes":projected,"same_volume_rollback_bytes":rollback});
    if allow_rotation {
        result["peak_projected_recovery_bytes"] = json!(peak_projected);
        result["budget_rotation_required"] = json!(rotation_required);
        result["retire_verified_artifacts"] = json!(retire);
    }
    Ok(result)
}

fn recovery_budget_mib(data: &Path) -> u64 {
    let override_value = std::env::var("TOFU_STORAGE_RECOVERY_COPY_BUDGET_MIB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0);
    let default = || {
        if std::env::var("TOFU_DEPLOYMENT_MODE").unwrap_or_default().trim().eq_ignore_ascii_case("distributed") {
            return 1048576;
        }
        let Ok(space) = platform::volume_space(data) else {
            return 65536;
        };
        let total_mib = space.total_bytes / (1024 * 1024);
        (total_mib / 2).clamp(4096, 512 * 1024)
    };
    override_value.unwrap_or_else(default).clamp(4096, 8 * 1024 * 1024)
}

pub(crate) fn prune(backups: &Path, preserve: &Path) -> OpResult<u64> {
    prune_with_retire(backups, preserve, &[])
}

pub(crate) fn prune_with_retire(backups: &Path, preserve: &Path, retire: &[String]) -> OpResult<u64> {
    let candidates: Vec<_> = inventory(backups)?.into_iter().filter(|a| a.valid).collect();
    if !candidates.iter().any(|a| a.path == preserve) {
        return Err(
            StorageError::new("database_integrity", "Backup retention requires a published recovery point").into()
        );
    }
    let mut removed = 0;
    for (index, artifact) in candidates.into_iter().enumerate() {
        if artifact.path == preserve
            || (index < retention()
                && !retire.iter().any(|name| artifact.path.file_name().is_some_and(|file| file == name.as_str())))
        {
            continue;
        }
        unlink(&artifact.path)?;
        unlink(&appended(&artifact.path, ".manifest.json"))?;
        removed += 1;
    }
    Ok(removed)
}

fn alive(value: &Value) -> bool {
    let pid = value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .or_else(|| value.as_f64().map(|v| v as i64))
        .unwrap_or(0);
    if pid < 1 || pid > i32::MAX as i64 {
        return false;
    }
    platform::pid_is_alive(pid as u32)
}

fn age(metadata: &fs::Metadata) -> f64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    now - platform::mtime_secs_f64(metadata)
}

pub(crate) fn reclaim(backups: &Path) -> OpResult<u64> {
    let ttl = setting("TOFU_STORAGE_SQLITE_BACKUP_TEMP_TTL_SECONDS", 3600, 1) as f64;
    let mut removed = 0;
    let mut protected = std::collections::HashSet::new();
    let paths: Vec<_> =
        fs::read_dir(backups).map_err(io)?.map(|e| e.map(|e| e.path()).map_err(io)).collect::<OpResult<_>>()?;
    for manifest in &paths {
        let name = manifest.file_name().unwrap_or_default().to_string_lossy();
        if !name.starts_with(".storage-sqlite-") || !name.contains(".tmp-") || !name.ends_with(".job.json") {
            continue;
        }
        let temporary = PathBuf::from(manifest.as_os_str().to_string_lossy().trim_end_matches(".job.json"));
        let Ok((payload, metadata)) = read_regular_manifest_bounded(manifest, MAX_MANIFEST_BYTES) else {
            protected.insert(temporary);
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&payload) else {
            protected.insert(temporary);
            continue;
        };
        if age(&metadata) <= ttl || alive(&value["pid"]) {
            protected.insert(temporary);
            continue;
        }
        for path in [&temporary, manifest] {
            if path.try_exists().map_err(io)? {
                unlink(path)?;
                removed += 1;
            }
        }
        unlink(&appended(manifest, ".lock"))?;
    }
    for temporary in paths {
        let name = temporary.file_name().unwrap_or_default().to_string_lossy();
        if !name.starts_with(".storage-sqlite-")
            || !name.contains(".tmp-")
            || name.ends_with(".job.json")
            || name.ends_with(".job.json.lock")
            || protected.contains(&temporary)
        {
            continue;
        }
        let manifest = appended(&temporary, ".job.json");
        let lock = super::ManifestLock::acquire(&manifest)?;
        match fs::symlink_metadata(&manifest) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        let Some(metadata) = regular(&temporary) else {
            continue;
        };
        if age(&metadata) > ttl {
            unlink(&temporary)?;
            removed += 1;
        }
        drop(lock);
        unlink(&appended(&manifest, ".lock"))?;
    }
    removed += reclaim_legacy(backups, ttl)?;
    Ok(removed)
}

fn legacy_temp_pattern() -> Option<&'static regex::Regex> {
    static PATTERN: OnceLock<Option<regex::Regex>> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(r"^\.tofu-\d{8}_\d{6}-(?P<pid>[1-9]\d*)-[0-9a-f]{8}\.sqlite3\.tmp-[0-9a-f]{32}$").ok()
        })
        .as_ref()
}

fn reclaim_legacy(backups: &Path, ttl: f64) -> OpResult<u64> {
    let directory =
        backups.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).join("db_snapshots");
    let Ok(entries) = fs::read_dir(&directory) else {
        return Ok(0);
    };
    let Some(pattern) = legacy_temp_pattern() else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in entries.take(256) {
        let path = entry.map_err(io)?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some(captures) = pattern.captures(&name) else {
            continue;
        };
        let Some(initial) = regular(&path) else {
            continue;
        };
        let Ok(initial_id) = platform::symlink_file_identity(&path) else {
            continue;
        };
        if age(&initial) <= ttl || alive(&json!(captures["pid"].to_string())) {
            continue;
        }
        let mut artifacts = Vec::new();
        let manifest = appended(&path, ".job.json");
        match read_regular_manifest_bounded(&manifest, MAX_MANIFEST_BYTES) {
            Ok((payload, metadata)) => {
                let Ok(value) = serde_json::from_slice::<Value>(&payload) else {
                    continue;
                };
                if age(&metadata) <= ttl || alive(&value["pid"]) {
                    continue;
                }
                artifacts.push(manifest);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        let mut unsafe_companion = false;
        for suffix in ["-journal", "-wal", "-shm"] {
            let companion = appended(&path, suffix);
            if fs::symlink_metadata(&companion).is_err() {
                continue;
            }
            if regular(&companion).is_none() {
                unsafe_companion = true;
                break;
            }
            artifacts.push(companion);
        }
        if unsafe_companion {
            continue;
        }
        let Some(current) = regular(&path) else {
            continue;
        };
        let Ok(current_id) = platform::symlink_file_identity(&path) else {
            continue;
        };
        if (initial_id, initial.len(), platform::mtime_secs_nanos(&initial))
            != (current_id, current.len(), platform::mtime_secs_nanos(&current))
        {
            continue;
        }
        artifacts.push(path);
        for artifact in artifacts {
            match fs::remove_file(artifact) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io(error)),
            }
        }
    }
    if removed > 0 {
        super::sync_directory(&directory)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_validation_is_bounded_and_strict() {
        let root = tempfile::tempdir().unwrap();
        let artifact = root.path().join("storage-sqlite-test.sqlite3");
        fs::write(&artifact, b"copy").unwrap();
        let manifest = appended(&artifact, ".manifest.json");
        let mut value = json!({"format":"tofu.storage-backup.v1","backend":"sqlite","artifact":"storage-sqlite-test.sqlite3","bytes":4,"integrity":"ok","sha256":"a".repeat(64)});
        super::super::write_json(&manifest, &value).unwrap();
        assert!(publication_valid(&artifact, 4));
        value["bytes"] = json!(4.0);
        super::super::write_json(&manifest, &value).unwrap();
        assert!(!publication_valid(&artifact, 4));
        fs::write(&manifest, vec![b' '; 16385]).unwrap();
        assert!(!publication_valid(&artifact, 4));
    }

    #[test]
    fn prune_refuses_unpublished_preserve() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            matches!(prune(root.path(), &root.path().join("absent")), Err(crate::error::Failure::Storage(e)) if e.code == "database_integrity")
        );
    }

    #[test]
    fn forced_rotation_never_retires_a_previous_point_before_new_publication() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("storage-sqlite-old.sqlite3");
        let new = root.path().join("storage-sqlite-new.sqlite3");
        fs::write(&old, b"old").unwrap();
        let publish = |path: &Path| {
            super::super::write_json(
                &appended(path, ".manifest.json"),
                &json!({
                    "format":"tofu.storage-backup.v1", "backend":"sqlite",
                    "artifact":path.file_name().unwrap().to_str().unwrap(),
                    "bytes":3, "integrity":"ok", "sha256":"a".repeat(64)
                }),
            )
            .unwrap();
        };
        publish(&old);
        let retired = vec![old.file_name().unwrap().to_str().unwrap().to_owned()];
        assert!(prune_with_retire(root.path(), &new, &retired).is_err());
        assert!(old.is_file());
        fs::write(&new, b"new").unwrap();
        publish(&new);
        assert_eq!(prune_with_retire(root.path(), &new, &retired).unwrap(), 1);
        assert!(new.is_file());
        assert!(!old.exists());
    }

    #[test]
    fn fastpath_capacity_records_peak_without_mutating_recovery_points() {
        let root = tempfile::tempdir().unwrap();
        let backups = root.path().join("backups");
        fs::create_dir(&backups).unwrap();
        let plan = capacity_fastpath(&backups, 0).unwrap();
        assert_eq!(plan["budget_rotation_required"], false);
        assert_eq!(plan["peak_projected_recovery_bytes"], 0);
        assert_eq!(plan["retire_verified_artifacts"], json!([]));
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 0);
    }

    #[test]
    fn rollback_names_are_exact() {
        assert!(rollback_name("tofu.db.pre-compact-20261118T120000Z"));
        assert!(!rollback_name("tofu.db.pre-compact-20261118T120000Z-wal"));
        assert!(!rollback_name("tofu.db.pre-compact-20261118X120000Z"));
    }

    fn mark_stale(path: &Path) {
        let times = fs::FileTimes::new().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1));
        fs::File::open(path).unwrap().set_times(times).unwrap();
    }

    fn padded_job_manifest(total_bytes: usize) -> Vec<u8> {
        let prefix = format!("{{\"pid\":{},\"p\":\"", i32::MAX);
        let suffix = "\"}";
        assert!(total_bytes >= prefix.len() + suffix.len());
        let mut bytes = Vec::with_capacity(total_bytes);
        bytes.extend_from_slice(prefix.as_bytes());
        bytes.resize(total_bytes - suffix.len(), b'a');
        bytes.extend_from_slice(suffix.as_bytes());
        assert_eq!(bytes.len(), total_bytes);
        bytes
    }

    #[cfg(unix)]
    fn create_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo").arg(path).status().unwrap();
        assert!(status.success(), "mkfifo failed: {status:?}");
    }

    #[cfg(unix)]
    fn run_without_hanging<F, T>(f: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("operation must not hang on FIFO")
    }

    #[test]
    fn publication_valid_rejects_unsafe_and_oversized_manifests() {
        let root = tempfile::tempdir().unwrap();
        let artifact = root.path().join("storage-sqlite-test.sqlite3");
        fs::write(&artifact, b"copy").unwrap();
        let manifest = appended(&artifact, ".manifest.json");
        let base = serde_json::to_vec(&json!({
            "format": "tofu.storage-backup.v1",
            "backend": "sqlite",
            "artifact": "storage-sqlite-test.sqlite3",
            "bytes": 4,
            "integrity": "ok",
            "sha256": "a".repeat(64)
        }))
        .unwrap();

        let mut exact = base.clone();
        exact.resize(16 * 1024, b' ');
        fs::write(&manifest, &exact).unwrap();
        assert!(publication_valid(&artifact, 4));

        let mut oversized = base.clone();
        oversized.resize(16 * 1024 + 1, b' ');
        fs::write(&manifest, &oversized).unwrap();
        assert!(!publication_valid(&artifact, 4));
        assert!(manifest.exists());
        fs::remove_file(&manifest).unwrap();

        fs::create_dir(&manifest).unwrap();
        assert!(!publication_valid(&artifact, 4));
        assert!(manifest.is_dir());
        fs::remove_dir(&manifest).unwrap();

        #[cfg(unix)]
        {
            let target = root.path().join("real-manifest.json");
            fs::write(&target, &base).unwrap();
            std::os::unix::fs::symlink(&target, &manifest).unwrap();
            assert!(!publication_valid(&artifact, 4));
            assert!(target.exists());
            fs::remove_file(&manifest).unwrap();

            std::os::unix::fs::symlink(root.path().join("missing.json"), &manifest).unwrap();
            assert!(!publication_valid(&artifact, 4));
            fs::remove_file(&manifest).unwrap();

            create_fifo(&manifest);
            let artifact_clone = artifact.clone();
            assert!(!run_without_hanging(move || publication_valid(&artifact_clone, 4)));
            assert!(fs::symlink_metadata(&manifest).is_ok());
        }
    }

    #[test]
    fn reclaim_rejects_unsafe_and_oversized_job_manifests_without_deleting() {
        assert!(!alive(&json!(i32::MAX)));
        let root = tempfile::tempdir().unwrap();
        let backups = root.path().join("backups");
        fs::create_dir(&backups).unwrap();

        let oversized_tmp = backups.join(".storage-sqlite-oversized.sqlite3.tmp-1");
        let oversized_manifest = appended(&oversized_tmp, ".job.json");
        fs::write(&oversized_tmp, b"partial").unwrap();
        fs::write(&oversized_manifest, padded_job_manifest(65_537)).unwrap();
        mark_stale(&oversized_tmp);
        mark_stale(&oversized_manifest);

        let dir_tmp = backups.join(".storage-sqlite-dir.sqlite3.tmp-2");
        let dir_manifest = appended(&dir_tmp, ".job.json");
        fs::write(&dir_tmp, b"partial").unwrap();
        mark_stale(&dir_tmp);
        fs::create_dir(&dir_manifest).unwrap();

        #[cfg(unix)]
        let (target, link_tmp, link_manifest, dangling_tmp, dangling_manifest, fifo_tmp, fifo_manifest) = {
            let target = root.path().join("outside.job.json");
            fs::write(&target, padded_job_manifest(128)).unwrap();
            mark_stale(&target);

            let link_tmp = backups.join(".storage-sqlite-link.sqlite3.tmp-3");
            let link_manifest = appended(&link_tmp, ".job.json");
            fs::write(&link_tmp, b"partial").unwrap();
            mark_stale(&link_tmp);
            std::os::unix::fs::symlink(&target, &link_manifest).unwrap();

            let dangling_tmp = backups.join(".storage-sqlite-dangling.sqlite3.tmp-4");
            let dangling_manifest = appended(&dangling_tmp, ".job.json");
            fs::write(&dangling_tmp, b"partial").unwrap();
            mark_stale(&dangling_tmp);
            std::os::unix::fs::symlink(root.path().join("absent.job.json"), &dangling_manifest).unwrap();

            let fifo_tmp = backups.join(".storage-sqlite-fifo.sqlite3.tmp-5");
            let fifo_manifest = appended(&fifo_tmp, ".job.json");
            fs::write(&fifo_tmp, b"partial").unwrap();
            mark_stale(&fifo_tmp);
            create_fifo(&fifo_manifest);

            (target, link_tmp, link_manifest, dangling_tmp, dangling_manifest, fifo_tmp, fifo_manifest)
        };

        #[cfg(unix)]
        let removed = {
            let backups_clone = backups.clone();
            run_without_hanging(move || reclaim(&backups_clone)).unwrap()
        };
        #[cfg(not(unix))]
        let removed = reclaim(&backups).unwrap();

        assert_eq!(removed, 0);
        assert!(oversized_tmp.exists());
        assert!(oversized_manifest.exists());
        assert!(dir_tmp.exists());
        assert!(dir_manifest.is_dir());
        #[cfg(unix)]
        {
            assert!(target.exists());
            assert!(link_tmp.exists());
            assert!(fs::symlink_metadata(&link_manifest).unwrap().file_type().is_symlink());
            assert!(dangling_tmp.exists());
            assert!(fs::symlink_metadata(&dangling_manifest).unwrap().file_type().is_symlink());
            assert!(fifo_tmp.exists());
            assert!(fs::symlink_metadata(&fifo_manifest).is_ok());
        }

        let exact_tmp = backups.join(".storage-sqlite-exact.sqlite3.tmp-6");
        let exact_manifest = appended(&exact_tmp, ".job.json");
        fs::write(&exact_tmp, b"partial").unwrap();
        fs::write(&exact_manifest, padded_job_manifest(65_536)).unwrap();
        mark_stale(&exact_tmp);
        mark_stale(&exact_manifest);
        assert_eq!(reclaim(&backups).unwrap(), 2);
        assert!(!exact_tmp.exists());
        assert!(!exact_manifest.exists());
    }

    #[test]
    fn reclaim_legacy_rejects_unsafe_and_oversized_job_manifests_without_deleting() {
        assert!(!alive(&json!(i32::MAX)));
        let root = tempfile::tempdir().unwrap();
        let backups = root.path().join("backups");
        let snapshots = root.path().join("db_snapshots");
        fs::create_dir_all(&backups).unwrap();
        fs::create_dir_all(&snapshots).unwrap();

        let legacy_name = |tail: &str| {
            format!(".tofu-20261118_120000-{}-abcdef12.sqlite3.tmp-0123456789abcdef0123456789abcd{tail}", i32::MAX)
        };

        let oversized_tmp = snapshots.join(legacy_name("01"));
        let oversized_manifest = appended(&oversized_tmp, ".job.json");
        fs::write(&oversized_tmp, b"partial").unwrap();
        fs::write(&oversized_manifest, padded_job_manifest(65_537)).unwrap();
        mark_stale(&oversized_tmp);
        mark_stale(&oversized_manifest);

        let dir_tmp = snapshots.join(legacy_name("02"));
        let dir_manifest = appended(&dir_tmp, ".job.json");
        fs::write(&dir_tmp, b"partial").unwrap();
        mark_stale(&dir_tmp);
        fs::create_dir(&dir_manifest).unwrap();

        #[cfg(unix)]
        let (target, link_tmp, link_manifest, dangling_tmp, dangling_manifest, fifo_tmp, fifo_manifest) = {
            let target = root.path().join("outside-legacy.job.json");
            fs::write(&target, padded_job_manifest(128)).unwrap();
            mark_stale(&target);

            let link_tmp = snapshots.join(legacy_name("03"));
            let link_manifest = appended(&link_tmp, ".job.json");
            fs::write(&link_tmp, b"partial").unwrap();
            mark_stale(&link_tmp);
            std::os::unix::fs::symlink(&target, &link_manifest).unwrap();

            let dangling_tmp = snapshots.join(legacy_name("04"));
            let dangling_manifest = appended(&dangling_tmp, ".job.json");
            fs::write(&dangling_tmp, b"partial").unwrap();
            mark_stale(&dangling_tmp);
            std::os::unix::fs::symlink(root.path().join("absent-legacy.job.json"), &dangling_manifest).unwrap();

            let fifo_tmp = snapshots.join(legacy_name("05"));
            let fifo_manifest = appended(&fifo_tmp, ".job.json");
            fs::write(&fifo_tmp, b"partial").unwrap();
            mark_stale(&fifo_tmp);
            create_fifo(&fifo_manifest);

            (target, link_tmp, link_manifest, dangling_tmp, dangling_manifest, fifo_tmp, fifo_manifest)
        };

        #[cfg(unix)]
        let removed = {
            let backups_clone = backups.clone();
            run_without_hanging(move || reclaim_legacy(&backups_clone, 3600.0)).unwrap()
        };
        #[cfg(not(unix))]
        let removed = reclaim_legacy(&backups, 3600.0).unwrap();

        assert_eq!(removed, 0);
        assert!(oversized_tmp.exists());
        assert!(oversized_manifest.exists());
        assert!(dir_tmp.exists());
        assert!(dir_manifest.is_dir());
        #[cfg(unix)]
        {
            assert!(target.exists());
            assert!(link_tmp.exists());
            assert!(fs::symlink_metadata(&link_manifest).unwrap().file_type().is_symlink());
            assert!(dangling_tmp.exists());
            assert!(fs::symlink_metadata(&dangling_manifest).unwrap().file_type().is_symlink());
            assert!(fifo_tmp.exists());
            assert!(fs::symlink_metadata(&fifo_manifest).is_ok());
        }

        let exact_tmp = snapshots.join(legacy_name("06"));
        let exact_manifest = appended(&exact_tmp, ".job.json");
        fs::write(&exact_tmp, b"partial").unwrap();
        fs::write(&exact_manifest, padded_job_manifest(65_536)).unwrap();
        mark_stale(&exact_tmp);
        mark_stale(&exact_manifest);
        assert_eq!(reclaim_legacy(&backups, 3600.0).unwrap(), 2);
        assert!(!exact_tmp.exists());
        assert!(!exact_manifest.exists());
    }

    #[test]
    fn read_regular_manifest_bounded_enforces_type_nofollow_and_limit() {
        assert_eq!(MAX_MANIFEST_BYTES, 65_536);
        assert!(legacy_temp_pattern().is_some());
        let root = tempfile::tempdir().unwrap();

        let missing = read_regular_manifest_bounded(&root.path().join("missing.json"), 16).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

        let regular_path = root.path().join("ok.json");
        fs::write(&regular_path, b"0123456789abcdef").unwrap();
        let (bytes, meta) = read_regular_manifest_bounded(&regular_path, 16).unwrap();
        assert_eq!(bytes, b"0123456789abcdef");
        assert_eq!(meta.len(), 16);

        let over = read_regular_manifest_bounded(&regular_path, 15).unwrap_err();
        assert_ne!(over.kind(), std::io::ErrorKind::NotFound);

        let dir = root.path().join("dir.json");
        fs::create_dir(&dir).unwrap();
        let dir_err = read_regular_manifest_bounded(&dir, 16).unwrap_err();
        assert_ne!(dir_err.kind(), std::io::ErrorKind::NotFound);

        #[cfg(unix)]
        {
            let link = root.path().join("link.json");
            std::os::unix::fs::symlink(&regular_path, &link).unwrap();
            let link_err = read_regular_manifest_bounded(&link, 16).unwrap_err();
            assert_ne!(link_err.kind(), std::io::ErrorKind::NotFound);

            let dangling = root.path().join("dangling.json");
            std::os::unix::fs::symlink(root.path().join("absent.json"), &dangling).unwrap();
            let dangling_err = read_regular_manifest_bounded(&dangling, 16).unwrap_err();
            assert_ne!(dangling_err.kind(), std::io::ErrorKind::NotFound);

            let fifo = root.path().join("fifo.json");
            create_fifo(&fifo);
            let fifo_err = run_without_hanging(move || read_regular_manifest_bounded(&fifo, 16)).unwrap_err();
            assert_ne!(fifo_err.kind(), std::io::ErrorKind::NotFound);
        }
    }
}
