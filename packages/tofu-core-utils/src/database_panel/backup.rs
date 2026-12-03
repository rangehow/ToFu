//! Pure-Rust backup target preparation, durable mirroring, ledger pruning, and receipt logic.

use std::fs::{self, File};
use std::path::{Component, Path};

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::util::{
    backup_error, create_dir_private_all, expand_tilde, fsync_dir_best_effort, json_as_i64,
    json_str_or_empty, json_truthy, opt_f64, opt_str, truncate_prefix_chars,
    write_json_atomic_private,
};

const DEFAULT_LEDGER_NAME: &str = "tofu-panel-backups.json";
const DEFAULT_KEEP_COPIES: usize = 2;
const MIN_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

fn is_safe_single_filename(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn copy_durable_inner(source: &Path, target_dir: &Path) -> CoreUtilsResult<String> {
    let file_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CoreUtilsError::os_error("source backup path has no filename"))?;
    let target = target_dir.join(file_name);
    let temporary = target_dir.join(format!("{file_name}.tmp-copy"));

    fs::copy(source, &temporary).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    let handle = File::open(&temporary).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    handle
        .sync_all()
        .map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    drop(handle);
    fs::rename(&temporary, &target).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    Ok(target.to_string_lossy().into_owned())
}

fn load_ledger_inner(target_dir: &Path, ledger_name: &str) -> Vec<Value> {
    let path = target_dir.join(ledger_name);
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn prune_ledger_inner(
    target_dir: &Path,
    ledger: &[Value],
    keep_copies: usize,
    ledger_name: &str,
) -> CoreUtilsResult<()> {
    let split_idx = ledger.len().saturating_sub(keep_copies);
    let excess = &ledger[..split_idx];
    let keep = &ledger[split_idx..];

    for entry in excess {
        if let Some(files) = entry.get("files").and_then(Value::as_array) {
            for item in files {
                let Some(name) = item.as_str() else {
                    continue;
                };
                if !is_safe_single_filename(name) {
                    continue;
                }
                let candidate = target_dir.join(name);
                if fs::symlink_metadata(&candidate).is_ok_and(|m| !m.file_type().is_symlink()) {
                    let _ = fs::remove_file(&candidate);
                }
            }
        }
    }

    write_json_atomic_private(&target_dir.join(ledger_name), &Value::Array(keep.to_vec()))
        .map_err(|e| CoreUtilsError::os_error(e.to_string()))
}

/// Best-effort directory `fsync`.
pub(crate) fn op_fsync_dir(payload: &Value) -> CoreUtilsResult<Value> {
    if let Some(path) = opt_str(payload, "path") {
        fsync_dir_best_effort(Path::new(path));
    }
    Ok(Value::Null)
}

/// Durable file copy into `target_dir` (`<name>.tmp-copy` -> fsync -> atomic rename).
pub(crate) fn op_copy_durable(payload: &Value) -> CoreUtilsResult<Value> {
    let source = opt_str(payload, "source").unwrap_or("");
    let target_dir = opt_str(payload, "target_dir").unwrap_or("");
    let target = copy_durable_inner(Path::new(source), Path::new(target_dir))?;
    Ok(Value::String(target))
}

/// Read the local backup ledger JSON array from `target_dir`.
pub(crate) fn op_load_ledger(payload: &Value) -> CoreUtilsResult<Value> {
    let target_dir = opt_str(payload, "target_dir").unwrap_or("");
    let ledger_name = opt_str(payload, "ledger_name").unwrap_or(DEFAULT_LEDGER_NAME);
    Ok(Value::Array(load_ledger_inner(
        Path::new(target_dir),
        ledger_name,
    )))
}

/// Prune excess ledger files safely (never following symlinks or escaping `target_dir`).
pub(crate) fn op_prune_ledger(payload: &Value) -> CoreUtilsResult<Value> {
    let target_dir = opt_str(payload, "target_dir").unwrap_or("");
    let ledger_name = opt_str(payload, "ledger_name").unwrap_or(DEFAULT_LEDGER_NAME);
    let keep_copies = payload
        .get("keep_copies")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_KEEP_COPIES, |n| n as usize);
    let empty = Vec::new();
    let ledger = payload
        .get("ledger")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    prune_ledger_inner(Path::new(target_dir), ledger, keep_copies, ledger_name)?;
    Ok(Value::Null)
}

/// Resolve, validate, and privately create the target backup directory.
pub(crate) fn op_prepare_target(payload: &Value) -> CoreUtilsResult<Value> {
    let explicit = opt_str(payload, "directory").unwrap_or("").trim();
    let pref_dir = payload
        .get("preferences")
        .and_then(|p| p.get("backup"))
        .and_then(|b| b.get("directory"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_raw = if !explicit.is_empty() {
        explicit
    } else {
        pref_dir
    };
    if target_raw.is_empty() {
        return Err(backup_error(
            "no_directory",
            "no backup directory configured",
        ));
    }

    let target_dir = expand_tilde(target_raw, opt_str(payload, "home_dir"));
    if !target_dir.is_absolute() {
        return Err(backup_error(
            "invalid_directory",
            "backup directory must be absolute",
        ));
    }
    if let Err(err) = create_dir_private_all(&target_dir) {
        return Err(backup_error(
            "invalid_directory",
            format!("cannot create backup directory: {err}"),
        ));
    }
    Ok(Value::String(target_dir.to_string_lossy().into_owned()))
}

/// Validate the `system.backup` authority summary and extract raw artifact/manifest fields.
pub(crate) fn op_validate_summary(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(summary) = payload.get("summary").and_then(Value::as_object) else {
        return Err(backup_error("snapshot_failed", "authority backup failed"));
    };
    if summary.get("ok") != Some(&Value::Bool(true)) {
        let raw_err = json_str_or_empty(summary.get("error"));
        let msg = if raw_err.is_empty() {
            "authority backup failed".to_owned()
        } else {
            truncate_prefix_chars(&raw_err, 300)
        };
        return Err(backup_error("snapshot_failed", msg));
    }
    let backup_raw = json_str_or_empty(summary.get("backup"));
    let manifest_raw = json_str_or_empty(summary.get("manifest"));
    let size = json_as_i64(summary.get("bytes")).unwrap_or(0);
    Ok(json!({
        "backup_raw": backup_raw,
        "manifest_raw": manifest_raw,
        "size": size,
    }))
}

/// Validate resolved artifact/manifest paths; either return a directory mirror plan or
/// complete a file-based durable mirror + ledger update.
pub(crate) fn op_mirror_or_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let empty = Map::new();
    let summary = payload
        .get("summary")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let artifact = Path::new(opt_str(payload, "artifact_path").unwrap_or(""));
    let manifest = Path::new(opt_str(payload, "manifest_path").unwrap_or(""));
    let target_dir_str = opt_str(payload, "target_dir").unwrap_or("");
    let target_dir = Path::new(target_dir_str);
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let size = json_as_i64(summary.get("bytes")).unwrap_or(0);
    let keep_copies = payload
        .get("keep_copies")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_KEEP_COPIES, |n| n as usize);
    let ledger_name = opt_str(payload, "ledger_name").unwrap_or(DEFAULT_LEDGER_NAME);

    let is_dir = summary.get("artifact_kind").and_then(Value::as_str) == Some("directory")
        || artifact.is_dir();

    if is_dir {
        if !artifact.is_dir() || !manifest.is_file() {
            return Err(backup_error(
                "snapshot_failed",
                "authority backup returned missing files",
            ));
        }
        let dest_name = format!("tofudb-backup-{}", now as i64);
        let destination = target_dir.join(&dest_name);
        return Ok(json!({
            "kind": "directory",
            "destination": destination.to_string_lossy(),
            "destination_name": dest_name,
            "size": size,
        }));
    }

    if !artifact.is_file() || !manifest.is_file() {
        return Err(backup_error(
            "snapshot_failed",
            "authority backup returned missing files",
        ));
    }

    let art_len = fs::metadata(artifact)
        .map_err(|e| CoreUtilsError::os_error(e.to_string()))?
        .len();
    let man_len = fs::metadata(manifest)
        .map_err(|e| CoreUtilsError::os_error(e.to_string()))?
        .len();
    let needed = art_len.saturating_add(man_len);
    let free_bytes = payload
        .get("free_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    if free_bytes < needed.saturating_add(MIN_HEADROOM_BYTES) {
        return Err(backup_error(
            "insufficient_space",
            format!("backup target has {free_bytes} bytes free, needs {needed}"),
        ));
    }

    let copied_art = copy_durable_inner(artifact, target_dir)?;
    let copied_man = copy_durable_inner(manifest, target_dir)?;
    let art_name = Path::new(&copied_art)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();
    let man_name = Path::new(&copied_man)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();
    let copied = vec![art_name, man_name];

    fsync_dir_best_effort(target_dir);
    let mut ledger = load_ledger_inner(target_dir, ledger_name);
    ledger.push(json!({
        "at": now,
        "bytes": size,
        "files": copied,
    }));
    prune_ledger_inner(target_dir, &ledger, keep_copies, ledger_name)?;

    Ok(json!({
        "kind": "file",
        "result": {
            "ok": true,
            "at": now,
            "bytes": size,
            "directory": target_dir_str,
            "files": copied,
            "error": "",
        }
    }))
}

/// Finalize a mirrored native directory backup (fsync, ledger update + prune, receipt assembly).
pub(crate) fn op_finalize_directory(payload: &Value) -> CoreUtilsResult<Value> {
    let empty = Map::new();
    let summary = payload
        .get("summary")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let target_dir_str = opt_str(payload, "target_dir").unwrap_or("");
    let target_dir = Path::new(target_dir_str);
    let destination_str = opt_str(payload, "destination").unwrap_or("");
    let destination = Path::new(destination_str);
    let dest_name = opt_str(payload, "destination_name").unwrap_or("");
    let size = json_as_i64(payload.get("size")).unwrap_or(0);
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let keep_copies = payload
        .get("keep_copies")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_KEEP_COPIES, |n| n as usize);
    let ledger_name = opt_str(payload, "ledger_name").unwrap_or(DEFAULT_LEDGER_NAME);

    fsync_dir_best_effort(&destination.join("snapshots"));
    fsync_dir_best_effort(destination);
    fsync_dir_best_effort(target_dir);

    let mut ledger = load_ledger_inner(target_dir, ledger_name);
    ledger.push(json!({
        "at": now,
        "bytes": size,
        "files": [dest_name],
    }));
    prune_ledger_inner(target_dir, &ledger, keep_copies, ledger_name)?;

    let backend = if json_truthy(summary.get("backend")) {
        summary
            .get("backend")
            .cloned()
            .unwrap_or_else(|| json!("tofudb"))
    } else {
        json!("tofudb")
    };
    let sha256 = summary.get("sha256").cloned().unwrap_or(Value::Null);

    Ok(json!({
        "ok": true,
        "at": now,
        "backend": backend,
        "bytes": size,
        "files": [dest_name],
        "target": target_dir_str,
        "directory": target_dir_str,
        "error": "",
        "sha256": sha256,
    }))
}

/// Format bounded failure receipt for `config_store.record_last_backup` and error re-raise.
pub(crate) fn op_failure_receipt(payload: &Value) -> CoreUtilsResult<Value> {
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let directory = opt_str(payload, "directory").unwrap_or("");
    let is_backup_error = payload
        .get("is_backup_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exc_type = opt_str(payload, "exc_type").unwrap_or("Exception");
    let code = opt_str(payload, "code").unwrap_or("backup_failed");
    let message = opt_str(payload, "message").unwrap_or("");

    let (record_error, raised_message) = if is_backup_error {
        (format!("{code}: {message}"), message.to_owned())
    } else {
        (
            format!("{exc_type}: {}", truncate_prefix_chars(message, 200)),
            format!("{exc_type}: {}", truncate_prefix_chars(message, 300)),
        )
    };

    Ok(json!({
        "receipt": {
            "ok": false,
            "at": now,
            "bytes": 0,
            "directory": directory,
            "error": record_error,
        },
        "raised_code": if is_backup_error { code } else { "backup_failed" },
        "raised_message": raised_message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-dbp-backup-test-{label}-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_prepare_target_validation_and_creation() {
        let err = op_prepare_target(&json!({
            "directory": "",
            "preferences": {"backup": {"directory": ""}}
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("no_directory"));

        let err = op_prepare_target(&json!({
            "directory": "relative/path",
            "preferences": {}
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("invalid_directory"));

        let root = temp_dir("prepare");
        let target = root.join("nested/backups");
        let created = op_prepare_target(&json!({
            "directory": target.to_string_lossy(),
            "preferences": {}
        }))
        .unwrap();
        assert_eq!(created.as_str().unwrap(), target.to_string_lossy());
        assert!(target.is_dir());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn test_file_mirror_and_ledger_pruning() {
        let root = temp_dir("file-mirror");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        let art1 = src.join("b1.sqlite");
        let man1 = src.join("b1.manifest");
        fs::write(&art1, b"sqlite-data-1").unwrap();
        fs::write(&man1, b"manifest-1").unwrap();

        let out = op_mirror_or_plan(&json!({
            "summary": {"ok": true, "bytes": 13},
            "artifact_path": art1.to_string_lossy(),
            "manifest_path": man1.to_string_lossy(),
            "target_dir": dst.to_string_lossy(),
            "free_bytes": 1_000_000_000u64,
            "now": 100.0,
            "keep_copies": 1
        }))
        .unwrap();
        assert_eq!(out["kind"], json!("file"));
        assert!(dst.join("b1.sqlite").is_file());

        let art2 = src.join("b2.sqlite");
        let man2 = src.join("b2.manifest");
        fs::write(&art2, b"sqlite-data-2").unwrap();
        fs::write(&man2, b"manifest-2").unwrap();

        let out2 = op_mirror_or_plan(&json!({
            "summary": {"ok": true, "bytes": 13},
            "artifact_path": art2.to_string_lossy(),
            "manifest_path": man2.to_string_lossy(),
            "target_dir": dst.to_string_lossy(),
            "free_bytes": 1_000_000_000u64,
            "now": 200.0,
            "keep_copies": 1
        }))
        .unwrap();
        assert_eq!(out2["kind"], json!("file"));
        assert!(!dst.join("b1.sqlite").exists());
        assert!(dst.join("b2.sqlite").is_file());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn test_insufficient_space_rejected() {
        let root = temp_dir("space");
        let art = root.join("a.db");
        let man = root.join("a.man");
        fs::write(&art, b"abc").unwrap();
        fs::write(&man, b"def").unwrap();
        let err = op_mirror_or_plan(&json!({
            "summary": {"ok": true, "bytes": 3},
            "artifact_path": art.to_string_lossy(),
            "manifest_path": man.to_string_lossy(),
            "target_dir": root.to_string_lossy(),
            "free_bytes": 1024u64,
            "now": 10.0
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("insufficient_space"));
        let _ = fs::remove_dir_all(root);
    }
}
