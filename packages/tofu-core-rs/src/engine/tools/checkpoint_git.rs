//! Zero-interference shadow-git Turn checkpoints, diff, and atomic rewind.
//!
//! Uses a private bare object store and isolated temporary `GIT_INDEX_FILE`
//! outside the user's real `.git/index`, `.git/HEAD`, branches, and stash:
//! - NEVER modifies `.git/HEAD`, `.git/index`, `git status`, or user history.
//! - Works identically in real Git repositories, linked Git worktrees, and
//!   plain non-Git directories.
//! - Preserves `.git/` and ignored directories (`target/`, `node_modules/`,
//!   `.venv/`, `__pycache__/`, and `.gitignore`d paths) during capture & rewind.
//! - Strictly confines all paths to the workspace root via `resolve_confined_path`
//!   and restores files atomically with preimage rollback on partial failure.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::fs_ops::{
    atomic_write_file, atomic_write_file_with_mode, resolve_confined_path,
    workspace_relative_display, FileEditMutex,
};

static SHADOW_INDEX_NONCE: AtomicU64 = AtomicU64::new(1);

const DEFAULT_SHADOW_EXCLUDES: &str = "\
.git
.git/
target/
node_modules/
.venv/
__pycache__/
";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub id: String,
    pub seq: u64,
    pub label: String,
    pub turn_id: Option<String>,
    pub timestamp_ms: u64,
    pub tree_oid: String,
    pub commit_oid: String,
    pub file_count: usize,
    pub changed_files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntry {
    mode: u32,
    oid: String,
    is_symlink: bool,
}

fn store_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_store(store_dir: &Path) -> Arc<Mutex<()>> {
    let mut table = store_locks().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        table
            .entry(store_dir.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Compute the isolated shadow-git store directory for `canonical_ws`.
/// Stored strictly outside the workspace so `git status` is never polluted.
pub fn shadow_store_dir(canonical_ws: &Path, store_root: Option<&Path>) -> PathBuf {
    let digest = Sha256::digest(canonical_ws.to_string_lossy().as_bytes());
    let ws_hash: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    match store_root {
        Some(root) => root.join("shadow-checkpoints").join(ws_hash),
        None => std::env::temp_dir()
            .join("tofu-shadow-checkpoints")
            .join(ws_hash),
    }
}

struct TempIndexGuard {
    path: PathBuf,
}

impl TempIndexGuard {
    fn new(git_dir: &Path) -> Self {
        let pid = std::process::id();
        let nonce = SHADOW_INDEX_NONCE.fetch_add(1, Ordering::Relaxed);
        Self {
            path: git_dir.join(format!("tmp-idx-{pid}-{nonce}")),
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

fn run_shadow_git(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
) -> Result<Vec<u8>, String> {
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
    let output = cmd
        .output()
        .map_err(|err| format!("failed to execute git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "shadow git {:?} failed (exit {:?}): {detail}",
            args.first().copied().unwrap_or(""),
            output.status.code()
        ));
    }
    Ok(output.stdout)
}

fn ensure_shadow_repo(canonical_ws: &Path, store_dir: &Path) -> Result<PathBuf, String> {
    let git_dir = store_dir.join("git");
    if !git_dir.join("HEAD").is_file() {
        fs::create_dir_all(&git_dir)
            .map_err(|err| format!("failed creating shadow store dir: {err}"))?;
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["init", "--bare", "--quiet"])
            .arg(&git_dir)
            .output()
            .map_err(|err| format!("failed initializing shadow git repo: {err}"))?;
        if !out.status.success() {
            return Err(format!(
                "git init --bare failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    sync_shadow_excludes(canonical_ws, &git_dir)?;
    Ok(git_dir)
}

fn sync_shadow_excludes(canonical_ws: &Path, git_dir: &Path) -> Result<(), String> {
    let info_dir = git_dir.join("info");
    fs::create_dir_all(&info_dir)
        .map_err(|err| format!("failed creating shadow info dir: {err}"))?;
    let mut rules = String::from(DEFAULT_SHADOW_EXCLUDES);
    // Honor the workspace repo's local `.git/info/exclude` (read-only) if present.
    let ws_exclude = canonical_ws.join(".git").join("info").join("exclude");
    if ws_exclude.is_file() {
        if let Ok(extra) = fs::read_to_string(&ws_exclude) {
            rules.push('\n');
            rules.push_str(&extra);
        }
    }
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    if existing != rules {
        atomic_write_file(&exclude_path, rules.as_bytes())
            .map_err(|err| format!("failed writing shadow exclude rules: {err}"))?;
    }
    Ok(())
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
    let out = cmd
        .output()
        .map_err(|err| format!("git commit-tree failed: {err}"))?;
    if !out.status.success() {
        return Err(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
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

fn count_tree_diff_files(git_dir: &Path, from_tree: &str, to_tree: &str) -> usize {
    let Ok(raw) = run_shadow_git(
        git_dir,
        None,
        None,
        &["diff-tree", "-r", "-z", "--name-only", from_tree, to_tree],
    ) else {
        return 0;
    };
    raw.split(|&b| b == 0).filter(|s| !s.is_empty()).count()
}

fn load_manifest(store_dir: &Path) -> Vec<CheckpointRecord> {
    let manifest_path = store_dir.join("checkpoints.json");
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_manifest(store_dir: &Path, records: &[CheckpointRecord]) -> Result<(), String> {
    let manifest_path = store_dir.join("checkpoints.json");
    let bytes = serde_json::to_vec_pretty(records)
        .map_err(|err| format!("failed serializing checkpoint manifest: {err}"))?;
    atomic_write_file(&manifest_path, &bytes)
        .map_err(|err| format!("failed saving checkpoint manifest: {err}"))
}

fn resolve_checkpoint_tree(
    records: &[CheckpointRecord],
    selector: &str,
) -> Result<(String, String), String> {
    let sel = selector.trim();
    if sel.is_empty() || sel.eq_ignore_ascii_case("latest") {
        let last = records
            .last()
            .ok_or_else(|| "no checkpoints exist for this workspace yet".to_owned())?;
        return Ok((last.id.clone(), last.tree_oid.clone()));
    }
    // Exact ID or tree/commit OID match
    if let Some(rec) = records
        .iter()
        .rev()
        .find(|r| r.id == sel || r.tree_oid == sel || r.commit_oid == sel)
    {
        return Ok((rec.id.clone(), rec.tree_oid.clone()));
    }
    // Unambiguous prefix match on ID or tree OID
    let matches: Vec<&CheckpointRecord> = records
        .iter()
        .filter(|r| r.id.starts_with(sel) || r.tree_oid.starts_with(sel))
        .collect();
    match matches.as_slice() {
        [single] => Ok((single.id.clone(), single.tree_oid.clone())),
        [] => Err(format!("checkpoint {sel:?} not found")),
        _ => Err(format!(
            "checkpoint prefix {sel:?} is ambiguous ({} matches)",
            matches.len()
        )),
    }
}

fn path_touches_dot_git(rel: &str) -> bool {
    Path::new(rel).components().any(|c| match c {
        Component::Normal(p) => p == ".git",
        _ => false,
    })
}

fn normalize_filter_paths(
    workspace: &Path,
    canonical_ws: &Path,
    raw_paths: Option<&Value>,
) -> Result<Vec<String>, String> {
    let Some(arr) = raw_paths.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(raw) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err("paths entries must be non-empty strings".to_owned());
        };
        let resolved = resolve_confined_path(workspace, raw)?;
        let rel = workspace_relative_display(canonical_ws, &resolved);
        if path_touches_dot_git(&rel) {
            return Err(format!("refusing to operate on .git path {raw:?}"));
        }
        let cleaned = rel.trim_end_matches('/').to_owned();
        if !cleaned.is_empty() && cleaned != "." {
            out.push(cleaned);
        }
    }
    Ok(out)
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── Schemas (Deferred / On-Demand Catalog — ZERO Round-0 wire bytes) ─────────

pub(super) fn workspace_checkpoint_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["create", "list"],
                "description": "Create a new shadow-git checkpoint (default) or list existing checkpoints."
            },
            "label": {
                "type": "string",
                "description": "Human-readable checkpoint label (for action=\"create\")."
            },
            "turn_id": {
                "type": "string",
                "description": "Optional Turn identifier associated with this checkpoint."
            }
        }
    })
}

pub(super) fn workspace_diff_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "from": {
                "type": "string",
                "description": "Base checkpoint ID or \"latest\" (default: \"latest\")."
            },
            "to": {
                "type": "string",
                "description": "Optional target checkpoint ID (omit to diff against current workspace)."
            },
            "paths": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Optional workspace-relative paths to filter the diff."
            },
            "stat_only": {
                "type": "boolean",
                "description": "Return only file change statistics without unified diff hunks."
            }
        }
    })
}

pub(super) fn workspace_rewind_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "checkpoint_id": {
                "type": "string",
                "description": "Target checkpoint ID (or \"latest\") to restore."
            },
            "paths": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Optional workspace-relative files/directories to selectively restore."
            },
            "dry_run": {
                "type": "boolean",
                "description": "Preview files that would be restored or removed without modifying disk."
            }
        },
        "required": ["checkpoint_id"]
    })
}

// ── Tool Entry Points ────────────────────────────────────────────────────────

/// Execute `workspace_checkpoint` (`create` or `list`).
pub fn tool_workspace_checkpoint(
    workspace: &Path,
    store_root: Option<&Path>,
    default_turn_id: Option<&str>,
    args: &Value,
) -> (String, bool) {
    let canonical_ws = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => return (format!("Error: workspace root unavailable: {err}"), true),
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("create");
    let store_dir = shadow_store_dir(&canonical_ws, store_root);
    let store_lock = lock_store(&store_dir);
    let _guard = store_lock.lock().unwrap_or_else(|e| e.into_inner());

    match action {
        "list" => {
            let records = load_manifest(&store_dir);
            let payload = json!({
                "workspace": canonical_ws.to_string_lossy(),
                "count": records.len(),
                "checkpoints": records,
            });
            (payload.to_string(), false)
        }
        "create" => {
            let git_dir = match ensure_shadow_repo(&canonical_ws, &store_dir) {
                Ok(d) => d,
                Err(err) => return (format!("Error creating checkpoint: {err}"), true),
            };
            let tree_oid = match capture_workspace_tree(&git_dir, &canonical_ws) {
                Ok(oid) => oid,
                Err(err) => return (format!("Error capturing workspace snapshot: {err}"), true),
            };
            let mut records = load_manifest(&store_dir);
            let seq = records.last().map_or(1, |r| r.seq + 1);
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("checkpoint-{seq:04}"));
            let turn_id = args
                .get("turn_id")
                .or_else(|| args.get("turnId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    default_turn_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
            let prev_commit = records.last().map(|r| r.commit_oid.as_str());
            let prev_tree = records.last().map(|r| r.tree_oid.as_str());
            let commit_oid = match create_shadow_commit(&git_dir, &tree_oid, prev_commit, &label) {
                Ok(oid) => oid,
                Err(err) => return (format!("Error committing shadow checkpoint: {err}"), true),
            };
            let short = &tree_oid[..8.min(tree_oid.len())];
            let id = format!("cp-{seq:04}-{short}");
            let ref_name = format!("refs/tofu/checkpoints/{id}");
            let _ = run_shadow_git(&git_dir, None, None, &["update-ref", &ref_name, &commit_oid]);

            let entries = match list_tree_entries(&git_dir, &tree_oid) {
                Ok(m) => m,
                Err(err) => return (format!("Error inspecting checkpoint tree: {err}"), true),
            };
            let file_count = entries.len();
            let changed_files = match prev_tree {
                Some(prev) => count_tree_diff_files(&git_dir, prev, &tree_oid),
                None => file_count,
            };
            let record = CheckpointRecord {
                id,
                seq,
                label,
                turn_id,
                timestamp_ms: now_unix_ms(),
                tree_oid,
                commit_oid,
                file_count,
                changed_files,
            };
            records.push(record.clone());
            if let Err(err) = save_manifest(&store_dir, &records) {
                return (format!("Error saving checkpoint manifest: {err}"), true);
            }
            (json!({"status": "ok", "checkpoint": record}).to_string(), false)
        }
        other => (
            format!("Error: unknown workspace_checkpoint action {other:?} (expected \"create\" or \"list\")"),
            true,
        ),
    }
}

/// Execute `workspace_diff` between two checkpoints or between a checkpoint and the live workspace.
pub fn tool_workspace_diff(
    workspace: &Path,
    store_root: Option<&Path>,
    args: &Value,
) -> (String, bool) {
    let canonical_ws = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => return (format!("Error: workspace root unavailable: {err}"), true),
    };
    let filters = match normalize_filter_paths(workspace, &canonical_ws, args.get("paths")) {
        Ok(f) => f,
        Err(err) => return (format!("Error running workspace_diff: {err}"), true),
    };
    let stat_only = args
        .get("stat_only")
        .or_else(|| args.get("statOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let from_sel = args
        .get("from")
        .or_else(|| args.get("checkpoint_id"))
        .and_then(Value::as_str)
        .unwrap_or("latest");
    let to_sel = args
        .get("to")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let store_dir = shadow_store_dir(&canonical_ws, store_root);
    let store_lock = lock_store(&store_dir);
    let _guard = store_lock.lock().unwrap_or_else(|e| e.into_inner());

    let records = load_manifest(&store_dir);
    let (from_id, from_tree) = match resolve_checkpoint_tree(&records, from_sel) {
        Ok(v) => v,
        Err(err) => return (format!("Error running workspace_diff: {err}"), true),
    };
    let git_dir = match ensure_shadow_repo(&canonical_ws, &store_dir) {
        Ok(d) => d,
        Err(err) => return (format!("Error opening shadow store: {err}"), true),
    };
    let (to_label, to_tree) = match to_sel {
        Some(sel) => match resolve_checkpoint_tree(&records, sel) {
            Ok((id, tree)) => (id, tree),
            Err(err) => return (format!("Error running workspace_diff: {err}"), true),
        },
        None => match capture_workspace_tree(&git_dir, &canonical_ws) {
            Ok(tree) => ("workspace".to_owned(), tree),
            Err(err) => return (format!("Error snapshotting current workspace: {err}"), true),
        },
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
    let stat_out = match run_shadow_git(&git_dir, None, None, &stat_args) {
        Ok(b) => String::from_utf8_lossy(&b).trim_end().to_owned(),
        Err(err) => return (format!("Error running workspace_diff stat: {err}"), true),
    };
    if stat_out.is_empty() {
        return (
            format!("# workspace_diff ({from_id} -> {to_label})\n(no differences)"),
            false,
        );
    }
    if stat_only {
        return (
            format!("# workspace_diff ({from_id} -> {to_label})\n{stat_out}"),
            false,
        );
    }

    let mut patch_args: Vec<&str> =
        vec!["diff-tree", "-r", "-p", "--no-color", &from_tree, &to_tree];
    if !filters.is_empty() {
        patch_args.push("--");
        for f in &filters {
            patch_args.push(f.as_str());
        }
    }
    let patch_out = match run_shadow_git(&git_dir, None, None, &patch_args) {
        Ok(b) => String::from_utf8_lossy(&b).trim_end().to_owned(),
        Err(err) => return (format!("Error running workspace_diff patch: {err}"), true),
    };
    (
        format!("# workspace_diff ({from_id} -> {to_label})\n{stat_out}\n\n{patch_out}"),
        false,
    )
}

/// Execute `workspace_rewind`, returning `(output, is_error)`.
pub fn tool_workspace_rewind(
    workspace: &Path,
    store_root: Option<&Path>,
    mutex: &FileEditMutex,
    args: &Value,
) -> (String, bool) {
    let (out, err, _) = tool_workspace_rewind_with_touched(workspace, store_root, mutex, args);
    (out, err)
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

fn snapshot_disk_preimage(path: &Path) -> Result<DiskPreimage, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(DiskPreimage::Absent),
        Err(err) => return Err(format!("failed stat preimage {}: {err}", path.display())),
    };
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = fs::read_link(path)
                .map_err(|err| format!("failed reading symlink {}: {err}", path.display()))?;
            return Ok(DiskPreimage::Symlink { target });
        }
        #[cfg(not(unix))]
        {
            return Ok(DiskPreimage::Absent);
        }
    }
    if meta.is_dir() {
        return Err(format!(
            "cannot overwrite directory {} during rewind",
            path.display()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|err| format!("failed reading preimage {}: {err}", path.display()))?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = None;
    Ok(DiskPreimage::File { bytes, mode })
}

fn restore_disk_preimage(path: &Path, preimage: &DiskPreimage) {
    match preimage {
        DiskPreimage::Absent => {
            let _ = fs::remove_file(path);
        }
        DiskPreimage::File { bytes, mode } => {
            let _ = atomic_write_file_with_mode(path, bytes, *mode);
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

/// Execute `workspace_rewind` atomically and return `(output, is_error, touched_paths)`.
pub fn tool_workspace_rewind_with_touched(
    workspace: &Path,
    store_root: Option<&Path>,
    mutex: &FileEditMutex,
    args: &Value,
) -> (String, bool, Vec<(String, PathBuf)>) {
    let canonical_ws = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => {
            return (
                format!("Error: workspace root unavailable: {err}"),
                true,
                Vec::new(),
            )
        }
    };
    let Some(sel) = args
        .get("checkpoint_id")
        .or_else(|| args.get("checkpointId"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (
            "Error: workspace_rewind requires checkpoint_id (or \"latest\")".into(),
            true,
            Vec::new(),
        );
    };
    let filters = match normalize_filter_paths(workspace, &canonical_ws, args.get("paths")) {
        Ok(f) => f,
        Err(err) => {
            return (
                format!("Error running workspace_rewind: {err}"),
                true,
                Vec::new(),
            )
        }
    };
    let dry_run = args
        .get("dry_run")
        .or_else(|| args.get("dryRun"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let store_dir = shadow_store_dir(&canonical_ws, store_root);
    let store_lock = lock_store(&store_dir);
    let _store_guard = store_lock.lock().unwrap_or_else(|e| e.into_inner());

    let records = load_manifest(&store_dir);
    let (cp_id, target_tree) = match resolve_checkpoint_tree(&records, sel) {
        Ok(v) => v,
        Err(err) => {
            return (
                format!("Error running workspace_rewind: {err}"),
                true,
                Vec::new(),
            )
        }
    };
    let git_dir = match ensure_shadow_repo(&canonical_ws, &store_dir) {
        Ok(d) => d,
        Err(err) => {
            return (
                format!("Error opening shadow store: {err}"),
                true,
                Vec::new(),
            )
        }
    };

    let target_entries = match list_tree_entries(&git_dir, &target_tree) {
        Ok(m) => m,
        Err(err) => {
            return (
                format!("Error reading checkpoint tree: {err}"),
                true,
                Vec::new(),
            )
        }
    };
    let current_tree = match capture_workspace_tree(&git_dir, &canonical_ws) {
        Ok(oid) => oid,
        Err(err) => {
            return (
                format!("Error snapshotting current workspace: {err}"),
                true,
                Vec::new(),
            )
        }
    };
    let current_entries = match list_tree_entries(&git_dir, &current_tree) {
        Ok(m) => m,
        Err(err) => {
            return (
                format!("Error reading current workspace tree: {err}"),
                true,
                Vec::new(),
            )
        }
    };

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
        let receipt = json!({
            "status": "dry_run",
            "checkpoint_id": cp_id,
            "tree_oid": target_tree,
            "would_restore": to_restore.iter().map(|(r, _)| r).collect::<Vec<_>>(),
            "would_remove": to_remove,
            "unchanged_count": unchanged_count,
        });
        return (receipt.to_string(), false, Vec::new());
    }

    // Validate confinement of EVERY target & removal path before mutating a single file.
    let mut resolved_restore: Vec<(String, PathBuf, TreeEntry)> =
        Vec::with_capacity(to_restore.len());
    let mut resolved_remove: Vec<(String, PathBuf)> = Vec::with_capacity(to_remove.len());
    let mut all_lock_paths: Vec<PathBuf> = Vec::with_capacity(to_restore.len() + to_remove.len());

    for (rel, entry) in to_restore {
        if path_touches_dot_git(&rel) {
            return (
                format!("Error: refusing to rewind .git path {rel:?}"),
                true,
                Vec::new(),
            );
        }
        let resolved = match resolve_confined_path(workspace, &rel) {
            Ok(p) => p,
            Err(err) => {
                return (
                    format!("Error validating rewind path {rel:?}: {err}"),
                    true,
                    Vec::new(),
                )
            }
        };
        all_lock_paths.push(resolved.clone());
        resolved_restore.push((rel, resolved, entry));
    }
    for rel in to_remove {
        if path_touches_dot_git(&rel) {
            return (
                format!("Error: refusing to remove .git path {rel:?}"),
                true,
                Vec::new(),
            );
        }
        let resolved = match resolve_confined_path(workspace, &rel) {
            Ok(p) => p,
            Err(err) => {
                return (
                    format!("Error validating rewind removal path {rel:?}: {err}"),
                    true,
                    Vec::new(),
                )
            }
        };
        all_lock_paths.push(resolved.clone());
        resolved_remove.push((rel, resolved));
    }

    // Acquire per-path sorted reentrant mutexes (no workspace lease).
    let _file_guard = mutex.lock_paths(&all_lock_paths);

    // Pre-fetch every blob from shadow-git BEFORE touching disk.
    let mut staged_blobs: Vec<(String, PathBuf, TreeEntry, Vec<u8>)> =
        Vec::with_capacity(resolved_restore.len());
    for (rel, resolved, entry) in resolved_restore {
        let bytes = match run_shadow_git(&git_dir, None, None, &["cat-file", "blob", &entry.oid]) {
            Ok(b) => b,
            Err(err) => {
                return (
                    format!("Error reading blob {} for {rel}: {err}", entry.oid),
                    true,
                    Vec::new(),
                )
            }
        };
        if entry.is_symlink {
            let target_str = String::from_utf8_lossy(&bytes);
            // Ensure restored symlink stays confined inside workspace!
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
            if let Err(err) = resolve_confined_path(workspace, &candidate_target) {
                return (
                    format!("Error: refusing to restore escaping symlink {rel}: {err}"),
                    true,
                    Vec::new(),
                );
            }
        }
        staged_blobs.push((rel, resolved, entry, bytes));
    }

    // Snapshot preimages of all paths to be removed or restored for rollback on partial failure.
    let mut preimages: HashMap<PathBuf, DiskPreimage> = HashMap::new();
    for (_, path) in &resolved_remove {
        if !preimages.contains_key(path) {
            match snapshot_disk_preimage(path) {
                Ok(pre) => {
                    preimages.insert(path.clone(), pre);
                }
                Err(err) => return (format!("Error preparing rewind: {err}"), true, Vec::new()),
            }
        }
    }
    for (_, path, _, _) in &staged_blobs {
        if !preimages.contains_key(path) {
            match snapshot_disk_preimage(path) {
                Ok(pre) => {
                    preimages.insert(path.clone(), pre);
                }
                Err(err) => return (format!("Error preparing rewind: {err}"), true, Vec::new()),
            }
        }
    }

    // Apply removals FIRST (clears path conflicts if a file became a dir or vice versa), then restores.
    let mut applied_paths: Vec<PathBuf> =
        Vec::with_capacity(resolved_remove.len() + staged_blobs.len());
    let mut removed_rels: Vec<String> = Vec::with_capacity(resolved_remove.len());
    let mut restored_rels: Vec<String> = Vec::with_capacity(staged_blobs.len());
    let mut touched: Vec<(String, PathBuf)> =
        Vec::with_capacity(resolved_remove.len() + staged_blobs.len());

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
                rollback(&applied_paths, &preimages);
                return (
                    format!("Error removing {rel} during rewind: {err} (rolled back)"),
                    true,
                    Vec::new(),
                );
            }
            prune_empty_parents(&canonical_ws, path);
        }
        applied_paths.push(path.clone());
        removed_rels.push(rel.clone());
        touched.push((rel.clone(), path.clone()));
    }

    for (rel, path, entry, bytes) in &staged_blobs {
        if entry.is_symlink {
            #[cfg(unix)]
            {
                if let Some(parent) = path.parent() {
                    if let Err(err) = fs::create_dir_all(parent) {
                        rollback(&applied_paths, &preimages);
                        return (
                            format!("Error creating parent dir for {rel}: {err} (rolled back)"),
                            true,
                            Vec::new(),
                        );
                    }
                }
                let _ = fs::remove_file(path);
                let target_str = String::from_utf8_lossy(bytes);
                if let Err(err) = std::os::unix::fs::symlink(target_str.as_ref(), path) {
                    rollback(&applied_paths, &preimages);
                    return (
                        format!("Error restoring symlink {rel}: {err} (rolled back)"),
                        true,
                        Vec::new(),
                    );
                }
            }
            #[cfg(not(unix))]
            {
                if let Err(err) = atomic_write_file_with_mode(path, bytes, None) {
                    rollback(&applied_paths, &preimages);
                    return (
                        format!("Error restoring {rel}: {err} (rolled back)"),
                        true,
                        Vec::new(),
                    );
                }
            }
        } else {
            let file_mode = if (entry.mode & 0o111) != 0 {
                0o755
            } else {
                0o644
            };
            if let Err(err) = atomic_write_file_with_mode(path, bytes, Some(file_mode)) {
                rollback(&applied_paths, &preimages);
                return (
                    format!("Error restoring {rel} during rewind: {err} (rolled back)"),
                    true,
                    Vec::new(),
                );
            }
        }
        applied_paths.push(path.clone());
        restored_rels.push(rel.clone());
        touched.push((rel.clone(), path.clone()));
    }

    let receipt = json!({
        "status": "ok",
        "checkpoint_id": cp_id,
        "tree_oid": target_tree,
        "restored_count": restored_rels.len(),
        "removed_count": removed_rels.len(),
        "unchanged_count": unchanged_count,
        "restored": restored_rels,
        "removed": removed_rels,
    });
    (receipt.to_string(), false, touched)
}

// ── Reusable Backend / CLI / Diff-Drawer Checkpoint Service Port ─────────────

/// Single file entry inside a structured [`WorkspaceDiffResult`] (ready for CLI
/// ANSI rendering and backend/Web Diff Drawer routes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDiffFile {
    pub path: String,
    pub status: String,
    pub additions: usize,
    pub deletions: usize,
    pub patch: String,
}

/// Structured net diff between two shadow-git checkpoints or between a
/// checkpoint and the current workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDiffResult {
    pub from_id: String,
    pub to_label: String,
    pub stat: String,
    pub unified_patch: String,
    pub files: Vec<WorkspaceDiffFile>,
    pub has_changes: bool,
}

/// Structured atomic rewind receipt returned by [`WorkspaceCheckpointPort`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRewindResult {
    pub checkpoint_id: String,
    pub tree_oid: String,
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged_count: usize,
    pub dry_run: bool,
}

/// Single authority classifier for tools that may mutate files inside a
/// workspace and therefore trigger automatic shadow-git checkpoint capture on a
/// Turn boundary.
pub fn is_workspace_mutating_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "write_file"
            | "edit_file"
            | "multi_edit"
            | "delete_file"
            | "move_file"
            | "apply_patch"
            | "run_command"
            | "workspace_rewind"
    )
}

/// Resolve a persistent shadow-git store root strictly outside `workspace` so
/// `--resume` sessions retain checkpoints across process restarts while never
/// polluting `git status`. Returns `None` (default `$TMPDIR` shadow root) if
/// the user state directory overlaps `workspace`.
pub fn default_persistent_checkpoint_store_root(workspace: &Path) -> Option<PathBuf> {
    let candidate = if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            Some(PathBuf::from(trimmed).join("tofu"))
        } else {
            None
        }
    } else {
        None
    }
    .or_else(|| {
        std::env::var("HOME")
            .ok()
            .map(|h| h.trim().to_owned())
            .filter(|h| !h.is_empty())
            .map(|h| PathBuf::from(h).join(".tofu"))
    })?;
    let canonical_ws = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    if candidate.starts_with(&canonical_ws) || canonical_ws.starts_with(&candidate) {
        return None;
    }
    Some(candidate)
}

/// Backend/Web/CLI service port for shadow-git workspace checkpoints, diffs,
/// and atomic rewind (designed for direct reuse by `AgentRunner`, `tofu chat`,
/// `tofu run`, and future server Diff Drawer endpoints).
pub trait WorkspaceCheckpointPort: Send + Sync {
    fn capture_checkpoint(
        &self,
        workspace: &Path,
        label: &str,
        turn_id: Option<&str>,
        deduplicate: bool,
    ) -> Result<CheckpointRecord, String>;

    fn list_checkpoints(&self, workspace: &Path) -> Result<Vec<CheckpointRecord>, String>;

    fn diff_checkpoint(
        &self,
        workspace: &Path,
        from_selector: &str,
        to_selector: Option<&str>,
        paths: &[String],
    ) -> Result<WorkspaceDiffResult, String>;

    fn rewind_checkpoint(
        &self,
        workspace: &Path,
        checkpoint_selector: &str,
        paths: &[String],
        dry_run: bool,
    ) -> Result<WorkspaceRewindResult, String>;
}

/// Concrete [`WorkspaceCheckpointPort`] backed by the zero-interference
/// shadow-git bare object store.
#[derive(Clone)]
pub struct ShadowGitCheckpointService {
    store_root: Option<PathBuf>,
    edit_mutex: Arc<FileEditMutex>,
}

impl ShadowGitCheckpointService {
    pub fn new(store_root: Option<PathBuf>) -> Self {
        Self {
            store_root,
            edit_mutex: Arc::new(FileEditMutex::new()),
        }
    }

    pub fn with_edit_mutex(store_root: Option<PathBuf>, edit_mutex: Arc<FileEditMutex>) -> Self {
        Self {
            store_root,
            edit_mutex,
        }
    }

    pub fn store_root(&self) -> Option<&Path> {
        self.store_root.as_deref()
    }

    /// Return the most recent recorded checkpoint for `workspace`, if any.
    pub fn latest_checkpoint(&self, workspace: &Path) -> Result<Option<CheckpointRecord>, String> {
        let records = self.list_checkpoints(workspace)?;
        Ok(records.into_iter().last())
    }

    /// Return `true` when the live workspace tree OID is byte-for-byte
    /// identical to `checkpoint_selector` without creating a new commit.
    pub fn workspace_matches_checkpoint(
        &self,
        workspace: &Path,
        checkpoint_selector: &str,
    ) -> Result<bool, String> {
        let canonical_ws = fs::canonicalize(workspace)
            .map_err(|err| format!("workspace root unavailable: {err}"))?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        let store_lock = lock_store(&store_dir);
        let _guard = store_lock.lock().unwrap_or_else(|e| e.into_inner());
        let records = load_manifest(&store_dir);
        let (_, target_tree) = resolve_checkpoint_tree(&records, checkpoint_selector)?;
        let git_dir = ensure_shadow_repo(&canonical_ws, &store_dir)?;
        let live_tree = capture_workspace_tree(&git_dir, &canonical_ws)?;
        Ok(live_tree == target_tree)
    }
}

impl WorkspaceCheckpointPort for ShadowGitCheckpointService {
    fn capture_checkpoint(
        &self,
        workspace: &Path,
        label: &str,
        turn_id: Option<&str>,
        deduplicate: bool,
    ) -> Result<CheckpointRecord, String> {
        let canonical_ws = fs::canonicalize(workspace)
            .map_err(|err| format!("workspace root unavailable: {err}"))?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        let store_lock = lock_store(&store_dir);
        let _guard = store_lock.lock().unwrap_or_else(|e| e.into_inner());

        let git_dir = ensure_shadow_repo(&canonical_ws, &store_dir)?;
        let tree_oid = capture_workspace_tree(&git_dir, &canonical_ws)?;
        let mut records = load_manifest(&store_dir);
        if deduplicate {
            if let Some(last) = records.last() {
                if last.tree_oid == tree_oid {
                    return Ok(last.clone());
                }
            }
        }
        let seq = records.last().map_or(1, |r| r.seq + 1);
        let trimmed_label = label.trim();
        let effective_label = if trimmed_label.is_empty() {
            format!("checkpoint-{seq:04}")
        } else {
            trimmed_label.to_owned()
        };
        let effective_turn_id = turn_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let prev_commit = records.last().map(|r| r.commit_oid.as_str());
        let prev_tree = records.last().map(|r| r.tree_oid.as_str());
        let commit_oid = create_shadow_commit(&git_dir, &tree_oid, prev_commit, &effective_label)?;
        let short = &tree_oid[..8.min(tree_oid.len())];
        let id = format!("cp-{seq:04}-{short}");
        let ref_name = format!("refs/tofu/checkpoints/{id}");
        let _ = run_shadow_git(
            &git_dir,
            None,
            None,
            &["update-ref", &ref_name, &commit_oid],
        );

        let entries = list_tree_entries(&git_dir, &tree_oid)?;
        let file_count = entries.len();
        let changed_files = match prev_tree {
            Some(prev) => count_tree_diff_files(&git_dir, prev, &tree_oid),
            None => file_count,
        };
        let record = CheckpointRecord {
            id,
            seq,
            label: effective_label,
            turn_id: effective_turn_id,
            timestamp_ms: now_unix_ms(),
            tree_oid,
            commit_oid,
            file_count,
            changed_files,
        };
        records.push(record.clone());
        save_manifest(&store_dir, &records)?;
        Ok(record)
    }

    fn list_checkpoints(&self, workspace: &Path) -> Result<Vec<CheckpointRecord>, String> {
        let canonical_ws = fs::canonicalize(workspace)
            .map_err(|err| format!("workspace root unavailable: {err}"))?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        let store_lock = lock_store(&store_dir);
        let _guard = store_lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(load_manifest(&store_dir))
    }

    fn diff_checkpoint(
        &self,
        workspace: &Path,
        from_selector: &str,
        to_selector: Option<&str>,
        paths: &[String],
    ) -> Result<WorkspaceDiffResult, String> {
        let canonical_ws = fs::canonicalize(workspace)
            .map_err(|err| format!("workspace root unavailable: {err}"))?;
        let raw_paths = if paths.is_empty() {
            None
        } else {
            Some(Value::Array(
                paths.iter().map(|p| Value::String(p.clone())).collect(),
            ))
        };
        let filters = normalize_filter_paths(workspace, &canonical_ws, raw_paths.as_ref())?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        let store_lock = lock_store(&store_dir);
        let _guard = store_lock.lock().unwrap_or_else(|e| e.into_inner());

        let records = load_manifest(&store_dir);
        let (from_id, from_tree) = resolve_checkpoint_tree(&records, from_selector)?;
        let git_dir = ensure_shadow_repo(&canonical_ws, &store_dir)?;
        let (to_label, to_tree) = match to_selector.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sel) => resolve_checkpoint_tree(&records, sel)?,
            None => (
                "workspace".to_owned(),
                capture_workspace_tree(&git_dir, &canonical_ws)?,
            ),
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
        let stat = String::from_utf8_lossy(&run_shadow_git(&git_dir, None, None, &stat_args)?)
            .trim_end()
            .to_owned();
        if stat.is_empty() {
            return Ok(WorkspaceDiffResult {
                from_id,
                to_label,
                stat: String::new(),
                unified_patch: String::new(),
                files: Vec::new(),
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
        let unified_patch =
            String::from_utf8_lossy(&run_shadow_git(&git_dir, None, None, &patch_args)?)
                .trim_end()
                .to_owned();
        let files = parse_unified_diff_files(&unified_patch);
        Ok(WorkspaceDiffResult {
            from_id,
            to_label,
            stat,
            unified_patch,
            files,
            has_changes: true,
        })
    }

    fn rewind_checkpoint(
        &self,
        workspace: &Path,
        checkpoint_selector: &str,
        paths: &[String],
        dry_run: bool,
    ) -> Result<WorkspaceRewindResult, String> {
        let mut args = serde_json::Map::new();
        args.insert(
            "checkpoint_id".into(),
            Value::String(checkpoint_selector.to_owned()),
        );
        args.insert("dry_run".into(), Value::Bool(dry_run));
        if !paths.is_empty() {
            args.insert(
                "paths".into(),
                Value::Array(paths.iter().map(|p| Value::String(p.clone())).collect()),
            );
        }
        let (out, is_err, _) = tool_workspace_rewind_with_touched(
            workspace,
            self.store_root.as_deref(),
            &self.edit_mutex,
            &Value::Object(args),
        );
        if is_err {
            return Err(out);
        }
        let val: Value = serde_json::from_str(&out)
            .map_err(|err| format!("failed parsing rewind receipt: {err}"))?;
        let str_vec = |key: &str| -> Vec<String> {
            val.get(key)
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let (restored, removed) = if dry_run {
            (str_vec("would_restore"), str_vec("would_remove"))
        } else {
            (str_vec("restored"), str_vec("removed"))
        };
        Ok(WorkspaceRewindResult {
            checkpoint_id: val["checkpoint_id"]
                .as_str()
                .unwrap_or(checkpoint_selector)
                .to_owned(),
            tree_oid: val["tree_oid"].as_str().unwrap_or("").to_owned(),
            restored,
            removed,
            unchanged_count: val["unchanged_count"].as_u64().unwrap_or(0) as usize,
            dry_run,
        })
    }
}

/// Split a `git diff-tree -r -p` patch into per-file structured diff entries.
pub fn parse_unified_diff_files(patch: &str) -> Vec<WorkspaceDiffFile> {
    let mut files: Vec<WorkspaceDiffFile> = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();

    let flush = |lines: &mut Vec<&str>, out: &mut Vec<WorkspaceDiffFile>| {
        if lines.is_empty() {
            return;
        }
        let header = lines[0];
        let mut path = header
            .strip_prefix("diff --git a/")
            .and_then(|rest| rest.split(" b/").nth(1))
            .unwrap_or("")
            .to_owned();
        let mut status = "modified".to_owned();
        let mut additions = 0usize;
        let mut deletions = 0usize;
        for &line in lines.iter().skip(1) {
            if line.starts_with("new file mode ") {
                status = "added".to_owned();
            } else if line.starts_with("deleted file mode ") {
                status = "deleted".to_owned();
            } else if let Some(p) = line.strip_prefix("+++ b/") {
                if path.is_empty() {
                    path = p.to_owned();
                }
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
        if !path.is_empty() {
            out.push(WorkspaceDiffFile {
                path,
                status,
                additions,
                deletions,
                patch: lines.join("\n"),
            });
        }
        lines.clear();
    };

    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            flush(&mut current_lines, &mut files);
        }
        if !current_lines.is_empty() || line.starts_with("diff --git ") {
            current_lines.push(line);
        }
    }
    flush(&mut current_lines, &mut files);
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn shadow_checkpoint_diff_and_rewind_work_in_non_git_workspace_and_preserve_ignored_dirs() {
        let ws = make_temp_dir("tofu-ckpt-nongit");
        let store = make_temp_dir("tofu-ckpt-store-nongit");
        let mutex = FileEditMutex::new();

        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join("target")).unwrap();
        fs::write(ws.join("src/a.txt"), "alpha v1\n").unwrap();
        fs::write(ws.join("src/b.txt"), "beta v1\n").unwrap();
        fs::write(ws.join("target/build.artifact"), "keep me\n").unwrap();

        let (cp_out, cp_err) = tool_workspace_checkpoint(
            &ws,
            Some(&store),
            Some("turn-1"),
            &json!({"action": "create", "label": "before-refactor"}),
        );
        assert!(!cp_err, "{cp_out}");
        let cp_val: Value = serde_json::from_str(&cp_out).unwrap();
        let cp_id = cp_val["checkpoint"]["id"].as_str().unwrap().to_owned();
        assert_eq!(cp_val["checkpoint"]["file_count"], 2);
        assert_eq!(cp_val["checkpoint"]["turn_id"], "turn-1");

        // Mutate: edit a.txt, delete b.txt, create c.txt, touch ignored target/build.artifact
        fs::write(ws.join("src/a.txt"), "alpha v2 mutated\n").unwrap();
        fs::remove_file(ws.join("src/b.txt")).unwrap();
        fs::write(ws.join("src/c.txt"), "brand new file\n").unwrap();
        fs::write(ws.join("target/build.artifact"), "updated build output\n").unwrap();

        let (diff_out, diff_err) = tool_workspace_diff(&ws, Some(&store), &json!({"from": cp_id}));
        assert!(!diff_err, "{diff_out}");
        assert!(diff_out.contains("src/a.txt"), "{diff_out}");
        assert!(diff_out.contains("src/b.txt"), "{diff_out}");
        assert!(diff_out.contains("src/c.txt"), "{diff_out}");
        assert!(
            !diff_out.contains("build.artifact"),
            "ignored dir must not appear in diff: {diff_out}"
        );

        // Path traversal must be refused cleanly
        let (esc_out, esc_err) = tool_workspace_rewind(
            &ws,
            Some(&store),
            &mutex,
            &json!({"checkpoint_id": cp_id, "paths": ["../outside.txt"]}),
        );
        assert!(esc_err, "escape must fail: {esc_out}");
        assert_eq!(
            fs::read_to_string(ws.join("src/a.txt")).unwrap(),
            "alpha v2 mutated\n"
        );

        // Full atomic rewind
        let (rw_out, rw_err) =
            tool_workspace_rewind(&ws, Some(&store), &mutex, &json!({"checkpoint_id": cp_id}));
        assert!(!rw_err, "{rw_out}");
        assert_eq!(
            fs::read_to_string(ws.join("src/a.txt")).unwrap(),
            "alpha v1\n"
        );
        assert_eq!(
            fs::read_to_string(ws.join("src/b.txt")).unwrap(),
            "beta v1\n"
        );
        assert!(
            !ws.join("src/c.txt").exists(),
            "post-checkpoint file must be removed"
        );
        assert_eq!(
            fs::read_to_string(ws.join("target/build.artifact")).unwrap(),
            "updated build output\n",
            "ignored dir must survive rewind untouched"
        );

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&store);
    }

    #[test]
    fn shadow_checkpoint_never_touches_real_git_head_index_status_or_branches() {
        let ws = make_temp_dir("tofu-ckpt-realgit");
        let store = make_temp_dir("tofu-ckpt-store-realgit");
        let mutex = FileEditMutex::new();

        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(&ws)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        git(&["init", "-b", "main"]);
        fs::write(ws.join("tracked.rs"), "fn main() {}\n").unwrap();
        git(&["add", "tracked.rs"]);
        git(&["commit", "-m", "initial"]);

        // Leave a staged change AND an untracked file to prove user's real index is preserved byte-for-byte!
        fs::write(ws.join("tracked.rs"), "fn main() { /* staged */ }\n").unwrap();
        git(&["add", "tracked.rs"]);
        fs::write(ws.join("untracked.rs"), "pub fn extra() {}\n").unwrap();

        let head_before = fs::read(ws.join(".git/HEAD")).unwrap();
        let index_before = fs::read(ws.join(".git/index")).unwrap();
        let status_before = git(&["status", "--porcelain"]);
        let branches_before = git(&["branch", "--list"]);

        let (cp_out, cp_err) = tool_workspace_checkpoint(
            &ws,
            Some(&store),
            None,
            &json!({"action": "create", "label": "turn-snap"}),
        );
        assert!(!cp_err, "{cp_out}");
        let cp_val: Value = serde_json::from_str(&cp_out).unwrap();
        let cp_id = cp_val["checkpoint"]["id"].as_str().unwrap().to_owned();

        // Real git state MUST be 100% untouched immediately after checkpoint!
        assert_eq!(fs::read(ws.join(".git/HEAD")).unwrap(), head_before);
        assert_eq!(fs::read(ws.join(".git/index")).unwrap(), index_before);
        assert_eq!(git(&["status", "--porcelain"]), status_before);
        assert_eq!(git(&["branch", "--list"]), branches_before);

        // Mutate workspace, diff, then rewind
        fs::write(ws.join("tracked.rs"), "fn main() { /* broken */ }\n").unwrap();
        fs::write(ws.join("untracked.rs"), "pub fn corrupted() {}\n").unwrap();
        fs::write(ws.join("junk.tmp"), "delete me\n").unwrap();

        let (diff_out, diff_err) = tool_workspace_diff(&ws, Some(&store), &json!({}));
        assert!(!diff_err, "{diff_out}");
        assert!(diff_out.contains("tracked.rs"), "{diff_out}");
        assert!(diff_out.contains("untracked.rs"), "{diff_out}");
        assert!(diff_out.contains("junk.tmp"), "{diff_out}");

        let (rw_out, rw_err) =
            tool_workspace_rewind(&ws, Some(&store), &mutex, &json!({"checkpoint_id": cp_id}));
        assert!(!rw_err, "{rw_out}");
        assert_eq!(
            fs::read_to_string(ws.join("tracked.rs")).unwrap(),
            "fn main() { /* staged */ }\n"
        );
        assert_eq!(
            fs::read_to_string(ws.join("untracked.rs")).unwrap(),
            "pub fn extra() {}\n"
        );
        assert!(!ws.join("junk.tmp").exists());

        // Real .git/HEAD, .git/index, status, and branches are STILL byte-for-byte untouched!
        assert_eq!(fs::read(ws.join(".git/HEAD")).unwrap(), head_before);
        assert_eq!(fs::read(ws.join(".git/index")).unwrap(), index_before);
        assert_eq!(git(&["status", "--porcelain"]), status_before);
        assert_eq!(git(&["branch", "--list"]), branches_before);

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&store);
    }
}
