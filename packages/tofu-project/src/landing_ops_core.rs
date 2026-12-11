//! Pure-Rust execution, parsing, classification, and formatting engines for
//! `checkout_landing.py`, `branch_landing.py`, `merge_queue.py`, `lanes.py`,
//! and `stale_residue.py`.
//!
//! Zero `unsafe`, zero new crates.

use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{ProjectError, ProjectResult};
use crate::radar_queue_core::{
    mq_classify, mq_fingerprint, mq_paths_fingerprint, mq_refusal_paths,
};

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

fn b64_enc(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn b64_dec(s: &str) -> ProjectResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s.as_bytes())
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))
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

fn stat_key_json(meta: &fs::Metadata) -> Value {
    json!([
        meta.mode() as i64,
        meta.size() as i64,
        stat_mtime_ns(meta),
        stat_ctime_ns(meta),
        meta.ino() as i64,
        meta.dev() as i64,
    ])
}

// ═══════════════════════════════════════════════════════════════════════════
//  checkout_landing
// ═══════════════════════════════════════════════════════════════════════════

/// Parse `ls-tree -r -z` records into ordered entries for `_tree_files`.
pub fn cl_parse_ls_tree_entries(stdout: &str) -> Value {
    let mut entries: Vec<Value> = Vec::new();
    for record in stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some((meta, path)) = record.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let (mode, kind, oid) = (parts[0], parts[1], parts[2]);
        if kind != "blob" || (mode != "100644" && mode != "100755") {
            return json!({
                "ok": false,
                "reason": "generated inputs must be regular files",
                "paths": [path],
            });
        }
        entries.push(json!({"path": path, "mode": mode, "oid": oid}));
    }
    json!({"ok": true, "entries": entries})
}

/// Parse `git cat-file --batch` stdout corresponding to ordered `paths`.
pub fn cl_parse_cat_file_batch(raw_b64: &str, keys: &[String]) -> ProjectResult<Value> {
    let raw = b64_dec(raw_b64)?;
    let mut out = Map::new();
    let mut offset = 0usize;
    for key in keys {
        let Some(nl_rel) = raw[offset..].iter().position(|&b| b == b'\n') else {
            return Err(ProjectError::value("truncated cat-file --batch output"));
        };
        let end = offset + nl_rel;
        let header = std::str::from_utf8(&raw[offset..end]).unwrap_or("");
        let parts: Vec<&str> = header.split_whitespace().collect();
        let size: usize = parts
            .get(2)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| ProjectError::value("invalid cat-file header size"))?;
        let data_start = end + 1;
        let data_end = data_start + size;
        if data_end > raw.len() {
            return Err(ProjectError::value("truncated cat-file blob payload"));
        }
        out.insert(
            key.clone(),
            Value::String(b64_enc(&raw[data_start..data_end])),
        );
        offset = (data_end + 1).min(raw.len());
    }
    Ok(Value::Object(out))
}

/// Inspect checkout path state (`_current`): parent blockers, lstat, optional read.
pub fn cl_read_current(top: &str, path: &str, read: bool) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let parts: Vec<&str> = path.split('/').collect();
    for depth in 1..parts.len() {
        let prefix = parts[..depth].join("/");
        match fs::symlink_metadata(top_p.join(&prefix)) {
            Ok(info) => {
                if (info.mode() & 0o170000) != 0o040000 {
                    return Ok(json!({
                        "kind": "blocked",
                        "fingerprint": ["blocked", prefix, stat_key_json(&info)],
                        "data_b64": "",
                        "executable": false,
                        "blocker": prefix,
                    }));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({
                    "kind": "missing",
                    "fingerprint": ["missing", prefix],
                    "data_b64": "",
                    "executable": false,
                    "blocker": "",
                }));
            }
            Err(e) => return Err(ProjectError::os(format!("lstat {prefix}: {e}"))),
        }
    }
    let full = top_p.join(path);
    let info = match fs::symlink_metadata(&full) {
        Ok(i) => i,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({
                "kind": "missing",
                "fingerprint": ["missing", path],
                "data_b64": "",
                "executable": false,
                "blocker": "",
            }));
        }
        Err(e) => return Err(ProjectError::os(format!("lstat {path}: {e}"))),
    };
    let key = stat_key_json(&info);
    let ft = info.mode() & 0o170000;
    if ft == 0o100000 {
        let data_b64 = if read {
            let bytes =
                fs::read(&full).map_err(|e| ProjectError::os(format!("read {path}: {e}")))?;
            b64_enc(&bytes)
        } else {
            String::new()
        };
        Ok(json!({
            "kind": "file",
            "fingerprint": key,
            "data_b64": data_b64,
            "executable": (info.mode() & 0o100) != 0,
            "blocker": "",
        }))
    } else if ft == 0o120000 {
        let data_b64 = if read {
            let target = fs::read_link(&full)
                .map_err(|e| ProjectError::os(format!("readlink {path}: {e}")))?;
            use std::os::unix::ffi::OsStrExt;
            b64_enc(target.as_os_str().as_bytes())
        } else {
            String::new()
        };
        Ok(json!({
            "kind": "link",
            "fingerprint": key,
            "data_b64": data_b64,
            "executable": false,
            "blocker": "",
        }))
    } else {
        Ok(json!({
            "kind": if ft == 0o040000 { "dir" } else { "other" },
            "fingerprint": key,
            "data_b64": "",
            "executable": false,
            "blocker": "",
        }))
    }
}

/// Apply delete & write steps atomically onto `top` (`checkout_landing._apply`).
pub fn cl_apply_steps(top: &str, steps: &[Value], pid: u32) -> ProjectResult<()> {
    let top_p = Path::new(top);
    let mut deletes: Vec<&str> = steps
        .iter()
        .filter(|s| s.get("action").and_then(Value::as_str) == Some("delete"))
        .filter_map(|s| s.get("path").and_then(Value::as_str))
        .collect();
    deletes.sort_by(|a, b| b.cmp(a));
    for rel in deletes {
        let full = top_p.join(rel);
        let _ = fs::remove_file(&full);
        let mut parent = full.parent();
        while let Some(p) = parent {
            if p == top_p {
                break;
            }
            if fs::remove_dir(p).is_err() {
                break;
            }
            parent = p.parent();
        }
    }
    for step in steps {
        if step.get("action").and_then(Value::as_str) != Some("write") {
            continue;
        }
        let Some(rel) = step.get("path").and_then(Value::as_str) else {
            continue;
        };
        let full = top_p.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ProjectError::os(format!("mkdir {}: {e}", parent.display())))?;
        }
        let fname = full
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tmp = full.with_file_name(format!(".{fname}.git-land-{pid}"));
        let _ = fs::remove_file(&tmp);
        let data = b64_dec(step.get("data_b64").and_then(Value::as_str).unwrap_or(""))?;
        let new_mode = step.get("new_mode").and_then(Value::as_str).or_else(|| {
            step.get("new")
                .and_then(|n| n.get("mode"))
                .and_then(Value::as_str)
        });
        if new_mode == Some("120000") {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            symlink(OsStr::from_bytes(&data), &tmp)
                .map_err(|e| ProjectError::os(format!("symlink {}: {e}", tmp.display())))?;
        } else {
            let executable = step
                .get("executable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mode = if executable { 0o777 } else { 0o666 };
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&tmp)
                .map_err(|e| ProjectError::os(format!("open {}: {e}", tmp.display())))?;
            f.write_all(&data)
                .map_err(|e| ProjectError::os(format!("write {}: {e}", tmp.display())))?;
        }
        fs::rename(&tmp, &full).map_err(|e| {
            ProjectError::os(format!(
                "rename {} -> {}: {e}",
                tmp.display(),
                full.display()
            ))
        })?;
    }
    Ok(())
}

pub fn cl_index_records(steps: &[Value], oid_length: usize) -> String {
    let zero = "0".repeat(oid_length);
    let mut out = String::new();
    for step in steps {
        let Some(path) = step.get("path").and_then(Value::as_str) else {
            continue;
        };
        if let (Some(mode), Some(oid)) = (
            step.get("new_mode").and_then(Value::as_str),
            step.get("new_oid").and_then(Value::as_str),
        ) {
            out.push_str(&format!("{mode} {oid}\t{path}\0"));
        } else {
            out.push_str(&format!("0 {zero}\t{path}\0"));
        }
    }
    out
}

pub(crate) const LOCAL_ADDITION_COLLISION: &str =
    "an untracked or uncommitted file already exists here";

pub fn cl_classify_step(
    old: Option<(&str, &str)>,
    new: Option<(&str, &str)>,
    current: Option<(&str, &str)>,
    is_vite: bool,
) -> Value {
    if current == new {
        return json!({"decision": "keep"});
    }
    if current == old {
        return match new {
            None => json!({"decision": "delete"}),
            Some((mode, _)) => json!({"decision": "write_smudged", "executable": mode == "100755"}),
        };
    }
    if is_vite {
        return match new {
            None => {
                json!({"decision": "vite_delete", "disposed": "regenerated: Vite serving graph"})
            }
            Some((mode, _)) => json!({
                "decision": "vite_write",
                "executable": mode == "100755",
                "disposed": "regenerated: Vite serving graph",
            }),
        };
    }
    let is_reg = |e: Option<(&str, &str)>| matches!(e, Some(("100644" | "100755", _)));
    if is_reg(old) && is_reg(new) && is_reg(current) {
        let ours = current.unwrap().0 == "100755";
        let base = old.unwrap().0 == "100755";
        let theirs = new.unwrap().0 == "100755";
        let executable = if ours == base { theirs } else { ours };
        return json!({"decision": "need_merge", "executable": executable});
    }
    let refusal = if old.is_none() {
        LOCAL_ADDITION_COLLISION
    } else if new.is_none() {
        "the branch deletes this file, which has uncommitted edits"
    } else if current.is_none() {
        "the branch changes this file, which is deleted (uncommitted) in the checkout"
    } else {
        "the file type clashes with uncommitted changes in the checkout"
    };
    json!({"decision": "refuse", "reason": refusal})
}

// ═══════════════════════════════════════════════════════════════════════════
//  branch_landing
// ═══════════════════════════════════════════════════════════════════════════

fn is_jsonc_path(path: &str) -> bool {
    path == "tsconfig.json" || path == "pyrightconfig.json" || path.starts_with(".vscode/")
}

pub fn bl_has_conflict_triplet(data: &[u8]) -> bool {
    let mut state = 0u8; // 0: need <<<, 1: need ===, 2: need >>>
    for line in data.split(|&b| b == b'\n') {
        let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
        match state {
            0 if trimmed.starts_with(b"<<<<<<< ") => state = 1,
            1 if trimmed == b"=======" => state = 2,
            2 if trimmed.starts_with(b">>>>>>> ") => return true,
            _ => {}
        }
    }
    false
}

pub fn bl_parse_blobs_batch(raw_b64: &str, unique_oids: &[String]) -> ProjectResult<Value> {
    let raw = b64_dec(raw_b64)?;
    let mut blobs = Map::new();
    let mut offset = 0usize;
    for oid in unique_oids {
        if offset >= raw.len() {
            break;
        }
        let Some(nl_rel) = raw[offset..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let end = offset + nl_rel;
        let header = String::from_utf8_lossy(&raw[offset..end]);
        let parts: Vec<&str> = header.split_whitespace().collect();
        offset = end + 1;
        if parts.len() >= 3 && parts[1] == "blob" {
            if let Ok(size) = parts[2].parse::<usize>() {
                if offset + size <= raw.len() {
                    blobs.insert(
                        oid.clone(),
                        Value::String(b64_enc(&raw[offset..offset + size])),
                    );
                    offset = (offset + size + 1).min(raw.len());
                }
            }
        }
    }
    Ok(Value::Object(blobs))
}

pub fn bl_sanity_candidates(diff_stdout: &str) -> Vec<Value> {
    let tokens: Vec<&str> = diff_stdout.split('\0').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < tokens.len() {
        let meta = tokens[i];
        let path = tokens[i + 1];
        i += 2;
        if meta.is_empty() || path.is_empty() {
            continue;
        }
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        if parts.len() < 5 {
            continue;
        }
        let (old_mode, new_mode, old_oid, new_oid) = (parts[0], parts[1], parts[2], parts[3]);
        if new_mode != "100644" && new_mode != "100755" {
            continue;
        }
        let is_test = path.starts_with("tests/") || path.contains("/tests/");
        if path.ends_with(".py") || (path.ends_with(".json") && !is_jsonc_path(path)) || !is_test {
            let old_clean = if old_mode == "000000" { "" } else { old_oid };
            out.push(json!([path, old_clean, new_oid]));
        }
    }
    out
}

/// Non-Python-AST structural checks for `_blob_defect`.
/// Returns `{"defect": "...", "need_py_compile": bool}`.
pub fn bl_blob_defect_check(path: &str, data_b64: &str) -> ProjectResult<Value> {
    let data = b64_dec(data_b64)?;
    if data.contains(&0u8) {
        return Ok(json!({"defect": "", "need_py_compile": false}));
    }
    let is_test = path.starts_with("tests/") || path.contains("/tests/");
    if !is_test && bl_has_conflict_triplet(&data) {
        return Ok(
            json!({"defect": "unresolved merge conflict markers", "need_py_compile": false}),
        );
    }
    if path.ends_with(".py") {
        match std::str::from_utf8(&data) {
            Ok(_) => return Ok(json!({"defect": "", "need_py_compile": true})),
            Err(e) => {
                return Ok(json!({
                    "defect": format!("invalid UTF-8: {e}"),
                    "need_py_compile": false,
                }));
            }
        }
    } else if path.ends_with(".json") && !is_jsonc_path(path) {
        match std::str::from_utf8(&data) {
            Err(e) => {
                return Ok(json!({
                    "defect": format!("invalid JSON: {e}"),
                    "need_py_compile": false,
                }));
            }
            Ok(text) => {
                if let Err(e) = serde_json::from_str::<Value>(text) {
                    return Ok(json!({
                        "defect": format!("invalid JSON: {e}"),
                        "need_py_compile": false,
                    }));
                }
            }
        }
    }
    Ok(json!({"defect": "", "need_py_compile": false}))
}

pub fn bl_open_holders(path: &str) -> Option<Vec<String>> {
    let proc_dir = Path::new("/proc");
    if !proc_dir.is_dir() {
        return None;
    }
    let target = fs::canonicalize(path).unwrap_or_else(|_| Path::new(path).to_path_buf());
    let mut holders = Vec::new();
    let Ok(rd) = fs::read_dir(proc_dir) else {
        return Some(holders);
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let mut found = false;
        for fd in fds.flatten() {
            if let Ok(link) = fs::read_link(fd.path()) {
                if link == target {
                    found = true;
                    break;
                }
            }
        }
        if found {
            holders.push(name);
        }
    }
    Some(holders)
}

pub fn bl_busy_lock_decision(
    lock_path: &str,
    now_s: f64,
    initial_ino: Option<u64>,
    initial_mtime_ns: Option<i64>,
    initial_mtime_s: Option<f64>,
    pre_holders: Option<Option<Vec<String>>>,
) -> Value {
    let lp = Path::new(lock_path);
    let (ino, mtime_ns, mtime_s) = match (initial_ino, initial_mtime_ns, initial_mtime_s) {
        (Some(i), Some(ns), Some(s)) => (i, ns, s),
        _ => match fs::metadata(lp) {
            Ok(m) => (
                m.ino(),
                stat_mtime_ns(&m),
                m.mtime() as f64 + (m.mtime_nsec() as f64 / 1_000_000_000.0),
            ),
            Err(_) => return json!({"action": "replan"}),
        },
    };
    let age = now_s - mtime_s;
    let holders = match pre_holders {
        Some(h) => h,
        None => bl_open_holders(lock_path),
    };
    if holders.as_ref().is_some_and(Vec::is_empty) {
        match fs::metadata(lp) {
            Err(_) => return json!({"action": "replan"}),
            Ok(again) => {
                if (again.ino(), stat_mtime_ns(&again)) != (ino, mtime_ns) {
                    return json!({"action": "replan"});
                }
            }
        }
    }
    match holders {
        None => json!({
            "action": "refuse",
            "live_holder": true,
            "reason": format!("{lock_path} is held by another Git process: Git is busy in this checkout"),
            "advice": "Rerun when it finishes.",
        }),
        Some(h) if !h.is_empty() => json!({
            "action": "refuse",
            "live_holder": true,
            "reason": format!("{lock_path} is held by process {}: Git is busy in this checkout", h.join(", ")),
            "advice": "Rerun when it finishes.",
        }),
        Some(_) => json!({
            "action": "refuse",
            "live_holder": false,
            "reason": format!("{lock_path} exists ({age:.0} s old) but no process of this user holds it open; a Git process probably exited while holding it"),
            "advice": "Confirm no Git command is running in this checkout, remove that file (Git requires the same manual step), and rerun.",
        }),
    }
}

pub fn bl_commit_message(
    label: &str,
    target: &str,
    is_branch: bool,
    owner: &str,
    owner_user_id: i64,
) -> String {
    let subject = if is_branch {
        format!("Merge branch '{label}' into {target}")
    } else {
        format!("Merge commit '{label}' into {target}")
    };
    if !is_branch {
        return subject;
    }
    let mut trailers = vec![format!("Tofu-Lane-Branch: {label}")];
    if !owner.is_empty() {
        trailers.push(format!("Tofu-Lane-Owner: {owner}"));
    }
    if owner_user_id > 0 {
        trailers.push(format!("Tofu-Lane-User-Id: {owner_user_id}"));
    }
    format!("{subject}\n\n{}", trailers.join("\n"))
}

pub fn bl_is_retriable(is_verification_regressed: bool, reason: &str) -> bool {
    if is_verification_regressed {
        return true;
    }
    const PATTERNS: &[&str] = &[
        "conflicts with the current branch",
        "generated outputs could not be rebuilt",
        "uncommitted work this landing would overwrite",
        "staged changes",
        "operation is in progress",
        "operation in progress",
        "working tree is stale",
        "reproduces an earlier state",
        "could not be checkpointed",
        "already being landed by another process",
        "index.lock",
    ];
    PATTERNS.iter().any(|p| reason.contains(p))
}

pub fn bl_format_sweep_notes(result: &Value) -> Vec<String> {
    let mut notes = Vec::new();
    if result.get("busy").and_then(Value::as_bool).unwrap_or(false) {
        notes.push("lane sweep: another sweep is running; nothing changed".to_owned());
    }
    if let Some(arr) = result.get("cleaned").and_then(Value::as_array) {
        for item in arr {
            let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
            let outcome = item
                .get("outcome")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("retired");
            notes.push(format!("lane sweep: cleaned {branch} ({outcome})"));
        }
    }
    if let Some(arr) = result.get("saved").and_then(Value::as_array) {
        for item in arr {
            let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
            let wip = item
                .get("wip")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?");
            let kept = if item.get("kept").and_then(Value::as_bool).unwrap_or(false) {
                " (checkout kept)"
            } else {
                ""
            };
            notes.push(format!(
                "lane sweep: saved {branch} at {wip}{kept}; restore with `tofu-project-cli lanes-restore {branch}`"
            ));
        }
    }
    if let Some(arr) = result.get("kept").and_then(Value::as_array) {
        for item in arr {
            let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
            let reason = item.get("reason").and_then(Value::as_str).unwrap_or("None");
            let ahead = item.get("ahead").and_then(Value::as_i64).unwrap_or(0);
            let extra = if ahead > 0 {
                format!(" ({ahead} ahead)")
            } else {
                String::new()
            };
            notes.push(format!("lane sweep: kept {branch}: {reason}{extra}"));
        }
    }
    notes
}

pub fn bl_format_cli_lines(result: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let status = result.get("status").and_then(Value::as_str).unwrap_or("");
    let branch = result.get("branch").and_then(Value::as_str).unwrap_or("");
    let into = result.get("into").and_then(Value::as_str).unwrap_or("");
    if status == "queued" {
        let reason = result.get("reason").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("Queued {branch} for landing on {into}: {reason}."));
        lines.push(
            "The merge queue retries automatically when the branch or shared branch moves; \
             the lane's conversation is asked to resolve a conflict or regression."
                .to_owned(),
        );
        if let Some(paths) = result.get("paths").and_then(Value::as_array) {
            for p in paths.iter().filter_map(Value::as_str) {
                lines.push(format!("  {p}"));
            }
        }
        return lines;
    }
    let pre = result
        .get("preIntegration")
        .and_then(Value::as_str)
        .unwrap_or("");
    let paths_n = result.get("paths").and_then(Value::as_i64).unwrap_or(0);
    if status == "already-merged" {
        lines.push(format!("{branch} is already merged into {into} ({pre})."));
    } else if status == "landable" {
        lines.push(format!(
            "{branch} merges cleanly into {into}: {paths_n} paths would change."
        ));
    } else {
        let commit = result.get("commit").and_then(Value::as_str).unwrap_or("");
        lines.push(format!(
            "Landed {branch} on {into}: merge {commit}; pre-integration tip {pre}; {paths_n} paths changed."
        ));
    }
    if let Some(v) = result.get("verification").and_then(Value::as_object) {
        let vs = v.get("status").and_then(Value::as_str).unwrap_or("");
        let vr = v.get("reason").and_then(Value::as_str).unwrap_or("");
        if vs == "passed" {
            let suffix = if vr.is_empty() {
                String::new()
            } else {
                format!(" ({vr})")
            };
            lines.push(format!("Merged-result verification passed{suffix}."));
        } else if vs == "unavailable" {
            let msg = if vr.is_empty() { "no evidence" } else { vr };
            lines.push(format!(
                "Merged-result verification was unavailable; the landing was published: {msg}"
            ));
        }
    }
    if let Some(carried) = result.get("carried").and_then(Value::as_array) {
        let items: Vec<&str> = carried.iter().filter_map(Value::as_str).collect();
        if !items.is_empty() {
            lines.push(format!(
                "Carried forward uncommitted edits in: {}",
                items.join(", ")
            ));
        }
    }
    if let Some(notified) = result.get("notified").and_then(Value::as_array) {
        for item in notified {
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let writer = item.get("writer").and_then(Value::as_str).unwrap_or("");
            let checkout = item.get("checkout").and_then(Value::as_str).unwrap_or("");
            let who = if !title.is_empty() {
                format!("\"{title}\" ({writer})")
            } else {
                writer.to_owned()
            };
            let paths: Vec<&str> = item
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            lines.push(format!(
                "Notified {who}, whose unlanded work in {checkout} also changes: {}",
                paths.join(", ")
            ));
        }
    }
    for key in ["cleanup", "laneSweep"] {
        if let Some(arr) = result.get(key).and_then(Value::as_array) {
            for note in arr.iter().filter_map(Value::as_str) {
                lines.push(note.to_owned());
            }
        }
    }
    lines
}

// ═══════════════════════════════════════════════════════════════════════════
//  merge_queue
// ═══════════════════════════════════════════════════════════════════════════

pub fn mq_read_doc(path: &str) -> ProjectResult<Value> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"version": 1, "records": {}}));
        }
        Err(e) => {
            return Err(ProjectError::runtime(format!(
                "the merge queue record is unreadable: {e}"
            )));
        }
    };
    let payload: Value = serde_json::from_str(&raw)
        .map_err(|e| ProjectError::runtime(format!("the merge queue record is unreadable: {e}")))?;
    if !payload.is_object() || !payload.get("records").is_some_and(Value::is_object) {
        return Err(ProjectError::runtime(
            "the merge queue record has an unknown shape",
        ));
    }
    Ok(payload)
}

pub fn mq_atomic_write(path: &str, payload: &Value) -> ProjectResult<()> {
    let p = Path::new(path);
    let parent = p
        .parent()
        .ok_or_else(|| ProjectError::os("missing parent for merge queue path"))?;
    fs::create_dir_all(parent)
        .map_err(|e| ProjectError::os(format!("mkdir {}: {e}", parent.display())))?;
    let tmp = parent.join(format!(".tmp-queue-{}", unique_suffix()));
    let bytes = serde_json::to_vec(payload).map_err(|e| ProjectError::value(e.to_string()))?;
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, p)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|e| ProjectError::os(format!("atomic queue write failed: {e}")))
}

#[allow(clippy::too_many_arguments)]
pub fn mq_build_submit_record(
    old: &Value,
    branch: &str,
    checkout: &str,
    owner: &str,
    owner_user_id: i64,
    source: &str,
    trunk: &str,
    reason: &str,
    fingerprint: &str,
    now: i64,
) -> Value {
    let old_obj = old.as_object();
    let old_str = |k: &str| {
        old_obj
            .and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let old_int = |k: &str| {
        old_obj
            .and_then(|m| m.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let repair = if old_str("fingerprint") == fingerprint {
        old_obj
            .and_then(|m| m.get("repair"))
            .and_then(Value::as_object)
            .cloned()
            .map(Value::Object)
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    let eff_checkout = if !checkout.is_empty() {
        checkout
    } else {
        old_str("checkout")
    };
    let eff_owner = if !owner.is_empty() {
        owner
    } else {
        old_str("owner")
    };
    let eff_uid = if owner_user_id != 0 {
        owner_user_id
    } else {
        old_int("ownerUserId")
    };
    let submitted_at = {
        let prev = old_int("submittedAt");
        if prev != 0 {
            prev
        } else {
            now
        }
    };
    json!({
        "version": 1,
        "branch": branch,
        "checkout": eff_checkout,
        "owner": eff_owner,
        "ownerUserId": eff_uid,
        "sourceTip": source,
        "submittedAt": submitted_at,
        "updatedAt": now,
        "state": "queued",
        "reason": reason,
        "paths": [],
        "fingerprint": fingerprint,
        "attempts": old_int("attempts"),
        "repair": repair,
        "verification": {},
        "lastTrunkTip": trunk,
    })
}

pub fn mq_shape_record(record: &Value, branch: &str) -> Value {
    let s = |k: &str, d: &str| {
        record
            .get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or(d)
            .to_owned()
    };
    let i = |k: &str| record.get(k).and_then(Value::as_i64).unwrap_or(0);
    let paths: Vec<String> = record
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let repair = record
        .get("repair")
        .and_then(Value::as_object)
        .cloned()
        .map(Value::Object)
        .unwrap_or_else(|| json!({}));
    let verification = record
        .get("verification")
        .and_then(Value::as_object)
        .cloned()
        .map(Value::Object)
        .unwrap_or_else(|| json!({}));
    json!({
        "branch": s("branch", branch),
        "checkout": s("checkout", ""),
        "owner": s("owner", ""),
        "owner_user_id": i("ownerUserId"),
        "source_tip": s("sourceTip", ""),
        "state": s("state", "queued"),
        "reason": s("reason", ""),
        "error": s("error", ""),
        "paths": paths,
        "fingerprint": s("fingerprint", ""),
        "repair": repair,
        "verification": verification,
        "attempts": i("attempts"),
        "submitted_at": i("submittedAt"),
        "updated_at": i("updatedAt"),
        "started_at": i("startedAt"),
        "heartbeat_at": i("heartbeatAt"),
    })
}

pub fn mq_summary_rows(records_obj: &Map<String, Value>, now: i64) -> Vec<Value> {
    let mut rows: Vec<(i64, String, Value)> = Vec::new();
    for (branch, rec) in records_obj {
        if !rec.is_object() {
            continue;
        }
        let mut shaped = mq_shape_record(rec, branch);
        let sub = shaped
            .get("submitted_at")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let b_name = shaped
            .get("branch")
            .and_then(Value::as_str)
            .unwrap_or(branch)
            .to_owned();
        let started_raw = shaped
            .get("started_at")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let updated = shaped
            .get("updated_at")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let state = shaped.get("state").and_then(Value::as_str).unwrap_or("");
        let started = if started_raw != 0 {
            started_raw
        } else {
            updated
        };
        let elapsed = if state == "processing" && started != 0 {
            (now - started).max(0)
        } else {
            0
        };
        let age = (now - updated).max(0);
        if let Some(m) = shaped.as_object_mut() {
            m.insert("elapsedSeconds".to_owned(), json!(elapsed));
            m.insert("ageSeconds".to_owned(), json!(age));
        }
        rows.push((sub, b_name, shaped));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    rows.into_iter().map(|(_, _, v)| v).collect()
}

pub fn mq_process_result_decision(
    result: &Value,
    trunk: &str,
    source: &str,
    repo_top: &str,
) -> Value {
    let status = result.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "landed" || status == "already-merged" {
        let through = result
            .get("commit")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                result
                    .get("preIntegration")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(source);
        return json!({"action": "clear", "through": through});
    }
    if status == "error" {
        let err_s: String = result
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(800)
            .collect();
        return json!({
            "action": "save",
            "changes": {"state": "queued", "reason": "error", "paths": [], "error": err_s},
            "request_repair": false,
        });
    }
    let raw_paths: Vec<String> = result
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let paths = mq_refusal_paths(&raw_paths);
    let kind = mq_classify(result);
    if kind == "busy" {
        return json!({
            "action": "save",
            "changes": {"state": "queued", "reason": kind, "paths": paths},
            "request_repair": false,
        });
    }
    if kind == "checkout_busy" {
        let pfp = mq_paths_fingerprint(repo_top, &paths);
        let fp = mq_fingerprint(trunk, source, &pfp);
        return json!({
            "action": "save",
            "changes": {"state": "blocked", "reason": kind, "paths": paths, "fingerprint": fp},
            "request_repair": false,
        });
    }
    let verification = result
        .get("verification")
        .and_then(Value::as_object)
        .cloned()
        .map(Value::Object)
        .unwrap_or_else(|| json!({}));
    let err_s: String = result
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(800)
        .collect();
    let fp = mq_fingerprint(trunk, source, "");
    json!({
        "action": "save",
        "changes": {
            "state": "blocked",
            "reason": kind,
            "paths": paths,
            "verification": verification,
            "fingerprint": fp,
            "error": err_s,
        },
        "request_repair": true,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
//  lanes
// ═══════════════════════════════════════════════════════════════════════════

pub fn ln_move_checkout(old: &str, new: &str) -> ProjectResult<Value> {
    let old_p = Path::new(old);
    let new_p = Path::new(new);
    let marker = fs::read_to_string(old_p.join(".git"))
        .map_err(|e| ProjectError::os(format!("read {old}/.git: {e}")))?;
    let trimmed = marker.trim();
    let Some(rest) = trimmed.strip_prefix("gitdir:") else {
        return Err(ProjectError::runtime(format!(
            "{old} is not a linked worktree"
        )));
    };
    let admin = Path::new(rest.trim());
    if !admin.is_absolute() {
        return Ok(json!({"status": "need_git_move"}));
    }
    fs::rename(old_p, new_p)
        .map_err(|e| ProjectError::os(format!("rename {old} -> {new}: {e}")))?;
    if !admin.is_dir() {
        let _ = fs::remove_dir_all(new_p);
        return Ok(json!({"status": "missing_admin"}));
    }
    fs::write(admin.join("gitdir"), format!("{new}/.git\n"))
        .map_err(|e| ProjectError::os(format!("write admin gitdir: {e}")))?;
    Ok(json!({"status": "moved"}))
}

pub fn ln_free_path(root: &str, slug: &str) -> String {
    let root_p = Path::new(root);
    let mut candidate = root_p.join(slug);
    let mut number = 1usize;
    while fs::symlink_metadata(&candidate).is_ok() {
        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            if (meta.mode() & 0o170000) == 0o120000
                && !candidate.exists()
                && fs::remove_file(&candidate).is_ok()
            {
                return candidate.to_string_lossy().into_owned();
            }
        }
        number += 1;
        candidate = root_p.join(format!("{slug}-{number}"));
    }
    candidate.to_string_lossy().into_owned()
}

pub fn ln_unreachable_spares(
    parents: &[String],
    current_real: &str,
    spare_prefix: &str,
) -> Vec<String> {
    let mut to_remove = Vec::new();
    for parent in parents {
        let p = Path::new(parent);
        if !p.is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(p) else {
            continue;
        };
        let mut spares: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(spare_prefix) {
                    Some(e.path().to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .collect();
        spares.sort();
        let start = if parent == current_real { 1 } else { 0 };
        if start < spares.len() {
            to_remove.extend(spares.into_iter().skip(start));
        }
    }
    to_remove
}

// ═══════════════════════════════════════════════════════════════════════════
//  stale_residue
// ═══════════════════════════════════════════════════════════════════════════

pub fn sr_match_discarded_batch(
    candidate_paths: &[String],
    candidate_oids: &HashMap<String, String>,
    discarded: &[Value],
    batch_stdout: &str,
) -> Vec<Value> {
    let records: Vec<Vec<&str>> = batch_stdout
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    let mut matches = Vec::new();
    let mut idx = 0usize;
    let mut matched_paths: HashSet<String> = HashSet::new();
    for path in candidate_paths {
        let oid = candidate_oids.get(path).map(String::as_str).unwrap_or("");
        for (entry_idx, _entry) in discarded.iter().enumerate() {
            let fields = records.get(idx).map(Vec::as_slice).unwrap_or(&[]);
            idx += 1;
            if matched_paths.contains(path) {
                continue;
            }
            if fields.len() >= 2 && fields[1] == "blob" && fields[0] == oid {
                matches.push(json!({"path": path, "entry_index": entry_idx}));
            }
        }
        // Track only after Python confirms `_wrote_it`, so return all matching (path, entry_index) pairs.
        let _ = &mut matched_paths;
    }
    matches
}

pub fn sr_replace_file(
    target: &str,
    data_b64: &str,
    executable: bool,
    pid: u32,
) -> ProjectResult<()> {
    let target_p = Path::new(target);
    let fname = target_p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = target_p.with_file_name(format!(".{fname}.discard-{pid}"));
    let data = b64_dec(data_b64)?;
    let mode = if executable { 0o777 } else { 0o666 };
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .map_err(|e| ProjectError::os(format!("open {}: {e}", tmp.display())))?;
    f.write_all(&data)
        .map_err(|e| ProjectError::os(format!("write {}: {e}", tmp.display())))?;
    drop(f);
    if let Err(e) = fs::rename(&tmp, target_p) {
        let _ = fs::remove_file(&tmp);
        return Err(ProjectError::os(format!("replace {target}: {e}")));
    }
    let _ = BTreeSet::<String>::new();
    Ok(())
}
