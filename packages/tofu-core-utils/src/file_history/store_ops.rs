//! Filesystem store operations, backup staging, version/orphan GC, snapshot
//! record construction, rewind/restore planning, and external-edit scanning.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::file_history::paths::{
    backup_blob_path, backups_dir, hash_rel_path, readme_path, store_dir,
};

const GITIGNORE_CONTENT: &str = "\
# Tofu file-history is local undo state, never project source.
*
!.gitignore
";

const README_CONTENT: &str = "\
Tofu file-history store.  Tracks per-file copy backups
so file edits made by the assistant can be undone or
redone round-by-round.  Safe to delete — you will lose
the in-session undo history but your project files are
unaffected.
";

fn now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(unix)]
fn metadata_mtime_f64(meta: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime() as f64 + (meta.mtime_nsec() as f64) / 1e9
}

#[cfg(not(unix))]
fn metadata_mtime_f64(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

pub fn highest_version(entry: Option<&Map<String, Value>>) -> i64 {
    let Some(e) = entry else {
        return 0;
    };
    let latest = e.get("latest_version").and_then(Value::as_i64).unwrap_or(0);
    let highest = e
        .get("highest_version")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    latest.max(highest)
}

/// Idempotent bootstrap of `<base_path>/.tofu/file-history/`.
///
/// Fails with `FileNotFoundError` when `base_path` does not exist so a retired
/// task checkout is never resurrected.
pub fn ensure_store(base_path: &str) -> CoreUtilsResult<String> {
    let root = Path::new(base_path);
    if !root.is_dir() {
        return Err(CoreUtilsError::file_not_found(format!(
            "No such file or directory: {base_path}"
        )));
    }
    let sd = store_dir(base_path);
    let tofu_dir = root.join(".tofu");
    let bdir = backups_dir(base_path);
    for dir in [&tofu_dir, &sd, &bdir] {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(CoreUtilsError::file_not_found(format!(
                    "No such file or directory: {}",
                    dir.display()
                )));
            }
            Err(e) => {
                return Err(CoreUtilsError::os_error(format!(
                    "mkdir {} failed: {e}",
                    dir.display()
                )));
            }
        }
    }

    let ignore = sd.join(".gitignore");
    if !ignore.exists() {
        let _ = fs::write(&ignore, GITIGNORE_CONTENT);
    }
    let readme = readme_path(base_path);
    if !readme.exists() {
        let _ = fs::write(&readme, README_CONTENT);
    }
    Ok(sd.to_string_lossy().into_owned())
}

fn atomic_write_bytes(dst: &Path, data: &[u8]) -> io::Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "destination has no parent"))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".fh-{}.tmp", Uuid::new_v4().simple()));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(data)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn atomic_copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "destination has no parent"))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".fh-blob-{}.tmp", Uuid::new_v4().simple()));
    let copy_res = (|| -> io::Result<()> {
        let mut reader = File::open(src)?;
        let mut writer = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        io::copy(&mut reader, &mut writer)?;
        writer.flush()?;
        writer.sync_all()?;
        Ok(())
    })();
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn first_seen_value(entry: Option<&Map<String, Value>>) -> Value {
    if let Some(existing) = entry.and_then(|e| e.get("first_seen")) {
        let truthy = match existing {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            Value::String(s) => !s.is_empty(),
            _ => true,
        };
        if truthy {
            return existing.clone();
        }
    }
    Value::from(now_secs_f64())
}

/// Stage a backup of `rel_path` from on-disk bytes.
pub fn stage_from_disk(
    base_path: &str,
    rel_path: &str,
    tracked: &Map<String, Value>,
    task_id: Option<&str>,
    max_backup_bytes: u64,
    max_versions_per_file: i64,
) -> Value {
    let abs_p = Path::new(base_path).join(rel_path);
    let entry = tracked.get(rel_path).and_then(Value::as_object);
    let latest = entry
        .and_then(|e| e.get("latest_version"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let is_deleted = entry
        .and_then(|e| e.get("deleted"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_too_large = entry
        .and_then(|e| e.get("too_large"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let task_str = task_id.unwrap_or("");

    let Ok(meta) = fs::metadata(&abs_p) else {
        if is_deleted {
            return json!({"version": null, "updated": false});
        }
        if latest == 0 {
            let new_entry = json!({
                "latest_version": 0,
                "deleted": true,
                "mtime": 0,
                "size": 0,
                "first_seen": now_secs_f64(),
                "last_writer_task_id": task_str,
            });
            return json!({
                "version": 0,
                "updated": true,
                "entry": new_entry,
                "blobPath": null,
                "gcNeeded": false,
            });
        }
        let new_v = highest_version(entry) + 1;
        let mut new_entry = entry.cloned().unwrap_or_default();
        new_entry.insert("latest_version".to_owned(), Value::from(new_v));
        new_entry.insert("deleted".to_owned(), Value::Bool(true));
        new_entry.insert("mtime".to_owned(), Value::from(0));
        new_entry.insert("size".to_owned(), Value::from(0));
        new_entry.insert(
            "last_writer_task_id".to_owned(),
            Value::String(task_str.to_owned()),
        );
        return json!({
            "version": new_v,
            "updated": true,
            "entry": Value::Object(new_entry),
            "blobPath": null,
            "gcNeeded": false,
        });
    };

    let size = meta.len();
    let mtime = metadata_mtime_f64(&meta);

    if size > max_backup_bytes {
        let new_v = highest_version(entry) + 1;
        let mut new_entry = entry.cloned().unwrap_or_default();
        new_entry.insert("latest_version".to_owned(), Value::from(new_v));
        new_entry.insert("deleted".to_owned(), Value::Bool(false));
        new_entry.insert("mtime".to_owned(), Value::from(mtime));
        new_entry.insert("size".to_owned(), Value::from(size));
        new_entry.insert("too_large".to_owned(), Value::Bool(true));
        new_entry.insert(
            "last_writer_task_id".to_owned(),
            Value::String(task_str.to_owned()),
        );
        return json!({
            "version": new_v,
            "updated": true,
            "entry": Value::Object(new_entry),
            "blobPath": null,
            "tooLarge": true,
            "size": size,
            "gcNeeded": false,
        });
    }

    let entry_size = entry.and_then(|e| e.get("size")).and_then(Value::as_u64);
    let entry_mtime = entry
        .and_then(|e| e.get("mtime"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if latest > 0
        && !is_deleted
        && !is_too_large
        && entry_size == Some(size)
        && (entry_mtime - mtime).abs() < 1e-3
    {
        return json!({"version": null, "updated": false});
    }

    let new_v = highest_version(entry) + 1;
    let dst = backup_blob_path(base_path, rel_path, new_v);
    if let Err(err) = atomic_copy_file(&abs_p, &dst) {
        return json!({
            "version": null,
            "updated": false,
            "copyFailed": true,
            "error": err.to_string(),
        });
    }

    let mut new_entry = entry.cloned().unwrap_or_default();
    new_entry.insert("latest_version".to_owned(), Value::from(new_v));
    new_entry.insert("deleted".to_owned(), Value::Bool(false));
    new_entry.insert("mtime".to_owned(), Value::from(mtime));
    new_entry.insert("size".to_owned(), Value::from(size));
    new_entry.insert("first_seen".to_owned(), first_seen_value(entry));
    new_entry.insert(
        "last_writer_task_id".to_owned(),
        Value::String(task_str.to_owned()),
    );
    let gc_needed = new_v - (max_versions_per_file - 1) > 1;
    json!({
        "version": new_v,
        "updated": true,
        "entry": Value::Object(new_entry),
        "blobPath": dst.to_string_lossy(),
        "gcNeeded": gc_needed,
    })
}

/// Stage a backup blob from caller-supplied base64-encoded bytes.
#[allow(clippy::too_many_arguments)]
pub fn stage_explicit(
    base_path: &str,
    rel_path: &str,
    content_b64: &str,
    tracked: &Map<String, Value>,
    task_id: Option<&str>,
    max_backup_bytes: u64,
    max_versions_per_file: i64,
) -> CoreUtilsResult<Value> {
    let data = BASE64_STANDARD.decode(content_b64).map_err(|e| {
        CoreUtilsError::value_error(format!("invalid base64 explicit content: {e}"))
    })?;
    if data.len() as u64 > max_backup_bytes {
        return Ok(json!({
            "version": null,
            "updated": false,
            "tooLarge": true,
            "size": data.len(),
        }));
    }
    let entry = tracked.get(rel_path).and_then(Value::as_object);
    let new_v = highest_version(entry) + 1;
    let dst = backup_blob_path(base_path, rel_path, new_v);
    if let Err(err) = atomic_write_bytes(&dst, &data) {
        return Ok(json!({
            "version": null,
            "updated": false,
            "writeFailed": true,
            "error": err.to_string(),
        }));
    }
    let task_str = task_id.unwrap_or("");
    let mut new_entry = entry.cloned().unwrap_or_default();
    new_entry.insert("latest_version".to_owned(), Value::from(new_v));
    new_entry.insert("deleted".to_owned(), Value::Bool(false));
    new_entry.insert("mtime".to_owned(), Value::from(0));
    new_entry.insert("size".to_owned(), Value::from(data.len() as u64));
    new_entry.insert("first_seen".to_owned(), first_seen_value(entry));
    new_entry.insert(
        "last_writer_task_id".to_owned(),
        Value::String(task_str.to_owned()),
    );
    let gc_needed = new_v - (max_versions_per_file - 1) > 1;
    Ok(json!({
        "version": new_v,
        "updated": true,
        "entry": Value::Object(new_entry),
        "blobPath": dst.to_string_lossy(),
        "gcNeeded": gc_needed,
    }))
}

/// Delete oldest unreferenced backup blobs beyond `max_versions_per_file`,
/// always preserving v1 and every version pinned by a snapshot.
pub fn gc_old_versions(
    base_path: &str,
    rel_path: &str,
    latest: i64,
    max_versions_per_file: i64,
    referenced: &HashSet<i64>,
) -> usize {
    let keep_above = latest - (max_versions_per_file - 1);
    if keep_above <= 1 {
        return 0;
    }
    let h = hash_rel_path(rel_path);
    let bucket = backups_dir(base_path).join(&h[..2]);
    let Ok(entries) = fs::read_dir(&bucket) else {
        return 0;
    };
    let prefix = format!("{h}@v");
    let mut removed = 0usize;
    for dir_entry in entries.flatten() {
        let name = dir_entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(v_str) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(v) = v_str.parse::<i64>() else {
            continue;
        };
        if v == 1 || v >= keep_above || referenced.contains(&v) {
            continue;
        }
        if fs::remove_file(dir_entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Delete backup blobs not pinned by any surviving snapshot, v1, or tracked latest.
pub fn gc_orphan_blobs(
    base_path: &str,
    referenced_versions: &BTreeMap<String, BTreeSet<i64>>,
    tracked: &Map<String, Value>,
) -> usize {
    let bdir = backups_dir(base_path);
    let Ok(buckets) = fs::read_dir(&bdir) else {
        return 0;
    };
    let mut keep_by_hash: HashMap<String, HashSet<i64>> = HashMap::new();
    for (rel, versions) in referenced_versions {
        let set = keep_by_hash.entry(hash_rel_path(rel)).or_default();
        set.extend(versions.iter().copied());
    }
    for (rel, info) in tracked {
        let lv = info
            .as_object()
            .and_then(|o| o.get("latest_version"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if lv > 0 {
            keep_by_hash
                .entry(hash_rel_path(rel))
                .or_default()
                .insert(lv);
        }
    }

    let mut removed = 0usize;
    for bucket_entry in buckets.flatten() {
        let bucket_path = bucket_entry.path();
        if !bucket_path.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&bucket_path) else {
            continue;
        };
        for file_entry in files.flatten() {
            let name = file_entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some((h, vstr)) = name_str.rsplit_once("@v") else {
                continue;
            };
            let Ok(v) = vstr.parse::<i64>() else {
                continue;
            };
            if v == 1 {
                continue;
            }
            if keep_by_hash.get(h).is_some_and(|set| set.contains(&v)) {
                continue;
            }
            if fs::remove_file(file_entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Construct a new snapshot record from `tracked`, or return `None` if nothing
/// is tracked and `external` is false.
#[allow(clippy::too_many_arguments)]
pub fn build_snapshot_record(
    tracked: &Map<String, Value>,
    task_id: Option<&str>,
    conv_id: Option<&str>,
    message_id: Option<&str>,
    tool_names: Vec<Value>,
    summary: Option<&str>,
    external: bool,
    redo_of: Option<&str>,
) -> Option<Value> {
    let mut files = Map::new();
    for (rel, info) in tracked {
        let info_obj = info.as_object();
        let v = info_obj
            .and_then(|o| o.get("latest_version"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let deleted = info_obj
            .and_then(|o| o.get("deleted"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if v > 0 || deleted {
            files.insert(rel.clone(), Value::from(if deleted { 0 } else { v }));
        }
    }
    if files.is_empty() && !external {
        return None;
    }
    let snap_id = Uuid::new_v4().simple().to_string();
    let clean_summary = summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    Some(json!({
        "id": snap_id,
        "taskId": task_id,
        "convId": conv_id,
        "messageId": message_id,
        "tools": tool_names,
        "summary": clean_summary,
        "when": now_secs_f64(),
        "files": Value::Object(files),
        "external": external,
        "redoOf": redo_of,
    }))
}

/// Plan per-file versions to restore for `rewind_to`.
pub fn plan_rewind(target: &Value, prior: Option<&Value>) -> Value {
    let target_files = target.get("files").and_then(Value::as_object);
    let prior_files = prior
        .and_then(|p| p.get("files"))
        .and_then(Value::as_object);
    let mut entries = Vec::new();
    if let Some(tf) = target_files {
        for rel in tf.keys() {
            let prev_v = prior_files
                .and_then(|pf| pf.get(rel))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            entries.push(json!({"path": rel, "version": prev_v}));
        }
    }
    json!({
        "hadPriorSnapshot": prior.is_some(),
        "entries": entries,
    })
}

/// Plan round-scoped per-file versions to re-apply for `restore_from`.
pub fn plan_restore(target: &Value, prior: Option<&Value>) -> Value {
    let target_files = target.get("files").and_then(Value::as_object);
    let prior_files = prior
        .and_then(|p| p.get("files"))
        .and_then(Value::as_object);
    let mut entries = Vec::new();
    if let Some(tf) = target_files {
        for (rel, v) in tf {
            if prior_files.is_some_and(|pf| pf.get(rel) == Some(v)) {
                continue;
            }
            let v_int = v.as_i64().unwrap_or(0);
            entries.push(json!({"path": rel, "version": v_int}));
        }
    }
    json!({"entries": entries})
}

/// Scan tracked files on disk for external-edit candidates.
pub fn scan_external_edits(
    base_path: &str,
    tracked: &Map<String, Value>,
    known_task_ids: &HashSet<String>,
) -> Value {
    let mut missing_drift: Vec<Value> = Vec::new();
    let mut missing_sibling: Vec<Value> = Vec::new();
    let mut stat_drifted: Vec<Value> = Vec::new();

    for (rel, info) in tracked {
        let Some(info_obj) = info.as_object() else {
            continue;
        };
        if info_obj
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let abs_p = Path::new(base_path).join(rel);
        let writer = info_obj
            .get("last_writer_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let attributed = !writer.is_empty() && known_task_ids.contains(writer);

        match fs::metadata(&abs_p) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if attributed {
                    missing_sibling.push(json!({"path": rel, "taskId": writer}));
                } else {
                    missing_drift.push(Value::String(rel.clone()));
                }
            }
            Err(_) => continue,
            Ok(meta) => {
                let size = meta.len();
                let mtime = metadata_mtime_f64(&meta);
                let info_size = info_obj.get("size").and_then(Value::as_u64);
                let info_mtime = info_obj.get("mtime").and_then(Value::as_f64).unwrap_or(0.0);
                if info_size != Some(size) || (mtime - info_mtime).abs() > 1e-3 {
                    stat_drifted.push(json!({
                        "path": rel,
                        "absPath": abs_p.to_string_lossy(),
                        "size": size,
                        "mtime": mtime,
                        "writer": writer,
                        "attributed": attributed,
                    }));
                }
            }
        }
    }

    json!({
        "missingDrift": missing_drift,
        "missingSibling": missing_sibling,
        "statDrifted": stat_drifted,
    })
}

/// Content guard: true iff `abs_p`'s current bytes equal the last backup blob.
pub fn disk_matches_last_backup(
    base_path: &str,
    rel_path: &str,
    info: &Map<String, Value>,
    abs_p: &str,
) -> bool {
    let v = info
        .get("latest_version")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let too_large = info
        .get("too_large")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let deleted = info
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if v <= 0 || too_large || deleted {
        return false;
    }
    let Ok(blob) = fs::read(backup_blob_path(base_path, rel_path, v)) else {
        return false;
    };
    let Ok(disk) = fs::read(abs_p) else {
        return false;
    };
    disk == blob
}

/// Patch stale `size`/`mtime` in a freshly loaded tracked index for
/// byte-identical files without touching version or `last_writer_task_id`.
pub fn reconcile_tracked_stats(
    fresh: &Map<String, Value>,
    reconcile: &Map<String, Value>,
) -> Value {
    let mut updated = fresh.clone();
    let mut changed = false;
    for (rel, stat_val) in reconcile {
        let Some(stat_obj) = stat_val.as_object() else {
            continue;
        };
        let Some(size) = stat_obj.get("size").and_then(Value::as_u64) else {
            continue;
        };
        let Some(mtime) = stat_obj.get("mtime").and_then(Value::as_f64) else {
            continue;
        };
        let Some(entry) = updated.get_mut(rel).and_then(Value::as_object_mut) else {
            continue;
        };
        if entry
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let cur_size = entry.get("size").and_then(Value::as_u64);
        let cur_mtime = entry.get("mtime").and_then(Value::as_f64).unwrap_or(0.0);
        if cur_size != Some(size) || (cur_mtime - mtime).abs() > 1e-3 {
            entry.insert("size".to_owned(), Value::from(size));
            entry.insert("mtime".to_owned(), Value::from(mtime));
            changed = true;
        }
    }
    json!({
        "changed": changed,
        "tracked": Value::Object(updated),
    })
}
