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
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_paper::build_runner::toolchain::subprocess_output_max_bytes;

use super::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT;
use super::fs_ops::{
    atomic_write_file, atomic_write_file_before_publish, atomic_write_file_with_mode,
    resolve_confined_path, workspace_relative_display, FileEditMutex,
};
use super::paper_studio::run_bounded_subprocess;

const DEFAULT_SHADOW_EXCLUDES: &str = "\
.git
.git/
target/
node_modules/
.venv/
__pycache__/
";

/// Canonical Git empty tree OID used as baseline when diffing the first checkpoint.
pub const EMPTY_TREE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Sidecar metadata file recording the canonical workspace path owned by a
/// shadow-checkpoint directory (`<data>/shadow-checkpoints/<sha256[..16]>/workspace.json`).
/// Stored beside `checkpoints.json` so existing array-schema readers remain untouched.
pub const WORKSPACE_META_FILE: &str = "workspace.json";

/// Per-file diff summary attached to a [`CheckpointRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointFileStat {
    pub path: String,
    pub status: String,
    pub insertions: usize,
    pub deletions: usize,
}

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
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub insertions: usize,
    #[serde(default)]
    pub deletions: usize,
    /// Populated for the immediate capture receipt; the workspace manifest
    /// persists only checkpoint metadata so its size never scales with the
    /// number of changed files per turn.
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<CheckpointFileStat>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntry {
    mode: u32,
    oid: String,
    is_symlink: bool,
}

// Separate namespace from workspace edits. The last holder/waiter evicts
// its entry, so short-lived worker checkouts leave no resident lock behind.
fn lock_store(store_dir: &Path) -> super::fs_ops::FileEditGuard<'static> {
    static LOCKS: OnceLock<FileEditMutex> = OnceLock::new();
    LOCKS
        .get_or_init(FileEditMutex::new)
        .lock_paths(&[store_dir.to_path_buf()])
}

/// Compute the isolated shadow-git store directory for `canonical_ws`.
/// Stored strictly outside the workspace so `git status` is never polluted.
pub fn shadow_store_dir(canonical_ws: &Path, store_root: Option<&Path>) -> PathBuf {
    let digest = Sha256::digest(canonical_ws.to_string_lossy().as_bytes());
    let ws_hash: String = hex::encode(&digest[..16]);
    match store_root {
        Some(root) => root.join("shadow-checkpoints").join(ws_hash),
        None => std::env::temp_dir()
            .join("tofu-shadow-checkpoints")
            .join(ws_hash),
    }
}

fn build_shadow_git_command(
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

fn finish_shadow_git_output(
    args: &[&str],
    output: std::process::Output,
) -> Result<Vec<u8>, String> {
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

fn run_shadow_git(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    shadow_git_input(git_dir, work_tree, index_file, args, None)
}

fn shadow_git_input(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
    input: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut cmd = build_shadow_git_command(git_dir, work_tree, index_file, args);
    let output = tofu_project::git_lanes_engine::git_output_with_input(&mut cmd, input)
        .map_err(|err| format!("failed to execute git: {err}"))?;
    finish_shadow_git_output(args, output)
}

fn run_shadow_git_bounded(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    shadow_git_input_bounded(git_dir, work_tree, index_file, args, None)
}

fn shadow_git_input_bounded(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
    input: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    shadow_git_input_with_limits(
        git_dir,
        work_tree,
        index_file,
        args,
        input,
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
    )
}

fn shadow_git_input_with_limits(
    git_dir: &Path,
    work_tree: Option<&Path>,
    index_file: Option<&Path>,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut cmd = build_shadow_git_command(git_dir, work_tree, index_file, args);
    let output = tofu_project::git_lanes_engine::git_output_with_input_bounded(
        &mut cmd,
        input,
        timeout,
        max_output_bytes,
    )
    .map_err(|err| format!("failed to execute git: {err}"))?;
    finish_shadow_git_output(args, output)
}

fn read_regular_file_bounded(path: &Path, label: &str) -> Result<Vec<u8>, String> {
    let (file, meta) = super::media_provider_exec::open_regular_file_nofollow(path, label)?;
    let limit = MAX_FRAME_BODY_BYTES as u64;
    if meta.len() > limit {
        return Err(format!(
            "{label} '{}' exceeds maximum size of {MAX_FRAME_BODY_BYTES} bytes (got {} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read {label} '{}': {err}", path.display()))?;
    if bytes.len() > MAX_FRAME_BODY_BYTES {
        return Err(format!(
            "{label} '{}' exceeds maximum size of {MAX_FRAME_BODY_BYTES} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

fn diff_repository(canonical_ws: &Path, store_dir: &Path, live: bool) -> Result<PathBuf, String> {
    if live {
        ensure_shadow_repo(canonical_ws, store_dir)
    } else {
        // Both trees are immutable and already pinned by published refs.
        Ok(store_dir.join("git"))
    }
}

fn ensure_shadow_repo(canonical_ws: &Path, store_dir: &Path) -> Result<PathBuf, String> {
    let repo = prepare_shadow_repo(canonical_ws, store_dir)?;
    repo.publish(store_dir, || Ok(((), None)))?;
    Ok(repo.git_dir)
}

struct PreparedShadowRepo {
    git_dir: PathBuf,
    metadata: Option<Vec<u8>>,
    exclude: Option<fs::File>,
}

impl PreparedShadowRepo {
    // The rules are already visible and the owner sidecar depends only on
    // the workspace. Flush them during Git staging rather than after update-ref.
    // The manifest remains the only publication point.
    fn publish<T>(
        &self,
        store: &Path,
        capture: impl FnOnce() -> Result<(T, Option<Vec<u8>>), String>,
    ) -> Result<T, String> {
        let path = store.join("checkpoints.json");
        if self.metadata.is_none() && self.exclude.is_none() {
            let (value, manifest) = capture()?;
            if let Some(bytes) = manifest {
                atomic_write_file(&path, &bytes)
                    .map_err(|e| format!("failed saving checkpoint manifest: {e}"))?;
            }
            return Ok(value);
        }
        let save_metadata = || {
            if let Some(bytes) = &self.metadata {
                atomic_write_file(&store.join(WORKSPACE_META_FILE), bytes)
                    .map_err(|e| io::Error::other(format!("shadow workspace metadata: {e}")))?;
            }
            Ok::<_, io::Error>(())
        };
        let sync_rules = || {
            if let Some(file) = &self.exclude {
                file.sync_all()?;
                if let Ok(dir) = fs::File::open(self.git_dir.join("info")) {
                    let _ = dir.sync_all();
                }
            }
            Ok::<_, io::Error>(())
        };
        std::thread::scope(|scope| {
            let meta = self.metadata.as_ref().and_then(|_| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, save_metadata)
                    .ok()
            });
            let rules = self.exclude.as_ref().and_then(|_| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, sync_rules)
                    .ok()
            });
            let ready = || {
                let join = |h: std::thread::ScopedJoinHandle<'_, io::Result<()>>| {
                    h.join()
                        .map_err(|_| io::Error::other("shadow setup panicked"))?
                };
                let owner = meta.map_or_else(save_metadata, join);
                let excludes = rules.map_or_else(sync_rules, join);
                owner.and(excludes)
            };
            let (value, manifest) = match capture() {
                Ok(result) => result,
                Err(e) => {
                    let _ = ready();
                    return Err(e);
                }
            };
            match manifest {
                Some(bytes) => atomic_write_file_before_publish(&path, &bytes, ready),
                None => ready(),
            }
            .map_err(|e| format!("failed publishing shadow checkpoint: {e}"))?;
            Ok(value)
        })
    }
}

fn prepare_shadow_repo(
    canonical_ws: &Path,
    store_dir: &Path,
) -> Result<PreparedShadowRepo, String> {
    let git_dir = store_dir.join("git");
    if !git_dir.join("HEAD").is_file() {
        fs::create_dir_all(&git_dir)
            .map_err(|err| format!("failed creating shadow store dir: {err}"))?;
        init_shadow_repo(&git_dir)?;
    }
    Ok(PreparedShadowRepo {
        metadata: workspace_metadata_update(canonical_ws, store_dir)?,
        exclude: prepare_shadow_excludes(canonical_ws, store_dir, &git_dir)?,
        git_dir,
    })
}

fn build_init_shadow_repo_command(git_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        // No template hooks or sample files in a private object store.
        .args(["init", "--bare", "--quiet", "--template="])
        .arg(git_dir);
    cmd
}

fn init_shadow_repo(git_dir: &Path) -> Result<(), String> {
    let mut cmd = build_init_shadow_repo_command(git_dir);
    let out = run_bounded_subprocess(
        &mut cmd,
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
        "checkpoint_git_init",
    )
    .map_err(|err| format!("failed initializing shadow git repo: {err}"))?;
    if !out.status.success() {
        return Err(format!(
            "git init --bare failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn workspace_metadata_update(
    canonical_ws: &Path,
    store_dir: &Path,
) -> Result<Option<Vec<u8>>, String> {
    let workspace_str = canonical_ws.to_string_lossy();
    let meta_path = store_dir.join(WORKSPACE_META_FILE);
    if let Ok(raw) = fs::read_to_string(&meta_path) {
        if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
            if parsed.get("workspace").and_then(Value::as_str) == Some(workspace_str.as_ref()) {
                return Ok(None);
            }
        }
    }
    let payload = json!({
        "workspace": workspace_str,
        "updated_at_ms": now_unix_ms(),
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|err| format!("failed serializing shadow workspace metadata: {err}"))?;
    Ok(Some(bytes))
}

fn prepare_shadow_excludes(
    canonical_ws: &Path,
    store_dir: &Path,
    git_dir: &Path,
) -> Result<Option<fs::File>, String> {
    let info_dir = git_dir.join("info");
    fs::create_dir_all(&info_dir)
        .map_err(|err| format!("failed creating shadow info dir: {err}"))?;
    let mut rules = String::from(DEFAULT_SHADOW_EXCLUDES);
    // If the shadow store itself lives under the workspace tree (e.g., repo-local
    // `data/shadow-checkpoints`), exclude it so snapshots never recurse into themselves.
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
    if existing == rules {
        return Ok(None);
    }
    // Git needs this derived cache before staging. Make the complete rules
    // visible atomically and retain the exact inode for the publication fence.
    // After interruption the next capture always recomputes and compares them.
    let install = || -> io::Result<fs::File> {
        let mut tmp = tempfile::NamedTempFile::new_in(&info_dir)?;
        tmp.write_all(rules.as_bytes())?;
        tmp.persist(&exclude_path).map_err(|err| err.error)
    };
    install()
        .map(Some)
        .map_err(|e| format!("failed writing shadow exclude rules: {e}"))
}

// A previously staged file stays tracked after it becomes ignored. Discover
// membership with an EMPTY index every time and let Git resolve attributes,
// including nested/ignored .gitattributes, before reusing any stat entries.
fn staging_inputs(git_dir: &Path, workspace: &Path, empty: &Path) -> Option<(Vec<u8>, Sha256)> {
    // Validate and read `config` before spawning `git` so a symlink, FIFO, or
    // oversized config fails closed immediately instead of stalling `git` or
    // following the link.
    let config_bytes =
        read_regular_file_bounded(&git_dir.join("config"), "shadow git config").ok()?;
    let paths = run_shadow_git_bounded(
        git_dir,
        Some(workspace),
        Some(empty),
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )
    .ok()?;
    // Embedded repositories are directories in this listing, not ordinary
    // files. A gitlink can change without its directory changing.
    if paths.split(|b| *b == 0).any(|p| p.ends_with(b"/")) {
        return None;
    }
    let attrs = shadow_git_input_bounded(
        git_dir,
        Some(workspace),
        Some(empty),
        &["check-attr", "-z", "--stdin", "--all"],
        Some(&paths),
    )
    .ok()?;
    if attrs
        .split(|b| *b == 0)
        .skip(1)
        .step_by(3)
        .any(|attr| attr == b"filter")
    {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(Sha256::digest(&paths));
    hash.update(Sha256::digest(attrs));
    hash.update(Sha256::digest(config_bytes));
    Some((paths, hash))
}

fn capture_workspace_tree(git_dir: &Path, canonical_ws: &Path) -> Result<String, String> {
    let cached = git_dir.join("capture.index");
    let seal = git_dir.join("capture.sha256");
    let scratch = tempfile::tempdir_in(git_dir)
        .map_err(|err| format!("cannot create private staging directory: {err}"))?;
    let inputs = staging_inputs(git_dir, canonical_ws, &scratch.path().join("empty"));
    let digest = |index: &Path| {
        let (_, hash) = inputs.as_ref()?;
        let bytes = fs::read(index).ok()?;
        Some(hash.clone().chain_update(bytes).finalize())
    };
    // Git replaces the private name via index.lock. A hard link preserves
    // Git's original index timestamp (including its racy-clean protection).
    // Verify the actual linked bytes, so a torn cache pair or another process
    // publishing a different index can only cause a cold capture.
    let candidate = scratch.path().join("candidate");
    let previous = read_regular_file_bounded(&seal, "shadow git capture seal").ok();
    let warm = inputs.is_some()
        && previous.is_some()
        && fs::hard_link(&cached, &candidate).is_ok()
        && digest(&candidate).is_some_and(|d| Some(&d[..]) == previous.as_deref());
    let tmp_idx = if warm {
        candidate
    } else {
        scratch.path().join("fresh")
    };
    run_shadow_git(
        git_dir,
        Some(canonical_ws),
        Some(&tmp_idx),
        &["add", "-A", "--", "."],
    )?;
    let out = run_shadow_git_bounded(git_dir, Some(canonical_ws), Some(&tmp_idx), &["write-tree"])?;
    let oid = String::from_utf8_lossy(&out).trim().to_owned();
    if oid.len() < 40 {
        return Err(format!("unexpected git write-tree output: {oid:?}"));
    }
    if let (Some((paths, _)), Some(next)) = (&inputs, digest(&tmp_idx)) {
        // Bind only an index with exactly the observed membership. This
        // catches path changes between discovery and Git's staging pass.
        if (!warm || Some(&next[..]) != previous.as_deref())
            && run_shadow_git_bounded(
                git_dir,
                Some(canonical_ws),
                Some(&tmp_idx),
                &["ls-files", "--cached", "-z"],
            )
            .is_ok_and(|actual| actual == *paths)
            && fs::rename(&tmp_idx, cached).is_ok()
        {
            let pending = scratch.path().join("digest");
            if fs::write(&pending, next).is_ok() {
                let _ = fs::rename(pending, seal);
            }
        }
    }
    Ok(oid)
}

fn build_shadow_commit_command(
    git_dir: &Path,
    tree_oid: &str,
    parent_commit: Option<&str>,
    label: &str,
) -> Command {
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
    cmd
}

fn create_shadow_commit(
    git_dir: &Path,
    tree_oid: &str,
    parent_commit: Option<&str>,
    label: &str,
) -> Result<String, String> {
    create_shadow_commit_bounded(
        git_dir,
        tree_oid,
        parent_commit,
        label,
        DEFAULT_DOMAIN_CLI_TIMEOUT,
        subprocess_output_max_bytes(),
    )
}

fn create_shadow_commit_bounded(
    git_dir: &Path,
    tree_oid: &str,
    parent_commit: Option<&str>,
    label: &str,
    timeout: Duration,
    max_stream_bytes: usize,
) -> Result<String, String> {
    let mut cmd = build_shadow_commit_command(git_dir, tree_oid, parent_commit, label);
    let out = run_bounded_subprocess(
        &mut cmd,
        timeout,
        max_stream_bytes,
        "checkpoint_git_commit_tree",
    )
    .map_err(|err| format!("git commit-tree failed: {err}"))?;
    if !out.status.success() {
        return Err(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if out.stdout_truncated {
        return Err(format!(
            "git commit-tree stdout exceeded the output limit ({max_stream_bytes} bytes)"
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

#[derive(Debug, Default)]
struct TreeStats {
    file_count: usize,
    files: Vec<CheckpointFileStat>,
    insertions: usize,
    deletions: usize,
}

fn compute_tree_diff_stats(
    git_dir: &Path,
    previous: Option<&CheckpointRecord>,
    to_tree: &str,
) -> Result<TreeStats, String> {
    let from_tree = previous.map_or(EMPTY_TREE_OID, |r| r.tree_oid.as_str());
    let count = previous.map_or(0, |r| r.file_count);
    if from_tree == to_tree {
        return Ok(TreeStats {
            file_count: count,
            ..TreeStats::default()
        });
    }
    // With rename detection off, each --raw record has one NUL-terminated
    // path. Git emits the --numstat records after the raw records. Use
    // raw path bytes as keys (tabs, newlines and non-UTF8 are legal).
    let diff = run_shadow_git(
        git_dir,
        None,
        None,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--raw",
            "--numstat",
            from_tree,
            to_tree,
        ],
    )?;
    parse_tree_stats(&diff, count)
}

fn parse_tree_stats(diff: &[u8], prior_count: usize) -> Result<TreeStats, String> {
    let mut stats = TreeStats {
        file_count: prior_count,
        ..TreeStats::default()
    };
    let mut changes = HashMap::new();
    let mut records = diff.split(|&b| b == 0).filter(|part| !part.is_empty());
    let malformed = "incomplete shadow git diff-tree output";
    while let Some(record) = records.next() {
        if let Some(header) = record.strip_prefix(b":") {
            let mut fields = header.split(|&b| b == b' ');
            let old = fields.next().ok_or(malformed)?;
            let new = fields.next().ok_or(malformed)?;
            let status = match fields.nth(2).ok_or(malformed)? {
                b"A" => "added",
                b"D" => "deleted",
                b"M" | b"T" => "modified",
                _ => return Err(malformed.into()),
            };
            let name = records
                .next()
                .filter(|name| !name.is_empty())
                .ok_or(malformed)?;
            if path_touches_dot_git(&String::from_utf8_lossy(name)) {
                continue;
            }
            // Like ls-tree -r, count regular files and symlinks, excluding
            // gitlinks. A type change may cross that boundary in either direction.
            let blob = |mode: &[u8]| matches!(mode, b"100644" | b"100755" | b"120000");
            if blob(old) != blob(new) {
                stats.file_count = if blob(old) {
                    stats.file_count.checked_sub(1)
                } else {
                    stats.file_count.checked_add(1)
                }
                .ok_or("inconsistent checkpoint file count")?;
            }
            if changes.insert(name, status).is_some() {
                return Err(malformed.into());
            }
            continue;
        }
        let mut cols = record.splitn(3, |&b| b == b'\t');
        let lines = |raw: &[u8]| -> Result<usize, &'static str> {
            if raw == b"-" {
                return Ok(0);
            } // binary
            std::str::from_utf8(raw)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or(malformed)
        };
        let insertions = lines(cols.next().ok_or(malformed)?)?;
        let deletions = lines(cols.next().ok_or(malformed)?)?;
        let name = cols.next().ok_or(malformed)?;
        let path = String::from_utf8_lossy(name);
        if path_touches_dot_git(&path) {
            continue;
        }
        let status = changes.remove(name).ok_or(malformed)?;
        stats.insertions = stats.insertions.saturating_add(insertions);
        stats.deletions = stats.deletions.saturating_add(deletions);
        stats.files.push(CheckpointFileStat {
            path: path.into_owned(),
            status: status.to_owned(),
            insertions,
            deletions,
        });
    }
    if !changes.is_empty() {
        return Err(malformed.into());
    }
    Ok(stats)
}

// A writer must never reset the sequence or replace the only history after
// a read error. A dangling symlink also looks like NotFound to fs::read.
fn read_manifest(store_dir: &Path) -> Result<Vec<CheckpointRecord>, String> {
    let manifest_path = store_dir.join("checkpoints.json");
    match fs::symlink_metadata(&manifest_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot inspect checkpoint manifest: {e}")),
        Ok(meta) if !meta.is_file() => {
            return Err("checkpoint manifest must be a regular file".into())
        }
        Ok(_) => {}
    };
    let raw =
        fs::read(manifest_path).map_err(|e| format!("cannot read checkpoint manifest: {e}"))?;
    serde_json::from_slice(&raw).map_err(|e| format!("invalid checkpoint manifest: {e}"))
}

fn resolve_checkpoint_record<'a>(
    records: &'a [CheckpointRecord],
    selector: &str,
) -> Result<&'a CheckpointRecord, String> {
    let sel = selector.trim();
    if sel.is_empty() || sel.eq_ignore_ascii_case("latest") {
        return records
            .last()
            .ok_or_else(|| "no checkpoints exist for this workspace yet".to_owned());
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
        [] => Err(format!("checkpoint {sel:?} not found")),
        _ => Err(format!(
            "checkpoint prefix {sel:?} is ambiguous ({} matches)",
            matches.len()
        )),
    }
}

fn resolve_checkpoint_tree(
    records: &[CheckpointRecord],
    selector: &str,
) -> Result<(String, String), String> {
    let rec = resolve_checkpoint_record(records, selector)?;
    Ok((rec.id.clone(), rec.tree_oid.clone()))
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
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
            )
        }
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("create");
    let store_dir = shadow_store_dir(&canonical_ws, store_root);
    match action {
        "list" => {
            // Publication atomically replaces the entire document.
            let records = match read_manifest(&store_dir) {
                Ok(records) => records,
                Err(err) => return (format!("Error running workspace_checkpoint: {err}"), true),
            };
            let payload = json!({
                "workspace": canonical_ws.to_string_lossy(),
                "count": records.len(),
                "checkpoints": records,
            });
            (payload.to_string(), false)
        }
        "create" => {
            let _guard = lock_store(&store_dir);
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("");
            let turn_id = args
                .get("turn_id")
                .or_else(|| args.get("turnId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| default_turn_id.map(str::trim).filter(|s| !s.is_empty()));
            let summary = args
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match capture_checkpoint_locked(
                &canonical_ws,
                &store_dir,
                label,
                turn_id,
                summary,
                false,
            ) {
                Ok(record) => (json!({"status": "ok", "checkpoint": record}).to_string(), false),
                Err(err) => (format!("Error creating checkpoint: {err}"), true),
            }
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
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
            )
        }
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
    let guard = to_sel.is_none().then(|| lock_store(&store_dir));

    let records = match read_manifest(&store_dir) {
        Ok(records) => records,
        Err(err) => return (format!("Error running workspace_diff: {err}"), true),
    };
    let (from_id, from_tree) = match resolve_checkpoint_tree(&records, from_sel) {
        Ok(v) => v,
        Err(err) => return (format!("Error running workspace_diff: {err}"), true),
    };
    let git_dir = match diff_repository(&canonical_ws, &store_dir, guard.is_some()) {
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

    drop(guard);
    let stat_out = match run_diff_tree_output(&git_dir, "--stat", &from_tree, &to_tree, &filters) {
        Ok(s) => s,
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

    let patch_out = match run_diff_tree_output(&git_dir, "-p", &from_tree, &to_tree, &filters) {
        Ok(s) => s,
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
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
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
    let _store_guard = lock_store(&store_dir);

    let records = match read_manifest(&store_dir) {
        Ok(records) => records,
        Err(err) => {
            return (
                format!("Error running workspace_rewind: {err}"),
                true,
                Vec::new(),
            )
        }
    };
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

    // Immutable blobs need no file locks. Fetch them all before acquiring
    // any, including binary data and repeated OIDs in path order.
    let oids: Vec<_> = to_restore
        .iter()
        .map(|(_, entry)| entry.oid.as_str())
        .collect();
    let raw = if oids.is_empty() {
        Vec::new()
    } else {
        let input = oids.join("\n") + "\n";
        match shadow_git_input(
            &git_dir,
            None,
            None,
            &["cat-file", "--batch"],
            Some(input.as_bytes()),
        ) {
            Ok(raw) => raw,
            Err(err) => {
                return (
                    format!("Error reading rewind blobs: {err}"),
                    true,
                    Vec::new(),
                )
            }
        }
    };
    let blobs = match tofu_project::git_landing_engine::parse_blob_batch(&raw, &oids) {
        Ok(blobs) => blobs,
        Err(err) => {
            return (
                format!("Error reading rewind blobs: {err}"),
                true,
                Vec::new(),
            )
        }
    };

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

    let _file_guard = mutex.lock_paths(&all_lock_paths);
    let mut staged_blobs = Vec::with_capacity(resolved_restore.len());
    for ((rel, resolved, entry), bytes) in resolved_restore.into_iter().zip(blobs) {
        if entry.is_symlink {
            let target_str = String::from_utf8_lossy(bytes);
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

    // Only independent regular files can overlap their durable writes. Path
    // aliases and symlinks retain the original ordered application semantics.
    let independent = staged_blobs.len() > 1
        && staged_blobs
            .iter()
            .all(|(rel, path, entry, _)| !entry.is_symlink && *path == canonical_ws.join(rel));
    let restore = |path: &Path, entry: &TreeEntry, bytes: &[u8]| -> std::io::Result<()> {
        if entry.is_symlink {
            #[cfg(unix)]
            {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let _ = fs::remove_file(path);
                return std::os::unix::fs::symlink(String::from_utf8_lossy(bytes).as_ref(), path);
            }
            #[cfg(not(unix))]
            return atomic_write_file_with_mode(path, bytes, None);
        }
        let mode = if entry.mode & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        atomic_write_file_with_mode(path, bytes, Some(mode))
    };
    let failure = std::thread::scope(|scope| {
        let writes: Vec<_> = staged_blobs
            .iter()
            .map(|(_, path, entry, bytes)| {
                independent
                    .then(|| {
                        std::thread::Builder::new()
                            .spawn_scoped(scope, || restore(path, entry, bytes))
                            .ok()
                    })
                    .flatten()
            })
            .collect();
        let mut failure = None;
        // Join every started write before rollback, including successes after
        // the first failure. Record receipts in the deterministic tree order.
        for ((rel, path, entry, bytes), worker) in staged_blobs.iter().zip(writes) {
            let outcome = match worker {
                Some(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err(std::io::Error::other("rewind worker panicked"))),
                None if failure.is_some() => continue,
                None => restore(path, entry, bytes),
            };
            if let Err(err) = outcome {
                if entry.is_symlink {
                    applied_paths.push(path.clone());
                }
                failure.get_or_insert_with(|| {
                    format!("Error restoring {rel} during rewind: {err} (rolled back)")
                });
                continue;
            }
            applied_paths.push(path.clone());
            restored_rels.push(rel.clone());
            touched.push((rel.clone(), path.clone()));
        }
        failure
    });
    if let Some(error) = failure {
        rollback(&applied_paths, &preimages);
        return (error, true, Vec::new());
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

/// Target comparison mode for [`ShadowGitCheckpointService::diff_checkpoint_target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffCompareTarget {
    /// Diff from the checkpoint's parent (or empty tree for baseline) into the checkpoint.
    Parent,
    /// Diff from the checkpoint into the current live workspace.
    Workspace,
    /// Diff from the checkpoint into another named checkpoint.
    Checkpoint(String),
}

/// Receipt returned by [`ShadowGitCheckpointService::revert_file`] (test-only
/// parity helper; production HTTP single-file revert is owned by
/// `packages/tofu-front-rs/host/src/routes/workspace_checkpoints.rs`).
#[cfg(test)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceRevertFileResult {
    pub checkpoint_id: String,
    pub path: String,
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged_count: usize,
    pub safety_checkpoint: Option<CheckpointRecord>,
}

/// Receipt returned by [`ShadowGitCheckpointService::branch_and_rewind`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceBranchRewindResult {
    pub checkpoint_id: String,
    pub tree_oid: String,
    pub branch_checkpoint: Option<CheckpointRecord>,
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
            | "managed_file_write"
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

    /// Look up one recorded checkpoint by exact ID, tree/commit OID, prefix, or `"latest"`.
    pub fn get_checkpoint(
        &self,
        workspace: &Path,
        selector: &str,
    ) -> Result<CheckpointRecord, String> {
        let records = self.list_checkpoints(workspace)?;
        resolve_checkpoint_record(&records, selector).cloned()
    }

    /// Capture a checkpoint with optional turn metadata and summary.
    pub fn capture_checkpoint_with_summary(
        &self,
        workspace: &Path,
        label: &str,
        turn_id: Option<&str>,
        summary: Option<&str>,
        deduplicate: bool,
    ) -> Result<CheckpointRecord, String> {
        let canonical_ws = fs::canonicalize(workspace).map_err(|err| {
            format!(
                "workspace root unavailable ({}): {err}",
                workspace.display()
            )
        })?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        let _guard = lock_store(&store_dir);
        capture_checkpoint_locked(
            &canonical_ws,
            &store_dir,
            label,
            turn_id,
            summary,
            deduplicate,
        )
    }

    /// Compute an authoritative unified diff for `checkpoint_selector` compared
    /// against its parent checkpoint, the current live workspace, or another
    /// target checkpoint.
    pub fn diff_checkpoint_target(
        &self,
        workspace: &Path,
        checkpoint_selector: &str,
        compare: DiffCompareTarget,
        paths: &[String],
    ) -> Result<WorkspaceDiffResult, String> {
        let canonical_ws = fs::canonicalize(workspace).map_err(|err| {
            format!(
                "workspace root unavailable ({}): {err}",
                workspace.display()
            )
        })?;
        let raw_paths = if paths.is_empty() {
            None
        } else {
            Some(Value::Array(
                paths.iter().map(|p| Value::String(p.clone())).collect(),
            ))
        };
        let filters = normalize_filter_paths(workspace, &canonical_ws, raw_paths.as_ref())?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        let guard = matches!(compare, DiffCompareTarget::Workspace).then(|| lock_store(&store_dir));

        let records = read_manifest(&store_dir)?;
        let target = resolve_checkpoint_record(&records, checkpoint_selector)?;
        let git_dir = diff_repository(&canonical_ws, &store_dir, guard.is_some())?;

        let (from_id, from_tree, to_label, to_tree) = match compare {
            DiffCompareTarget::Parent => {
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
                    ),
                    None => (
                        "empty".to_owned(),
                        EMPTY_TREE_OID.to_owned(),
                        target.id.clone(),
                        target.tree_oid.clone(),
                    ),
                }
            }
            DiffCompareTarget::Workspace => (
                target.id.clone(),
                target.tree_oid.clone(),
                "workspace".to_owned(),
                capture_workspace_tree(&git_dir, &canonical_ws)?,
            ),
            DiffCompareTarget::Checkpoint(other) => {
                let (other_id, other_tree) = resolve_checkpoint_tree(&records, &other)?;
                (
                    target.id.clone(),
                    target.tree_oid.clone(),
                    other_id,
                    other_tree,
                )
            }
        };

        drop(guard);
        diff_trees(
            &git_dir, &from_id, &from_tree, &to_label, &to_tree, &filters,
        )
    }

    /// Atomically restore one confined workspace-relative file to its state in
    /// `checkpoint_selector`, optionally capturing a pre-revert safety
    /// checkpoint so the revert itself is one-click undoable.
    ///
    /// Scoped to `#[cfg(test)]`: production HTTP single-file revert is owned by
    /// `packages/tofu-front-rs/host/src/routes/workspace_checkpoints.rs`, so
    /// keeping this parity helper test-only avoids LLVM dead-code stripping in
    /// release binaries.
    #[cfg(test)]
    pub fn revert_file(
        &self,
        workspace: &Path,
        checkpoint_selector: &str,
        relative_path: &str,
        create_safety_checkpoint: bool,
    ) -> Result<WorkspaceRevertFileResult, String> {
        let trimmed = relative_path.trim();
        if trimmed.is_empty() {
            return Err("file path must be non-empty".to_owned());
        }
        let canonical_ws = fs::canonicalize(workspace).map_err(|err| {
            format!(
                "workspace root unavailable ({}): {err}",
                workspace.display()
            )
        })?;
        let resolved = resolve_confined_path(workspace, trimmed)?;
        let rel = workspace_relative_display(&canonical_ws, &resolved);
        if rel.is_empty() || rel == "." || path_touches_dot_git(&rel) {
            return Err(format!("refusing to revert protected path {trimmed:?}"));
        }

        // Validate target checkpoint exists before creating any safety snapshot.
        let target = self.get_checkpoint(workspace, checkpoint_selector)?;
        let safety_checkpoint = if create_safety_checkpoint {
            Some(self.capture_checkpoint_with_summary(
                workspace,
                &format!("before-revert-{}", target.id),
                None,
                Some(&format!(
                    "Safety snapshot before reverting {rel} to {}",
                    target.id
                )),
                true,
            )?)
        } else {
            None
        };
        let rewind =
            self.rewind_checkpoint(workspace, &target.id, std::slice::from_ref(&rel), false)?;
        Ok(WorkspaceRevertFileResult {
            checkpoint_id: rewind.checkpoint_id,
            path: rel,
            restored: rewind.restored,
            removed: rewind.removed,
            unchanged_count: rewind.unchanged_count,
            safety_checkpoint,
        })
    }

    /// Rewind the workspace to `checkpoint_selector`, optionally snapshotting
    /// the current workspace first (`branch = true`) so zero work is ever lost.
    pub fn branch_and_rewind(
        &self,
        workspace: &Path,
        checkpoint_selector: &str,
        branch: bool,
        branch_label: Option<&str>,
        paths: &[String],
        dry_run: bool,
    ) -> Result<WorkspaceBranchRewindResult, String> {
        // Resolve the target checkpoint BEFORE potentially appending a branch snapshot
        // so selectors like `"latest"` refer to the user's intended target.
        let target = self.get_checkpoint(workspace, checkpoint_selector)?;
        let branch_checkpoint = if branch && !dry_run {
            let label = branch_label
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("branch-before-rewind-{}", target.id));
            let summary = format!("Saved workspace state before rewinding to {}", target.id);
            Some(self.capture_checkpoint_with_summary(
                workspace,
                &label,
                None,
                Some(&summary),
                true,
            )?)
        } else {
            None
        };
        let rewind = self.rewind_checkpoint(workspace, &target.id, paths, dry_run)?;
        Ok(WorkspaceBranchRewindResult {
            checkpoint_id: rewind.checkpoint_id,
            tree_oid: rewind.tree_oid,
            branch_checkpoint,
            restored: rewind.restored,
            removed: rewind.removed,
            unchanged_count: rewind.unchanged_count,
            dry_run: rewind.dry_run,
        })
    }

    /// Return `true` when the live workspace tree OID is byte-for-byte
    /// identical to `checkpoint_selector` without creating a new commit.
    pub fn workspace_matches_checkpoint(
        &self,
        workspace: &Path,
        checkpoint_selector: &str,
    ) -> Result<bool, String> {
        let canonical_ws = fs::canonicalize(workspace).map_err(|err| {
            format!(
                "workspace root unavailable ({}): {err}",
                workspace.display()
            )
        })?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        let _guard = lock_store(&store_dir);
        let records = read_manifest(&store_dir)?;
        let (_, target_tree) = resolve_checkpoint_tree(&records, checkpoint_selector)?;
        let git_dir = ensure_shadow_repo(&canonical_ws, &store_dir)?;
        let live_tree = capture_workspace_tree(&git_dir, &canonical_ws)?;
        Ok(live_tree == target_tree)
    }
}

fn capture_checkpoint_locked(
    canonical_ws: &Path,
    store_dir: &Path,
    label: &str,
    turn_id: Option<&str>,
    summary: Option<&str>,
    deduplicate: bool,
) -> Result<CheckpointRecord, String> {
    let records = read_manifest(store_dir)?;
    let repo = prepare_shadow_repo(canonical_ws, store_dir)?;
    repo.publish(store_dir, || {
        build_checkpoint(
            canonical_ws,
            &repo.git_dir,
            records,
            label,
            turn_id,
            summary,
            deduplicate,
        )
    })
}

fn build_checkpoint(
    canonical_ws: &Path,
    git_dir: &Path,
    mut records: Vec<CheckpointRecord>,
    label: &str,
    turn_id: Option<&str>,
    summary: Option<&str>,
    deduplicate: bool,
) -> Result<(CheckpointRecord, Option<Vec<u8>>), String> {
    let tree_oid = capture_workspace_tree(git_dir, canonical_ws)?;
    if deduplicate {
        if let Some(last) = records.last() {
            if last.tree_oid == tree_oid {
                return Ok((last.clone(), None));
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
    let effective_summary = summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let prev_id = records.last().map(|r| r.id.clone());
    let prev_commit = records.last().map(|r| r.commit_oid.as_str());
    let TreeStats {
        file_count,
        files,
        insertions,
        deletions,
    } = compute_tree_diff_stats(git_dir, records.last(), &tree_oid)?;
    let commit_oid = create_shadow_commit(git_dir, &tree_oid, prev_commit, &effective_label)?;
    let short = &tree_oid[..8.min(tree_oid.len())];
    let id = format!("cp-{seq:04}-{short}");
    let ref_name = format!("refs/tofu/checkpoints/{id}");
    run_shadow_git_bounded(git_dir, None, None, &["update-ref", &ref_name, &commit_oid])?;
    let changed_files = files.len();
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
        parent_id: prev_id,
        summary: effective_summary,
        insertions,
        deletions,
        files,
    };
    // Persist metadata only: reloaded records derive file details from the
    // shadow git trees, while the capture receipt returns the populated list.
    let mut persisted = record.clone();
    persisted.files.clear();
    records.push(persisted);
    let bytes = serde_json::to_vec_pretty(&records)
        .map_err(|err| format!("failed serializing checkpoint manifest: {err}"))?;
    Ok((record, Some(bytes)))
}

fn run_diff_tree_output(
    git_dir: &Path,
    mode_flag: &str,
    from_tree: &str,
    to_tree: &str,
    filters: &[String],
) -> Result<String, String> {
    let mut args: Vec<&str> = vec![
        "diff-tree",
        "-r",
        mode_flag,
        "--no-color",
        from_tree,
        to_tree,
    ];
    if !filters.is_empty() {
        args.push("--");
        for f in filters {
            args.push(f.as_str());
        }
    }
    let raw = run_shadow_git(git_dir, None, None, &args)?;
    Ok(String::from_utf8_lossy(&raw).trim_end().to_owned())
}

fn diff_trees(
    git_dir: &Path,
    from_id: &str,
    from_tree: &str,
    to_label: &str,
    to_tree: &str,
    filters: &[String],
) -> Result<WorkspaceDiffResult, String> {
    let stat = run_diff_tree_output(git_dir, "--stat", from_tree, to_tree, filters)?;
    if stat.is_empty() {
        return Ok(WorkspaceDiffResult {
            from_id: from_id.to_owned(),
            to_label: to_label.to_owned(),
            stat: String::new(),
            unified_patch: String::new(),
            files: Vec::new(),
            has_changes: false,
        });
    }

    let unified_patch = run_diff_tree_output(git_dir, "-p", from_tree, to_tree, filters)?;
    let files = parse_unified_diff_files(&unified_patch);
    Ok(WorkspaceDiffResult {
        from_id: from_id.to_owned(),
        to_label: to_label.to_owned(),
        stat,
        unified_patch,
        files,
        has_changes: true,
    })
}

/// Composable turn-boundary shadow-git checkpoint hook shared across
/// `tofu-engine serve` (`execute_job.rs`) and `tofu-server` (`execution_host`).
///
/// Captures a deduplicated pre-turn baseline lazily before the first
/// workspace-mutating tool executes (zero overhead on read-only turns), and
/// records the post-turn checkpoint with turn metadata (`turn_id`, timestamp,
/// summary, changed file list + insertions/deletions) on [`Self::finalize_turn`].
pub struct TurnShadowCheckpointHook {
    workspace: PathBuf,
    service: ShadowGitCheckpointService,
    turn_id: String,
    state: Mutex<TurnShadowCheckpointState>,
}

#[derive(Default)]
struct TurnShadowCheckpointState {
    pre_turn_checkpoint: Option<CheckpointRecord>,
    mutated: bool,
    mutating_tools: Vec<String>,
}

impl TurnShadowCheckpointHook {
    pub fn new(workspace: PathBuf, service: ShadowGitCheckpointService, turn_id: String) -> Self {
        Self {
            workspace,
            service,
            turn_id,
            state: Mutex::new(TurnShadowCheckpointState::default()),
        }
    }

    #[cfg(test)]
    pub fn pre_turn_checkpoint(&self) -> Option<CheckpointRecord> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pre_turn_checkpoint
            .clone()
    }

    #[cfg(test)]
    pub fn was_mutated(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).mutated
    }

    /// Record the post-turn shadow-git checkpoint when any workspace-mutating
    /// tool ran during the turn and the live workspace differs from the
    /// pre-turn baseline.
    pub fn finalize_turn(&self, summary: Option<&str>) -> Option<CheckpointRecord> {
        let (mutated, pre_tree_oid, tools_used) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.mutated,
                guard
                    .pre_turn_checkpoint
                    .as_ref()
                    .map(|c| c.tree_oid.clone()),
                guard.mutating_tools.clone(),
            )
        };
        if !mutated || !self.workspace.is_dir() {
            return None;
        }
        let clean_summary = summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(collapse_turn_summary)
            .or_else(|| {
                (!tools_used.is_empty())
                    .then(|| format!("Workspace updated via {}", tools_used.join(", ")))
            });
        let label = format!("turn-{}", self.turn_id);
        let record = self
            .service
            .capture_checkpoint_with_summary(
                &self.workspace,
                &label,
                Some(&self.turn_id),
                clean_summary.as_deref(),
                true,
            )
            .ok()?;
        // If nothing actually changed on disk relative to the pre-turn baseline,
        // `deduplicate = true` returns the pre-turn checkpoint; treat as no-op.
        if pre_tree_oid.as_deref() == Some(record.tree_oid.as_str()) {
            return None;
        }
        Some(record)
    }
}

fn collapse_turn_summary(raw: &str) -> String {
    let single_line = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut out: String = single_line.chars().take(180).collect();
    if single_line.chars().count() > 180 {
        out.push('…');
    }
    out
}

impl super::super::ports::HarnessHook for TurnShadowCheckpointHook {
    fn before_tool(
        &self,
        _round: u32,
        call: &super::super::types::ToolCall,
        cancel: &super::super::cancel::CancelToken,
    ) -> super::super::ports::HookDecision {
        if cancel.is_cancelled() || !is_workspace_mutating_tool(&call.name) {
            return super::super::ports::HookDecision::Continue;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.mutating_tools.iter().any(|t| t == &call.name) {
            guard.mutating_tools.push(call.name.clone());
        }
        if !guard.mutated {
            guard.mutated = true;
            if guard.pre_turn_checkpoint.is_none() && self.workspace.is_dir() {
                let label = format!("before-turn-{}", self.turn_id);
                let summary = format!("Pre-turn baseline before {}", call.name);
                if let Ok(rec) = self.service.capture_checkpoint_with_summary(
                    &self.workspace,
                    &label,
                    Some(&self.turn_id),
                    Some(&summary),
                    true,
                ) {
                    guard.pre_turn_checkpoint = Some(rec);
                }
            }
        }
        super::super::ports::HookDecision::Continue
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
        self.capture_checkpoint_with_summary(workspace, label, turn_id, None, deduplicate)
    }

    fn list_checkpoints(&self, workspace: &Path) -> Result<Vec<CheckpointRecord>, String> {
        let canonical_ws = fs::canonicalize(workspace).map_err(|err| {
            format!(
                "workspace root unavailable ({}): {err}",
                workspace.display()
            )
        })?;
        let store_dir = shadow_store_dir(&canonical_ws, self.store_root.as_deref());
        read_manifest(&store_dir)
    }

    fn diff_checkpoint(
        &self,
        workspace: &Path,
        from_selector: &str,
        to_selector: Option<&str>,
        paths: &[String],
    ) -> Result<WorkspaceDiffResult, String> {
        let compare = match to_selector.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sel) => DiffCompareTarget::Checkpoint(sel.to_owned()),
            None => DiffCompareTarget::Workspace,
        };
        self.diff_checkpoint_target(workspace, from_selector, compare, paths)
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
    #[ignore = "manual performance probe"]
    fn bench_shadow_capture_and_rewind() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let service = ShadowGitCheckpointService::new(Some(store.path().to_owned()));
        let save = || {
            service
                .capture_checkpoint(ws.path(), "bench", None, true)
                .unwrap()
        };
        fs::write(ws.path().join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
        for n in 0..2048 {
            fs::write(
                ws.path().join(format!("{n}.txt")),
                format!("{n}\n{}", "x".repeat(16384)),
            )
            .unwrap();
        }
        let first = save();
        let start = std::time::Instant::now();
        for _ in 0..5 {
            assert_eq!(save().id, first.id);
        }
        let unchanged = start.elapsed();
        let start = std::time::Instant::now();
        for n in 0..5 {
            fs::write(ws.path().join(format!("{n}.txt")), "changed\n").unwrap();
            assert_eq!(save().changed_files, 1);
        }
        let changed = start.elapsed();
        for n in 5..100 {
            fs::write(ws.path().join(format!("{n}.txt")), "changed\n").unwrap();
        }
        let start = std::time::Instant::now();
        let restored = service
            .rewind_checkpoint(ws.path(), &first.id, &[], false)
            .unwrap();
        eprintln!(
            "shadow unchanged x5 {unchanged:?}, one edit x5 {changed:?}, rewind 100 {:?}",
            start.elapsed()
        );
        assert_eq!(restored.restored.len(), 100);
        assert!(service
            .workspace_matches_checkpoint(ws.path(), &first.id)
            .unwrap());
    }

    #[test]
    fn captures_match_clean_staging_after_ignore_attribute_and_same_size_changes() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let git = ensure_shadow_repo(ws.path(), store.path()).unwrap();
        let check = || {
            let tree = capture_workspace_tree(&git, ws.path()).unwrap();
            let fresh = tempfile::tempdir().unwrap();
            let clean = ensure_shadow_repo(ws.path(), fresh.path()).unwrap();
            assert_eq!(tree, capture_workspace_tree(&clean, ws.path()).unwrap());
            tree
        };
        let file = ws.path().join("a.txt");
        fs::write(&file, "abc\r\n").unwrap();
        let first = check();
        let cached = git.join("capture.index");
        assert!(cached.is_file());
        fs::write(&cached, b"broken index").unwrap();
        assert_eq!(check(), first);
        assert_ne!(fs::read(&cached).unwrap(), b"broken index");
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, "xyz\r\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_ne!(check(), first);
        fs::write(ws.path().join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
        check();
        fs::write(ws.path().join(".gitattributes"), "*.txt -text\n").unwrap();
        check();
        fs::write(ws.path().join(".gitignore"), "a.txt\n").unwrap();
        check();
        fs::remove_file(ws.path().join(".gitignore")).unwrap();
        check();
        fs::remove_file(ws.path().join(".gitattributes")).unwrap();
        check();
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        fs::write(file.join("nested"), "value").unwrap();
        check();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn rewind_failure_rolls_back_siblings_and_removals() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let service = ShadowGitCheckpointService::new(Some(store.path().to_owned()));
        // NAME_MAX is enough for the original but not its atomic temp name.
        let long = "m".repeat(255);
        for path in ["a", &long, "z"] {
            fs::write(ws.path().join(path), "before").unwrap();
        }
        let first = service
            .capture_checkpoint(ws.path(), "base", None, false)
            .unwrap();
        for path in ["a", &long, "z", "added"] {
            fs::write(ws.path().join(path), "after").unwrap();
        }
        let err = service
            .rewind_checkpoint(ws.path(), &first.id, &[], false)
            .unwrap_err();
        assert!(err.contains("rolled back"), "{err}");
        for path in ["a", &long, "z", "added"] {
            assert_eq!(fs::read(ws.path().join(path)).unwrap(), b"after");
        }
    }

    #[test]
    fn checkpoint_stats_distinguish_raw_names_and_gitlinks_and_reject_partial_diffs() {
        // A gitlink becomes a symlink, another file becomes a gitlink.
        // The two names have the same lossy Unicode display.
        let raw = b":160000 120000 abc def T\0a\xff\0:100644 160000 abc def T\0a\xfe\0";
        let rows = b"1\t2\ta\xfe\0-\t-\ta\xff\0";
        let stats = parse_tree_stats(&[raw.as_slice(), rows].concat(), 1).unwrap();
        assert_eq!(stats.file_count, 1);
        assert_eq!(stats.files.len(), 2);
        assert_eq!((stats.insertions, stats.deletions), (1, 2));
        assert!(parse_tree_stats(raw, 1).is_err());
        assert!(parse_tree_stats(rows, 1).is_err());
        assert!(parse_tree_stats(b":100644 000000 abc def D\0a\x000\t1\ta\0", 0).is_err());
        let link = parse_tree_stats(b":000000 160000 000 abc A\0mod\x001\t0\tmod\0", 0).unwrap();
        assert_eq!(link.file_count, 0);
    }

    #[test]
    fn checkpoint_stats_follow_blob_changes_without_losing_unusual_paths() {
        let ws = make_temp_dir("checkpoint-delta");
        let store = make_temp_dir("checkpoint-store");
        let service = ShadowGitCheckpointService::new(Some(store.clone()));
        let save = || {
            service
                .capture_checkpoint(&ws, "round", None, false)
                .unwrap()
        };
        let key = if cfg!(windows) {
            "with spaces"
        } else {
            "with\ttab\nand newline"
        };
        fs::write(ws.join(key), "original\n").unwrap();
        fs::write(ws.join("deleted"), "one\ntwo\n").unwrap();
        fs::write(ws.join("unchanged"), "stay\n").unwrap();
        let first = save();
        assert_eq!(
            (first.file_count, first.changed_files, first.insertions),
            (3, 3, 4)
        );
        fs::remove_file(ws.join("deleted")).unwrap();
        fs::write(ws.join(key), "replaced\n").unwrap();
        let binary = if cfg!(windows) { "binary" } else { ":binary" };
        fs::write(ws.join(binary), b"\x00\x01").unwrap();
        fs::write(ws.join("added"), "more\n").unwrap();
        let second = save();
        assert_eq!((second.file_count, second.changed_files), (4, 4));
        assert_eq!((second.insertions, second.deletions), (2, 3));
        for (name, status) in [
            (key, "modified"),
            (binary, "added"),
            ("added", "added"),
            ("deleted", "deleted"),
        ] {
            assert!(second
                .files
                .iter()
                .any(|f| f.path == name && f.status == status));
        }
        let repeat = save();
        assert_eq!((repeat.file_count, repeat.changed_files), (4, 0));
        assert_eq!(repeat.parent_id.as_ref(), Some(&second.id));
        assert_eq!(repeat.tree_oid, second.tree_oid);
        let _ = fs::remove_dir_all(ws);
        let _ = fs::remove_dir_all(store);
    }

    #[test]
    fn manifest_persists_metadata_only_and_reads_legacy_file_lists() {
        let ws = make_temp_dir("checkpoint-compact-manifest");
        let store = make_temp_dir("checkpoint-compact-store");
        let canonical = fs::canonicalize(&ws).unwrap();
        let store_dir = shadow_store_dir(&canonical, Some(&store));
        let service = ShadowGitCheckpointService::new(Some(store.clone()));
        fs::write(ws.join("a.txt"), "a\n").unwrap();
        fs::write(ws.join("b.txt"), "b\n").unwrap();

        let first = service
            .capture_checkpoint(&ws, "first", None, false)
            .unwrap();
        assert_eq!(
            first.files.len(),
            2,
            "capture receipt still returns file stats"
        );
        let manifest_path = store_dir.join("checkpoints.json");
        let raw = fs::read_to_string(&manifest_path).unwrap();
        assert!(
            !raw.contains("\"files\""),
            "manifest must stay metadata-only: {raw}"
        );

        let legacy = format!(
            "[{{\"id\":\"cp-0001-legacy\",\"seq\":1,\"label\":\"legacy\",\"turn_id\":null,\"timestamp_ms\":1,\"tree_oid\":\"{}\",\"commit_oid\":\"{}\",\"file_count\":2,\"changed_files\":2,\"parent_id\":null,\"summary\":null,\"insertions\":2,\"deletions\":0,\"files\":[{{\"path\":\"legacy/a.txt\",\"status\":\"added\",\"insertions\":1,\"deletions\":0}},{{\"path\":\"legacy/b.txt\",\"status\":\"added\",\"insertions\":1,\"deletions\":0}}]}}]",
            first.tree_oid, first.commit_oid
        );
        fs::write(&manifest_path, legacy).unwrap();
        let loaded = service.list_checkpoints(&ws).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "cp-0001-legacy");
        assert_eq!(loaded[0].changed_files, 2);
        assert!(
            loaded[0].files.is_empty(),
            "legacy file lists are dropped on load"
        );

        fs::write(ws.join("a.txt"), "changed\n").unwrap();
        let second = service
            .capture_checkpoint(&ws, "second", None, false)
            .unwrap();
        assert_eq!(second.changed_files, 1);
        let rewritten = fs::read_to_string(&manifest_path).unwrap();
        assert!(
            !rewritten.contains("\"files\""),
            "rewrite must drop legacy lists: {rewritten}"
        );
        assert_eq!(service.list_checkpoints(&ws).unwrap().len(), 2);
        let _ = fs::remove_dir_all(ws);
        let _ = fs::remove_dir_all(store);
    }

    #[test]
    fn pending_setup_failure_never_publishes_the_manifest_or_leaves_a_temp_file() {
        let root = tempfile::tempdir().unwrap();
        let manifest = root.path().join("checkpoints.json");
        fs::write(&manifest, "[]").unwrap();
        let result =
            super::super::fs_ops::atomic_write_file_before_publish(&manifest, b"[{}]", || {
                assert_eq!(fs::read(&manifest)?, b"[]");
                Err(std::io::Error::other("metadata sync failed"))
            });
        assert_eq!(result.unwrap_err().to_string(), "metadata sync failed");
        assert_eq!(fs::read(&manifest).unwrap(), b"[]");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_capture_joins_setup_without_publishing_a_checkpoint() {
        let ws = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = root.path();
        let repo = prepare_shadow_repo(ws.path(), store).unwrap();
        let result = repo.publish::<()>(store, || Err("tree failed".into()));
        assert_eq!(result.unwrap_err(), "tree failed");
        assert!(!store.join("checkpoints.json").exists());
        assert!(workspace_metadata_update(ws.path(), store)
            .unwrap()
            .is_none());
        assert!(prepare_shadow_excludes(ws.path(), store, &repo.git_dir)
            .unwrap()
            .is_none());
    }

    #[test]
    fn setup_must_succeed_before_a_checkpoint_becomes_visible() {
        let ws = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = shadow_store_dir(&ws.path().canonicalize().unwrap(), Some(root.path()));
        let meta = store.join(WORKSPACE_META_FILE);
        fs::create_dir_all(&meta).unwrap();
        fs::write(ws.path().join("item"), "one").unwrap();
        let service = ShadowGitCheckpointService::new(Some(root.path().into()));
        let capture = || service.capture_checkpoint(ws.path(), "save", None, true);
        assert!(capture().unwrap_err().contains("metadata"));
        assert!(!store.join("checkpoints.json").exists());
        fs::remove_dir(&meta).unwrap();
        let first = capture().unwrap();
        assert_eq!(first.file_count, 1);
        fs::remove_file(&meta).unwrap();
        fs::write(store.join("git/info/exclude"), "item\n").unwrap();
        assert_eq!(capture().unwrap().id, first.id);
        assert!(meta.is_file());
        assert_eq!(service.list_checkpoints(ws.path()).unwrap().len(), 1);
    }

    #[test]
    fn capture_never_replaces_an_unreadable_or_invalid_manifest() {
        let ws = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = shadow_store_dir(&ws.path().canonicalize().unwrap(), Some(root.path()));
        let manifest = store.join("checkpoints.json");
        fs::create_dir_all(&store).unwrap();
        let service = ShadowGitCheckpointService::new(Some(root.path().into()));
        fs::write(ws.path().join("a"), "version").unwrap();
        let capture = || service.capture_checkpoint(ws.path(), "next", None, false);
        fs::write(&manifest, b"[{\"id\":\"cp-0001-").unwrap();
        assert!(service.list_checkpoints(ws.path()).is_err());
        assert!(capture().unwrap_err().contains("manifest"));
        assert_eq!(fs::read(&manifest).unwrap(), b"[{\"id\":\"cp-0001-");
        fs::remove_file(&manifest).unwrap();
        fs::create_dir(&manifest).unwrap();
        assert!(capture().unwrap_err().contains("manifest"));
        assert!(!store.join("git/refs/tofu").exists());
        fs::remove_dir(&manifest).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("nonexistent", &manifest).unwrap();
            assert!(capture().unwrap_err().contains("manifest"));
            assert!(manifest.is_symlink());
            fs::remove_file(&manifest).unwrap();
        }
        assert_eq!(capture().unwrap().seq, 1);
    }

    #[test]
    fn checkpoint_does_not_publish_a_manifest_entry_if_the_ref_cannot_be_created() {
        let ws = make_temp_dir("checkpoint-ref-failure");
        let store = make_temp_dir("checkpoint-ref-store");
        let service = ShadowGitCheckpointService::new(Some(store.clone()));
        let canonical = fs::canonicalize(&ws).unwrap();
        let dir = shadow_store_dir(&canonical, Some(&store));
        let git = ensure_shadow_repo(&canonical, &dir).unwrap();
        fs::write(git.join("refs/tofu"), "blocked").unwrap();
        fs::write(ws.join("hello"), "world\n").unwrap();
        let outcome = service.capture_checkpoint(&ws, "test", None, false);
        assert!(
            outcome.is_err(),
            "a missing ref must not appear recoverable"
        );
        assert!(read_manifest(&dir).unwrap().is_empty());
        let _ = fs::remove_dir_all(ws);
        let _ = fs::remove_dir_all(store);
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

    #[test]
    fn turn_hook_records_rich_stats_diff_parent_revert_file_and_branch_rewind() {
        use super::super::super::ports::{HarnessHook, HookDecision};
        use super::super::super::types::ToolCall;

        let ws = make_temp_dir("tofu-ckpt-hook");
        let store = make_temp_dir("tofu-ckpt-store-hook");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(
            ws.join("src/lib.rs"),
            "pub fn answer() -> i32 {\n    41\n}\n",
        )
        .unwrap();
        fs::write(ws.join("README.md"), "# Demo\n").unwrap();

        let service = ShadowGitCheckpointService::new(Some(store.clone()));

        let cancel = super::super::super::cancel::CancelToken::new();
        // Read-only turn triggers zero checkpoints.
        let ro_hook = TurnShadowCheckpointHook::new(ws.clone(), service.clone(), "turn-ro".into());
        assert_eq!(
            ro_hook.before_tool(
                1,
                &ToolCall {
                    id: "c0".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
                &cancel,
            ),
            HookDecision::Continue
        );
        assert!(!ro_hook.was_mutated());
        assert!(ro_hook.finalize_turn(Some("read only")).is_none());
        assert!(service.list_checkpoints(&ws).unwrap().is_empty());

        // Mutating turn captures baseline before first write + post-turn checkpoint with stats.
        let hook = TurnShadowCheckpointHook::new(ws.clone(), service.clone(), "turn-1".into());
        hook.before_tool(
            1,
            &ToolCall {
                id: "c1".into(),
                name: "edit_file".into(),
                arguments: "{}".into(),
            },
            &cancel,
        );
        assert!(hook.was_mutated());
        let baseline = hook.pre_turn_checkpoint().expect("baseline checkpoint");
        assert_eq!(baseline.turn_id.as_deref(), Some("turn-1"));

        fs::write(
            ws.join("src/lib.rs"),
            "pub fn answer() -> i32 {\n    42\n}\n\npub fn extra() -> bool {\n    true\n}\n",
        )
        .unwrap();
        fs::write(ws.join("src/new_mod.rs"), "pub const VERSION: u32 = 1;\n").unwrap();

        let turn_cp = hook
            .finalize_turn(Some("Updated answer to 42 and added new_mod"))
            .expect("post-turn checkpoint");
        assert_eq!(turn_cp.turn_id.as_deref(), Some("turn-1"));
        assert_eq!(turn_cp.parent_id.as_deref(), Some(baseline.id.as_str()));
        assert_eq!(
            turn_cp.summary.as_deref(),
            Some("Updated answer to 42 and added new_mod")
        );
        assert_eq!(turn_cp.changed_files, 2);
        assert!(turn_cp.insertions >= 6, "insertions={}", turn_cp.insertions);
        assert_eq!(turn_cp.deletions, 1);
        assert_eq!(turn_cp.files.len(), 2);

        // Diff vs parent shows exactly what turn-1 changed.
        let diff_parent = service
            .diff_checkpoint_target(&ws, &turn_cp.id, DiffCompareTarget::Parent, &[])
            .unwrap();
        assert!(diff_parent.has_changes);
        assert_eq!(diff_parent.from_id, baseline.id);
        assert_eq!(diff_parent.to_label, turn_cp.id);
        assert_eq!(diff_parent.files.len(), 2);

        // Single-file revert restores only src/lib.rs with safety snapshot & refuses traversal.
        assert!(service
            .revert_file(&ws, &baseline.id, "../escape.rs", false)
            .is_err());
        assert!(service
            .revert_file(&ws, &baseline.id, ".git/HEAD", false)
            .is_err());

        let reverted = service
            .revert_file(&ws, &baseline.id, "src/lib.rs", true)
            .unwrap();
        assert_eq!(reverted.path, "src/lib.rs");
        assert_eq!(reverted.restored, vec!["src/lib.rs".to_owned()]);
        assert!(reverted.safety_checkpoint.is_some());
        assert!(fs::read_to_string(ws.join("src/lib.rs"))
            .unwrap()
            .contains("41"));
        // Untouched file remains intact.
        assert!(ws.join("src/new_mod.rs").is_file());

        // Branch & rewind to baseline saves current workspace before rewinding so zero work is lost!
        fs::write(ws.join("src/wip.rs"), "// precious wip\n").unwrap();
        let rewound = service
            .branch_and_rewind(&ws, &baseline.id, true, Some("wip-branch"), &[], false)
            .unwrap();
        let branch_cp = rewound
            .branch_checkpoint
            .expect("branch checkpoint captured before rewind");
        assert_eq!(branch_cp.label, "wip-branch");
        assert!(!ws.join("src/wip.rs").exists());
        assert!(!ws.join("src/new_mod.rs").exists());

        // Undoing back to branch_cp recovers the WIP file cleanly!
        let undo = service
            .branch_and_rewind(&ws, &branch_cp.id, false, None, &[], false)
            .unwrap();
        assert!(undo.branch_checkpoint.is_none());
        assert_eq!(
            fs::read_to_string(ws.join("src/wip.rs")).unwrap(),
            "// precious wip\n"
        );

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&store);
    }

    #[test]
    fn shadow_store_inside_workspace_excludes_itself() {
        let ws = make_temp_dir("tofu-ckpt-self-excl");
        let internal_store_root = ws.join("data");
        fs::create_dir_all(&internal_store_root).unwrap();
        fs::write(ws.join("hello.txt"), "hello\n").unwrap();

        let service = ShadowGitCheckpointService::new(Some(internal_store_root));
        let cp1 = service
            .capture_checkpoint_with_summary(&ws, "cp1", Some("t1"), None, false)
            .unwrap();
        let cp2 = service
            .capture_checkpoint_with_summary(&ws, "cp2", Some("t2"), None, true)
            .unwrap();
        // Because the store excludes itself, the second capture sees an identical tree!
        assert_eq!(cp1.tree_oid, cp2.tree_oid);
        assert_eq!(cp1.id, cp2.id);

        // `workspace.json` sidecar records the canonical workspace path for fail-closed GC.
        let canonical_ws = fs::canonicalize(&ws).unwrap();
        let store_dir = shadow_store_dir(&canonical_ws, Some(&ws.join("data")));
        let meta: Value =
            serde_json::from_str(&fs::read_to_string(store_dir.join(WORKSPACE_META_FILE)).unwrap())
                .unwrap();
        assert_eq!(
            meta["workspace"],
            json!(canonical_ws.to_string_lossy().as_ref())
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn turn_shadow_checkpoint_hook_skips_capture_when_cancelled() {
        use super::super::super::cancel::CancelToken;
        use super::super::super::ports::{HarnessHook, HookDecision};
        use super::super::super::types::ToolCall;

        let ws = make_temp_dir("tofu-ckpt-hook-cancel");
        let store = make_temp_dir("tofu-ckpt-store-cancel");
        let _ = fs::remove_dir_all(&store);
        fs::write(ws.join("hello.txt"), "hello\n").unwrap();

        let service = ShadowGitCheckpointService::new(Some(store.clone()));
        let hook = TurnShadowCheckpointHook::new(ws.clone(), service.clone(), "turn-cancel".into());
        let cancel = CancelToken::new();
        cancel.cancel("user_stop");
        let decision = hook.before_tool(
            1,
            &ToolCall {
                id: "c1".into(),
                name: "edit_file".into(),
                arguments: "{}".into(),
            },
            &cancel,
        );
        assert_eq!(decision, HookDecision::Continue);
        assert!(!hook.was_mutated(), "cancelled hook must not flip mutated");
        assert!(hook.pre_turn_checkpoint().is_none());
        assert!(hook.finalize_turn(Some("cancelled")).is_none());
        assert!(service.list_checkpoints(&ws).unwrap().is_empty());
        assert!(
            !store.exists(),
            "cancelled hook must not touch shadow store"
        );

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&store);
    }

    #[test]
    fn shadow_git_init_and_commit_tree_enforce_non_interactive_env_and_reject_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join("shadow.git");
        fs::create_dir_all(&git_dir).unwrap();

        let init_cmd = build_init_shadow_repo_command(&git_dir);
        assert!(init_cmd.get_envs().any(|(k, v)| {
            k == "GIT_TERMINAL_PROMPT" && v.and_then(|s| s.to_str()) == Some("0")
        }));
        init_shadow_repo(&git_dir).unwrap();
        assert!(git_dir.join("HEAD").is_file());

        let commit_cmd = build_shadow_commit_command(&git_dir, EMPTY_TREE_OID, None, "initial");
        assert!(commit_cmd.get_envs().any(|(k, v)| {
            k == "GIT_TERMINAL_PROMPT" && v.and_then(|s| s.to_str()) == Some("0")
        }));

        let oid = create_shadow_commit(&git_dir, EMPTY_TREE_OID, None, "initial").unwrap();
        assert_eq!(oid.len(), 40, "unexpected commit oid: {oid}");

        let err = create_shadow_commit_bounded(
            &git_dir,
            EMPTY_TREE_OID,
            Some(&oid),
            "truncated",
            Duration::from_secs(5),
            8,
        )
        .expect_err("truncated commit-tree stdout must be rejected");
        assert!(err.contains("output limit"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status:?}");
    }

    #[cfg(unix)]
    fn run_with_fifo_watchdog<T, F>(fifo_path: &Path, timeout: Duration, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        use std::os::unix::fs::OpenOptionsExt;

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(timeout) {
            Ok(val) => {
                handle.join().expect("worker thread exited cleanly");
                val
            }
            Err(_) => {
                // Unblock a stuck O_RDONLY open on the FIFO so the worker exits instead of leaking.
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo_path);
                let _ = handle.join();
                panic!("operation blocked on FIFO {}", fifo_path.display());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn w30_shadow_git_config_and_seal_reject_symlink_and_fifo() {
        use std::os::unix::fs::symlink;

        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        fs::write(ws.path().join("hello.txt"), "world\n").unwrap();
        let git_dir = ensure_shadow_repo(ws.path(), store.path()).unwrap();
        let empty_dir = tempfile::tempdir().unwrap();
        let empty = empty_dir.path().join("empty");

        // Warm up once to produce capture.index and capture.sha256.
        let first_tree = capture_workspace_tree(&git_dir, ws.path()).unwrap();
        let seal = git_dir.join("capture.sha256");
        let config = git_dir.join("config");
        assert!(seal.is_file());
        assert!(config.is_file());

        // 1. Symlink at git_dir/config causes staging_inputs to fail closed (None).
        let config_bytes = fs::read(&config).unwrap();
        let real_config = store.path().join("real-config");
        fs::write(&real_config, &config_bytes).unwrap();
        fs::remove_file(&config).unwrap();
        symlink(&real_config, &config).unwrap();
        assert!(
            staging_inputs(&git_dir, ws.path(), &empty).is_none(),
            "staging_inputs must reject symlinked config"
        );

        // 2. FIFO at git_dir/config does not block and returns None.
        fs::remove_file(&config).unwrap();
        make_fifo(&config);
        let git_for_fifo = git_dir.clone();
        let ws_for_fifo = ws.path().to_path_buf();
        let empty_for_fifo = empty.clone();
        let fifo_res = run_with_fifo_watchdog(&config, Duration::from_secs(10), move || {
            staging_inputs(&git_for_fifo, &ws_for_fifo, &empty_for_fifo).is_some()
        });
        assert!(!fifo_res, "staging_inputs must reject FIFO config");
        fs::remove_file(&config).unwrap();
        fs::write(&config, &config_bytes).unwrap();
        assert!(
            staging_inputs(&git_dir, ws.path(), &empty).is_some(),
            "normal staging_inputs must succeed"
        );

        // 3. Symlink at capture.sha256 must not be followed for a warm hit; capture falls back cold and replaces it.
        let seal_bytes = fs::read(&seal).unwrap();
        let real_seal = store.path().join("real-seal");
        fs::write(&real_seal, &seal_bytes).unwrap();
        fs::remove_file(&seal).unwrap();
        symlink(&real_seal, &seal).unwrap();
        assert_eq!(
            capture_workspace_tree(&git_dir, ws.path()).unwrap(),
            first_tree
        );
        assert!(
            !fs::symlink_metadata(&seal)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlinked seal must be rejected and replaced on cold capture"
        );

        // 4. FIFO at capture.sha256 must not block read_regular_file_bounded or capture_workspace_tree.
        fs::remove_file(&seal).unwrap();
        make_fifo(&seal);
        let seal_for_read = seal.clone();
        let seal_read_err = run_with_fifo_watchdog(&seal, Duration::from_secs(5), move || {
            read_regular_file_bounded(&seal_for_read, "shadow git capture seal").unwrap_err()
        });
        assert!(
            seal_read_err.contains("regular file"),
            "unexpected seal FIFO error: {seal_read_err}"
        );
        let git_for_seal = git_dir.clone();
        let ws_for_seal = ws.path().to_path_buf();
        let seal_tree = run_with_fifo_watchdog(&seal, Duration::from_secs(30), move || {
            capture_workspace_tree(&git_for_seal, &ws_for_seal).unwrap()
        });
        assert_eq!(seal_tree, first_tree);
        assert!(fs::symlink_metadata(&seal).unwrap().file_type().is_file());
    }

    #[test]
    fn w30_shadow_git_bounded_rejects_oversize_and_timeout_while_normal_succeeds() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        fs::write(ws.path().join("a.txt"), "hello\n").unwrap();
        let git_dir = ensure_shadow_repo(ws.path(), store.path()).unwrap();
        let empty = scratch.path().join("empty");

        // Oversized metadata file is rejected before reading.
        let big = scratch.path().join("big-config");
        let big_file = fs::File::create(&big).unwrap();
        big_file.set_len((MAX_FRAME_BODY_BYTES as u64) + 1).unwrap();
        let err = read_regular_file_bounded(&big, "shadow git config")
            .expect_err("oversized metadata file must fail");
        assert!(err.contains("exceeds maximum size"), "{err}");

        // Normal `staging_inputs` and bounded `write-tree` succeed.
        assert!(staging_inputs(&git_dir, ws.path(), &empty).is_some());
        let idx = scratch.path().join("idx");
        run_shadow_git(
            &git_dir,
            Some(ws.path()),
            Some(&idx),
            &["add", "-A", "--", "."],
        )
        .unwrap();
        let tree_out =
            run_shadow_git_bounded(&git_dir, Some(ws.path()), Some(&idx), &["write-tree"]).unwrap();
        let oid = String::from_utf8_lossy(&tree_out).trim().to_owned();
        assert_eq!(oid.len(), 40, "unexpected tree oid: {oid}");

        // Bounded metadata helper rejects oversized stdout.
        let err = shadow_git_input_with_limits(
            &git_dir,
            Some(ws.path()),
            Some(&idx),
            &["write-tree"],
            None,
            Duration::from_secs(10),
            8,
        )
        .expect_err("oversized stdout must be rejected");
        assert!(err.contains("exceeded"), "unexpected error: {err}");

        // Bounded metadata helper rejects hung subprocess on timeout.
        #[cfg(unix)]
        {
            let started = std::time::Instant::now();
            let err = shadow_git_input_with_limits(
                &git_dir,
                None,
                None,
                &["-c", "alias.slow=!sleep 10", "slow"],
                None,
                Duration::from_millis(120),
                4096,
            )
            .expect_err("timed-out git subprocess must be rejected");
            assert!(err.contains("timed out"), "unexpected error: {err}");
            assert!(
                started.elapsed() < Duration::from_secs(8),
                "timeout took too long: {:?}",
                started.elapsed()
            );
        }
    }
}
