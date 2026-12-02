//! Pure-Rust desktop installer artifact store operations (`lib/desktop_dist/store.py`).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{OpsError, OpsResult};

const MANIFEST_NAME: &str = "manifest.json";

#[inline]
pub fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Traversal-proof direct-child filename validation (Windows + POSIX safe).
pub fn is_safe_artifact_filename(filename: &str) -> bool {
    if filename.is_empty() || filename != filename.trim() || filename.len() > 240 {
        return false;
    }
    let lower = filename.to_ascii_lowercase();
    if filename == "."
        || filename == ".."
        || lower == "manifest.json"
        || lower == "manifest.json.lock"
        || filename.ends_with(".part")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
        || filename.chars().any(|ch| (ch as u32) < 32)
    {
        return false;
    }
    // Reject Windows drive prefix (ntpath.splitdrive: len >= 2 and second char is ':').
    if filename.as_bytes().get(1) == Some(&b':') {
        return false;
    }
    Path::new(filename).file_name().and_then(|s| s.to_str()) == Some(filename)
}

pub fn safe_artifact_path(store_dir: &str, filename: &str) -> Option<PathBuf> {
    if !is_safe_artifact_filename(filename) {
        return None;
    }
    Some(Path::new(store_dir).join(filename))
}

pub fn is_regular_non_symlink(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => !meta.file_type().is_symlink() && meta.is_file(),
        Err(_) => false,
    }
}

pub fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let trimmed = version.trim();
    let rest = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let mut parts = rest.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch_seg = parts.next()?;
    let digits_end = patch_seg.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 0 {
        return None;
    }
    let patch: u64 = patch_seg[..digits_end].parse().ok()?;
    Some((major, minor, patch))
}

fn version_sort_key(val: Option<&Value>) -> (bool, u64, u64, u64) {
    let s = match val {
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    match parse_semver(s) {
        Some((a, b, c)) => (true, a, b, c),
        None => (false, 0, 0, 0),
    }
}

pub fn load_manifest_obj(store_dir: &str) -> Map<String, Value> {
    let path = Path::new(store_dir).join(MANIFEST_NAME);
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(_) => return empty_manifest(),
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return empty_manifest(),
    };
    let Value::Object(mut obj) = parsed else {
        return empty_manifest();
    };
    if !obj.get("artifacts").is_some_and(Value::is_object) {
        obj.insert("artifacts".into(), Value::Object(Map::new()));
    }
    obj.entry("tag")
        .or_insert_with(|| Value::String(String::new()));
    obj.entry("refreshed_at").or_insert_with(|| json!(0.0));
    obj.entry("last_error").or_insert(Value::Null);
    obj
}

fn empty_manifest() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("tag".into(), Value::String(String::new()));
    m.insert("refreshed_at".into(), json!(0.0));
    m.insert("last_error".into(), Value::Null);
    m.insert("artifacts".into(), Value::Object(Map::new()));
    m
}

pub fn valid_artifacts_map(store_dir: &str) -> Map<String, Value> {
    let manifest = load_manifest_obj(store_dir);
    let mut out = Map::new();
    if let Some(arts) = manifest.get("artifacts").and_then(Value::as_object) {
        for (name, entry) in arts {
            if let Some(obj) = entry.as_object() {
                if is_safe_artifact_filename(name)
                    && obj.get("filename").and_then(Value::as_str) == Some(name.as_str())
                {
                    out.insert(name.clone(), entry.clone());
                }
            }
        }
    }
    out
}

fn compare_artifact_desc(a: &Value, b: &Value) -> std::cmp::Ordering {
    let ka = (
        version_sort_key(a.get("version")),
        if a.get("source").and_then(Value::as_str) == Some("built") {
            1u8
        } else {
            0u8
        },
        a.get("fetched_at").and_then(Value::as_f64).unwrap_or(0.0),
    );
    let kb = (
        version_sort_key(b.get("version")),
        if b.get("source").and_then(Value::as_str) == Some("built") {
            1u8
        } else {
            0u8
        },
        b.get("fetched_at").and_then(Value::as_f64).unwrap_or(0.0),
    );
    kb.0.cmp(&ka.0)
        .then_with(|| kb.1.cmp(&ka.1))
        .then_with(|| kb.2.total_cmp(&ka.2))
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<Value> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    let mtime_ns: i128 = (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
    Some(json!([
        meta.dev(),
        meta.ino(),
        meta.size(),
        mtime_ns.to_string(),
    ]))
}

#[cfg(not(unix))]
fn file_identity(path: &Path) -> Option<Value> {
    let meta = fs::symlink_metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(json!([0u64, 0u64, meta.len(), mtime_ns.to_string()]))
}

pub fn op_artifact_path(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(filename) = payload.get("filename").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    match safe_artifact_path(store_dir, filename) {
        Some(p) => Ok(Value::String(p.to_string_lossy().into_owned())),
        None => Ok(Value::Null),
    }
}

pub fn op_load_manifest(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::Object(load_manifest_obj(store_dir)))
}

pub fn op_artifacts(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::Object(valid_artifacts_map(store_dir)))
}

pub fn op_resolve_file(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(filename) = payload.get("filename").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let Some(path) = safe_artifact_path(store_dir, filename) else {
        return Ok(Value::Null);
    };
    let arts = valid_artifacts_map(store_dir);
    if !arts.contains_key(filename) {
        return Ok(Value::Null);
    }
    if is_regular_non_symlink(&path) {
        Ok(Value::String(path.to_string_lossy().into_owned()))
    } else {
        Ok(Value::Null)
    }
}

pub fn op_find_for_platform(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("full");
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let arts = valid_artifacts_map(store_dir);
    let mut out = Vec::new();
    for row in rows {
        let Some(arr) = row.as_array() else {
            continue;
        };
        if arr.len() < 2 {
            continue;
        }
        let Some(row_os) = arr[0].as_str() else {
            continue;
        };
        let Some(row_arch) = arr[1].as_str() else {
            continue;
        };
        let mut cands: Vec<&Value> = arts
            .values()
            .filter(|a| {
                let Some(obj) = a.as_object() else {
                    return false;
                };
                let entry_kind = obj.get("kind").and_then(Value::as_str).unwrap_or("full");
                if entry_kind != kind {
                    return false;
                }
                if obj.get("os").and_then(Value::as_str) != Some(row_os)
                    || obj.get("arch").and_then(Value::as_str) != Some(row_arch)
                {
                    return false;
                }
                let Some(fname) = obj.get("filename").and_then(Value::as_str) else {
                    return false;
                };
                safe_artifact_path(store_dir, fname).is_some_and(|p| is_regular_non_symlink(&p))
            })
            .collect();
        if cands.is_empty() {
            continue;
        }
        cands.sort_by(|a, b| compare_artifact_desc(a, b));
        out.push(cands[0].clone());
    }
    Ok(Value::Array(out))
}

pub fn op_find_node_binary(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_os = payload
        .get("os_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let target_arch = payload
        .get("arch")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if target_os.is_empty() {
        return Ok(Value::Null);
    }

    let arts = valid_artifacts_map(store_dir);
    let mut cands: Vec<&Value> = arts
        .values()
        .filter(|entry| {
            let Some(obj) = entry.as_object() else {
                return false;
            };
            if obj.get("kind").and_then(Value::as_str) != Some("node")
                || obj.get("os").and_then(Value::as_str) != Some(target_os.as_str())
            {
                return false;
            }
            if !target_arch.is_empty()
                && obj.get("arch").and_then(Value::as_str) != Some(target_arch.as_str())
            {
                return false;
            }
            let Some(fname) = obj.get("filename").and_then(Value::as_str) else {
                return false;
            };
            safe_artifact_path(store_dir, fname).is_some_and(|p| is_regular_non_symlink(&p))
        })
        .collect();
    if cands.is_empty() {
        return Ok(Value::Null);
    }
    cands.sort_by(|a, b| compare_artifact_desc(a, b));
    Ok(cands[0].clone())
}

pub fn op_stage_node_binary(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing store_dir"))?;
    let source_path = payload
        .get("source_path")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing source_path"))?;
    let mut target_os = payload
        .get("os_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if target_os.is_empty() {
        target_os = match std::env::consts::OS {
            "macos" => "macos",
            "windows" => "windows",
            other => other,
        }
        .to_owned();
    }
    let mut target_arch = payload
        .get("arch")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if target_arch.is_empty() {
        target_arch = match std::env::consts::ARCH {
            "aarch64" | "arm64" => "arm64",
            "x86_64" | "amd64" => "x86_64",
            other => other,
        }
        .to_owned();
    }
    let target_version = payload
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("0.0.0")
        .trim()
        .to_owned();
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("built");
    let raw_filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let git_sha = payload.get("git_sha").and_then(Value::as_str).unwrap_or("");

    let suffix = if target_os == "windows" { ".exe" } else { "" };
    let name = if !raw_filename.is_empty() {
        raw_filename.to_owned()
    } else {
        format!("tofu-node-{target_version}-{target_os}-{target_arch}{suffix}")
    };
    let Some(dest) = safe_artifact_path(store_dir, &name) else {
        return Err(OpsError::value_error(format!(
            "unsafe node binary artifact filename: {name:?}"
        )));
    };
    let dest_part = PathBuf::from(format!("{}.part", dest.to_string_lossy()));

    let copy_res: Result<(u64, String), OpsError> = (|| {
        let mut src_fh = File::open(source_path)
            .map_err(|e| OpsError::os_error(format!("failed to open {source_path}: {e}")))?;
        let mut dst_fh = File::create(&dest_part).map_err(|e| {
            OpsError::os_error(format!("failed to create {}: {e}", dest_part.display()))
        })?;
        let mut hasher = Sha256::new();
        let mut size: u64 = 0;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = src_fh
                .read(&mut buf)
                .map_err(|e| OpsError::os_error(format!("read failed: {e}")))?;
            if n == 0 {
                break;
            }
            dst_fh
                .write_all(&buf[..n])
                .map_err(|e| OpsError::os_error(format!("write failed: {e}")))?;
            hasher.update(&buf[..n]);
            size += n as u64;
        }
        dst_fh
            .flush()
            .and_then(|()| dst_fh.sync_all())
            .map_err(|e| OpsError::os_error(format!("fsync failed: {e}")))?;
        drop(dst_fh);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&dest_part, perms)
                .map_err(|e| OpsError::os_error(format!("chmod failed: {e}")))?;
        }
        fs::rename(&dest_part, &dest)
            .map_err(|e| OpsError::os_error(format!("replace failed: {e}")))?;
        Ok((size, hex::encode(hasher.finalize())))
    })();

    let (size, sha256) = match copy_res {
        Ok(pair) => pair,
        Err(err) => {
            let _ = fs::remove_file(&dest_part);
            return Err(err);
        }
    };

    let mut entry = Map::new();
    entry.insert("kind".into(), json!("node"));
    entry.insert("os".into(), json!(target_os));
    entry.insert("arch".into(), json!(target_arch));
    entry.insert(
        "label".into(),
        json!(format!("Tofu Node ({target_os} {target_arch})")),
    );
    entry.insert("filename".into(), json!(name));
    entry.insert("size".into(), json!(size));
    entry.insert("sha256".into(), json!(sha256));
    entry.insert("source".into(), json!(source));
    entry.insert("version".into(), json!(target_version));
    entry.insert("fetched_at".into(), json!(now_unix_f64()));
    if !git_sha.is_empty() {
        entry.insert("git_sha".into(), json!(git_sha));
    }
    Ok(Value::Object(entry))
}

pub fn op_version_key(payload: &Value) -> OpsResult<Value> {
    let raw = match payload.get("version") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    match parse_semver(&raw) {
        Some((a, b, c)) => Ok(json!([a, b, c])),
        None => Ok(json!([0])),
    }
}

pub fn op_older_than_server(payload: &Value) -> OpsResult<Value> {
    let sv = payload
        .get("server_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw = match payload.get("version") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let res = match (parse_semver(sv), parse_semver(&raw)) {
        (Some(mine), Some(theirs)) => theirs < mine,
        _ => false,
    };
    Ok(Value::Bool(res))
}

pub fn op_ages(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(now_unix_f64);
    let m = load_manifest_obj(store_dir);

    let refreshed_at = m.get("refreshed_at").and_then(Value::as_f64).unwrap_or(0.0);
    let checked_at = m.get("checked_at").and_then(Value::as_f64).unwrap_or(0.0);
    let manifest_age = if refreshed_at == 0.0 {
        Value::Null
    } else {
        json!((now - refreshed_at).max(0.0))
    };

    let err_at = m
        .get("last_error")
        .and_then(Value::as_object)
        .and_then(|e| e.get("at"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let last_error_age = if err_at == 0.0 {
        Value::Null
    } else {
        json!((now - err_at).max(0.0))
    };

    let newest = refreshed_at.max(checked_at);
    let last_check_age = if newest == 0.0 {
        Value::Null
    } else {
        json!((now - newest).max(0.0))
    };

    Ok(json!({
        "manifest_age_s": manifest_age,
        "last_error_age_s": last_error_age,
        "last_check_age_s": last_check_age,
    }))
}

pub fn op_plan_prune(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let keep: HashSet<&str> = payload
        .get("keep_names")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let sources: HashSet<&str> = payload
        .get("sources")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut manifest = match payload.get("manifest").and_then(Value::as_object) {
        Some(obj) => obj.clone(),
        None => Map::new(),
    };
    let mut arts = match manifest.get("artifacts").and_then(Value::as_object) {
        Some(obj) => obj.clone(),
        None => Map::new(),
    };

    let mut removed = Vec::new();
    let mut retired_files = Map::new();
    let keys: Vec<String> = arts.keys().cloned().collect();
    for name in keys {
        if keep.contains(name.as_str()) {
            continue;
        }
        let source = arts
            .get(&name)
            .and_then(Value::as_object)
            .and_then(|e| e.get("source"))
            .and_then(Value::as_str)
            .unwrap_or("mirrored");
        if !sources.contains(source) {
            continue;
        }
        if let Some(path) = safe_artifact_path(store_dir, &name) {
            if let Some(id) = file_identity(&path) {
                retired_files.insert(name.clone(), id);
            }
        }
        arts.remove(&name);
        removed.push(Value::String(name));
    }

    manifest.insert("artifacts".into(), Value::Object(arts));
    Ok(json!({
        "manifest": Value::Object(manifest),
        "removed": Value::Array(removed),
        "retired_files": Value::Object(retired_files),
    }))
}

pub fn op_unlink_retired(payload: &Value) -> OpsResult<Value> {
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let current_arts = payload
        .get("manifest")
        .and_then(Value::as_object)
        .and_then(|m| m.get("artifacts"))
        .and_then(Value::as_object);
    let Some(retired) = payload.get("retired_files").and_then(Value::as_object) else {
        return Ok(json!({"unlinked": []}));
    };

    let mut unlinked = Vec::new();
    for (name, expected_id) in retired {
        if current_arts.is_some_and(|arts| arts.contains_key(name)) {
            continue;
        }
        let Some(path) = safe_artifact_path(store_dir, name) else {
            continue;
        };
        if let Some(cur_id) = file_identity(&path) {
            if &cur_id == expected_id && fs::remove_file(&path).is_ok() {
                unlinked.push(Value::String(name.clone()));
            }
        }
    }
    Ok(json!({"unlinked": unlinked}))
}

pub fn op_mutate_manifest(payload: &Value) -> OpsResult<Value> {
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing action"))?;
    let mut manifest = match payload.get("manifest").and_then(Value::as_object) {
        Some(obj) => obj.clone(),
        None => Map::new(),
    };
    if !manifest.get("artifacts").is_some_and(Value::is_object) {
        manifest.insert("artifacts".into(), Value::Object(Map::new()));
    }
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(now_unix_f64);

    match action {
        "update_section" => {
            let section = payload
                .get("section")
                .and_then(Value::as_str)
                .ok_or_else(|| OpsError::value_error("missing section"))?;
            let mut merged = manifest
                .get(section)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(fields) = payload.get("fields").and_then(Value::as_object) {
                for (k, v) in fields {
                    merged.insert(k.clone(), v.clone());
                }
            }
            manifest.insert(section.to_owned(), Value::Object(merged));
        }
        "record_artifact" => {
            let entry = payload
                .get("entry")
                .and_then(Value::as_object)
                .ok_or_else(|| OpsError::value_error("missing entry"))?;
            let name = entry
                .get("filename")
                .and_then(Value::as_str)
                .ok_or_else(|| OpsError::value_error("missing entry.filename"))?;
            if let Some(arts) = manifest.get_mut("artifacts").and_then(Value::as_object_mut) {
                arts.insert(name.to_owned(), Value::Object(entry.clone()));
            }
        }
        "mark_refresh" => {
            let tag = payload.get("tag").and_then(Value::as_str).unwrap_or("");
            let error = payload.get("error").and_then(Value::as_str);
            if !tag.is_empty() {
                manifest.insert("tag".into(), Value::String(tag.to_owned()));
            }
            match error {
                None => {
                    manifest.insert("refreshed_at".into(), json!(now));
                    manifest.insert("last_error".into(), Value::Null);
                }
                Some(err_msg) => {
                    manifest.insert("last_error".into(), json!({"at": now, "error": err_msg}));
                }
            }
        }
        "mark_checked" => {
            manifest.insert("checked_at".into(), json!(now));
        }
        _ => {
            return Err(OpsError::value_error(format!(
                "unknown manifest mutation action: {action}"
            )));
        }
    }
    Ok(Value::Object(manifest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_filename_validation_blocks_traversal_and_reserved() {
        assert!(is_safe_artifact_filename("Tofu-Setup-0.14.2-win64.exe"));
        for bad in [
            "",
            ".",
            "..",
            "../x.exe",
            "..\\x.exe",
            "/tmp/x.exe",
            "C:\\x.exe",
            "C:x.exe",
            "manifest.json",
            "MANIFEST.JSON.LOCK",
            "a.exe.part",
            " lead.exe",
            "null\0byte.exe",
            "ctrl\x07.exe",
        ] {
            assert!(!is_safe_artifact_filename(bad), "should reject {bad:?}");
        }
        assert!(!is_safe_artifact_filename(&"a".repeat(241)));
    }

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("0.14.2"), Some((0, 14, 2)));
        assert_eq!(parse_semver("v0.19.2-rc1"), Some((0, 19, 2)));
        assert_eq!(parse_semver("nightly"), None);
        assert_eq!(parse_semver(""), None);
    }

    #[test]
    fn mutate_manifest_actions_and_prune_plan() {
        let m = op_mutate_manifest(&json!({
            "action": "record_artifact",
            "manifest": {},
            "entry": {"filename": "Tofu-Setup-0.14.2-win64.exe", "source": "mirrored", "os": "windows", "arch": "x86_64"}
        }))
        .unwrap();
        assert!(m["artifacts"]["Tofu-Setup-0.14.2-win64.exe"].is_object());

        let m2 = op_mutate_manifest(&json!({
            "action": "mark_refresh",
            "manifest": m,
            "tag": "v0.14.2",
            "error": null,
            "now": 1000.0
        }))
        .unwrap();
        assert_eq!(m2["tag"], "v0.14.2");
        assert_eq!(m2["refreshed_at"], 1000.0);

        let m3 = op_mutate_manifest(&json!({
            "action": "update_section",
            "manifest": m2,
            "section": "build",
            "fields": {"state": "ok"}
        }))
        .unwrap();
        assert_eq!(m3["build"]["state"], "ok");

        let plan = op_plan_prune(&json!({
            "store_dir": "/nonexistent",
            "manifest": m3,
            "keep_names": [],
            "sources": ["mirrored"]
        }))
        .unwrap();
        assert_eq!(plan["removed"], json!(["Tofu-Setup-0.14.2-win64.exe"]));
        assert!(plan["manifest"]["artifacts"]
            .as_object()
            .unwrap()
            .is_empty());
    }
}
