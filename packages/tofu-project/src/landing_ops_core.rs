//! Pure-Rust execution, parsing, classification, and formatting engines for
//! `checkout_landing`, `branch_landing`, `merge_queue`, `lanes`,
//! and `stale_residue`.
//!
//! Zero `unsafe`, zero new crates.

use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{ProjectError, ProjectResult};
use crate::radar_queue_core::{
    mq_classify, mq_fingerprint, mq_paths_fingerprint, mq_refusal_paths,
};

fn b64_enc(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn b64_dec(s: &str) -> ProjectResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s.as_bytes())
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))
}

fn stat_mtime_ns(meta: &fs::Metadata) -> i64 {
    crate::fs_compat::meta_mtime_ns(meta)
}

fn stat_ctime_ns(meta: &fs::Metadata) -> i64 {
    crate::fs_compat::meta_ctime_ns(meta)
}

fn stat_key_json(meta: &fs::Metadata) -> Value {
    json!([
        crate::fs_compat::meta_mode(meta) as i64,
        meta.len() as i64,
        stat_mtime_ns(meta),
        stat_ctime_ns(meta),
        crate::fs_compat::meta_ino(meta) as i64,
        crate::fs_compat::meta_dev(meta) as i64,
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
                if (crate::fs_compat::meta_mode(&info) & 0o170000) != 0o040000 {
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
    let mode = crate::fs_compat::meta_mode(&info);
    let ft = mode & 0o170000;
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
            "executable": (mode & 0o100) != 0,
            "blocker": "",
        }))
    } else if ft == 0o120000 {
        let data_b64 = if read {
            let target = fs::read_link(&full)
                .map_err(|e| ProjectError::os(format!("readlink {path}: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                b64_enc(target.as_os_str().as_bytes())
            }
            #[cfg(not(unix))]
            {
                b64_enc(target.to_string_lossy().as_bytes())
            }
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

/// The boundary a landing hits when this process cannot write the target
/// checkout's working tree: the one write landing cannot avoid. Merge commits,
/// refs and the private index all live under `<checkout>/.git`, which a worker
/// write ruleset grants (a linked worktree's common dir), but the tree sync does
/// not. Landing must name that boundary instead of dying on a raw `EACCES`
/// after it has already created the merge commit.
pub const CANNOT_WRITE_TARGET_CHECKOUT: &str = "cannot-write-target-checkout";

static WRITE_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

/// The exact command a caller whose write ruleset includes `checkout` runs to
/// land `branch`; a landing refused for `cannot-write-target-checkout` prints
/// this so the recovery is a copy-paste, never a guess.
pub fn cl_land_command(branch: &str, checkout: &Path) -> String {
    format!(
        "tofu-project-cli land {branch} --into {}",
        checkout.display()
    )
}

/// The recovery command for an interrupted landing on a checkout this process
/// cannot write.
pub fn cl_recover_command(checkout: &Path) -> String {
    format!(
        "tofu-project-cli recover-landing --into {}",
        checkout.display()
    )
}

/// One directory landing must create, replace or remove files in, and the
/// refusal the kernel gave when this process tried to write there.
pub struct TargetWriteDenial {
    pub dir: PathBuf,
    /// The `open(O_CREAT)` refusal, verbatim (`Permission denied (os error 13)`).
    pub error: String,
    /// The directory's permission bits, so a reader can tell a mode-bit refusal
    /// from one a write ruleset (Landlock in this deployment) imposed on a
    /// directory whose own mode already grants the write.
    pub mode: u32,
}

impl TargetWriteDenial {
    /// Whether the directory's own mode grants the owner the write landing
    /// needs: then the denial cannot come from DAC.
    fn mode_grants_write(&self) -> bool {
        self.mode & 0o200 != 0
    }

    /// Why the write was refused, at the precision the evidence supports.
    pub fn detail(&self) -> String {
        if self.mode_grants_write() {
            format!(
                "this process cannot create a file in {} ({}); the directory's mode ({:o}) grants \
                 its owner that write, so the refusal comes from the write ruleset confining this \
                 process (Landlock in this deployment), not from the directory's mode bits",
                self.dir.display(),
                self.error,
                self.mode & 0o7777,
            )
        } else {
            format!(
                "this process cannot create a file in {} ({}); the directory's mode ({:o}) does \
                 not grant it",
                self.dir.display(),
                self.error,
                self.mode & 0o7777,
            )
        }
    }
}

/// The directory a landing would write `path` into: its parent, or the nearest
/// ancestor that already exists when the landing creates the parent itself.
fn cl_write_dir(top: &Path, path: &Path) -> Option<PathBuf> {
    let mut dir = path.parent()?;
    loop {
        if dir.is_dir() {
            return Some(dir.to_path_buf());
        }
        if dir == top {
            return None;
        }
        dir = dir.parent()?;
    }
}

/// Prove this process can create a regular file in `dir`, and say why not when
/// it cannot. Landing's only unavoidable write is exactly this one.
pub fn cl_dir_write_denial(dir: &Path) -> Option<TargetWriteDenial> {
    match unnamed_dir_probe(dir) {
        Some(Ok(())) => None,
        Some(Err(denial)) => Some(denial),
        None => named_dir_probe(dir),
    }
}

fn write_denial_at(dir: &Path, error: String) -> TargetWriteDenial {
    TargetWriteDenial {
        dir: dir.to_path_buf(),
        error,
        mode: fs::metadata(dir)
            .map(|meta| crate::fs_compat::meta_mode(&meta))
            .unwrap_or(0),
    }
}

#[cfg(target_os = "linux")]
fn errno_text(errno: rustix::io::Errno) -> String {
    std::io::Error::from_raw_os_error(errno.raw_os_error()).to_string()
}

/// Create a file in `dir` without leaving one behind: an unnamed `O_TMPFILE`
/// open asks the kernel the only question landing needs — may this process add a
/// regular file here? — and `None` reports that the platform or file system
/// cannot answer it.
#[cfg(target_os = "linux")]
fn unnamed_dir_probe(dir: &Path) -> Option<Result<(), TargetWriteDenial>> {
    use rustix::fs::{open, Mode, OFlags};
    match open(
        dir,
        OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::from(0o600),
    ) {
        Ok(fd) => {
            drop(fd);
            Some(Ok(()))
        }
        // The platform or file system cannot answer the unnamed question.
        Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::INVAL | rustix::io::Errno::ISDIR) => {
            None
        }
        Err(errno) => Some(Err(write_denial_at(dir, errno_text(errno)))),
    }
}

#[cfg(not(target_os = "linux"))]
fn unnamed_dir_probe(_dir: &Path) -> Option<Result<(), TargetWriteDenial>> {
    None
}

/// The named fallback for file systems without `O_TMPFILE`. Every attempt gets
/// its own name so a refused removal can never be mistaken for a refused write.
fn named_dir_probe(dir: &Path) -> Option<TargetWriteDenial> {
    for _ in 0..64 {
        let seq = WRITE_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = dir.join(format!(".tofu-write-probe-{}-{seq}", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        crate::fs_compat::set_open_mode(&mut opts, 0o600);
        match opts.open(&probe) {
            Ok(_) => {
                let _ = fs::remove_file(&probe);
                return None;
            }
            // Another probe of this process already owns that name: the
            // directory accepted the creation, so it is writable.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Some(write_denial_at(dir, error.to_string())),
        }
    }
    None
}

/// Prove this process can perform the only write a checkout landing needs:
/// creating, replacing or removing the working-tree entries in `paths` (the
/// paths the planned merge touches). Returns the first directory the kernel
/// refuses so a landing can name what it cannot do before it does anything.
pub fn cl_target_write_denial(top: &Path, paths: &[String]) -> Option<TargetWriteDenial> {
    let mut probed: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in paths {
        let dir = cl_write_dir(top, &top.join(rel))?;
        if probed.insert(dir.clone()) {
            if let Some(denial) = cl_dir_write_denial(&dir) {
                return Some(denial);
            }
        }
    }
    None
}

/// Apply delete & write steps atomically onto `top` (`checkout_landing._apply`).
pub fn cl_apply_steps(top: &str, steps: &[Value], pid: u32) -> ProjectResult<()> {
    let top_p = Path::new(top);
    // A plan this process cannot write must fail as a named refusal, never as a
    // raw errno halfway through the file set.
    let planned: Vec<String> = steps
        .iter()
        .filter(|step| matches!(step["action"].as_str(), Some("write" | "delete")))
        .filter_map(|step| step["path"].as_str().map(str::to_owned))
        .collect();
    if let Some(denial) = cl_target_write_denial(top_p, &planned) {
        return Err(ProjectError::permission(format!(
            "{CANNOT_WRITE_TARGET_CHECKOUT}: {}",
            denial.detail()
        )));
    }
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
            #[cfg(unix)]
            {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt;
                std::os::unix::fs::symlink(OsStr::from_bytes(&data), &tmp)
                    .map_err(|e| ProjectError::os(format!("symlink {}: {e}", tmp.display())))?;
            }
            #[cfg(not(unix))]
            {
                let target = std::str::from_utf8(&data).map_err(|e| {
                    ProjectError::os(format!("symlink target utf8 {}: {e}", tmp.display()))
                })?;
                crate::fs_compat::symlink_auto(Path::new(target), &tmp)
                    .map_err(|e| ProjectError::os(format!("symlink {}: {e}", tmp.display())))?;
            }
        } else {
            let executable = step
                .get("executable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mode = if executable { 0o777 } else { 0o666 };
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            crate::fs_compat::set_open_mode(&mut opts, mode);
            let mut f = opts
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
    if let (
        Some((old_mode @ ("100644" | "100755"), _)),
        Some((new_mode @ ("100644" | "100755"), _)),
        Some((cur_mode @ ("100644" | "100755"), _)),
    ) = (old, new, current)
    {
        let ours = cur_mode == "100755";
        let base = old_mode == "100755";
        let theirs = new_mode == "100755";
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
                crate::fs_compat::meta_ino(&m),
                stat_mtime_ns(&m),
                crate::fs_compat::meta_mtime_secs_f64(&m),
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
                if (crate::fs_compat::meta_ino(&again), stat_mtime_ns(&again)) != (ino, mtime_ns) {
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

/// The merge queue's own empty but valid document.
pub fn mq_empty_doc() -> Value {
    json!({"version": 1, "records": {}})
}

fn mq_parse_doc(bytes: &[u8]) -> Result<Value, String> {
    let payload: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !payload.is_object() || !payload.get("records").is_some_and(Value::is_object) {
        return Err("the merge queue record has an unknown shape".into());
    }
    Ok(payload)
}

/// Read the landing intents.
///
/// A truncated, zero-length or unparsable document is quarantined as
/// `tofu-merge-queue.json.corrupt-<ts>`, one structured line is appended to
/// `tofu-merge-queue.json.recovery.jsonl`, and the intents are served from the
/// last known good document the queue last published. Only when that copy is
/// missing as well does the queue report an empty document, which is a valid
/// state: the driver then reconciles the branches that still exist in Git.
pub fn mq_read_doc(path: &str) -> ProjectResult<Value> {
    let loaded = crate::state_file::load_document(
        Path::new(path),
        "merge-queue",
        mq_parse_doc,
        mq_empty_doc,
    )
    .map_err(|e| ProjectError::runtime(format!("the merge queue record is unreadable: {e}")))?;
    if let Some(recovery) = loaded.recovery {
        eprintln!(
            "tofu: recovered the landing queue from {} at {} ({})",
            recovery.restored.as_str(),
            recovery.store.display(),
            recovery.detail
        );
    }
    Ok(loaded.value)
}

pub fn mq_atomic_write(path: &str, payload: &Value) -> ProjectResult<()> {
    let bytes = serde_json::to_vec(payload).map_err(|e| ProjectError::value(e.to_string()))?;
    crate::state_file::write_document(Path::new(path), "merge-queue", &bytes)
        .map_err(|e| ProjectError::os(format!("atomic queue write failed: {e}")))
}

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
    // This file is the worktree registration Git itself reads: a truncated
    // write here leaves the checkout unusable, so it is published atomically.
    crate::state_file::write_atomic(&admin.join("gitdir"), format!("{new}/.git\n").as_bytes())
        .map_err(|e| ProjectError::os(format!("write admin gitdir: {e}")))?;
    Ok(json!({"status": "moved"}))
}

pub fn ln_free_path(root: &str, slug: &str) -> String {
    let root_p = Path::new(root);
    let mut candidate = root_p.join(slug);
    let mut number = 1usize;
    while fs::symlink_metadata(&candidate).is_ok() {
        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            if (crate::fs_compat::meta_mode(&meta) & 0o170000) == 0o120000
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
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    crate::fs_compat::set_open_mode(&mut opts, mode);
    let mut f = opts
        .open(&tmp)
        .map_err(|e| ProjectError::os(format!("open {}: {e}", tmp.display())))?;
    f.write_all(&data)
        .map_err(|e| ProjectError::os(format!("write {}: {e}", tmp.display())))?;
    drop(f);
    if let Err(e) = fs::rename(&tmp, target_p) {
        let _ = fs::remove_file(&tmp);
        return Err(ProjectError::os(format!("replace {target}: {e}")));
    }
    Ok(())
}

// ============================================================================
// Checkout / branch landing planning & conflict helpers
// ============================================================================

pub fn cl_entry_of(
    kind: &str,
    data_b64: &str,
    executable: bool,
    oid: &str,
    file_mode: bool,
    old_mode: Option<&str>,
    new_mode: Option<&str>,
    use_sha256: bool,
) -> ProjectResult<Option<Value>> {
    if kind == "link" {
        let data = b64_dec(data_b64)?;
        let header = format!("blob {}\0", data.len());
        let hex = if use_sha256 {
            let mut h = Sha256::new();
            h.update(header.as_bytes());
            h.update(&data);
            format!("{:x}", h.finalize())
        } else {
            let mut buf = Vec::with_capacity(header.len() + data.len());
            buf.extend_from_slice(header.as_bytes());
            buf.extend_from_slice(&data);
            let digest = crate::dispatch_changes_budget::sha1_bytes(&buf);
            let mut out = String::with_capacity(40);
            for b in digest {
                out.push_str(&format!("{b:02x}"));
            }
            out
        };
        return Ok(Some(json!({"mode": "120000", "oid": hex})));
    }
    if kind != "file" {
        return Ok(None);
    }
    let mode = if file_mode {
        if executable {
            "100755"
        } else {
            "100644"
        }
    } else {
        old_mode
            .filter(|m| *m != "120000")
            .or_else(|| new_mode.filter(|m| *m != "120000"))
            .unwrap_or("100644")
    };
    Ok(Some(json!({"mode": mode, "oid": oid})))
}

pub fn cl_filter_plan_changes(changes: &[Value]) -> Value {
    let mut kept = Vec::new();
    let mut refusals = Vec::new();
    for row in changes {
        let Some(arr) = row.as_array() else { continue };
        if arr.len() != 3 {
            continue;
        }
        let path = arr[0].as_str().unwrap_or("");
        let bad_mode = [1usize, 2usize].iter().any(|&idx| {
            arr[idx]
                .as_object()
                .and_then(|o| o.get("mode"))
                .and_then(Value::as_str)
                .map(|m| !matches!(m, "100644" | "100755" | "120000"))
                .unwrap_or(false)
        });
        if path.contains('\n') || bad_mode {
            refusals.push(json!([
                path,
                "submodules and newline paths are not supported"
            ]));
        } else {
            kept.push(row.clone());
        }
    }
    json!({"kept": kept, "refusals": refusals})
}

pub fn cl_finish_generated_steps(
    output_paths: &[String],
    observed_meta: &Map<String, Value>,
    existing_steps: &Map<String, Value>,
    before_entries: &Map<String, Value>,
    committed_entries: &Map<String, Value>,
    outputs_b64: &Map<String, Value>,
    current_b64: &Map<String, Value>,
    committed_b64: &Map<String, Value>,
    before_b64: &Map<String, Value>,
) -> Value {
    let mut actions = Vec::new();
    for path in output_paths {
        let Some(state) = observed_meta.get(path).and_then(Value::as_object) else {
            continue;
        };
        let kind = state.get("kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "file" | "missing") {
            return json!({
                "ok": false,
                "reason": "generated output has an unsafe file type",
                "paths": [path],
            });
        }
        let existing_step = existing_steps.get(path);
        let is_new = existing_step.is_none();
        if is_new
            && outputs_b64.get(path) == current_b64.get(path)
            && committed_b64.get(path) == before_b64.get(path)
        {
            continue;
        }
        let (old_mode, new_mode) = match existing_step {
            None => (
                before_entries
                    .get(path)
                    .and_then(|e| e.get("mode"))
                    .and_then(Value::as_str),
                committed_entries
                    .get(path)
                    .and_then(|e| e.get("mode"))
                    .and_then(Value::as_str),
            ),
            Some(st) => (
                st.get("old_mode").and_then(Value::as_str),
                st.get("new_mode").and_then(Value::as_str),
            ),
        };
        let state_exec = state
            .get("executable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let base_exec = old_mode == Some("100755");
        let new_exec = new_mode == Some("100755");
        let executable = if kind == "file" && state_exec != base_exec {
            state_exec
        } else {
            new_exec
        };
        let data = outputs_b64.get(path);
        let carried = data != committed_b64.get(path) || executable != new_exec;
        let action = if data == current_b64.get(path) && executable == state_exec {
            "keep"
        } else if data.is_none() {
            "delete"
        } else {
            "write"
        };
        actions.push(json!({
            "path": path,
            "is_new": is_new,
            "executable": executable,
            "carried": carried,
            "data_b64": data.and_then(Value::as_str).unwrap_or(""),
            "action": action,
        }));
    }
    json!({"ok": true, "actions": actions})
}

pub fn bl_merge_conflict_advice(
    unmerged_stdout: &str,
    merged_stdout: &str,
    all_generated: bool,
    paths_override: Option<&[String]>,
) -> Value {
    let paths: Vec<String> = match paths_override {
        Some(p) => p.to_vec(),
        None => {
            let mut set = BTreeSet::new();
            for entry in unmerged_stdout.split('\0') {
                if let Some((_, p)) = entry.split_once('\t') {
                    set.insert(p.to_owned());
                }
            }
            set.into_iter().collect()
        }
    };
    let advice = bl_conflict_advice(!paths.is_empty() && all_generated);
    let display_paths = if !paths.is_empty() {
        paths
    } else {
        merged_stdout
            .lines()
            .filter(|l| l.starts_with("CONFLICT"))
            .map(str::to_owned)
            .collect()
    };
    json!({"paths": display_paths, "advice": advice})
}

pub fn bl_conflict_plan(partial_tree: &str, stage_records: &[String]) -> Value {
    let mut path_set: BTreeSet<String> = BTreeSet::new();
    for rec in stage_records {
        if let Some((_, p)) = rec.split_once('\t') {
            path_set.insert(p.to_owned());
        }
    }
    let paths: Vec<String> = path_set.into_iter().collect();
    let zero = "0".repeat(partial_tree.len());
    let mut removals = String::new();
    for p in &paths {
        removals.push_str(&format!("0 {zero}\t{p}\0"));
    }
    let mut stage_stdin = String::new();
    for rec in stage_records {
        stage_stdin.push_str(rec);
        stage_stdin.push('\0');
    }
    json!({
        "paths": paths,
        "removals": removals,
        "stage_stdin": stage_stdin,
    })
}

pub fn bl_conflict_advice(all_generated: bool) -> String {
    if all_generated {
        "Only generated files conflict. Merge the current branch into the worktree branch, \
         regenerate these files from the merged sources with their generators (never hand-merge \
         them), run their checks, commit there, then rerun."
            .to_owned()
    } else {
        "Merge the current branch into the worktree branch, resolve and commit there, then rerun."
            .to_owned()
    }
}

pub fn bl_classify_merge_tree(returncode: i64, stdout: &str, stderr: &str) -> Value {
    if returncode == 0 {
        let tree = stdout.split('\0').next().unwrap_or("").trim();
        return json!({"status": "ok", "tree": tree});
    }
    if returncode == 1 {
        let tokens: Vec<String> = stdout
            .split('\0')
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect();
        if tokens.is_empty() {
            return json!({"status": "error", "detail": "git merge-tree reported a conflict with empty output"});
        }
        return json!({
            "status": "conflict",
            "partial_tree": tokens[0].trim(),
            "stage_records": tokens[1..],
        });
    }
    let err_raw = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let lower = err_raw.to_lowercase();
    if lower.contains("unrelated histories") {
        return json!({"status": "unrelated"});
    }
    if returncode == 129 || lower.contains("unknown option") {
        return json!({"status": "unsupported"});
    }
    let clipped: String = err_raw.chars().take(800).collect();
    json!({"status": "error", "detail": format!("git merge-tree failed: {clipped}")})
}

// ============================================================================
// Lane formatting, cleanup, remove, and restore helpers
// ============================================================================

pub fn ln_format_lane_row(
    branch: &str,
    checkout: &str,
    counts_stdout: &str,
    uncommitted: usize,
    saved: &str,
    landing: Option<&str>,
) -> Value {
    let parts: Vec<&str> = counts_stdout.split_whitespace().collect();
    let (behind, ahead) = if parts.len() == 2 {
        (
            parts[0]
                .parse::<i64>()
                .ok()
                .map(Value::from)
                .unwrap_or(Value::Null),
            parts[1]
                .parse::<i64>()
                .ok()
                .map(Value::from)
                .unwrap_or(Value::Null),
        )
    } else {
        (Value::Null, Value::Null)
    };
    let saved_short: String = saved.chars().take(12).collect();
    let mut obj = Map::new();
    obj.insert("branch".into(), Value::String(branch.to_owned()));
    obj.insert("checkout".into(), Value::String(checkout.to_owned()));
    obj.insert("behind".into(), behind);
    obj.insert("ahead".into(), ahead);
    obj.insert("uncommitted".into(), Value::from(uncommitted));
    obj.insert("savedWork".into(), Value::String(saved_short));
    if let Some(l) = landing {
        obj.insert("landing".into(), Value::String(l.to_owned()));
    }
    Value::Object(obj)
}

pub fn ln_cleanup_dry_run_entry(
    branch: &str,
    checkout: &str,
    dirty: bool,
    wip: &str,
    wip_contained: bool,
) -> Value {
    let wip_short: String = wip.chars().take(12).collect();
    if dirty {
        json!({
            "bucket": "saved",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "wip": wip_short,
                "kept": true,
                "reason": "unmerged-working-tree",
                "outcome": "would-save",
            }
        })
    } else if !wip.is_empty() && !wip_contained {
        json!({
            "bucket": "saved",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "wip": wip_short,
                "outcome": "would-save",
            }
        })
    } else {
        json!({
            "bucket": "cleaned",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "outcome": "would-clean",
            }
        })
    }
}

pub fn ln_cleanup_wip_ref_entry(branch: &str, wip: &str, contained: bool, dry_run: bool) -> Value {
    let wip_short: String = wip.chars().take(12).collect();
    if dry_run {
        json!({
            "bucket": if contained { "cleaned" } else { "saved" },
            "drop_wip": false,
            "entry": {
                "branch": branch,
                "checkout": "",
                "wip": wip_short,
                "outcome": if contained { "would-drop-wip" } else { "would-save" },
            }
        })
    } else if contained {
        json!({
            "bucket": "cleaned",
            "drop_wip": true,
            "entry": {
                "branch": branch,
                "checkout": "",
                "outcome": "wip-dropped",
            }
        })
    } else {
        json!({
            "bucket": "saved",
            "drop_wip": false,
            "entry": {
                "branch": branch,
                "checkout": "",
                "wip": wip_short,
                "reason": "unmerged-wip",
            }
        })
    }
}

pub fn ln_remove_precheck(
    branch: &str,
    trunk: &str,
    tip: &str,
    checkout: Option<&str>,
    is_lane: bool,
    ahead: i64,
    saved: &str,
) -> ProjectResult<()> {
    if tip.is_empty() {
        return Err(ProjectError::runtime(format!(
            "branch {branch} does not exist"
        )));
    }
    let Some(co) = checkout else {
        return Err(ProjectError::runtime(format!(
            "branch {branch} has no lane checkout; give it one with \
             `tofu-project-cli lanes-restore {branch}` first"
        )));
    };
    if !is_lane {
        return Err(ProjectError::runtime(format!(
            "branch {branch} is checked out in {co}, which is not a lane"
        )));
    }
    if ahead != 0 {
        let plural = if ahead > 1 { "s" } else { "" };
        let trunk_short = trunk.strip_prefix("refs/heads/").unwrap_or(trunk);
        return Err(ProjectError::runtime(format!(
            "lane {branch} has {ahead} commit{plural} {trunk_short} does not contain; \
             land it with `tofu-project-cli land {branch}`"
        )));
    }
    if !saved.is_empty() {
        let short = &saved[..saved.len().min(12)];
        return Err(ProjectError::runtime(format!(
            "lane {branch} has saved uncommitted work at refs/tofu/lanes/{branch}; \
             inspect it with `git show {short}`"
        )));
    }
    Ok(())
}

pub fn ln_restore_status_message(
    wip: &str,
    recovered: bool,
    wip_parent_matches_tip: bool,
    replayed: Option<&str>,
) -> Value {
    if wip.is_empty() {
        let msg = if recovered {
            "recovered the branch from its saved work; no working tree was saved"
        } else {
            "restored; no uncommitted work was saved"
        };
        return json!({"apply": false, "message": msg});
    }
    let wshort = &wip[..wip.len().min(12)];
    if !wip_parent_matches_tip {
        return json!({
            "apply": false,
            "message": format!(
                "restored; the saved uncommitted work ({wshort}) predates the \
                 branch tip, inspect it with `git show {wshort}`"
            ),
        });
    }
    if let Some(rep) = replayed {
        let rshort = &rep[..rep.len().min(12)];
        return json!({
            "apply": false,
            "message": format!(
                "restored; the saved work ({wshort}) reproduces the tree of \
                 {rshort}, a state this lane already left, so it was not applied"
            ),
        });
    }
    let msg = if recovered {
        "recovered the branch and its saved uncommitted work"
    } else {
        "restored with its saved uncommitted work"
    };
    json!({"apply": true, "message": msg})
}

pub fn ln_cleanup_guard_entry(
    branch: &str,
    checkout: &str,
    checkout_real: &str,
    cwd_real: &str,
    in_skip: bool,
    in_active: bool,
) -> Value {
    let cwd_inside = cwd_real == checkout_real
        || (!checkout_real.is_empty()
            && cwd_real.starts_with(checkout_real)
            && (checkout_real.ends_with('/')
                || cwd_real.as_bytes().get(checkout_real.len()) == Some(&b'/')));
    let reason = if cwd_inside {
        Some("current-checkout")
    } else if in_skip {
        Some("requested")
    } else if in_active {
        Some("active-binding")
    } else {
        None
    };
    match reason {
        Some(r) => json!({"branch": branch, "checkout": checkout, "reason": r}),
        None => Value::Null,
    }
}

pub fn ln_cleanup_finalize_entry(
    branch: &str,
    checkout: &str,
    outcome: &str,
    wip_unmerged: bool,
    saved_wip: &str,
    wip: &str,
    delete_rc: i64,
    delete_stderr: &str,
) -> Value {
    if outcome == "kept" {
        return json!({
            "bucket": "kept",
            "entry": {"branch": branch, "checkout": checkout, "reason": "retire-kept"},
            "drop_wip": false,
        });
    }
    if wip_unmerged {
        let chosen = if !saved_wip.is_empty() {
            saved_wip
        } else {
            wip
        };
        let short = &chosen[..chosen.len().min(12)];
        let reason = if !saved_wip.is_empty() {
            "unmerged-working-tree"
        } else {
            "unmerged-wip"
        };
        return json!({
            "bucket": "saved",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "wip": short,
                "outcome": outcome,
                "reason": reason,
            },
            "drop_wip": false,
        });
    }
    if delete_rc != 0 {
        let trimmed = delete_stderr.trim();
        let detail: String = trimmed.chars().take(300).collect();
        return json!({
            "bucket": "kept",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "reason": "branch-delete-failed",
                "detail": detail,
            },
            "drop_wip": false,
        });
    }
    json!({
        "bucket": "cleaned",
        "entry": {"branch": branch, "checkout": checkout, "outcome": outcome},
        "drop_wip": !wip.is_empty() || !saved_wip.is_empty(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_remove_precheck_and_restore_status() {
        let missing = ln_remove_precheck("feat", "refs/heads/main", "", None, false, 0, "")
            .expect_err("missing branch tip must fail");
        assert!(
            matches!(missing, ProjectError::Runtime(ref msg) if msg.contains("branch feat does not exist")),
            "unexpected error: {missing:?}"
        );
        ln_remove_precheck("feat", "refs/heads/main", "abc", Some("/w"), true, 0, "")
            .expect("clean lane with 0 ahead commits passes precheck");
        let msg = ln_restore_status_message("abcdef1234567890", false, false, None);
        assert_eq!(msg["apply"], false);
        assert!(msg["message"].as_str().unwrap().contains("abcdef123456"));
    }

    #[test]
    fn cl_entry_of_symlink_sha1() {
        let b64 = b64_enc(b"target/path");
        let e = cl_entry_of("link", &b64, false, "", true, None, None, false)
            .unwrap()
            .unwrap();
        assert_eq!(e["mode"], "120000");
        assert_eq!(e["oid"].as_str().unwrap().len(), 40);
    }
}
