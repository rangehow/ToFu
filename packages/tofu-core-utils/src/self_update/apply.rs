//! Apply strategies: tarball validation/overlay/landing verification, git apply state machine, deps & engine prep.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Local;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::self_update::status::is_skipped_path;
use crate::self_update::{opt_bool, opt_i64, opt_str, opt_str_vec, py_repr_str, truncate_chars};

fn base_result(old_version: &str, method: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(false));
    m.insert("old_version".into(), Value::String(old_version.to_owned()));
    m.insert("new_version".into(), Value::String(old_version.to_owned()));
    m.insert("changed".into(), Value::Bool(false));
    m.insert("needs_restart".into(), Value::Bool(false));
    m.insert("error".into(), Value::Null);
    m.insert("detail".into(), Value::String(String::new()));
    m.insert("method".into(), Value::String(method.to_owned()));
    m.insert("deps_changed".into(), Value::Bool(false));
    m.insert("deps_installed".into(), Value::Bool(false));
    m.insert("deps_detail".into(), Value::String(String::new()));
    m
}

fn clone_result_map(payload: &Value) -> Map<String, Value> {
    payload
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn is_nt_abs(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn is_unsafe_tar_path(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    let portable = name.replace('\\', "/");
    portable.starts_with('/') || is_nt_abs(name) || portable.split('/').any(|p| p == "..")
}

pub fn op_validate_tar_members(payload: &Value) -> CoreUtilsResult<Value> {
    let max_members = payload
        .get("max_members")
        .and_then(Value::as_u64)
        .unwrap_or(50_000) as usize;
    let max_extract_bytes = payload
        .get("max_extract_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(2 * 1024 * 1024 * 1024);

    let members = payload
        .get("members")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("members must be a list"))?;

    let mut unpacked: u64 = 0;
    for (idx, member) in members.iter().enumerate() {
        let index = idx + 1;
        if index > max_members {
            return Err(CoreUtilsError::value_error(format!(
                "release archive has more than {max_members} members"
            )));
        }
        let name = member.get("name").and_then(Value::as_str).unwrap_or("");
        if is_unsafe_tar_path(name) {
            return Err(CoreUtilsError::value_error(format!(
                "unsafe release archive path: {}",
                py_repr_str(name)
            )));
        }
        let is_file = member
            .get("is_file")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_dir = member
            .get("is_dir")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !(is_file || is_dir) {
            return Err(CoreUtilsError::value_error(format!(
                "unsupported release archive member type: {}",
                py_repr_str(name)
            )));
        }
        if is_file {
            let size = member
                .get("size")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u64;
            unpacked = unpacked.saturating_add(size);
            if unpacked > max_extract_bytes {
                return Err(CoreUtilsError::value_error(
                    "release archive expands beyond the safe size limit",
                ));
            }
        }
    }
    Ok(json!({
        "ok": true,
        "count": members.len(),
        "unpacked_bytes": unpacked,
    }))
}

pub fn op_tarball_init(payload: &Value) -> CoreUtilsResult<Value> {
    let old = opt_str(payload, "old_version").unwrap_or("0.0.0");
    let template = opt_str(payload, "tarball_url_template").unwrap_or("");
    let tag = opt_str(payload, "tag").unwrap_or("");
    Ok(json!({
        "result": Value::Object(base_result(old, "tarball")),
        "url": template.replace("{ref}", tag),
    }))
}

pub fn op_tarball_check_response(payload: &Value) -> CoreUtilsResult<Value> {
    let status_code = opt_i64(payload, "status_code").unwrap_or(0);
    let url = opt_str(payload, "url").unwrap_or("");
    let max_bytes = payload
        .get("max_download_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(512 * 1024 * 1024);

    if status_code != 200 {
        return Ok(json!({
            "ok": false,
            "error": "Could not download the release archive.",
            "detail": format!("HTTP {status_code} from {url}"),
        }));
    }

    let content_len: u64 = match payload.get("content_length") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    };
    if content_len > max_bytes {
        return Err(CoreUtilsError::value_error(
            "release archive exceeds the 512 MiB download limit",
        ));
    }
    Ok(json!({"ok": true, "content_len": content_len}))
}

fn fmt_bytes(mut n: f64) -> String {
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{n:.0} {unit}")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.0;
    }
    format!("{n:.1} GB")
}

pub fn op_tarball_format_progress(payload: &Value) -> CoreUtilsResult<Value> {
    let loaded = payload.get("loaded").and_then(Value::as_u64).unwrap_or(0);
    let content_len = payload
        .get("content_len")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .max(1e-6);
    let speed = (loaded as f64) / elapsed;
    let pct: Option<u64> = if content_len > 0 {
        Some(((u128::from(loaded) * 100) / u128::from(content_len)) as u64)
    } else {
        None
    };
    let detail = if content_len > 0 {
        format!(
            "{} / {} \u{00b7} {}/s",
            fmt_bytes(loaded as f64),
            fmt_bytes(content_len as f64),
            fmt_bytes(speed)
        )
    } else {
        format!(
            "{} \u{00b7} {}/s",
            fmt_bytes(loaded as f64),
            fmt_bytes(speed)
        )
    };
    let total_val = if content_len > 0 {
        json!(content_len)
    } else {
        Value::Null
    };
    Ok(json!({
        "detail": detail,
        "meta": {
            "pct": pct,
            "loaded": loaded,
            "total": total_val,
            "speed": speed,
        },
    }))
}

pub fn op_tarball_eval_download(payload: &Value) -> CoreUtilsResult<Value> {
    let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0);
    if total < 1024 {
        return Ok(json!({
            "ok": false,
            "error": "Downloaded archive is implausibly small \u{2014} aborting.",
            "detail": format!("{total} bytes"),
        }));
    }
    Ok(json!({"ok": true}))
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn posix_rel(path: &Path, root: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel
        .iter()
        .map(|os| os.to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

fn relpath_display(target: &Path, base: &Path) -> String {
    match target.strip_prefix(base) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => target.to_string_lossy().into_owned(),
    }
}

pub fn op_prepare_tarball_overlay(payload: &Value) -> CoreUtilsResult<Value> {
    let extract_dir = PathBuf::from(opt_str(payload, "extract_dir").unwrap_or(""));
    let dest_root = PathBuf::from(opt_str(payload, "dest_root").unwrap_or(""));
    let backup_dir_name = opt_str(payload, "backup_dir_name").unwrap_or(".update_backup");
    let old_version = opt_str(payload, "old_version").unwrap_or("0.0.0");
    let skip_prefixes = opt_str_vec(payload, "overlay_skip_prefixes");

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(&extract_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                roots.push(p);
            }
        }
    }
    let src_root = if roots.len() == 1 {
        roots.remove(0)
    } else {
        extract_dir
    };

    for sentinel in ["server.py", "VERSION", "lib"] {
        if !src_root.join(sentinel).exists() {
            return Ok(json!({
                "ok": false,
                "error": "Downloaded archive is not a valid Tofu release \u{2014} aborting (nothing changed).",
                "detail": format!("missing {sentinel}"),
                "missing_sentinel": sentinel,
            }));
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    let new_version = match fs::read_to_string(src_root.join("VERSION")) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                old_version.to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        Err(e) => {
            warnings.push(format!("could not read VERSION from archive: {e}"));
            old_version.to_owned()
        }
    };

    let req_old = file_sha256(&dest_root.join("requirements.txt")).unwrap_or_default();
    let req_new = file_sha256(&src_root.join("requirements.txt")).unwrap_or_default();
    let deps_changed = (req_new != req_old) || req_new.is_empty() || req_old.is_empty();

    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let backup_dir = dest_root.join(backup_dir_name).join(stamp);

    let mut skipped: u64 = 0;
    let mut files: Vec<Value> = Vec::new();
    for entry in WalkDir::new(&src_root)
        .sort_by_file_name()
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_dir() {
            continue;
        }
        let abs_src = entry.path();
        let Some(rel) = posix_rel(abs_src, &src_root) else {
            continue;
        };
        if is_skipped_path(&rel, &skip_prefixes) {
            skipped += 1;
            continue;
        }
        let dest = dest_root.join(&rel);
        let backup = if dest.is_file() {
            Some(backup_dir.join(&rel).to_string_lossy().into_owned())
        } else {
            None
        };
        files.push(json!({
            "src": abs_src.to_string_lossy(),
            "dest": dest.to_string_lossy(),
            "rel": rel,
            "backup": backup,
        }));
    }

    Ok(json!({
        "ok": true,
        "src_root": src_root.to_string_lossy(),
        "backup_dir": backup_dir.to_string_lossy(),
        "new_version": new_version,
        "deps_changed": deps_changed,
        "skipped": skipped,
        "files": files,
        "warnings": warnings,
    }))
}

pub fn op_verify_landed_py_integrity(payload: &Value) -> CoreUtilsResult<Value> {
    let src_root = PathBuf::from(opt_str(payload, "src_root").unwrap_or(""));
    let dest_root = PathBuf::from(opt_str(payload, "dest_root").unwrap_or(""));
    let backup_root = opt_str(payload, "backup_dir")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let skip_prefixes = opt_str_vec(payload, "overlay_skip_prefixes");
    let excluded: HashSet<String> = opt_str_vec(payload, "excluded_rels").into_iter().collect();

    let mut bad: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for entry in WalkDir::new(&src_root)
        .sort_by_file_name()
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let abs_src = entry.path();
        if abs_src.extension().and_then(|e| e.to_str()) != Some("py") {
            continue;
        }
        let Some(rel) = posix_rel(abs_src, &src_root) else {
            continue;
        };
        if excluded.contains(&rel) || is_skipped_path(&rel, &skip_prefixes) {
            continue;
        }
        let Ok(src_meta) = fs::metadata(abs_src) else {
            continue;
        };
        let ssz = src_meta.len();
        if ssz == 0 {
            continue;
        }
        let dest_p = dest_root.join(&rel);
        let dsz: i64 = match fs::metadata(&dest_p) {
            Ok(m) => m.len() as i64,
            Err(_) => -1,
        };
        if dsz < 0 || (dsz as u64) < ssz {
            let mut action = "no_backup";
            if let Some(ref broot) = backup_root {
                let bpath = broot.join(&rel);
                if bpath.is_file() {
                    let mk_parent = match dest_p.parent() {
                        Some(p) if !p.as_os_str().is_empty() => fs::create_dir_all(p),
                        _ => Ok(()),
                    };
                    let restore_res =
                        mk_parent.and_then(|()| fs::copy(&bpath, &dest_p).map(|_| ()));
                    match restore_res {
                        Ok(()) => action = "restored",
                        Err(e) => {
                            warnings.push(format!("restore {rel} failed: {e}"));
                        }
                    }
                }
            }
            bad.push(json!([rel, ssz, dsz, action]));
        }
    }

    Ok(json!({
        "ok": bad.is_empty(),
        "bad": bad,
        "warnings": warnings,
    }))
}

pub fn op_tarball_overlay_error(payload: &Value) -> CoreUtilsResult<Value> {
    let mut res = clone_result_map(payload);
    let stage = opt_str(payload, "stage").unwrap_or("overlay");
    let exc_text = opt_str(payload, "exc_text").unwrap_or("");
    let (emit_stage, err_msg, detail) = match stage {
        "download" => (
            "fetch",
            "Could not download the release archive.",
            truncate_chars(exc_text, 500),
        ),
        "extract" => (
            "pull",
            "Could not extract the release archive (corrupt download?).",
            truncate_chars(exc_text, 500),
        ),
        _ => {
            let backup_dir = Path::new(opt_str(payload, "backup_dir").unwrap_or(""));
            let dest_root = Path::new(opt_str(payload, "dest_root").unwrap_or(""));
            let rel_backup = relpath_display(backup_dir, dest_root);
            (
                "pull",
                "Update failed partway through writing files. Original files were backed up.",
                format!(
                    "{} \u{2014} backup at {rel_backup}",
                    truncate_chars(exc_text, 300)
                ),
            )
        }
    };
    res.insert("error".into(), Value::String(err_msg.into()));
    res.insert("detail".into(), Value::String(detail.clone()));
    Ok(json!({
        "result": Value::Object(res),
        "event": [emit_stage, "error", detail, Value::Null],
    }))
}

pub fn op_tarball_finalize_overlay(payload: &Value) -> CoreUtilsResult<Value> {
    let mut res = clone_result_map(payload);
    let copied = payload.get("copied").and_then(Value::as_u64).unwrap_or(0);
    let backed_up = payload
        .get("backed_up")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let skipped = payload.get("skipped").and_then(Value::as_u64).unwrap_or(0);
    let new_ver = opt_str(payload, "new_version").unwrap_or("");
    let backup_dir_str = opt_str(payload, "backup_dir").unwrap_or("");
    let dest_root_str = opt_str(payload, "dest_root").unwrap_or("");

    let changed = copied > 0;
    res.insert("changed".into(), Value::Bool(changed));
    res.insert("new_version".into(), Value::String(new_ver.to_owned()));
    res.insert(
        "detail".into(),
        Value::String(format!(
            "overlaid {copied} file(s), backed up {backed_up}, preserved {skipped} (note: a tarball update cannot remove files deleted upstream)"
        )),
    );

    let integ_ok = payload
        .get("integ")
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !integ_ok {
        let empty = Vec::new();
        let bad = payload
            .get("integ")
            .and_then(|v| v.get("bad"))
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        let names = bad
            .iter()
            .take(5)
            .filter_map(|item| item.get(0).and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(", ");
        let more = if bad.len() <= 5 {
            String::new()
        } else {
            format!(" (+{} more)", bad.len() - 5)
        };
        let n_restored = bad
            .iter()
            .filter(|item| item.get(3).and_then(Value::as_str) == Some("restored"))
            .count();
        let backup_path = Path::new(backup_dir_str);
        let backup_label = if backup_path.is_dir() {
            relpath_display(backup_path, Path::new(dest_root_str))
        } else {
            backup_dir_str.to_owned()
        };
        res.insert("ok".into(), Value::Bool(false));
        res.insert(
            "error".into(),
            Value::String(format!(
                "Update landed {} truncated / missing Python file(s) on disk (likely a cross-DC filesystem atomic-move race). The update was NOT applied. {n_restored} pre-update file(s) were restored from backup.",
                bad.len()
            )),
        );
        res.insert(
            "detail".into(),
            Value::String(format!("{names}{more} \u{2014} backup at {backup_label}")),
        );
        let sample: Vec<Value> = bad.iter().take(20).cloned().collect();
        return Ok(json!({
            "ok": false,
            "result": Value::Object(res),
            "bad_count": bad.len(),
            "bad_sample": sample,
        }));
    }

    res.insert("ok".into(), Value::Bool(true));
    res.insert("needs_restart".into(), Value::Bool(changed));
    Ok(json!({
        "ok": true,
        "result": Value::Object(res),
        "bad_count": 0,
        "bad_sample": [],
    }))
}

pub fn op_git_apply_init(payload: &Value) -> CoreUtilsResult<Value> {
    let old = opt_str(payload, "old_version").unwrap_or("0.0.0");
    let mut res = base_result(old, "git");
    let clean = payload
        .get("tree_status")
        .and_then(|s| s.get("clean"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !clean {
        let blocking: Vec<String> = payload
            .get("tree_status")
            .and_then(|s| s.get("blocking"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let sample = blocking
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        res.insert(
            "error".into(),
            Value::String(
                "Local changes to tracked files would be overwritten by the update. Commit, revert, or remove them first."
                    .into(),
            ),
        );
        res.insert(
            "detail".into(),
            Value::String(format!("{} changed file(s): {sample}", blocking.len())),
        );
        return Ok(json!({
            "clean": false,
            "result": Value::Object(res),
            "blocking_count": blocking.len(),
            "sample": sample,
        }));
    }
    Ok(json!({
        "clean": true,
        "result": Value::Object(res),
        "blocking_count": 0,
        "sample": "",
    }))
}

pub fn op_git_progress_step(payload: &Value) -> CoreUtilsResult<Value> {
    let phase = opt_str(payload, "phase").unwrap_or("");
    let pct = opt_i64(payload, "pct").unwrap_or(0);
    let mut flipped = opt_bool(payload, "flipped").unwrap_or(false);
    let mut events: Vec<Value> = Vec::new();

    if pct >= 100 {
        if !flipped {
            events.push(json!(["fetch", "active", phase, {"pct": 100, "phase": phase}]));
            events.push(json!(["fetch", "done", "", Value::Null]));
            events.push(json!(["pull", "active", "", Value::Null]));
            flipped = true;
        }
    } else {
        if flipped {
            events.push(json!(["fetch", "active", "", Value::Null]));
            flipped = false;
        }
        events.push(json!(["fetch", "active", phase, {"pct": pct, "phase": phase}]));
    }

    Ok(json!({"flipped": flipped, "events": events}))
}

pub fn op_git_eval_pull(payload: &Value) -> CoreUtilsResult<Value> {
    let mut res = clone_result_map(payload);
    let mut events: Vec<Value> = Vec::new();

    if let Some(exc_text) = opt_str(payload, "exc_text") {
        let detail = truncate_chars(exc_text, 500);
        res.insert(
            "error".into(),
            Value::String("git command error during update.".into()),
        );
        res.insert("detail".into(), Value::String(detail.clone()));
        events.push(json!(["pull", "error", detail, Value::Null]));
        return Ok(json!({"ok": false, "result": Value::Object(res), "events": events}));
    }

    let rc = opt_i64(payload, "returncode").unwrap_or(1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let stderr = opt_str(payload, "stderr").unwrap_or("");
    let flipped = opt_bool(payload, "flipped").unwrap_or(false);

    if rc != 0 {
        let raw = if !stderr.is_empty() { stderr } else { stdout };
        let blob = truncate_chars(raw, 500);
        if blob.contains("ff-only") || blob.contains("diverge") || blob.contains("non-fast-forward")
        {
            res.insert(
                "error".into(),
                Value::String("git pull --ff-only failed (history may have diverged).".into()),
            );
            events.push(json!(["pull", "error", blob, Value::Null]));
        } else {
            res.insert(
                "error".into(),
                Value::String("git fetch/pull failed.".into()),
            );
            events.push(json!(["fetch", "error", blob, Value::Null]));
        }
        res.insert("detail".into(), Value::String(blob));
        return Ok(json!({"ok": false, "result": Value::Object(res), "events": events}));
    }

    if !flipped {
        events.push(json!(["fetch", "done", "", Value::Null]));
        events.push(json!(["pull", "active", "", Value::Null]));
    }
    let out = stdout.trim();
    let changed = !out.contains("Already up to date");
    res.insert("detail".into(), Value::String(truncate_chars(out, 500)));
    res.insert("changed".into(), Value::Bool(changed));
    events.push(json!(["pull", "done", "", Value::Null]));
    Ok(json!({"ok": true, "result": Value::Object(res), "events": events}))
}

pub fn op_git_eval_post_pull(payload: &Value) -> CoreUtilsResult<Value> {
    let mut res = clone_result_map(payload);
    let root = Path::new(opt_str(payload, "root").unwrap_or(""));
    let old = opt_str(payload, "old_version").unwrap_or("0.0.0");
    let mut version_warning: Option<String> = None;
    let new_ver = match fs::read_to_string(root.join("VERSION")) {
        Ok(text) => text.trim().to_owned(),
        Err(e) => {
            version_warning = Some(e.to_string());
            old.to_owned()
        }
    };
    res.insert("new_version".into(), Value::String(new_ver));

    let changed = res.get("changed").and_then(Value::as_bool).unwrap_or(false);
    if changed && opt_i64(payload, "fsck_rc").is_some_and(|rc| rc != 0) {
        let fsck_stderr = opt_str(payload, "fsck_stderr").unwrap_or("");
        let fsck_stdout = opt_str(payload, "fsck_stdout").unwrap_or("");
        let combined = format!("{fsck_stderr}{fsck_stdout}");
        let blob = truncate_chars(&combined, 500);
        res.insert("ok".into(), Value::Bool(false));
        res.insert(
            "error".into(),
            Value::String(
                "Post-pull integrity check failed \u{2014} the local git object store may be corrupt. Run \"git fsck\" and repair before restarting."
                    .into(),
            ),
        );
        res.insert("detail".into(), Value::String(blob.clone()));
        return Ok(json!({
            "ok": false,
            "result": Value::Object(res),
            "version_warning": version_warning,
            "fsck_blob": blob,
        }));
    }

    res.insert("ok".into(), Value::Bool(true));
    res.insert("needs_restart".into(), Value::Bool(changed));
    Ok(json!({
        "ok": true,
        "result": Value::Object(res),
        "version_warning": version_warning,
        "fsck_blob": Value::Null,
    }))
}

pub fn op_eval_deps_result(payload: &Value) -> CoreUtilsResult<Value> {
    let mut res = clone_result_map(payload);
    let method = opt_str(payload, "method").unwrap_or("git");
    let deps_changed = opt_bool(payload, "deps_changed").unwrap_or(false);
    let dep = payload.get("dep").and_then(Value::as_object);

    if !deps_changed {
        return Ok(json!({
            "result": Value::Object(res),
            "event": ["deps", "skip", "", Value::Null],
        }));
    }
    res.insert("deps_changed".into(), Value::Bool(true));
    let Some(dep_map) = dep else {
        return Ok(json!({
            "result": Value::Object(res),
            "event": ["deps", "skip", "", Value::Null],
        }));
    };

    let dep_ok = dep_map.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let dep_detail = dep_map
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    res.insert("deps_installed".into(), Value::Bool(dep_ok));
    res.insert("deps_detail".into(), Value::String(dep_detail.clone()));

    let event = if !dep_ok {
        let msg = if method == "git" {
            "Code updated, but installing new dependencies failed. Run \"pip install -r requirements.txt\" manually, then restart."
        } else {
            "Code updated, but installing dependencies failed. Run \"pip install -r requirements.txt\" manually, then restart."
        };
        res.insert("ok".into(), Value::Bool(false));
        res.insert("error".into(), Value::String(msg.into()));
        json!(["deps", "error", dep_detail, Value::Null])
    } else {
        json!(["deps", "done", "", Value::Null])
    };

    Ok(json!({"result": Value::Object(res), "event": event}))
}

pub fn op_eval_engine_prep(payload: &Value) -> CoreUtilsResult<Value> {
    let mut res = clone_result_map(payload);
    let error = opt_str(payload, "error").unwrap_or("");
    let event = if !error.is_empty() {
        res.insert("ok".into(), Value::Bool(false));
        res.insert("needs_restart".into(), Value::Bool(false));
        res.insert(
            "error".into(),
            Value::String(
                "Storage engine preparation failed. The current server is still running.".into(),
            ),
        );
        res.insert("detail".into(), Value::String(error.to_owned()));
        json!(["error", error])
    } else {
        json!(["done", "Storage engine is ready"])
    };
    Ok(json!({"result": Value::Object(res), "event": event}))
}

pub fn op_apply_no_release_result(payload: &Value) -> CoreUtilsResult<Value> {
    let old = opt_str(payload, "old_version").unwrap_or("0.0.0");
    let mut res = base_result(old, "tarball");
    res.insert(
        "error".into(),
        Value::String("Could not determine the latest release to download.".into()),
    );
    Ok(Value::Object(res))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_tar_members_rejects_escape_links_and_limits() {
        let ok = op_validate_tar_members(&json!({
            "members": [
                {"name": "wrap/server.py", "is_file": true, "is_dir": false, "size": 100},
                {"name": "wrap/lib", "is_file": false, "is_dir": true, "size": 0},
            ],
            "max_members": 10,
            "max_extract_bytes": 1024,
        }))
        .unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["unpacked_bytes"], 100);

        let link_err = op_validate_tar_members(&json!({
            "members": [
                {"name": "wrap/lib", "is_file": false, "is_dir": false, "size": 0},
            ],
            "max_members": 10,
            "max_extract_bytes": 1024,
        }))
        .unwrap_err();
        assert!(link_err.message.contains("member type"));

        let trav_err = op_validate_tar_members(&json!({
            "members": [
                {"name": "wrap/../../etc/passwd", "is_file": true, "is_dir": false, "size": 5},
            ],
            "max_members": 10,
            "max_extract_bytes": 1024,
        }))
        .unwrap_err();
        assert!(trav_err.message.contains("unsafe release archive path"));

        let win_err = op_validate_tar_members(&json!({
            "members": [
                {"name": "C:\\Windows\\evil.dll", "is_file": true, "is_dir": false, "size": 5},
            ],
            "max_members": 10,
            "max_extract_bytes": 1024,
        }))
        .unwrap_err();
        assert!(win_err.message.contains("unsafe release archive path"));
    }

    #[test]
    fn tarball_progress_formats_bytes_and_speed() {
        let res = op_tarball_format_progress(&json!({
            "loaded": 5120,
            "content_len": 10240,
            "elapsed": 2.0,
        }))
        .unwrap();
        assert_eq!(res["meta"]["pct"], 50);
        assert_eq!(res["meta"]["loaded"], 5120);
        assert_eq!(res["meta"]["total"], 10240);
        assert!(res["detail"].as_str().unwrap().contains("/s"));
    }

    #[test]
    fn git_progress_state_machine_flips_at_100_and_resumes_below_100() {
        let s1 = op_git_progress_step(&json!({
            "phase": "Receiving objects",
            "pct": 100,
            "flipped": false,
        }))
        .unwrap();
        assert_eq!(s1["flipped"], true);
        assert_eq!(s1["events"].as_array().unwrap().len(), 3);
        assert_eq!(s1["events"][1][0], "fetch");
        assert_eq!(s1["events"][1][1], "done");
        assert_eq!(s1["events"][2][0], "pull");
        assert_eq!(s1["events"][2][1], "active");
        assert!(s1["events"][2][3].is_null());

        let s2 = op_git_progress_step(&json!({
            "phase": "Resolving deltas",
            "pct": 40,
            "flipped": true,
        }))
        .unwrap();
        assert_eq!(s2["flipped"], false);
        assert_eq!(s2["events"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn verify_landed_py_integrity_detects_truncation_and_restores_backup() {
        let unique = format!(
            "tofu-su-test-{}-{}",
            std::process::id(),
            Local::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let tmp = std::env::temp_dir().join(unique);
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        let bak = tmp.join("bak");
        fs::create_dir_all(src.join("lib")).unwrap();
        fs::create_dir_all(dst.join("lib")).unwrap();
        fs::create_dir_all(bak.join("lib")).unwrap();
        fs::write(src.join("lib/foo.py"), "NEW CONTENT LONGER\n").unwrap();
        fs::write(dst.join("lib/foo.py"), "").unwrap();
        fs::write(bak.join("lib/foo.py"), "OLD CONTENT\n").unwrap();

        let res = op_verify_landed_py_integrity(&json!({
            "src_root": src.to_string_lossy(),
            "dest_root": dst.to_string_lossy(),
            "backup_dir": bak.to_string_lossy(),
            "overlay_skip_prefixes": [".tofu/", "data/"],
        }))
        .unwrap();
        assert_eq!(res["ok"], false);
        assert_eq!(res["bad"][0][0], "lib/foo.py");
        assert_eq!(res["bad"][0][2], 0);
        assert_eq!(res["bad"][0][3], "restored");
        assert_eq!(
            fs::read_to_string(dst.join("lib/foo.py")).unwrap(),
            "OLD CONTENT\n"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
