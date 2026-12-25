//! Native Rust API v4 handlers for conversation workspace shadow-git time-travel
//! checkpoints, authoritative diffs, single-file revert, and branch-and-rewind:
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/checkpoints`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/checkpoints/{checkpoint_id}/diff`
//! - `POST` `/api/v4/conversations/{conv_id}/checkpoints/{checkpoint_id}/revert-file`
//! - `POST` `/api/v4/conversations/{conv_id}/checkpoints/{checkpoint_id}/rewind`
//!
//! Security & enterprise invariants (Design Principle 1):
//! - Default-deny authn/authz: requires an authenticated [`AuthContext`] with
//!   positive `owner_id` and the `"conversations"` scope; foreign or missing
//!   conversations fail closed as `404 Not Found`.
//! - Tenant-aware workspace binding: managed workspace bindings are verified
//!   against `(owner_id, tenant_id)`, multi-tenant sessions confine workspaces
//!   under the tenant runtime root, and system roots are always refused.
//! - Zero path traversal: every file filter, revert target, rewind path, and
//!   restored symlink is strictly confined inside the canonical workspace root
//!   and can never touch `.git/`.
//! - Single HTTP/Web checkpoint authority for list, diff, single-file revert,
//!   and branch-and-rewind routes with exact on-disk store parity
//!   (`<data_dir>/shadow-checkpoints/<sha256[..16]>`) and `.lock` coordination
//!   alongside `tofu-core-rs`'s Turn-capture `ShadowGitCheckpointService` (kept
//!   decoupled from `tofu-core-rs` to avoid adding a heavy engine dependency to
//!   `tofu-front-host`).

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use http::{HeaderMap, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;
use tofu_paper::build_runner::toolchain::{
    helper_subprocess_timeout, run_command_bounded, subprocess_output_max_bytes, BoundedOutput,
};

use crate::auth::AuthContext;
use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_to_string_bounded, BoundedReadError,
};
use crate::routes::{
    optional_bool, optional_list_str, optional_str, parse_json_body, parse_query_pairs,
    percent_decode_segment, query_param, require_owner_id, require_principal, sha256_hex,
    tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    FileMutexLease, NativeRoutes,
};
use crate::BoxBody;

const EMPTY_TREE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const DEFAULT_SHADOW_EXCLUDES: &str = "\
.git
.git/
target/
node_modules/
.venv/
__pycache__/
";
const FORBIDDEN_WORKSPACE_ROOTS: [&str; 14] = [
    "/", "/etc", "/usr", "/bin", "/sbin", "/boot", "/sys", "/proc", "/dev", "/var", "/lib",
    "/lib32", "/lib64", "/root",
];

static SHADOW_INDEX_NONCE: AtomicU64 = AtomicU64::new(1);

// ── Route matching ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum CheckpointRoute {
    List {
        conv_id: String,
    },
    Diff {
        conv_id: String,
        checkpoint_id: String,
    },
    RevertFile {
        conv_id: String,
        checkpoint_id: String,
    },
    Rewind {
        conv_id: String,
        checkpoint_id: String,
    },
}

fn match_route(method: &Method, path: &str) -> Option<CheckpointRoute> {
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.first().is_none_or(|s| s.is_empty()) {
        return None;
    }
    let conv_id = percent_decode_segment(segs[0])?;
    if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains('\0') {
        return None;
    }
    match (method, segs.as_slice()) {
        (&Method::GET | &Method::HEAD, [_, "checkpoints"]) => {
            Some(CheckpointRoute::List { conv_id })
        }
        (&Method::GET | &Method::HEAD, [_, "checkpoints", raw_cp, "diff"])
            if !raw_cp.is_empty() =>
        {
            let checkpoint_id = percent_decode_segment(raw_cp)?;
            if checkpoint_id.is_empty()
                || checkpoint_id.contains('/')
                || checkpoint_id.contains('\0')
            {
                return None;
            }
            Some(CheckpointRoute::Diff {
                conv_id,
                checkpoint_id,
            })
        }
        (&Method::POST, [_, "checkpoints", raw_cp, "revert-file"]) if !raw_cp.is_empty() => {
            let checkpoint_id = percent_decode_segment(raw_cp)?;
            if checkpoint_id.is_empty()
                || checkpoint_id.contains('/')
                || checkpoint_id.contains('\0')
            {
                return None;
            }
            Some(CheckpointRoute::RevertFile {
                conv_id,
                checkpoint_id,
            })
        }
        (&Method::POST, [_, "checkpoints", raw_cp, "rewind"]) if !raw_cp.is_empty() => {
            let checkpoint_id = percent_decode_segment(raw_cp)?;
            if checkpoint_id.is_empty()
                || checkpoint_id.contains('/')
                || checkpoint_id.contains('\0')
            {
                return None;
            }
            Some(CheckpointRoute::Rewind {
                conv_id,
                checkpoint_id,
            })
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    !matches!(method, &Method::GET | &Method::HEAD) && match_route(method, path).is_some()
}

// ── Shadow-git manifest & DTOs (exact parity with tofu-core-rs checkpoint_git) ─

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CheckpointFileStat {
    path: String,
    status: String,
    insertions: usize,
    deletions: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckpointRecord {
    id: String,
    seq: u64,
    label: String,
    turn_id: Option<String>,
    timestamp_ms: u64,
    tree_oid: String,
    commit_oid: String,
    file_count: usize,
    changed_files: usize,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    insertions: usize,
    #[serde(default)]
    deletions: usize,
    /// Populated for the immediate capture receipt; the shared workspace
    /// manifest persists only checkpoint metadata so its size never scales
    /// with the number of changed files per turn.
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    files: Vec<CheckpointFileStat>,
}

impl CheckpointRecord {
    fn to_api_json(&self) -> Value {
        json!({
            "id": self.id,
            "seq": self.seq,
            "label": self.label,
            "turnId": self.turn_id,
            "parentId": self.parent_id,
            "summary": self.summary,
            "timestampMs": self.timestamp_ms,
            "treeOid": self.tree_oid,
            "commitOid": self.commit_oid,
            "fileCount": self.file_count,
            "changedFiles": self.changed_files,
            "insertions": self.insertions,
            "deletions": self.deletions,
            "files": self.files.iter().map(|f| json!({
                "path": f.path,
                "status": f.status,
                "insertions": f.insertions,
                "deletions": f.deletions,
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiffFileEntry {
    path: String,
    status: String,
    additions: usize,
    deletions: usize,
    patch: String,
    patch_omitted: bool,
    patch_truncated: bool,
}

#[derive(Debug, Clone)]
struct DiffOutput {
    checkpoint_id: String,
    from_id: String,
    to_label: String,
    compare: String,
    stat: String,
    unified_patch: String,
    unified_patch_truncated: bool,
    files: Vec<DiffFileEntry>,
    has_changes: bool,
}

#[derive(Debug, Clone)]
struct RewindOutput {
    checkpoint_id: String,
    tree_oid: String,
    branch_checkpoint: Option<CheckpointRecord>,
    restored: Vec<String>,
    removed: Vec<String>,
    unchanged_count: usize,
    dry_run: bool,
}

#[derive(Debug)]
pub(crate) enum CheckpointOpError {
    NotFound(String),
    BadRequest(String),
    Internal(String),
}

// ── Per-store locking & shadow-git implementation ────────────────────────────

fn lock_store(store_dir: &Path) -> FileMutexLease {
    FileMutexLease::acquire(store_dir)
}

struct StoreFileLock {
    file: fs::File,
}

impl StoreFileLock {
    fn acquire(store_dir: &Path) -> Result<Self, CheckpointOpError> {
        fs::create_dir_all(store_dir).map_err(|err| {
            CheckpointOpError::Internal(format!("failed creating shadow store dir: {err}"))
        })?;
        let lock_path = store_dir.join(".lock");
        #[cfg(not(unix))]
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if meta.file_type().is_symlink() {
                return Err(CheckpointOpError::Internal(
                    "shadow store lock must not be a symlink".to_owned(),
                ));
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;

            options.mode(0o600).custom_flags(
                (OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32,
            );
        }
        let file = options.open(&lock_path).map_err(|err| {
            CheckpointOpError::Internal(format!("failed opening shadow store lock: {err}"))
        })?;
        let meta = file.metadata().map_err(|err| {
            CheckpointOpError::Internal(format!("failed inspecting shadow store lock: {err}"))
        })?;
        if !meta.is_file() {
            return Err(CheckpointOpError::Internal(
                "shadow store lock is not a regular file".to_owned(),
            ));
        }
        fs2::FileExt::lock_exclusive(&file).map_err(|err| {
            CheckpointOpError::Internal(format!("failed locking shadow store: {err}"))
        })?;
        Ok(Self { file })
    }
}

impl Drop for StoreFileLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

fn shadow_store_dir(canonical_ws: &Path, data_dir: &Path) -> PathBuf {
    let digest = Sha256::digest(canonical_ws.to_string_lossy().as_bytes());
    let ws_hash: String = hex::encode(&digest[..16]);
    data_dir.join("shadow-checkpoints").join(ws_hash)
}

struct TempIndexGuard {
    path: PathBuf,
}

impl TempIndexGuard {
    fn new(git_dir: &Path) -> Self {
        let pid = std::process::id();
        let nonce = SHADOW_INDEX_NONCE.fetch_add(1, Ordering::Relaxed);
        Self {
            path: git_dir.join(format!("tmp-http-idx-{pid}-{nonce}")),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let lock_path = PathBuf::from(format!("{}.lock", self.path.display()));
        let _ = fs::remove_file(lock_path);
    }
}

fn atomic_write_bytes(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<(), String> {
    if path.parent().is_none() {
        return Err(format!("missing parent directory for {}", path.display()));
    }
    let opts = tofu_bytes_util::fs_safe::AtomicWriteOptions {
        unix_mode: Some(mode.unwrap_or(0o600)),
        create_parents: true,
        private_parents: false,
        reject_symlink_target: false,
        sync_file: true,
        sync_parent_dir: true,
        ..tofu_bytes_util::fs_safe::AtomicWriteOptions::default()
    };
    tofu_bytes_util::fs_safe::write_file_atomic_with_options(path, bytes, opts)
        .map_err(|e| format!("atomic write {}: {e}", path.display()))
}

pub(crate) fn path_touches_dot_git(rel: &str) -> bool {
    Path::new(rel).components().any(|c| match c {
        Component::Normal(p) => p == ".git",
        _ => false,
    })
}

/// Strictly confine a workspace-relative path to `canonical_ws` with zero
/// `..` traversal, zero NUL bytes, zero `.git` access, and symlink escape protection.
pub(crate) fn resolve_confined_relative_path(
    canonical_ws: &Path,
    raw: &str,
) -> Result<(String, PathBuf), CheckpointOpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CheckpointOpError::BadRequest(
            "path must be a non-empty workspace-relative string".into(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(CheckpointOpError::BadRequest(
            "path contains an illegal NUL byte".into(),
        ));
    }
    let normalized_input = trimmed.replace('\\', "/");
    let candidate = Path::new(&normalized_input);
    let mut clean_parts: Vec<String> = Vec::new();
    for comp in candidate.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let seg_str = seg.to_string_lossy();
                if seg_str == ".git" {
                    return Err(CheckpointOpError::BadRequest(format!(
                        "refusing to operate on .git path {trimmed:?}"
                    )));
                }
                clean_parts.push(seg_str.into_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CheckpointOpError::BadRequest(format!(
                    "path {trimmed:?} escapes the conversation workspace"
                )));
            }
        }
    }
    if clean_parts.is_empty() {
        return Err(CheckpointOpError::BadRequest(
            "path must reference a file inside the workspace".into(),
        ));
    }
    let rel = clean_parts.join("/");
    let joined = canonical_ws.join(&rel);

    // Walk up to the deepest existing ancestor (via `symlink_metadata`, so dangling
    // symlinks are never skipped as missing) and canonicalize it to block symlink escapes.
    let mut probe = joined.as_path();
    let mut trailing: Vec<std::ffi::OsString> = Vec::new();
    let mut resolved = loop {
        match fs::symlink_metadata(probe) {
            Ok(meta) => {
                let canon = fs::canonicalize(probe).map_err(|err| {
                    if meta.file_type().is_symlink() {
                        CheckpointOpError::BadRequest(format!(
                            "path {trimmed:?} traverses an unresolvable symlink: {err}"
                        ))
                    } else {
                        CheckpointOpError::BadRequest(format!("invalid path {trimmed:?}: {err}"))
                    }
                })?;
                break canon;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(name) = probe.file_name() {
                    trailing.push(name.to_owned());
                }
                let Some(parent) = probe.parent() else {
                    return Err(CheckpointOpError::BadRequest(format!(
                        "path {trimmed:?} cannot be resolved inside workspace"
                    )));
                };
                probe = parent;
            }
            Err(err) => {
                return Err(CheckpointOpError::BadRequest(format!(
                    "invalid path {trimmed:?}: {err}"
                )));
            }
        }
    };
    for part in trailing.into_iter().rev() {
        resolved.push(part);
    }
    if !resolved.starts_with(canonical_ws) {
        return Err(CheckpointOpError::BadRequest(format!(
            "path {trimmed:?} escapes workspace confinement via symlink"
        )));
    }
    Ok((rel, resolved))
}

fn run_git_bounded_raw(
    cmd: &mut Command,
    max_stream_bytes: usize,
    context: &str,
) -> Result<BoundedOutput, String> {
    cmd.stdin(Stdio::null());
    let output = run_command_bounded(cmd, helper_subprocess_timeout(), max_stream_bytes, context)
        .map_err(|err| format!("failed to execute {context}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let (detail, truncated) = if !stderr.is_empty() {
            (stderr, output.stderr_truncated)
        } else {
            (stdout, output.stderr_truncated || output.stdout_truncated)
        };
        let suffix = if truncated { " (output truncated)" } else { "" };
        return Err(format!(
            "{context} failed (exit {:?}): {detail}{suffix}",
            output.status.code()
        ));
    }
    Ok(output)
}

fn run_git_bounded(
    cmd: &mut Command,
    max_stream_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, String> {
    let output = run_git_bounded_raw(cmd, max_stream_bytes, context)?;
    if output.stdout_truncated {
        return Err(format!(
            "{context} output truncated at {max_stream_bytes} bytes"
        ));
    }
    Ok(output.stdout)
}

fn shadow_git_command(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_DIR", git_dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_NAMESPACE")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "core.symlinks=true",
        ]);
    if let Some(wt) = work_tree {
        cmd.env("GIT_WORK_TREE", wt).current_dir(wt);
    }
    if let Some(idx) = index_file {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    cmd.args(args);
    cmd
}

fn run_shadow_git(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    let mut cmd = shadow_git_command(git_dir, work_tree, index_file, args);
    let context = format!("shadow git {:?}", args.first().copied().unwrap_or(""));
    run_git_bounded(&mut cmd, subprocess_output_max_bytes(), &context)
}

/// Run a read-only shadow-git command and report truncation instead of failing
/// the caller. Diff endpoints use this to return a bounded file list and fetch
/// oversized per-file patches on demand rather than rejecting the whole review.
fn run_shadow_git_capture(git_dir: &Path, args: &[&str]) -> Result<(Vec<u8>, bool), String> {
    let mut cmd = shadow_git_command(git_dir, None, None, args);
    let context = format!("shadow git {:?}", args.first().copied().unwrap_or(""));
    let output = run_git_bounded_raw(&mut cmd, subprocess_output_max_bytes(), &context)?;
    Ok((output.stdout, output.stdout_truncated))
}

fn ensure_shadow_repo(canonical_ws: &Path, store_dir: &Path) -> Result<PathBuf, String> {
    let git_dir = store_dir.join("git");
    if !git_dir.join("HEAD").is_file() {
        fs::create_dir_all(&git_dir)
            .map_err(|err| format!("failed creating shadow store dir: {err}"))?;
        let mut cmd = Command::new("git");
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            // No template hooks or sample files in a private object store.
            .args(["init", "--bare", "--quiet", "--template="])
            .arg(&git_dir);
        let _ = run_git_bounded(&mut cmd, subprocess_output_max_bytes(), "git init --bare")?;
    }
    let info_dir = git_dir.join("info");
    fs::create_dir_all(&info_dir)
        .map_err(|err| format!("failed creating shadow info dir: {err}"))?;
    let mut rules = String::from(DEFAULT_SHADOW_EXCLUDES);
    let canon_store = fs::canonicalize(store_dir).unwrap_or_else(|_| store_dir.to_path_buf());
    if let Ok(rel) = canon_store.strip_prefix(canonical_ws) {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let trimmed = rel_str.trim_matches('/');
        if !trimmed.is_empty() {
            rules.push('/');
            rules.push_str(trimmed);
            rules.push_str("/\n");
        }
        if let Some(parent_rel) = rel.parent() {
            let parent_str = parent_rel.to_string_lossy().replace('\\', "/");
            let parent_trimmed = parent_str.trim_matches('/');
            if !parent_trimmed.is_empty() && parent_trimmed.ends_with("shadow-checkpoints") {
                rules.push('/');
                rules.push_str(parent_trimmed);
                rules.push_str("/\n");
            }
        }
    }
    let ws_exclude = canonical_ws.join(".git").join("info").join("exclude");
    match read_regular_nofollow_to_string_bounded(&ws_exclude, crate::MAX_NATIVE_JSON_BODY_BYTES) {
        Ok(extra) => {
            rules.push('\n');
            rules.push_str(&extra);
        }
        Err(BoundedReadError::NotFound) => {}
        Err(BoundedReadError::Io(err)) if err.kind() == std::io::ErrorKind::NotADirectory => {}
        Err(err) => {
            return Err(format!("failed reading workspace exclude file: {err}"));
        }
    }
    let exclude_path = info_dir.join("exclude");
    let existing_exclude = match read_regular_nofollow_to_string_bounded(
        &exclude_path,
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    ) {
        Ok(text) => Some(text),
        Err(BoundedReadError::NotFound) => None,
        Err(err) => {
            return Err(format!("failed reading shadow exclude file: {err}"));
        }
    };
    if existing_exclude.as_deref() != Some(rules.as_str()) {
        atomic_write_bytes(&exclude_path, rules.as_bytes(), None)?;
    }
    Ok(git_dir)
}

fn capture_workspace_tree(git_dir: &Path, canonical_ws: &Path) -> Result<String, String> {
    let tmp_idx = TempIndexGuard::new(git_dir);
    let _ = run_shadow_git(
        git_dir,
        Some(canonical_ws),
        Some(tmp_idx.path()),
        &["add", "-A", "--", "."],
    )?;
    let out = run_shadow_git(
        git_dir,
        Some(canonical_ws),
        Some(tmp_idx.path()),
        &["write-tree"],
    )?;
    let oid = String::from_utf8_lossy(&out).trim().to_owned();
    if oid.len() < 40 {
        return Err(format!("unexpected git write-tree output: {oid:?}"));
    }
    Ok(oid)
}

fn create_shadow_commit(
    git_dir: &Path,
    tree_oid: &str,
    parent_commit: Option<&str>,
    label: &str,
) -> Result<String, String> {
    create_shadow_commit_with_cap(
        git_dir,
        tree_oid,
        parent_commit,
        label,
        subprocess_output_max_bytes(),
    )
}

fn create_shadow_commit_with_cap(
    git_dir: &Path,
    tree_oid: &str,
    parent_commit: Option<&str>,
    label: &str,
    max_stream_bytes: usize,
) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.env("GIT_DIR", git_dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "ToFu Checkpoint")
        .env("GIT_AUTHOR_EMAIL", "checkpoint@tofu.local")
        .env("GIT_COMMITTER_NAME", "ToFu Checkpoint")
        .env("GIT_COMMITTER_EMAIL", "checkpoint@tofu.local")
        .args(["commit-tree", tree_oid]);
    if let Some(parent) = parent_commit {
        cmd.args(["-p", parent]);
    }
    cmd.args(["-m", label]);
    let stdout = run_git_bounded(&mut cmd, max_stream_bytes, "git commit-tree")?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntry {
    mode: u32,
    oid: String,
    is_symlink: bool,
}

fn list_tree_entries(
    git_dir: &Path,
    tree_oid: &str,
) -> Result<BTreeMap<String, TreeEntry>, String> {
    let raw = run_shadow_git(git_dir, None, None, &["ls-tree", "-r", "-z", tree_oid])?;
    let mut map = BTreeMap::new();
    for rec in raw.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let Some(tab_pos) = rec.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&rec[..tab_pos]);
        let rel = String::from_utf8_lossy(&rec[tab_pos + 1..]).into_owned();
        if path_touches_dot_git(&rel) {
            continue;
        }
        let mut parts = meta.split_whitespace();
        let mode_str = parts.next().unwrap_or("100644");
        let obj_type = parts.next().unwrap_or("blob");
        let oid = parts.next().unwrap_or("").to_owned();
        if obj_type != "blob" || oid.is_empty() {
            continue;
        }
        let mode = u32::from_str_radix(mode_str, 8).unwrap_or(0o100644);
        let is_symlink = (mode & 0o170000) == 0o120000;
        map.insert(
            rel,
            TreeEntry {
                mode,
                oid,
                is_symlink,
            },
        );
    }
    Ok(map)
}

fn parse_name_status_z(raw: &[u8]) -> BTreeMap<String, String> {
    let mut statuses = BTreeMap::new();
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).filter(|s| !s.is_empty()).collect();
    let mut i = 0;
    while i + 1 < parts.len() {
        let code = String::from_utf8_lossy(parts[i]);
        let status = match code.chars().next().unwrap_or('M') {
            'A' => "added",
            'D' => "deleted",
            'R' | 'C' => {
                if i + 2 < parts.len() {
                    let path = String::from_utf8_lossy(parts[i + 2]).into_owned();
                    statuses.insert(path, "modified".to_owned());
                    i += 3;
                    continue;
                }
                "modified"
            }
            _ => "modified",
        };
        let path = String::from_utf8_lossy(parts[i + 1]).into_owned();
        statuses.insert(path, status.to_owned());
        i += 2;
    }
    statuses
}

fn compute_tree_diff_stats(
    git_dir: &Path,
    prev_tree: Option<&str>,
    to_tree: &str,
) -> (Vec<CheckpointFileStat>, usize, usize) {
    let from_tree = prev_tree.unwrap_or(EMPTY_TREE_OID);
    let statuses = run_shadow_git(
        git_dir,
        None,
        None,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            from_tree,
            to_tree,
        ],
    )
    .map(|raw| parse_name_status_z(&raw))
    .unwrap_or_default();

    let Ok(numstat_raw) = run_shadow_git(
        git_dir,
        None,
        None,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--numstat",
            from_tree,
            to_tree,
        ],
    ) else {
        return (Vec::new(), 0, 0);
    };

    let mut files = Vec::new();
    let mut total_insertions = 0usize;
    let mut total_deletions = 0usize;
    for rec in numstat_raw.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(rec);
        let mut cols = line.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        if path.is_empty() || path_touches_dot_git(path) {
            continue;
        }
        let insertions = add_s.parse::<usize>().unwrap_or(0);
        let deletions = del_s.parse::<usize>().unwrap_or(0);
        total_insertions = total_insertions.saturating_add(insertions);
        total_deletions = total_deletions.saturating_add(deletions);
        let status = statuses
            .get(path)
            .cloned()
            .unwrap_or_else(|| "modified".to_owned());
        files.push(CheckpointFileStat {
            path: path.to_owned(),
            status,
            insertions,
            deletions,
        });
    }
    (files, total_insertions, total_deletions)
}

fn load_manifest(store_dir: &Path) -> Result<Vec<CheckpointRecord>, CheckpointOpError> {
    let manifest_path = store_dir.join("checkpoints.json");
    let file = match open_regular_nofollow(&manifest_path) {
        Ok(file) => file,
        Err(BoundedReadError::NotFound) => return Ok(Vec::new()),
        Err(err) => {
            return Err(CheckpointOpError::Internal(format!(
                "failed reading checkpoint manifest: {err}"
            )));
        }
    };
    // Local state, not an HTTP body: stream-parse instead of applying the
    // 2 MiB JSON-store cap. Legacy manifests may still carry per-file `files`
    // arrays, which serde skips without retaining them.
    serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|err| CheckpointOpError::Internal(format!("invalid checkpoint manifest: {err}")))
}

fn save_manifest(store_dir: &Path, records: &[CheckpointRecord]) -> Result<(), String> {
    let manifest_path = store_dir.join("checkpoints.json");
    let bytes = serde_json::to_vec_pretty(records)
        .map_err(|err| format!("failed serializing checkpoint manifest: {err}"))?;
    atomic_write_bytes(&manifest_path, &bytes, None)
}

fn resolve_checkpoint<'a>(
    records: &'a [CheckpointRecord],
    selector: &str,
) -> Result<&'a CheckpointRecord, CheckpointOpError> {
    let sel = selector.trim();
    if sel.is_empty() || sel.eq_ignore_ascii_case("latest") {
        return records.last().ok_or_else(|| {
            CheckpointOpError::NotFound("No checkpoints exist for this workspace yet".into())
        });
    }
    if let Some(rec) = records
        .iter()
        .rev()
        .find(|r| r.id == sel || r.tree_oid == sel || r.commit_oid == sel)
    {
        return Ok(rec);
    }
    let matches: Vec<&CheckpointRecord> = records
        .iter()
        .filter(|r| r.id.starts_with(sel) || r.tree_oid.starts_with(sel))
        .collect();
    match matches.as_slice() {
        [single] => Ok(single),
        [] => Err(CheckpointOpError::NotFound(format!(
            "Checkpoint {sel:?} not found"
        ))),
        _ => Err(CheckpointOpError::BadRequest(format!(
            "Checkpoint prefix {sel:?} is ambiguous ({} matches)",
            matches.len()
        ))),
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn capture_checkpoint_locked(
    canonical_ws: &Path,
    store_dir: &Path,
    git_dir: &Path,
    records: &mut Vec<CheckpointRecord>,
    label: &str,
    summary: Option<&str>,
    deduplicate: bool,
) -> Result<CheckpointRecord, CheckpointOpError> {
    let tree_oid =
        capture_workspace_tree(git_dir, canonical_ws).map_err(CheckpointOpError::Internal)?;
    if deduplicate {
        if let Some(last) = records.last() {
            if last.tree_oid == tree_oid {
                return Ok(last.clone());
            }
        }
    }
    let seq = records.last().map_or(1, |r| r.seq + 1);
    let effective_label = if label.trim().is_empty() {
        format!("checkpoint-{seq:04}")
    } else {
        label.trim().to_owned()
    };
    let prev_id = records.last().map(|r| r.id.clone());
    let prev_commit = records.last().map(|r| r.commit_oid.as_str());
    let prev_tree = records.last().map(|r| r.tree_oid.as_str());
    let commit_oid = create_shadow_commit(git_dir, &tree_oid, prev_commit, &effective_label)
        .map_err(CheckpointOpError::Internal)?;
    let short = &tree_oid[..8.min(tree_oid.len())];
    let id = format!("cp-{seq:04}-{short}");
    let ref_name = format!("refs/tofu/checkpoints/{id}");
    let _ = run_shadow_git(git_dir, None, None, &["update-ref", &ref_name, &commit_oid]);

    let entries = list_tree_entries(git_dir, &tree_oid).map_err(CheckpointOpError::Internal)?;
    let file_count = entries.len();
    let (files, insertions, deletions) = compute_tree_diff_stats(git_dir, prev_tree, &tree_oid);
    let changed_files = files.len();
    let record = CheckpointRecord {
        id,
        seq,
        label: effective_label,
        turn_id: None,
        timestamp_ms: now_unix_ms(),
        tree_oid,
        commit_oid,
        file_count,
        changed_files,
        parent_id: prev_id,
        summary: summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        insertions,
        deletions,
        files,
    };
    let mut persisted = record.clone();
    persisted.files.clear();
    records.push(persisted);
    save_manifest(store_dir, records).map_err(CheckpointOpError::Internal)?;
    Ok(record)
}

fn parse_unified_diff_files(patch: &str) -> Vec<DiffFileEntry> {
    let mut files = Vec::new();
    let mut current: Vec<&str> = Vec::new();

    let flush = |lines: &mut Vec<&str>, out: &mut Vec<DiffFileEntry>| {
        if lines.is_empty() {
            return;
        }
        let header = lines[0];
        let mut path = String::new();
        let mut status = "modified".to_owned();
        let mut additions = 0usize;
        let mut deletions = 0usize;
        for &line in lines.iter().skip(1) {
            if line.starts_with("new file mode ") {
                status = "added".to_owned();
            } else if line.starts_with("deleted file mode ") {
                status = "deleted".to_owned();
            } else if let Some(p) = line.strip_prefix("+++ b/") {
                path = p.to_owned();
            } else if let Some(p) = line.strip_prefix("--- a/") {
                if path.is_empty() {
                    path = p.to_owned();
                }
            } else if line.starts_with('+') && !line.starts_with("+++") {
                additions += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                deletions += 1;
            }
        }
        if path.is_empty() {
            path = header
                .strip_prefix("diff --git a/")
                .and_then(|rest| rest.rsplit_once(" b/").map(|(_, right)| right))
                .unwrap_or("")
                .to_owned();
        }
        if !path.is_empty() {
            out.push(DiffFileEntry {
                path,
                status,
                additions,
                deletions,
                patch: lines.join("\n"),
                patch_omitted: false,
                patch_truncated: false,
            });
        }
        lines.clear();
    };

    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            flush(&mut current, &mut files);
        }
        if !current.is_empty() || line.starts_with("diff --git ") {
            current.push(line);
        }
    }
    flush(&mut current, &mut files);
    files
}

fn parse_numstat_z(raw: &[u8]) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    for rec in raw.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(rec);
        let mut cols = line.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        if path.is_empty() || path_touches_dot_git(path) {
            continue;
        }
        out.push((
            path.to_owned(),
            add_s.parse::<usize>().unwrap_or(0),
            del_s.parse::<usize>().unwrap_or(0),
        ));
    }
    out
}

fn attach_patch_map(files: &mut [DiffFileEntry], parsed: Vec<DiffFileEntry>) {
    let mut by_path: HashMap<String, String> = parsed
        .into_iter()
        .map(|entry| (entry.path, entry.patch))
        .collect();
    for file in files.iter_mut() {
        if let Some(patch) = by_path.remove(&file.path) {
            file.patch = patch;
        }
    }
}

fn list_checkpoints_blocking(
    canonical_ws: &Path,
    data_dir: &Path,
) -> Result<Vec<CheckpointRecord>, CheckpointOpError> {
    let store_dir = shadow_store_dir(canonical_ws, data_dir);
    let mem_lock = lock_store(&store_dir);
    let _mem_guard = mem_lock.lock();
    if fs::symlink_metadata(store_dir.join("checkpoints.json"))
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Vec::new());
    }
    let _file_lock = StoreFileLock::acquire(&store_dir)?;
    load_manifest(&store_dir)
}

fn diff_checkpoint_blocking(
    canonical_ws: &Path,
    data_dir: &Path,
    checkpoint_id: &str,
    compare: &str,
    to_selector: Option<&str>,
    raw_paths: &[String],
) -> Result<DiffOutput, CheckpointOpError> {
    let mut filters = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let (rel, _) = resolve_confined_relative_path(canonical_ws, raw)?;
        filters.push(rel);
    }

    let store_dir = shadow_store_dir(canonical_ws, data_dir);
    let mem_lock = lock_store(&store_dir);
    let _mem_guard = mem_lock.lock();
    let _file_lock = StoreFileLock::acquire(&store_dir)?;

    let records = load_manifest(&store_dir)?;
    let target = resolve_checkpoint(&records, checkpoint_id)?;
    let git_dir =
        ensure_shadow_repo(canonical_ws, &store_dir).map_err(CheckpointOpError::Internal)?;

    let (from_id, from_tree, to_label, to_tree, resolved_compare) =
        if let Some(to_sel) = to_selector.map(str::trim).filter(|s| !s.is_empty()) {
            let other = resolve_checkpoint(&records, to_sel)?;
            (
                target.id.clone(),
                target.tree_oid.clone(),
                other.id.clone(),
                other.tree_oid.clone(),
                "checkpoint".to_owned(),
            )
        } else if compare.eq_ignore_ascii_case("workspace") {
            let live_tree = capture_workspace_tree(&git_dir, canonical_ws)
                .map_err(CheckpointOpError::Internal)?;
            (
                target.id.clone(),
                target.tree_oid.clone(),
                "workspace".to_owned(),
                live_tree,
                "workspace".to_owned(),
            )
        } else {
            let parent = target
                .parent_id
                .as_deref()
                .and_then(|pid| records.iter().find(|r| r.id == pid))
                .or_else(|| {
                    let idx = records.iter().position(|r| r.id == target.id)?;
                    idx.checked_sub(1).and_then(|p| records.get(p))
                });
            match parent {
                Some(p) => (
                    p.id.clone(),
                    p.tree_oid.clone(),
                    target.id.clone(),
                    target.tree_oid.clone(),
                    "parent".to_owned(),
                ),
                None => (
                    "empty".to_owned(),
                    EMPTY_TREE_OID.to_owned(),
                    target.id.clone(),
                    target.tree_oid.clone(),
                    "parent".to_owned(),
                ),
            }
        };

    let mut stat_args: Vec<&str> = vec![
        "diff-tree",
        "-r",
        "--stat",
        "--no-color",
        &from_tree,
        &to_tree,
    ];
    if !filters.is_empty() {
        stat_args.push("--");
        for f in &filters {
            stat_args.push(f.as_str());
        }
    }
    let stat = match run_shadow_git(&git_dir, None, None, &stat_args) {
        Ok(raw) => String::from_utf8_lossy(&raw).trim_end().to_owned(),
        Err(_) => String::new(),
    };

    let mut status_args: Vec<&str> = vec![
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--name-status",
        &from_tree,
        &to_tree,
    ];
    if !filters.is_empty() {
        status_args.push("--");
        for f in &filters {
            status_args.push(f.as_str());
        }
    }
    let statuses = run_shadow_git(&git_dir, None, None, &status_args)
        .map(|raw| parse_name_status_z(&raw))
        .map_err(CheckpointOpError::Internal)?;

    let mut numstat_args: Vec<&str> = vec![
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--numstat",
        &from_tree,
        &to_tree,
    ];
    if !filters.is_empty() {
        numstat_args.push("--");
        for f in &filters {
            numstat_args.push(f.as_str());
        }
    }
    let numstat_raw =
        run_shadow_git(&git_dir, None, None, &numstat_args).map_err(CheckpointOpError::Internal)?;
    let mut files: Vec<DiffFileEntry> = parse_numstat_z(&numstat_raw)
        .into_iter()
        .map(|(path, additions, deletions)| DiffFileEntry {
            status: statuses
                .get(&path)
                .cloned()
                .unwrap_or_else(|| "modified".to_owned()),
            path,
            additions,
            deletions,
            patch: String::new(),
            patch_omitted: false,
            patch_truncated: false,
        })
        .collect();

    if files.is_empty() {
        return Ok(DiffOutput {
            checkpoint_id: target.id.clone(),
            from_id,
            to_label,
            compare: resolved_compare,
            stat,
            unified_patch: String::new(),
            unified_patch_truncated: false,
            files,
            has_changes: false,
        });
    }

    let mut patch_args: Vec<&str> =
        vec!["diff-tree", "-r", "-p", "--no-color", &from_tree, &to_tree];
    if !filters.is_empty() {
        patch_args.push("--");
        for f in &filters {
            patch_args.push(f.as_str());
        }
    }
    let (patch_bytes, patch_truncated) =
        run_shadow_git_capture(&git_dir, &patch_args).map_err(CheckpointOpError::Internal)?;
    let mut unified_patch = String::new();
    if !patch_truncated {
        unified_patch = String::from_utf8_lossy(&patch_bytes).trim_end().to_owned();
        let parsed = parse_unified_diff_files(&unified_patch);
        attach_patch_map(&mut files, parsed);
    } else if !filters.is_empty() {
        // Re-run each filtered path independently so one oversized file does not
        // hide the others; the frontend requests one file per call.
        for filter in &filters {
            let single_args = vec![
                "diff-tree",
                "-r",
                "-p",
                "--no-color",
                &from_tree,
                &to_tree,
                "--",
                filter.as_str(),
            ];
            let (single_bytes, single_truncated) = run_shadow_git_capture(&git_dir, &single_args)
                .map_err(CheckpointOpError::Internal)?;
            if single_truncated {
                let filter_owned = vec![filter.clone()];
                for entry in files
                    .iter_mut()
                    .filter(|entry| rel_matches_filters(&entry.path, &filter_owned))
                {
                    entry.patch_truncated = true;
                }
                continue;
            }
            let text = String::from_utf8_lossy(&single_bytes).trim_end().to_owned();
            attach_patch_map(&mut files, parse_unified_diff_files(&text));
        }
    } else {
        // The whole patch exceeds the bounded capture window: keep the exact
        // file list/stats and let the drawer request individual files lazily.
        for entry in &mut files {
            entry.patch_omitted = true;
        }
    }
    let unified_patch_truncated = patch_truncated;
    if filters.is_empty() && patch_truncated {
        unified_patch = String::new();
    }
    Ok(DiffOutput {
        checkpoint_id: target.id.clone(),
        from_id,
        to_label,
        compare: resolved_compare,
        stat,
        unified_patch,
        unified_patch_truncated,
        files,
        has_changes: true,
    })
}

#[derive(Clone)]
enum DiskPreimage {
    Absent,
    File {
        bytes: Vec<u8>,
        mode: Option<u32>,
    },
    #[cfg(unix)]
    Symlink {
        target: PathBuf,
    },
}

fn snapshot_disk_preimage(path: &Path) -> Result<DiskPreimage, CheckpointOpError> {
    let file = match open_regular_nofollow(path) {
        Ok(file) => file,
        Err(BoundedReadError::NotFound) => return Ok(DiskPreimage::Absent),
        Err(BoundedReadError::Symlink) => {
            #[cfg(unix)]
            {
                let target = fs::read_link(path).map_err(|err| {
                    CheckpointOpError::Internal(format!(
                        "failed reading symlink {}: {err}",
                        path.display()
                    ))
                })?;
                return Ok(DiskPreimage::Symlink { target });
            }
            #[cfg(not(unix))]
            {
                return Ok(DiskPreimage::Absent);
            }
        }
        Err(BoundedReadError::NotRegularFile) => {
            if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                return Err(CheckpointOpError::BadRequest(format!(
                    "cannot overwrite directory {} during rewind",
                    path.display()
                )));
            }
            return Err(CheckpointOpError::BadRequest(format!(
                "cannot snapshot non-regular file {} during rewind",
                path.display()
            )));
        }
        Err(BoundedReadError::TooLarge { limit }) => {
            return Err(CheckpointOpError::BadRequest(format!(
                "preimage {} exceeds maximum size of {limit} bytes",
                path.display()
            )));
        }
        Err(BoundedReadError::Io(err)) => {
            return Err(CheckpointOpError::Internal(format!(
                "failed opening preimage {}: {err}",
                path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|err| {
        CheckpointOpError::Internal(format!("failed stat preimage {}: {err}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(CheckpointOpError::BadRequest(format!(
            "cannot snapshot non-regular file {} during rewind",
            path.display()
        )));
    }
    let limit_u64 = u64::try_from(MAX_PAYLOAD_BYTES).unwrap_or(u64::MAX);
    if meta.len() > limit_u64 {
        return Err(CheckpointOpError::BadRequest(format!(
            "preimage {} exceeds maximum size of {MAX_PAYLOAD_BYTES} bytes",
            path.display()
        )));
    }
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = None;
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| {
            CheckpointOpError::Internal(format!(
                "failed reading preimage {}: {err}",
                path.display()
            ))
        })?;
    if bytes.len() > MAX_PAYLOAD_BYTES {
        return Err(CheckpointOpError::BadRequest(format!(
            "preimage {} exceeds maximum size of {MAX_PAYLOAD_BYTES} bytes",
            path.display()
        )));
    }
    Ok(DiskPreimage::File { bytes, mode })
}

fn restore_disk_preimage(path: &Path, preimage: &DiskPreimage) {
    match preimage {
        DiskPreimage::Absent => {
            let _ = fs::remove_file(path);
        }
        DiskPreimage::File { bytes, mode } => {
            let _ = atomic_write_bytes(path, bytes, *mode);
        }
        #[cfg(unix)]
        DiskPreimage::Symlink { target } => {
            let _ = fs::remove_file(path);
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = std::os::unix::fs::symlink(target, path);
        }
    }
}

fn prune_empty_parents(canonical_ws: &Path, removed_file: &Path) {
    let mut cur = removed_file.parent();
    while let Some(dir) = cur {
        if dir == canonical_ws || !dir.starts_with(canonical_ws) {
            break;
        }
        if dir.file_name().is_some_and(|n| n == ".git") {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn rel_matches_filters(rel: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|f| {
        rel == f
            || rel
                .strip_prefix(f.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

#[allow(clippy::too_many_arguments)]
fn rewind_checkpoint_blocking(
    canonical_ws: &Path,
    data_dir: &Path,
    checkpoint_id: &str,
    raw_paths: &[String],
    branch: bool,
    branch_label: Option<&str>,
    branch_summary: Option<&str>,
    dry_run: bool,
) -> Result<RewindOutput, CheckpointOpError> {
    let mut filters = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let (rel, _) = resolve_confined_relative_path(canonical_ws, raw)?;
        filters.push(rel);
    }

    let store_dir = shadow_store_dir(canonical_ws, data_dir);
    let mem_lock = lock_store(&store_dir);
    let _mem_guard = mem_lock.lock();
    let _file_lock = StoreFileLock::acquire(&store_dir)?;

    let mut records = load_manifest(&store_dir)?;
    let target = resolve_checkpoint(&records, checkpoint_id)?.clone();
    let git_dir =
        ensure_shadow_repo(canonical_ws, &store_dir).map_err(CheckpointOpError::Internal)?;

    let branch_checkpoint = if branch && !dry_run {
        let default_label = format!("branch-before-rewind-{}", target.id);
        let label = branch_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_label);
        let default_summary = format!("Saved workspace state before rewinding to {}", target.id);
        let summary = branch_summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_summary);
        Some(capture_checkpoint_locked(
            canonical_ws,
            &store_dir,
            &git_dir,
            &mut records,
            label,
            Some(summary),
            true,
        )?)
    } else {
        None
    };

    let target_entries =
        list_tree_entries(&git_dir, &target.tree_oid).map_err(CheckpointOpError::Internal)?;
    let current_tree =
        capture_workspace_tree(&git_dir, canonical_ws).map_err(CheckpointOpError::Internal)?;
    let current_entries =
        list_tree_entries(&git_dir, &current_tree).map_err(CheckpointOpError::Internal)?;

    let mut to_restore: Vec<(String, TreeEntry)> = Vec::new();
    let mut to_remove: Vec<String> = Vec::new();
    let mut unchanged_count = 0usize;

    for (rel, target_entry) in &target_entries {
        if !rel_matches_filters(rel, &filters) {
            continue;
        }
        match current_entries.get(rel) {
            Some(cur) if cur == target_entry => unchanged_count += 1,
            _ => to_restore.push((rel.clone(), target_entry.clone())),
        }
    }
    for rel in current_entries.keys() {
        if !rel_matches_filters(rel, &filters) {
            continue;
        }
        if !target_entries.contains_key(rel) {
            to_remove.push(rel.clone());
        }
    }

    if dry_run {
        return Ok(RewindOutput {
            checkpoint_id: target.id,
            tree_oid: target.tree_oid,
            branch_checkpoint: None,
            restored: to_restore.into_iter().map(|(r, _)| r).collect(),
            removed: to_remove,
            unchanged_count,
            dry_run: true,
        });
    }

    // Validate confinement of every path BEFORE modifying disk.
    let mut resolved_restore: Vec<(String, PathBuf, TreeEntry)> =
        Vec::with_capacity(to_restore.len());
    let mut resolved_remove: Vec<(String, PathBuf)> = Vec::with_capacity(to_remove.len());
    for (rel, entry) in to_restore {
        let (clean_rel, abs) = resolve_confined_relative_path(canonical_ws, &rel)?;
        resolved_restore.push((clean_rel, abs, entry));
    }
    for rel in to_remove {
        let (clean_rel, abs) = resolve_confined_relative_path(canonical_ws, &rel)?;
        resolved_remove.push((clean_rel, abs));
    }

    // Pre-fetch blobs & verify symlink confinement before writing.
    let mut staged_blobs: Vec<(String, PathBuf, TreeEntry, Vec<u8>)> =
        Vec::with_capacity(resolved_restore.len());
    for (rel, abs, entry) in resolved_restore {
        let bytes = run_shadow_git(&git_dir, None, None, &["cat-file", "blob", &entry.oid])
            .map_err(CheckpointOpError::Internal)?;
        if entry.is_symlink {
            let target_str = String::from_utf8_lossy(&bytes);
            let candidate_target = if Path::new(target_str.as_ref()).is_absolute() {
                target_str.into_owned()
            } else {
                let parent_rel = Path::new(&rel)
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                if parent_rel.is_empty() {
                    target_str.into_owned()
                } else {
                    format!("{parent_rel}/{target_str}")
                }
            };
            let _ = resolve_confined_relative_path(canonical_ws, &candidate_target)?;
        }
        staged_blobs.push((rel, abs, entry, bytes));
    }

    // Snapshot preimages for atomic rollback on partial failure.
    let mut preimages: HashMap<PathBuf, DiskPreimage> = HashMap::new();
    for (_, path) in &resolved_remove {
        if !preimages.contains_key(path) {
            preimages.insert(path.clone(), snapshot_disk_preimage(path)?);
        }
    }
    for (_, path, _, _) in &staged_blobs {
        if !preimages.contains_key(path) {
            preimages.insert(path.clone(), snapshot_disk_preimage(path)?);
        }
    }

    let mut applied: Vec<PathBuf> = Vec::with_capacity(resolved_remove.len() + staged_blobs.len());
    let mut removed_rels: Vec<String> = Vec::with_capacity(resolved_remove.len());
    let mut restored_rels: Vec<String> = Vec::with_capacity(staged_blobs.len());

    let rollback = |applied: &[PathBuf], preimages: &HashMap<PathBuf, DiskPreimage>| {
        for p in applied.iter().rev() {
            if let Some(pre) = preimages.get(p) {
                restore_disk_preimage(p, pre);
            }
        }
    };

    for (rel, path) in &resolved_remove {
        if path.symlink_metadata().is_ok() {
            if let Err(err) = fs::remove_file(path) {
                rollback(&applied, &preimages);
                return Err(CheckpointOpError::Internal(format!(
                    "failed removing {rel} during rewind: {err} (rolled back)"
                )));
            }
            prune_empty_parents(canonical_ws, path);
        }
        applied.push(path.clone());
        removed_rels.push(rel.clone());
    }

    for (rel, path, entry, bytes) in &staged_blobs {
        if entry.is_symlink {
            #[cfg(unix)]
            {
                if let Some(parent) = path.parent() {
                    if let Err(err) = fs::create_dir_all(parent) {
                        rollback(&applied, &preimages);
                        return Err(CheckpointOpError::Internal(format!(
                            "failed creating parent dir for {rel}: {err} (rolled back)"
                        )));
                    }
                }
                let _ = fs::remove_file(path);
                let target_str = String::from_utf8_lossy(bytes);
                if let Err(err) = std::os::unix::fs::symlink(target_str.as_ref(), path) {
                    rollback(&applied, &preimages);
                    return Err(CheckpointOpError::Internal(format!(
                        "failed restoring symlink {rel}: {err} (rolled back)"
                    )));
                }
            }
            #[cfg(not(unix))]
            {
                if let Err(err) = atomic_write_bytes(path, bytes, None) {
                    rollback(&applied, &preimages);
                    return Err(CheckpointOpError::Internal(format!(
                        "failed restoring {rel}: {err} (rolled back)"
                    )));
                }
            }
        } else {
            let file_mode = if (entry.mode & 0o111) != 0 {
                0o755
            } else {
                0o644
            };
            if let Err(err) = atomic_write_bytes(path, bytes, Some(file_mode)) {
                rollback(&applied, &preimages);
                return Err(CheckpointOpError::Internal(format!(
                    "failed restoring {rel}: {err} (rolled back)"
                )));
            }
        }
        applied.push(path.clone());
        restored_rels.push(rel.clone());
    }

    Ok(RewindOutput {
        checkpoint_id: target.id,
        tree_oid: target.tree_oid,
        branch_checkpoint,
        restored: restored_rels,
        removed: removed_rels,
        unchanged_count,
        dry_run: false,
    })
}

// ── Conversation ownership & workspace authorization ─────────────────────────

pub(crate) enum WorkspaceResolution {
    Authorized(PathBuf),
    NoneConfigured,
}

pub(crate) enum AuthzFailure {
    NotFound(String),
    Forbidden(String),
    BadRequest(String),
    Storage(crate::routes::RouteStorageError),
}

fn extract_settings_map(conv: &Map<String, Value>) -> Map<String, Value> {
    if let Some(obj) = conv.get("settings").and_then(Value::as_object) {
        return obj.clone();
    }
    if let Some(obj) = conv
        .get("metadata")
        .and_then(|m| m.get("settings"))
        .and_then(Value::as_object)
    {
        return obj.clone();
    }
    Map::new()
}

fn extract_workspace_candidate(
    conv: &Map<String, Value>,
    settings: &Map<String, Value>,
) -> Option<String> {
    for source in [settings, conv] {
        for key in ["workspace", "projectPath", "project_path", "workingDir"] {
            if let Some(raw) = source
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(raw.to_owned());
            }
        }
        if let Some(first) = source
            .get("projectPaths")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .find(|s| !s.trim().is_empty())
            })
        {
            return Some(first.trim().to_owned());
        }
    }
    None
}

pub(crate) async fn resolve_owned_conversation_workspace(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conv_id: &str,
) -> Result<WorkspaceResolution, AuthzFailure> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));

    let conv = match routes.query("conversation.get", payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Err(AuthzFailure::NotFound("Conversation not found".into())),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_not_found" | "database_forbidden"
            ) =>
        {
            return Err(AuthzFailure::NotFound("Conversation not found".into()));
        }
        Err(err) => return Err(AuthzFailure::Storage(err)),
    };

    // Explicit owner_id verification (fail closed if storage returned a mismatched record).
    for owner_key in ["userId", "user_id", "ownerUserId", "owner_user_id"] {
        if let Some(record_owner) = conv.get(owner_key).and_then(Value::as_i64) {
            if record_owner != owner {
                return Err(AuthzFailure::NotFound("Conversation not found".into()));
            }
        }
    }

    let settings = extract_settings_map(&conv);
    let req_tenant = tenant_id_str(Some(principal));
    if !req_tenant.is_empty() {
        let conv_tenant = settings
            .get("_turnPrincipalTenantId")
            .or_else(|| conv.get("tenantId"))
            .or_else(|| conv.get("tenant_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(existing_tenant) = conv_tenant {
            if existing_tenant != req_tenant {
                return Err(AuthzFailure::NotFound("Conversation not found".into()));
            }
        }
    }

    // If the conversation carries a managed execution identity binding, verify it strictly.
    if settings.contains_key("_conversationExecutionIdentity") {
        #[cfg(unix)]
        {
            let owner_u64 = u64::try_from(owner).map_err(|_| {
                AuthzFailure::Forbidden("Invalid conversation owner identity".into())
            })?;
            if let Some(verified) = crate::routes::conversations_ext::verify_managed_owner_workspace(
                routes, principal, &settings, owner_u64, conv_id,
            ) {
                let canon = tokio::fs::canonicalize(&verified).await.map_err(|_| {
                    AuthzFailure::BadRequest("Managed conversation workspace is unavailable".into())
                })?;
                if !tokio::fs::metadata(&canon).await.is_ok_and(|m| m.is_dir()) {
                    return Err(AuthzFailure::BadRequest(
                        "Managed conversation workspace is not a directory".into(),
                    ));
                }
                return Ok(WorkspaceResolution::Authorized(canon));
            }
            return Err(AuthzFailure::Forbidden(
                "Workspace binding failed owner/tenant verification".into(),
            ));
        }
    }

    let Some(raw_workspace) = extract_workspace_candidate(&conv, &settings) else {
        return Ok(WorkspaceResolution::NoneConfigured);
    };

    let ws_path = Path::new(&raw_workspace);
    if !ws_path.is_absolute() {
        return Err(AuthzFailure::BadRequest(
            "Conversation workspace path must be absolute".into(),
        ));
    }
    let canon = tokio::fs::canonicalize(ws_path).await.map_err(|_| {
        AuthzFailure::BadRequest("Conversation workspace directory does not exist".into())
    })?;
    if !tokio::fs::metadata(&canon).await.is_ok_and(|m| m.is_dir()) {
        return Err(AuthzFailure::BadRequest(
            "Conversation workspace path is not a directory".into(),
        ));
    }
    let canon_str = canon.to_string_lossy();
    if FORBIDDEN_WORKSPACE_ROOTS.contains(&canon_str.as_ref()) {
        return Err(AuthzFailure::Forbidden(
            "Refusing to operate on a protected system root directory".into(),
        ));
    }

    // Multi-tenant enterprise isolation: when a request principal carries a
    // tenant_id, refuse arbitrary host paths outside that tenant's runtime root.
    if !req_tenant.is_empty() {
        let data_root = tokio::fs::canonicalize(routes.data_dir())
            .await
            .unwrap_or_else(|_| routes.data_dir());
        let tenant_root = data_root
            .join("conversation-tenants")
            .join(sha256_hex(req_tenant.as_bytes()));
        if !canon.starts_with(&tenant_root) {
            return Err(AuthzFailure::Forbidden(
                "Workspace path is outside authorized tenant boundary".into(),
            ));
        }
    }
    // TODO(enterprise): in multi-user non-tenant personal deployments, bind local
    // host project paths to an explicit per-owner workspace allowlist.

    Ok(WorkspaceResolution::Authorized(canon))
}

pub(crate) fn authz_error_response(
    method: &Method,
    err: AuthzFailure,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    match err {
        AuthzFailure::NotFound(msg) => v4_not_found(method, &msg, path, request_id),
        AuthzFailure::Forbidden(msg) => v4_forbidden(method, &msg, path, request_id),
        AuthzFailure::BadRequest(msg) => v4_bad_request(method, &msg, path, request_id),
        AuthzFailure::Storage(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

fn op_error_response(
    method: &Method,
    err: CheckpointOpError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    match err {
        CheckpointOpError::NotFound(msg) => v4_not_found(method, &msg, path, request_id),
        CheckpointOpError::BadRequest(msg) => v4_bad_request(method, &msg, path, request_id),
        CheckpointOpError::Internal(msg) => v4_internal_error(method, &msg, path, request_id),
    }
}

// ── Main HTTP handler entry point ────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let principal = match require_principal(principal, method, path, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(resp),
    };
    let Some(owner) = require_owner_id(Some(principal)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !principal.has_scope("conversations") {
        return Some(v4_forbidden(
            method,
            "Missing required scope: conversations",
            path,
            request_id,
        ));
    }

    let data_dir = routes.data_dir();
    match route {
        CheckpointRoute::List { conv_id } => {
            let ws = match resolve_owned_conversation_workspace(routes, principal, owner, &conv_id)
                .await
            {
                Ok(WorkspaceResolution::Authorized(ws)) => ws,
                Ok(WorkspaceResolution::NoneConfigured) => {
                    return Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({
                            "conversationId": conv_id,
                            "workspace": Value::Null,
                            "hasWorkspace": false,
                            "count": 0,
                            "checkpoints": [],
                        }),
                        request_id,
                    ));
                }
                Err(err) => return Some(authz_error_response(method, err, path, request_id)),
            };
            let ws_display = ws.to_string_lossy().into_owned();
            let list_res =
                crate::spawn_blocking(move || list_checkpoints_blocking(&ws, &data_dir)).await;
            let records = match list_res {
                Ok(Ok(records)) => records,
                Ok(Err(err)) => return Some(op_error_response(method, err, path, request_id)),
                Err(err) => {
                    return Some(v4_internal_error(
                        method,
                        &format!("checkpoint list worker failed: {err}"),
                        path,
                        request_id,
                    ))
                }
            };
            let payload = json!({
                "conversationId": conv_id,
                "workspace": ws_display,
                "hasWorkspace": true,
                "count": records.len(),
                "checkpoints": records.iter().map(CheckpointRecord::to_api_json).collect::<Vec<_>>(),
            });
            Some(v4_conditional_read_response(
                method, headers, &payload, request_id,
            ))
        }
        CheckpointRoute::Diff {
            conv_id,
            checkpoint_id,
        } => {
            let ws = match resolve_owned_conversation_workspace(routes, principal, owner, &conv_id)
                .await
            {
                Ok(WorkspaceResolution::Authorized(ws)) => ws,
                Ok(WorkspaceResolution::NoneConfigured) => {
                    return Some(v4_not_found(
                        method,
                        "Conversation has no workspace configured",
                        path,
                        request_id,
                    ));
                }
                Err(err) => return Some(authz_error_response(method, err, path, request_id)),
            };

            let compare = query_param(query, "compare")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "parent".to_owned());
            if !matches!(compare.as_str(), "parent" | "workspace" | "checkpoint") {
                return Some(v4_bad_request(
                    method,
                    "compare must be one of \"parent\", \"workspace\", or \"checkpoint\"",
                    path,
                    request_id,
                ));
            }
            let to_sel = query_param(query, "to")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            if compare == "checkpoint" && to_sel.is_none() {
                return Some(v4_bad_request(
                    method,
                    "compare=checkpoint requires the `to` query parameter",
                    path,
                    request_id,
                ));
            }
            let path_filters: Vec<String> = parse_query_pairs(query)
                .into_iter()
                .filter(|(k, _)| k == "path")
                .map(|(_, v)| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .collect();

            let cp_id_clone = checkpoint_id.clone();
            let diff_res = crate::spawn_blocking(move || {
                diff_checkpoint_blocking(
                    &ws,
                    &data_dir,
                    &cp_id_clone,
                    &compare,
                    to_sel.as_deref(),
                    &path_filters,
                )
            })
            .await;

            let diff = match diff_res {
                Ok(Ok(diff)) => diff,
                Ok(Err(err)) => return Some(op_error_response(method, err, path, request_id)),
                Err(err) => {
                    return Some(v4_internal_error(
                        method,
                        &format!("checkpoint diff worker failed: {err}"),
                        path,
                        request_id,
                    ))
                }
            };
            let total_additions: usize = diff.files.iter().map(|f| f.additions).sum();
            let total_deletions: usize = diff.files.iter().map(|f| f.deletions).sum();
            let payload = json!({
                "conversationId": conv_id,
                "checkpointId": diff.checkpoint_id,
                "fromId": diff.from_id,
                "toLabel": diff.to_label,
                "compare": diff.compare,
                "stat": diff.stat,
                "unifiedPatch": diff.unified_patch,
                "unifiedPatchTruncated": diff.unified_patch_truncated,
                "hasChanges": diff.has_changes,
                "totalAdditions": total_additions,
                "totalDeletions": total_deletions,
                "files": diff.files.iter().map(|f| json!({
                    "path": f.path,
                    "status": f.status,
                    "additions": f.additions,
                    "deletions": f.deletions,
                    "patch": f.patch,
                    "patchOmitted": f.patch_omitted,
                    "patchTruncated": f.patch_truncated,
                })).collect::<Vec<_>>(),
            });
            Some(v4_conditional_read_response(
                method, headers, &payload, request_id,
            ))
        }
        CheckpointRoute::RevertFile {
            conv_id,
            checkpoint_id,
        } => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["path", "branch", "branchLabel", "branch_label"]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let rel_path = match optional_str(&parsed, "path", "", Some(4096)) {
                Ok(p) if !p.is_empty() => p,
                Ok(_) => {
                    return Some(v4_bad_request(
                        method,
                        "path is required and must be a non-empty workspace-relative string",
                        path,
                        request_id,
                    ))
                }
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let branch = match optional_bool(&parsed, "branch", true) {
                Ok(b) => b,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let branch_label = match optional_str(&parsed, "branchLabel", "", Some(256)) {
                Ok(v) if !v.is_empty() => Some(v),
                Ok(_) => match optional_str(&parsed, "branch_label", "", Some(256)) {
                    Ok(v) if !v.is_empty() => Some(v),
                    Ok(_) => None,
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                },
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };

            let ws = match resolve_owned_conversation_workspace(routes, principal, owner, &conv_id)
                .await
            {
                Ok(WorkspaceResolution::Authorized(ws)) => ws,
                Ok(WorkspaceResolution::NoneConfigured) => {
                    return Some(v4_not_found(
                        method,
                        "Conversation has no workspace configured",
                        path,
                        request_id,
                    ));
                }
                Err(err) => return Some(authz_error_response(method, err, path, request_id)),
            };

            let cp_id_clone = checkpoint_id.clone();
            let rel_clone = rel_path.clone();
            let revert_res = crate::spawn_blocking(move || {
                let (clean_rel, _) = resolve_confined_relative_path(&ws, &rel_clone)?;
                let default_label = format!("before-revert-{cp_id_clone}");
                let effective_label = branch_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&default_label);
                let summary =
                    format!("Safety snapshot before reverting {clean_rel} to {cp_id_clone}");
                let outcome = rewind_checkpoint_blocking(
                    &ws,
                    &data_dir,
                    &cp_id_clone,
                    std::slice::from_ref(&clean_rel),
                    branch,
                    Some(effective_label),
                    Some(&summary),
                    false,
                )?;
                Ok::<(String, RewindOutput), CheckpointOpError>((clean_rel, outcome))
            })
            .await;

            let (clean_rel, outcome) = match revert_res {
                Ok(Ok(res)) => res,
                Ok(Err(err)) => return Some(op_error_response(method, err, path, request_id)),
                Err(err) => {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "checkpoint_revert_failed",
                        &format!("revert-file worker failed: {err}"),
                        path,
                        request_id,
                    ))
                }
            };

            let payload = json!({
                "status": "ok",
                "conversationId": conv_id,
                "checkpointId": outcome.checkpoint_id,
                "path": clean_rel,
                "restored": outcome.restored,
                "removed": outcome.removed,
                "unchangedCount": outcome.unchanged_count,
                "safetyCheckpoint": outcome.branch_checkpoint.as_ref().map(CheckpointRecord::to_api_json),
            });
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &payload,
                request_id,
            ))
        }
        CheckpointRoute::Rewind {
            conv_id,
            checkpoint_id,
        } => {
            let parsed = match parse_json_body(
                body,
                headers,
                true,
                false,
                Some(&[
                    "branch",
                    "branchLabel",
                    "branch_label",
                    "paths",
                    "dryRun",
                    "dry_run",
                ]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let branch = match optional_bool(&parsed, "branch", false) {
                Ok(b) => b,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let dry_run = match optional_bool(&parsed, "dryRun", false) {
                Ok(true) => true,
                Ok(false) => match optional_bool(&parsed, "dry_run", false) {
                    Ok(b) => b,
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                },
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let branch_label = match optional_str(&parsed, "branchLabel", "", Some(256)) {
                Ok(v) if !v.is_empty() => Some(v),
                Ok(_) => match optional_str(&parsed, "branch_label", "", Some(256)) {
                    Ok(v) if !v.is_empty() => Some(v),
                    Ok(_) => None,
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                },
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let paths = match optional_list_str(&parsed, "paths") {
                Ok(list) => list,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };

            let ws = match resolve_owned_conversation_workspace(routes, principal, owner, &conv_id)
                .await
            {
                Ok(WorkspaceResolution::Authorized(ws)) => ws,
                Ok(WorkspaceResolution::NoneConfigured) => {
                    return Some(v4_not_found(
                        method,
                        "Conversation has no workspace configured",
                        path,
                        request_id,
                    ));
                }
                Err(err) => return Some(authz_error_response(method, err, path, request_id)),
            };

            let cp_id_clone = checkpoint_id.clone();
            let rewind_res = crate::spawn_blocking(move || {
                rewind_checkpoint_blocking(
                    &ws,
                    &data_dir,
                    &cp_id_clone,
                    &paths,
                    branch,
                    branch_label.as_deref(),
                    None,
                    dry_run,
                )
            })
            .await;

            let outcome = match rewind_res {
                Ok(Ok(res)) => res,
                Ok(Err(err)) => return Some(op_error_response(method, err, path, request_id)),
                Err(err) => {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "checkpoint_rewind_failed",
                        &format!("rewind worker failed: {err}"),
                        path,
                        request_id,
                    ))
                }
            };

            let payload = json!({
                "status": if outcome.dry_run { "dry_run" } else { "ok" },
                "conversationId": conv_id,
                "checkpointId": outcome.checkpoint_id,
                "treeOid": outcome.tree_oid,
                "branch": branch,
                "branchCheckpoint": outcome.branch_checkpoint.as_ref().map(CheckpointRecord::to_api_json),
                "restored": outcome.restored,
                "removed": outcome.removed,
                "unchangedCount": outcome.unchanged_count,
                "dryRun": outcome.dry_run,
            });
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &payload,
                request_id,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use std::sync::Arc;

    struct FakeConvStorage {
        owner: i64,
        conv_id: String,
        workspace: Option<PathBuf>,
    }

    impl ApiStoragePort for FakeConvStorage {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "conversation.get" {
                let req_owner = payload.get("user_id").and_then(Value::as_i64);
                let req_conv = payload.get("conv_id").and_then(Value::as_str);
                if req_owner == Some(self.owner) && req_conv == Some(self.conv_id.as_str()) {
                    let mut settings = Map::new();
                    if let Some(ref ws) = self.workspace {
                        settings.insert(
                            "projectPath".into(),
                            Value::String(ws.to_string_lossy().into_owned()),
                        );
                    }
                    return Ok(json!({
                        "id": self.conv_id,
                        "userId": self.owner,
                        "settings": settings,
                    }));
                }
                return Err(RouteStorageError::new(
                    "database_not_found",
                    "Conversation not found",
                    false,
                    None,
                    None,
                ));
            }
            Ok(json!({}))
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn auth_for(owner: i64, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: format!("key-{owner}"),
            name: format!("user-{owner}"),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn seed_two_checkpoints(ws: &Path, data_dir: &Path) -> (CheckpointRecord, CheckpointRecord) {
        let canonical = fs::canonicalize(ws).unwrap();
        let store_dir = shadow_store_dir(&canonical, data_dir);
        let git_dir = ensure_shadow_repo(&canonical, &store_dir).unwrap();
        let mut records = Vec::new();
        let cp1 = capture_checkpoint_locked(
            &canonical,
            &store_dir,
            &git_dir,
            &mut records,
            "before-turn-1",
            Some("Initial baseline"),
            false,
        )
        .unwrap();
        fs::write(
            canonical.join("src/main.rs"),
            "fn main() { println!(\"v2\"); }\n",
        )
        .unwrap();
        fs::write(canonical.join("src/extra.rs"), "pub const X: i32 = 7;\n").unwrap();
        let cp2 = capture_checkpoint_locked(
            &canonical,
            &store_dir,
            &git_dir,
            &mut records,
            "turn-1",
            Some("Updated main.rs and added extra.rs"),
            false,
        )
        .unwrap();
        let manifest_raw = fs::read_to_string(store_dir.join("checkpoints.json")).unwrap();
        assert!(
            !manifest_raw.contains("\"files\""),
            "manifest must persist checkpoint metadata without per-file lists"
        );
        assert!(!cp1.files.is_empty() && !cp2.files.is_empty());
        (cp1, cp2)
    }

    #[tokio::test]
    async fn checkpoints_routes_enforce_authz_owner_isolation_and_path_confinement() {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("src")).unwrap();
        fs::write(
            ws.path().join("src/main.rs"),
            "fn main() { println!(\"v1\"); }\n",
        )
        .unwrap();
        let (cp1, cp2) = seed_two_checkpoints(ws.path(), data.path());

        let routes = NativeRoutes::with_store(Arc::new(FakeConvStorage {
            owner: 7,
            conv_id: "conv-1".into(),
            workspace: Some(ws.path().to_path_buf()),
        }))
        .with_data_dir(data.path().to_path_buf());
        let headers = HeaderMap::new();

        // 1. Unauthenticated -> 401
        let unauth = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-1/checkpoints",
                None,
                &headers,
                Bytes::new(),
                None,
                "r-unauth",
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Missing scope -> 403
        let wrong_scope = auth_for(7, &["chat"]);
        let forbidden = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-1/checkpoints",
                None,
                &headers,
                Bytes::new(),
                Some(&wrong_scope),
                "r-scope",
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        // 3. Foreign owner -> 404 (never leaks conversation existence)
        let foreign = auth_for(99, &["conversations"]);
        let foreign_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-1/checkpoints",
                None,
                &headers,
                Bytes::new(),
                Some(&foreign),
                "r-foreign",
            )
            .await
            .unwrap();
        assert_eq!(foreign_resp.status(), StatusCode::NOT_FOUND);

        // 4. Tenant-scoped user with workspace outside tenant root -> 403
        let mut tenant_user = auth_for(7, &["conversations"]);
        tenant_user.tenant_id = Some("acme-corp".into());
        let tenant_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-1/checkpoints",
                None,
                &headers,
                Bytes::new(),
                Some(&tenant_user),
                "r-tenant",
            )
            .await
            .unwrap();
        assert_eq!(tenant_resp.status(), StatusCode::FORBIDDEN);

        // 5. Authorized owner: list checkpoints
        let owner = auth_for(7, &["conversations"]);
        let list_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-1/checkpoints",
                None,
                &headers,
                Bytes::new(),
                Some(&owner),
                "r-list",
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = read_json(list_resp).await;
        assert_eq!(list_body["data"]["count"], 2);
        assert_eq!(list_body["data"]["checkpoints"][1]["id"], cp2.id);
        assert_eq!(list_body["data"]["checkpoints"][1]["changedFiles"], 2);

        // 6. Diff vs parent
        let diff_path = format!("/api/v4/conversations/conv-1/checkpoints/{}/diff", cp2.id);
        let diff_resp = routes
            .handle(
                &Method::GET,
                &diff_path,
                Some("compare=parent"),
                &headers,
                Bytes::new(),
                Some(&owner),
                "r-diff",
            )
            .await
            .unwrap();
        assert_eq!(diff_resp.status(), StatusCode::OK);
        let diff_body = read_json(diff_resp).await;
        assert_eq!(diff_body["data"]["fromId"], cp1.id);
        assert_eq!(diff_body["data"]["hasChanges"], true);
        assert_eq!(diff_body["data"]["files"].as_array().unwrap().len(), 2);

        // 7. Path traversal & .git access are rejected with 400
        let mut json_headers = HeaderMap::new();
        json_headers.insert("content-type", "application/json".parse().unwrap());
        let revert_path = format!(
            "/api/v4/conversations/conv-1/checkpoints/{}/revert-file",
            cp1.id
        );
        for evil in ["../outside.txt", "/etc/passwd", ".git/HEAD"] {
            let bad = routes
                .handle(
                    &Method::POST,
                    &revert_path,
                    None,
                    &json_headers,
                    Bytes::from(json!({"path": evil}).to_string()),
                    Some(&owner),
                    "r-evil",
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "path={evil}");
        }

        // 8. Revert single file cleanly with safety checkpoint
        let rev_resp = routes
            .handle(
                &Method::POST,
                &revert_path,
                None,
                &json_headers,
                Bytes::from(json!({"path": "src/main.rs", "branch": true}).to_string()),
                Some(&owner),
                "r-revert",
            )
            .await
            .unwrap();
        assert_eq!(rev_resp.status(), StatusCode::OK);
        let rev_body = read_json(rev_resp).await;
        assert_eq!(rev_body["data"]["restored"], json!(["src/main.rs"]));
        assert!(rev_body["data"]["safetyCheckpoint"].is_object());
        assert!(fs::read_to_string(ws.path().join("src/main.rs"))
            .unwrap()
            .contains("v1"));
        // Unselected file remains intact
        assert!(ws.path().join("src/extra.rs").is_file());

        // 9. Branch & rewind restores full workspace while preserving pre-rewind snapshot
        fs::write(ws.path().join("src/wip.rs"), "// unsaved wip\n").unwrap();
        let rewind_path = format!("/api/v4/conversations/conv-1/checkpoints/{}/rewind", cp1.id);
        let rw_resp = routes
            .handle(
                &Method::POST,
                &rewind_path,
                None,
                &json_headers,
                Bytes::from(
                    json!({"branch": true, "branchLabel": "save-before-rewind"}).to_string(),
                ),
                Some(&owner),
                "r-rewind",
            )
            .await
            .unwrap();
        assert_eq!(rw_resp.status(), StatusCode::OK);
        let rw_body = read_json(rw_resp).await;
        let branch_id = rw_body["data"]["branchCheckpoint"]["id"]
            .as_str()
            .expect("branch checkpoint id")
            .to_owned();
        assert!(!ws.path().join("src/wip.rs").exists());
        assert!(!ws.path().join("src/extra.rs").exists());

        // 10. Undo rewind by rewinding to branch_id recovers wip.rs!
        let undo_path = format!(
            "/api/v4/conversations/conv-1/checkpoints/{}/rewind",
            branch_id
        );
        let undo_resp = routes
            .handle(
                &Method::POST,
                &undo_path,
                None,
                &json_headers,
                Bytes::from(json!({"branch": false}).to_string()),
                Some(&owner),
                "r-undo",
            )
            .await
            .unwrap();
        assert_eq!(undo_resp.status(), StatusCode::OK);
        assert_eq!(
            fs::read_to_string(ws.path().join("src/wip.rs")).unwrap(),
            "// unsaved wip\n"
        );
    }

    #[tokio::test]
    async fn conversation_without_workspace_returns_empty_checkpoint_list() {
        let data = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(FakeConvStorage {
            owner: 7,
            conv_id: "conv-no-ws".into(),
            workspace: None,
        }))
        .with_data_dir(data.path().to_path_buf());
        let owner = auth_for(7, &["conversations"]);
        let resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-no-ws/checkpoints",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&owner),
                "r-nows",
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["data"]["hasWorkspace"], false);
        assert_eq!(body["data"]["count"], 0);
        assert_eq!(body["data"]["checkpoints"], json!([]));
    }

    #[tokio::test]
    async fn checkpoint_diff_omits_oversized_patch_and_serves_single_file_on_demand() {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        fs::write(ws.path().join("small.txt"), "one\n").unwrap();
        fs::write(ws.path().join("big.txt"), "seed\n").unwrap();

        let canonical = fs::canonicalize(ws.path()).unwrap();
        let store_dir = shadow_store_dir(&canonical, data.path());
        let git_dir = ensure_shadow_repo(&canonical, &store_dir).unwrap();
        let mut records = Vec::new();
        let cp1 = capture_checkpoint_locked(
            &canonical,
            &store_dir,
            &git_dir,
            &mut records,
            "before-big-turn",
            None,
            false,
        )
        .unwrap();

        fs::write(ws.path().join("small.txt"), "two\n").unwrap();
        let max_bytes = tofu_paper::build_runner::toolchain::subprocess_output_max_bytes();
        let line = format!("{}\n", "x".repeat(64));
        let line_count = max_bytes / line.len() + 2_000;
        let mut big = String::with_capacity(line_count * line.len());
        for _ in 0..line_count {
            big.push_str(&line);
        }
        fs::write(ws.path().join("big.txt"), big).unwrap();
        let cp2 = capture_checkpoint_locked(
            &canonical,
            &store_dir,
            &git_dir,
            &mut records,
            "big-turn",
            None,
            false,
        )
        .unwrap();

        let routes = NativeRoutes::with_store(Arc::new(FakeConvStorage {
            owner: 7,
            conv_id: "conv-big".into(),
            workspace: Some(ws.path().to_path_buf()),
        }))
        .with_data_dir(data.path().to_path_buf());
        let owner = auth_for(7, &["conversations"]);
        let headers = HeaderMap::new();
        let diff_path = format!("/api/v4/conversations/conv-big/checkpoints/{}/diff", cp2.id);

        // The unfiltered diff exceeds the bounded capture window. It must still
        // return the exact file list/stats instead of failing the whole review.
        let resp = routes
            .handle(
                &Method::GET,
                &diff_path,
                Some("compare=parent"),
                &headers,
                Bytes::new(),
                Some(&owner),
                "r-big-diff",
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["data"]["fromId"], cp1.id);
        assert_eq!(body["data"]["hasChanges"], true);
        assert_eq!(body["data"]["unifiedPatch"], "");
        assert_eq!(body["data"]["unifiedPatchTruncated"], true);
        let files = body["data"]["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        for file in files {
            assert_eq!(file["patch"], "");
            assert_eq!(file["patchOmitted"], true);
            assert_eq!(file["patchTruncated"], false);
        }

        // A small filtered file still returns its inline patch.
        let small_resp = routes
            .handle(
                &Method::GET,
                &diff_path,
                Some("compare=parent&path=small.txt"),
                &headers,
                Bytes::new(),
                Some(&owner),
                "r-small-diff",
            )
            .await
            .unwrap();
        assert_eq!(small_resp.status(), StatusCode::OK);
        let small_body = read_json(small_resp).await;
        let small_files = small_body["data"]["files"].as_array().unwrap();
        assert_eq!(small_files.len(), 1);
        assert_eq!(small_files[0]["path"], "small.txt");
        assert!(
            small_files[0]["patch"].as_str().unwrap().contains("+two"),
            "small file patch should be included: {}",
            small_files[0]["patch"]
        );
        assert_eq!(small_files[0]["patchOmitted"], false);
        assert_eq!(small_files[0]["patchTruncated"], false);

        // A single oversized file is marked truncated rather than failing.
        let big_resp = routes
            .handle(
                &Method::GET,
                &diff_path,
                Some("compare=parent&path=big.txt"),
                &headers,
                Bytes::new(),
                Some(&owner),
                "r-big-file-diff",
            )
            .await
            .unwrap();
        assert_eq!(big_resp.status(), StatusCode::OK);
        let big_body = read_json(big_resp).await;
        let big_files = big_body["data"]["files"].as_array().unwrap();
        assert_eq!(big_files.len(), 1);
        assert_eq!(big_files[0]["path"], "big.txt");
        assert_eq!(big_files[0]["patch"], "");
        assert_eq!(big_files[0]["patchOmitted"], false);
        assert_eq!(big_files[0]["patchTruncated"], true);
    }

    #[test]
    fn lock_store_reclaims_dropped_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("shadow-store-reclaim");
        let lease = lock_store(&store_dir);
        let _guard = lease.lock();
        assert!(crate::routes::wire_helpers::has_file_mutex_entry(
            &store_dir
        ));
        drop(_guard);
        drop(lease);
        assert!(
            !crate::routes::wire_helpers::has_file_mutex_entry(&store_dir),
            "dropped store lock entry must be reclaimed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_confined_relative_path_rejects_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let canon_ws = fs::canonicalize(&ws).unwrap();

        symlink(outside.join("missing-file.txt"), ws.join("escape-file")).unwrap();
        symlink(outside.join("missing-dir"), ws.join("escape-dir")).unwrap();

        assert!(
            resolve_confined_relative_path(&canon_ws, "escape-file").is_err(),
            "dangling file symlink escaping workspace must be rejected"
        );
        assert!(
            resolve_confined_relative_path(&canon_ws, "escape-dir/nested.txt").is_err(),
            "dangling directory symlink escaping workspace must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn store_file_lock_rejects_symlink_and_sets_0600() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let victim = tmp.path().join("victim.lock");
        fs::write(&victim, "").unwrap();
        let lock_path = store_dir.join(".lock");
        symlink(&victim, &lock_path).unwrap();

        assert!(
            StoreFileLock::acquire(&store_dir).is_err(),
            "StoreFileLock must reject symlinked .lock"
        );
        fs::remove_file(&lock_path).unwrap();

        fs::create_dir(&lock_path).unwrap();
        assert!(
            StoreFileLock::acquire(&store_dir).is_err(),
            "StoreFileLock must reject directory .lock"
        );
        fs::remove_dir(&lock_path).unwrap();

        let lock = StoreFileLock::acquire(&store_dir).unwrap();
        let mode = fs::symlink_metadata(&lock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "StoreFileLock must create .lock with 0o600");
        drop(lock);
    }

    #[cfg(unix)]
    #[test]
    fn manifest_and_exclude_reads_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let store_dir = tmp.path().join("store");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&store_dir).unwrap();
        let canon_ws = fs::canonicalize(&ws).unwrap();

        let victim_manifest = tmp.path().join("victim-checkpoints.json");
        let sample = vec![CheckpointRecord {
            id: "cp-1".into(),
            seq: 1,
            label: "seed".into(),
            turn_id: None,
            timestamp_ms: 1,
            tree_oid: EMPTY_TREE_OID.into(),
            commit_oid: EMPTY_TREE_OID.into(),
            file_count: 0,
            changed_files: 0,
            parent_id: None,
            summary: None,
            insertions: 0,
            deletions: 0,
            files: Vec::new(),
        }];
        fs::write(&victim_manifest, serde_json::to_vec(&sample).unwrap()).unwrap();
        // Missing manifest preserves empty Ok semantics.
        assert!(load_manifest(&store_dir).unwrap().is_empty());

        symlink(&victim_manifest, store_dir.join("checkpoints.json")).unwrap();
        assert!(
            load_manifest(&store_dir).is_err(),
            "load_manifest must reject symlinked checkpoints.json"
        );
        fs::remove_file(store_dir.join("checkpoints.json")).unwrap();

        // Dangling manifest symlink is also rejected (not treated as NotFound).
        symlink(
            tmp.path().join("missing-manifest.json"),
            store_dir.join("checkpoints.json"),
        )
        .unwrap();
        assert!(
            load_manifest(&store_dir).is_err(),
            "load_manifest must reject dangling symlink checkpoints.json"
        );
        fs::remove_file(store_dir.join("checkpoints.json")).unwrap();

        // Corrupt manifests are surfaced instead of silently resetting history.
        fs::write(store_dir.join("checkpoints.json"), b"[{\"id\":\"broken\"").unwrap();
        assert!(
            load_manifest(&store_dir).is_err(),
            "load_manifest must surface malformed checkpoints.json"
        );
        fs::remove_file(store_dir.join("checkpoints.json")).unwrap();

        let victim_exclude = tmp.path().join("victim-exclude");
        fs::write(&victim_exclude, "secret-pattern/\n").unwrap();
        let ws_info = ws.join(".git").join("info");
        fs::create_dir_all(&ws_info).unwrap();
        let ws_exclude = ws_info.join("exclude");
        symlink(&victim_exclude, &ws_exclude).unwrap();
        assert!(
            ensure_shadow_repo(&canon_ws, &store_dir).is_err(),
            "ensure_shadow_repo must reject symlinked workspace exclude file"
        );
        fs::remove_file(&ws_exclude).unwrap();

        let git_dir = ensure_shadow_repo(&canon_ws, &store_dir).unwrap();
        let shadow_exclude = git_dir.join("info").join("exclude");
        fs::remove_file(&shadow_exclude).unwrap();
        symlink(&victim_exclude, &shadow_exclude).unwrap();
        assert!(
            ensure_shadow_repo(&canon_ws, &store_dir).is_err(),
            "ensure_shadow_repo must reject symlinked shadow exclude file"
        );
    }

    #[test]
    fn legacy_manifest_above_json_cap_loads_and_compacts_on_save() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let legacy_files: Vec<Value> = (0..9000)
            .map(|i| {
                json!({
                    "path": format!("src/generated/module-{i:05}-{}.rs", "x".repeat(160)),
                    "status": "modified",
                    "insertions": 1,
                    "deletions": 0,
                })
            })
            .collect();
        let legacy = json!([{
            "id": "cp-0001-legacy",
            "seq": 1,
            "label": "legacy",
            "turn_id": "turn-1",
            "timestamp_ms": 1,
            "tree_oid": EMPTY_TREE_OID,
            "commit_oid": EMPTY_TREE_OID,
            "file_count": 9000,
            "changed_files": 9000,
            "parent_id": null,
            "summary": "legacy manifest",
            "insertions": 9000,
            "deletions": 0,
            "files": legacy_files,
        }]);
        let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
        assert!(legacy_bytes.len() > crate::MAX_NATIVE_JSON_BODY_BYTES);
        let manifest_path = store_dir.join("checkpoints.json");
        fs::write(&manifest_path, &legacy_bytes).unwrap();

        let records = load_manifest(&store_dir).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "cp-0001-legacy");
        assert_eq!(records[0].changed_files, 9000);
        assert!(
            records[0].files.is_empty(),
            "legacy per-file lists must be skipped on load"
        );

        save_manifest(&store_dir, &records).unwrap();
        let compact = fs::read(&manifest_path).unwrap();
        assert!(
            compact.len() < 4096,
            "manifest should shrink to metadata only: {} bytes",
            compact.len()
        );
        assert!(!String::from_utf8_lossy(&compact).contains("src/generated/module-"));
    }

    #[test]
    fn snapshot_disk_preimage_rejects_oversized_and_preserves_regular_dir_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();

        // Missing path yields Absent.
        assert!(matches!(
            snapshot_disk_preimage(&tmp.path().join("missing")).unwrap(),
            DiskPreimage::Absent
        ));

        // Directory is rejected with BadRequest.
        let subdir = tmp.path().join("dir");
        fs::create_dir(&subdir).unwrap();
        assert!(matches!(
            snapshot_disk_preimage(&subdir),
            Err(CheckpointOpError::BadRequest(_))
        ));

        // Regular file preserves exact bytes and Unix mode.
        let reg = tmp.path().join("script.sh");
        fs::write(&reg, b"#!/bin/sh\necho ok\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&reg, fs::Permissions::from_mode(0o755)).unwrap();
        }
        match snapshot_disk_preimage(&reg).unwrap() {
            DiskPreimage::File { bytes, mode } => {
                assert_eq!(bytes, b"#!/bin/sh\necho ok\n");
                #[cfg(unix)]
                assert_eq!(mode, Some(0o755));
                #[cfg(not(unix))]
                let _ = mode;
            }
            _ => panic!("expected regular file preimage"),
        }

        // Oversized regular file (> MAX_PAYLOAD_BYTES) returns an error.
        let big = tmp.path().join("big.bin");
        let f = fs::File::create(&big).unwrap();
        f.set_len(tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES as u64 + 1)
            .unwrap();
        drop(f);
        assert!(
            matches!(
                snapshot_disk_preimage(&big),
                Err(CheckpointOpError::BadRequest(_))
            ),
            "oversized preimage must be rejected with a clear typed error"
        );

        #[cfg(unix)]
        {
            // Live and dangling symlinks preserve their symlink target.
            let live_link = tmp.path().join("live-link");
            std::os::unix::fs::symlink("script.sh", &live_link).unwrap();
            match snapshot_disk_preimage(&live_link).unwrap() {
                DiskPreimage::Symlink { target } => assert_eq!(target, Path::new("script.sh")),
                _ => panic!("expected symlink preimage for live symlink"),
            }
            let dangling_link = tmp.path().join("dangling-link");
            std::os::unix::fs::symlink("nowhere.txt", &dangling_link).unwrap();
            match snapshot_disk_preimage(&dangling_link).unwrap() {
                DiskPreimage::Symlink { target } => assert_eq!(target, Path::new("nowhere.txt")),
                _ => panic!("expected symlink preimage for dangling symlink"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_disk_preimage_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("pipe.txt");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");
        let fifo_bg = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(snapshot_disk_preimage(&fifo_bg).map(|_| ()));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => {
                let _ = handle.join();
                assert!(
                    matches!(res, Err(CheckpointOpError::BadRequest(_))),
                    "FIFO preimage must be rejected with BadRequest, got {res:?}"
                );
            }
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = handle.join();
                panic!("snapshot_disk_preimage blocked on FIFO");
            }
        }
    }

    #[test]
    fn ensure_shadow_repo_and_shadow_git_reject_truncated_output_and_commit_normally() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let store_dir = tmp.path().join("store");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("hello.txt"), "hello world\n").unwrap();
        let canon_ws = fs::canonicalize(&ws).unwrap();

        let git_dir = ensure_shadow_repo(&canon_ws, &store_dir).unwrap();
        assert!(git_dir.join("HEAD").is_file());
        let hooks_dir = git_dir.join("hooks");
        assert!(
            !hooks_dir.exists() || fs::read_dir(&hooks_dir).unwrap().next().is_none(),
            "ensure_shadow_repo must initialize bare repo with --template= (no template hooks)"
        );

        // Normal tree capture, commit, and cat-file succeed.
        let tree_oid = capture_workspace_tree(&git_dir, &canon_ws).unwrap();
        let commit_oid = create_shadow_commit(&git_dir, &tree_oid, None, "initial").unwrap();
        assert_eq!(commit_oid.len(), 40);
        let obj_type =
            run_shadow_git(&git_dir, None, None, &["cat-file", "-t", &commit_oid]).unwrap();
        assert_eq!(obj_type, b"commit\n");

        // Blob exceeding subprocess_output_max_bytes() must be rejected as truncated.
        let max_bytes = tofu_paper::build_runner::toolchain::subprocess_output_max_bytes();
        let huge_path = tmp.path().join("huge.bin");
        fs::write(&huge_path, vec![b'a'; max_bytes + 1]).unwrap();
        let huge_str = huge_path.to_str().unwrap();
        let blob_raw =
            run_shadow_git(&git_dir, None, None, &["hash-object", "-w", huge_str]).unwrap();
        let blob_oid = String::from_utf8(blob_raw).unwrap().trim().to_owned();
        let err = run_shadow_git(&git_dir, None, None, &["cat-file", "blob", &blob_oid])
            .expect_err("run_shadow_git must reject truncated stdout");
        assert!(
            err.contains("truncat"),
            "expected truncation error message, got: {err}"
        );

        // `commit-tree` (41-byte OID + newline) rejects truncated stdout when capped below its output.
        let commit_err = create_shadow_commit_with_cap(&git_dir, &tree_oid, None, "capped", 16)
            .expect_err("create_shadow_commit must reject truncated stdout");
        assert!(
            commit_err.contains("truncat"),
            "expected truncation error message, got: {commit_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_bytes_preserves_mode_defaults_private_and_cleans_up_on_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let exec_path = tmp.path().join("run.sh");
        atomic_write_bytes(&exec_path, b"#!/bin/sh\n", Some(0o755)).unwrap();
        assert_eq!(fs::read(&exec_path).unwrap(), b"#!/bin/sh\n");
        assert_eq!(
            fs::symlink_metadata(&exec_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        let priv_path = tmp.path().join("manifest.json");
        atomic_write_bytes(&priv_path, b"[]", None).unwrap();
        assert_eq!(fs::read(&priv_path).unwrap(), b"[]");
        assert_eq!(
            fs::symlink_metadata(&priv_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let ro_path = tmp.path().join("readonly.txt");
        atomic_write_bytes(&ro_path, b"ro", Some(0o444)).unwrap();
        assert_eq!(fs::read(&ro_path).unwrap(), b"ro");
        assert_eq!(
            fs::symlink_metadata(&ro_path).unwrap().permissions().mode() & 0o777,
            0o444
        );

        // Pre-planted predictable symlink does not get followed or overwritten.
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"intact").unwrap();
        let next_nonce = SHADOW_INDEX_NONCE.load(Ordering::Relaxed);
        let decoy = tmp
            .path()
            .join(format!(".tofu-cp-tmp-{}-{next_nonce}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &decoy).unwrap();
        let safe_path = tmp.path().join("safe.txt");
        atomic_write_bytes(&safe_path, b"new", Some(0o644)).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"intact");
        assert_eq!(fs::read(&safe_path).unwrap(), b"new");
        fs::remove_file(&decoy).unwrap();

        let dir_target = tmp.path().join("existing-dir");
        fs::create_dir(&dir_target).unwrap();
        assert!(atomic_write_bytes(&dir_target, b"nope", None).is_err());

        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tofu-cp-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }
}
