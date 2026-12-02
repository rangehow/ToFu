//! Pure-Rust filesystem, manifest, integrity, copy, and retention engine for
//! `lib/project_mod/content_shadow.py`.
//!
//! Zero `unsafe`, zero new crates. Uses `O_NOFOLLOW | O_NONBLOCK` via
//! `OpenOptionsExt::custom_flags` to match FIFO/symlink fail-closed safety.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{ProjectError, ProjectResult};
use crate::landing_core::{cs_entry_bytes, cs_relative, cs_validate_manifest};

// Linux O_NOFOLLOW | O_NONBLOCK values (identical across x86_64/aarch64 Linux;
// wait: on aarch64 O_NOFOLLOW is 0o100000 and on x86_64 O_NOFOLLOW is 0o400000).
#[cfg(target_arch = "aarch64")]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(not(target_arch = "aarch64"))]
const O_NOFOLLOW: i32 = 0o400000;
const O_NONBLOCK: i32 = 0o4000;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_suffix() -> String {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{pid}-{seq}-{nanos}")
}

fn sha256_hex_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

fn is_reg(mode: u32) -> bool {
    (mode & 0o170000) == 0o100000
}

fn is_symlink_path(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| (m.mode() & 0o170000) == 0o120000)
        .unwrap_or(false)
}

fn stat_mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

fn stat_ctime_ns(meta: &fs::Metadata) -> i64 {
    meta.ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.ctime_nsec())
}

fn meta_identity(meta: &fs::Metadata) -> ProjectResult<Vec<i64>> {
    if !is_reg(meta.mode()) {
        return Err(ProjectError::value("not a regular file"));
    }
    Ok(vec![
        meta.dev() as i64,
        meta.ino() as i64,
        meta.size() as i64,
        stat_mtime_ns(meta),
        stat_ctime_ns(meta),
        (meta.mode() & 0o7777) as i64,
    ])
}

pub fn identity(path: &str) -> ProjectResult<Vec<i64>> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| ProjectError::os(format!("lstat failed for {path}: {e}")))?;
    meta_identity(&meta)
}

fn cached_path(directory: &Path, relative: &str) -> PathBuf {
    directory.join(sha256_hex_bytes(relative.as_bytes()))
}

fn open_nofollow_nonblock_reg(path: &Path) -> Result<(File, fs::Metadata), ()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(|_| ())?;
    let meta = file.metadata().map_err(|_| ())?;
    if !is_reg(meta.mode()) {
        return Err(());
    }
    Ok((file, meta))
}

fn read_json_safe(path: &Path) -> Result<Value, ()> {
    let (mut file, meta) = open_nofollow_nonblock_reg(path)?;
    if meta.nlink() != 1 {
        return Err(());
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|_| ())?;
    serde_json::from_str(&text).map_err(|_| ())
}

pub fn read_manifest(directory: &str, format: &str) -> Value {
    let dir = Path::new(directory);
    if is_symlink_path(dir) {
        return json!({});
    }
    match read_json_safe(&dir.join("manifest.json")) {
        Ok(data) if cs_validate_manifest(&data, format) => data,
        _ => json!({}),
    }
}

pub fn owned(directory: &str, format: &str, expected_root: Option<&str>) -> bool {
    let dir = Path::new(directory);
    if is_symlink_path(dir) {
        return false;
    }
    let owner = match read_json_safe(&dir.join(".owner.json")) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let Some(obj) = owner.as_object() else {
        return false;
    };
    let Some(source) = obj.get("root").and_then(Value::as_str) else {
        return false;
    };
    if obj.get("format").and_then(Value::as_str) != Some(format) {
        return false;
    }
    let Some(dir_name) = dir.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if sha256_hex_bytes(source.as_bytes()) != dir_name {
        return false;
    }
    expected_root.is_none_or(|r| r == source)
}

pub fn claim_root(directory: &str, format: &str, root: &str) -> ProjectResult<bool> {
    if owned(directory, format, Some(root)) {
        return Ok(true);
    }
    let dir = Path::new(directory);
    let mut rd = fs::read_dir(dir)
        .map_err(|e| ProjectError::os(format!("cannot read dir {directory}: {e}")))?;
    if rd.next().is_some() {
        return Ok(false);
    }
    let owner_path = dir.join(".owner.json");
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&owner_path)
        .map_err(|e| ProjectError::os(format!("cannot create .owner.json: {e}")))?;
    let payload = serde_json::to_vec(&json!({"format": format, "root": root}))
        .map_err(|e| ProjectError::value(e.to_string()))?;
    f.write_all(&payload)
        .map_err(|e| ProjectError::os(format!("cannot write .owner.json: {e}")))?;
    let _ = f.sync_all();
    drop(f);
    if let Ok(d) = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(true)
}

pub fn publish_manifest(directory: &str, manifest: &Value) -> ProjectResult<()> {
    let dir = Path::new(directory);
    let tmp = dir.join(format!(".manifest-{}", unique_suffix()));
    let bytes = serde_json::to_vec(manifest).map_err(|e| ProjectError::value(e.to_string()))?;
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(&bytes)?;
        f.flush()?;
        drop(f);
        fs::rename(&tmp, dir.join("manifest.json"))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|e| ProjectError::os(format!("manifest publish failed: {e}")))
}

fn state_identity(state: &Value) -> Option<Vec<i64>> {
    let arr = state.get("identity")?.as_array()?;
    if arr.len() != 6 {
        return None;
    }
    arr.iter().map(Value::as_i64).collect()
}

pub fn valid_cached(directory: &str, relative: &str, state: &Value) -> bool {
    let Some(ident) = state_identity(state) else {
        return false;
    };
    let Some(times) = state.get("cachedTimes").and_then(Value::as_array) else {
        return false;
    };
    if times.len() != 2 {
        return false;
    }
    let (Some(exp_mtime), Some(exp_ctime)) = (times[0].as_i64(), times[1].as_i64()) else {
        return false;
    };
    let Some(exp_sha) = state.get("sha256").and_then(Value::as_str) else {
        return false;
    };
    let path = cached_path(Path::new(directory), relative);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return false;
    };
    if !is_reg(meta.mode())
        || meta.nlink() != 1
        || (meta.size() as i64) != ident[2]
        || stat_mtime_ns(&meta) != exp_mtime
        || stat_ctime_ns(&meta) != exp_ctime
    {
        return false;
    }
    let Ok((mut file, _)) = open_nofollow_nonblock_reg(&path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    hex::encode(hasher.finalize()) == exp_sha
}

pub fn candidate_hit(directory: &str, path: &str, relative: &str, state: &Value) -> bool {
    let Some(exp_ident) = state_identity(state) else {
        return false;
    };
    match identity(path) {
        Ok(cur) if cur == exp_ident => valid_cached(directory, relative, state),
        _ => false,
    }
}

pub fn check_candidates(directory: &str, items: &[Value]) -> Vec<bool> {
    items
        .iter()
        .map(|item| {
            let Some(obj) = item.as_object() else {
                return false;
            };
            let Some(path) = obj.get("path").and_then(Value::as_str) else {
                return false;
            };
            let Some(relative) = obj.get("relative").and_then(Value::as_str) else {
                return false;
            };
            let Some(state) = obj.get("state") else {
                return false;
            };
            candidate_hit(directory, path, relative, state)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn select_candidates(
    root: &str,
    candidates: &[String],
    entries: &serde_json::Map<String, Value>,
    entry_paths: Option<&[String]>,
    entry_sizes: Option<&[i64]>,
    min_file_bytes: i64,
    max_file_bytes: i64,
    sync_round_files: usize,
) -> Value {
    let mut to_check: Vec<Value> = Vec::new();
    let mut pending: Vec<String> = Vec::new();

    for (index, path) in candidates.iter().enumerate() {
        if entries.is_empty() && pending.len() >= sync_round_files {
            break;
        }
        let Ok(relative) = cs_relative(root, path) else {
            continue;
        };
        if let Some(state) = entries.get(&relative) {
            let size = state
                .get("identity")
                .and_then(Value::as_array)
                .and_then(|a| a.get(2))
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            if size >= 0 {
                if size < min_file_bytes {
                    continue;
                }
                to_check.push(json!({
                    "index": index,
                    "path": path,
                    "relative": relative,
                    "state": state,
                }));
                continue;
            }
        }
        if pending.len() < sync_round_files {
            if let (Some(ep), Some(es)) = (entry_paths, entry_sizes) {
                let pos = ep.partition_point(|p| p.as_str() < relative.as_str());
                if pos >= ep.len() || ep[pos] != relative {
                    continue;
                }
                let sz = es.get(pos).copied().unwrap_or(-1);
                if sz < min_file_bytes || sz > max_file_bytes {
                    continue;
                }
            }
            pending.push(path.clone());
        }
    }

    json!({
        "candidates_to_check": to_check,
        "pending": pending,
    })
}

pub fn copy_file(
    path: &str,
    directory: &str,
    relative: &str,
    expected_identity: &[i64],
    now_s: f64,
) -> ProjectResult<Option<Value>> {
    if expected_identity.len() != 6 {
        return Ok(None);
    }
    let src_p = Path::new(path);
    let Ok(real) = fs::canonicalize(src_p) else {
        return Ok(None);
    };
    if real.to_string_lossy() != path {
        return Ok(None);
    }
    let Ok((mut source, before)) = open_nofollow_nonblock_reg(src_p) else {
        return Ok(None);
    };
    let Ok(before_id) = meta_identity(&before) else {
        return Ok(None);
    };
    if before_id != expected_identity {
        return Ok(None);
    }
    let dir = Path::new(directory);
    let tmp = dir.join(format!(".copy-{}", unique_suffix()));
    let size = expected_identity[2];
    if size < 0 {
        return Ok(None);
    }
    let res: Result<Option<Value>, std::io::Error> = (|| {
        let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let mut remaining = size as usize;
        let mut digest = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        while remaining > 0 {
            let want = remaining.min(buf.len());
            let n = source.read(&mut buf[..want])?;
            if n == 0 {
                return Ok(None);
            }
            out.write_all(&buf[..n])?;
            digest.update(&buf[..n]);
            remaining -= n;
        }
        let mut extra = [0u8; 1];
        if source.read(&mut extra)? != 0 {
            return Ok(None);
        }
        if identity(path).ok().as_deref() != Some(expected_identity) {
            return Ok(None);
        }
        drop(out);
        let dest = cached_path(dir, relative);
        fs::rename(&tmp, &dest)?;
        let meta = fs::metadata(&dest)?;
        let allocated = meta.blocks().saturating_mul(512) as i64;
        let storage_bytes = cs_entry_bytes(size, relative, allocated);
        Ok(Some(json!({
            "identity": expected_identity,
            "sha256": hex::encode(digest.finalize()),
            "cachedTimes": [stat_mtime_ns(&meta), stat_ctime_ns(&meta)],
            "storageBytes": storage_bytes,
            "used": now_s,
        })))
    })();
    if tmp.exists() {
        let _ = fs::remove_file(&tmp);
    }
    match res {
        Ok(v) => Ok(v),
        Err(e) => Err(ProjectError::os(format!("shadow copy failed: {e}"))),
    }
}

fn is_64_hex(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn reclaim_orphans(directory: &str, entry_relatives: &[String]) -> ProjectResult<usize> {
    let dir = Path::new(directory);
    let owned_names: HashSet<String> = entry_relatives
        .iter()
        .map(|rel| sha256_hex_bytes(rel.as_bytes()))
        .collect();
    let rd =
        fs::read_dir(dir).map_err(|e| ProjectError::os(format!("reclaim read_dir failed: {e}")))?;
    let mut removed = 0usize;
    for item in rd {
        let entry = match item {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_orphan = name.starts_with(".copy-")
            || name.starts_with(".manifest-")
            || (is_64_hex(&name) && !owned_names.contains(&name));
        if !is_orphan {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if is_reg(meta.mode()) && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

pub fn prune_scan(home: &str, format: &str) -> Value {
    let home_p = Path::new(home);
    let Ok(rd) = fs::read_dir(home_p) else {
        return json!({"roots": [], "total": 0});
    };
    let mut roots: Vec<(f64, String, i64)> = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if !is_64_hex(&name) {
            continue;
        }
        let dir_path = item.path();
        let dir_s = dir_path.to_string_lossy().into_owned();
        let manifest = read_manifest(&dir_s, format);
        if !owned(&dir_s, format, None) {
            continue;
        }
        let owner_meta = match fs::metadata(dir_path.join(".owner.json")) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let (mtime, mut size) = if manifest.as_object().is_some_and(|m| !m.is_empty()) {
            let entries_sum: i64 = manifest
                .get("entries")
                .and_then(Value::as_object)
                .map(|m| {
                    m.values()
                        .filter_map(|v| v.get("storageBytes").and_then(Value::as_i64))
                        .sum()
                })
                .unwrap_or(0);
            let mmeta = match fs::metadata(dir_path.join("manifest.json")) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let mtime = mmeta.mtime() as f64 + (mmeta.mtime_nsec() as f64 / 1_000_000_000.0);
            (mtime, entries_sum + (mmeta.blocks() as i64) * 512)
        } else {
            let mtime =
                owner_meta.mtime() as f64 + (owner_meta.mtime_nsec() as f64 / 1_000_000_000.0);
            let mut sum: i64 = 0;
            if let Ok(sub) = fs::read_dir(&dir_path) {
                for f in sub.flatten() {
                    if let Ok(lm) = fs::symlink_metadata(f.path()) {
                        if is_reg(lm.mode()) {
                            let s = lm.size() as i64;
                            let b = (lm.blocks() as i64) * 512;
                            sum += s.max(b);
                        }
                    }
                }
            }
            (mtime, sum)
        };
        size += owner_meta.size() as i64;
        roots.push((mtime, dir_s, size));
    }
    roots.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let total: i64 = roots.iter().map(|r| r.2).sum();
    json!({
        "roots": roots.into_iter().map(|(u, d, s)| json!([u, d, s])).collect::<Vec<_>>(),
        "total": total,
    })
}
