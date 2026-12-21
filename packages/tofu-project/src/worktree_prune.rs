//! Safe, auditable Git worktree hygiene (`tofu project prune-worktrees`) and
//! evict-only reclamation of settled managed worktrees under
//! `data/integration/worktrees/`.
//!
//! Safety invariants (fail-closed):
//! - Never touches the primary/main checkout or bare worktrees.
//! - Never touches locked worktrees (`locked` in `git worktree list`).
//! - Never touches the caller's own working directory or any worktree containing
//!   a live process `cwd` (scanned via `/proc/[0-9]*/cwd` on Linux).
//! - Never touches spare pool worktrees (`.spare-*`) while their directory exists.
//! - Never touches worktrees with an active integration creation intent
//!   (`<git_common_dir>/tofu-integration/<sha256(path)>.create.json`) or a held
//!   exclusive lease (`<key>.lock`).
//! - Never touches worktrees with an in-progress Git operation (`MERGE_HEAD`,
//!   `REBASE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `BISECT_LOG`,
//!   `rebase-merge`, `rebase-apply`).
//! - Never touches worktrees with staged, unstaged, or untracked changes
//!   (`git status --porcelain=v1 -z --untracked-files=normal` must be empty).
//! - Never touches worktrees whose `HEAD` has unmerged commits not reachable from
//!   the destination branch `HEAD` (`git merge-base --is-ancestor`).
//! - Never invokes `git worktree remove --force`.
//! - Re-verifies every safety guard (existence, canonical path, admin `gitdir`,
//!   lock marker, caller/live process `cwd`, integration lease/intent, current
//!   `HEAD` ancestry and optional expected target ref/OID, in-progress Git
//!   operations, and clean working tree) immediately before reclaiming `target/`
//!   or invoking `git worktree remove`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{ProjectError, ProjectResult};

const SPARE_PREFIX: &str = ".spare-";
const REMOVING_PREFIX: &str = ".removing-";
/// `PATH_MAX` bound for reading a Git `.git` `gitdir:` or `commondir` pointer file.
pub(crate) const MAX_GIT_POINTER_BYTES: u64 = 4096;
/// Structural nesting limit for `data/worktrees/swarm/**/.git` and
/// `data/integration/worktrees/**/.git` (e.g. `<repo-hash>/<user>/<worker>/.git`).
const NESTED_WORKTREE_SCAN_DEPTH: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub locked: bool,
    pub prunable: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneWorktreesOptions {
    pub apply: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneWorktreeDecision {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub status: String,
    pub reason: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorruptGitRef {
    pub kind: String,
    pub ref_name: String,
    pub path: String,
    pub size_bytes: u64,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorruptGitRefsReport {
    pub git_common_dir: String,
    pub corrupt_refs: Vec<CorruptGitRef>,
    pub repaired: usize,
    pub errors: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneWorktreesReport {
    pub mode: String,
    pub main_checkout: String,
    pub git_common_dir: String,
    pub scanned: usize,
    pub reclaimable: usize,
    pub removed: usize,
    pub pruned_metadata: usize,
    pub protected: usize,
    pub reclaimed_target_bytes: u64,
    pub corrupt_refs_found: usize,
    pub repaired_corrupt_refs: usize,
    pub errors: usize,
    pub entries: Vec<PruneWorktreeDecision>,
    pub corrupt_refs: Vec<CorruptGitRef>,
}

fn run_git(
    cwd: &Path,
    args: &[&str],
    env: Option<&HashMap<String, String>>,
) -> Result<std::process::Output, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd);
    cmd.args(["-c", "core.fsmonitor=false"]);
    cmd.args(args);
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    if let Some(map) = env {
        for (k, v) in map {
            if matches!(
                k.as_str(),
                "GIT_DIR"
                    | "GIT_WORK_TREE"
                    | "GIT_INDEX_FILE"
                    | "GIT_OBJECT_DIRECTORY"
                    | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                    | "GIT_COMMON_DIR"
            ) {
                continue;
            }
            cmd.env(k, v);
        }
    }
    crate::git_lanes_engine::git_output_with_input_bounded(
        &mut cmd,
        None,
        crate::git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
        crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
    )
    .map_err(|err| format!("failed to run git {:?}: {err}", args))
}

/// Parse `git worktree list --porcelain -z` output.
pub fn parse_worktree_list_porcelain_z(raw: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;

    for token in raw.split('\0') {
        if token.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = token.strip_prefix("worktree ") {
            if let Some(prev) = current.take() {
                entries.push(prev);
            }
            current = Some(WorktreeEntry {
                path: PathBuf::from(path),
                head: None,
                branch: None,
                bare: false,
                detached: false,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if let Some(head) = token.strip_prefix("HEAD ") {
            let trimmed = head.trim();
            if !trimmed.is_empty() {
                entry.head = Some(trimmed.to_owned());
            }
        } else if let Some(branch) = token.strip_prefix("branch ") {
            let trimmed = branch.trim();
            if !trimmed.is_empty() {
                entry.branch = Some(trimmed.to_owned());
            }
        } else if token == "bare" {
            entry.bare = true;
        } else if token == "detached" {
            entry.detached = true;
        } else if token == "locked" || token.starts_with("locked ") {
            entry.locked = true;
        } else if token == "prunable" || token.starts_with("prunable ") {
            entry.prunable = true;
        }
    }
    if let Some(entry) = current.take() {
        entries.push(entry);
    }
    entries
}

fn canonicalize_lossy(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn read_small_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
    let bytes = crate::fs_compat::read_regular_nofollow_bounded(path, max_bytes).ok()?;
    String::from_utf8(bytes).ok()
}

/// Resolve the Git common directory (`<repo>/.git` or bare repo dir) from a
/// linked worktree's `.git` `gitdir:` pointer file without spawning `git`.
fn worktree_git_common_dir(wt_dir: &Path) -> Option<PathBuf> {
    common_from_admin(&worktree_git_dir_from_file(wt_dir)?)
}

fn worktree_git_dir_from_file(wt_dir: &Path) -> Option<PathBuf> {
    let text = read_small_regular_file(&wt_dir.join(".git"), MAX_GIT_POINTER_BYTES)?;
    let raw_gitdir = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    if raw_gitdir.is_empty() {
        return None;
    }
    let gitdir_path = Path::new(raw_gitdir);
    let resolved_gitdir = if gitdir_path.is_absolute() {
        canonicalize_lossy(gitdir_path)
    } else {
        canonicalize_lossy(&wt_dir.join(gitdir_path))
    };
    Some(resolved_gitdir)
}

fn common_from_admin(resolved_gitdir: &Path) -> Option<PathBuf> {
    if let Some(common_raw) =
        read_small_regular_file(&resolved_gitdir.join("commondir"), MAX_GIT_POINTER_BYTES)
    {
        let trimmed = common_raw.trim();
        if !trimmed.is_empty() {
            let common_path = Path::new(trimmed);
            let common = if common_path.is_absolute() {
                canonicalize_lossy(common_path)
            } else {
                canonicalize_lossy(&resolved_gitdir.join(common_path))
            };
            return common.is_dir().then_some(common);
        }
    }
    if resolved_gitdir
        .parent()
        .and_then(|parent| parent.file_name())
        .is_some_and(|name| name == "worktrees")
    {
        let common = resolved_gitdir.parent()?.parent()?;
        return common.is_dir().then(|| canonicalize_lossy(common));
    }
    None
}

fn worktree_parent_repo_from_gitfile(wt_dir: &Path) -> Option<PathBuf> {
    let common = worktree_git_common_dir(wt_dir)?;
    if common.file_name().is_some_and(|name| name == ".git") {
        let parent = common.parent()?;
        parent.is_dir().then(|| canonicalize_lossy(parent))
    } else if common.join("HEAD").is_file() {
        Some(common)
    } else {
        None
    }
}

fn scan_worktree_tree_for_repos(dir: &Path, remaining_depth: usize, repos: &mut BTreeSet<PathBuf>) {
    if remaining_depth == 0 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(REMOVING_PREFIX)
            || name_str.starts_with(SPARE_PREFIX)
            || matches!(name_str, ".git" | "target" | "node_modules")
        {
            continue;
        }
        let dot_git = path.join(".git");
        if dot_git.exists() {
            if let Some(repo) = worktree_parent_repo_from_gitfile(&path) {
                repos.insert(repo);
            }
            continue;
        }
        scan_worktree_tree_for_repos(&path, remaining_depth - 1, repos);
    }
}

/// Canonical external worktree directory outside `canonical_repo`, honoring
/// `TOFU_WORKTREE_ROOT` when configured or defaulting to
/// `<canonical_repo_parent>/.tofu-worktrees`.
pub fn external_worktree_base_dir(
    canonical_repo: &Path,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let explicit = match env {
        Some(map) => map.get("TOFU_WORKTREE_ROOT").cloned(),
        None => std::env::var("TOFU_WORKTREE_ROOT").ok(),
    };
    if let Some(raw) = explicit.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        return Some(if p.is_absolute() {
            p
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        });
    }
    let primary = canonicalize_lossy(canonical_repo);
    primary
        .parent()
        .map(|parent| parent.join(".tofu-worktrees"))
}

/// Discover every distinct parent Git repository checkout referenced by linked
/// worktrees under `data_root/worktrees/*/.git`, `data_root/worktrees/swarm/**/.git`,
/// `data_root/integration/worktrees/**/.git`, and external `.tofu-worktrees/**/.git`
/// (or `$TOFU_WORKTREE_ROOT/**/.git`) (bounded depth, never following symlinks).
/// Always includes `main_checkout` first and deduplicates the rest in deterministic
/// sorted order.
pub fn discover_worktree_parent_repos(data_root: &Path, main_checkout: &Path) -> Vec<PathBuf> {
    let primary = canonicalize_lossy(main_checkout);
    let mut discovered = BTreeSet::new();

    let flat_worktrees = data_root.join("worktrees");
    if let Ok(entries) = fs::read_dir(&flat_worktrees) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str == "swarm"
                || name_str.starts_with(REMOVING_PREFIX)
                || name_str.starts_with(SPARE_PREFIX)
            {
                continue;
            }
            if let Some(repo) = worktree_parent_repo_from_gitfile(&path) {
                discovered.insert(repo);
            }
        }
    }

    scan_worktree_tree_for_repos(
        &flat_worktrees.join("swarm"),
        NESTED_WORKTREE_SCAN_DEPTH,
        &mut discovered,
    );
    scan_worktree_tree_for_repos(
        &data_root.join("integration/worktrees"),
        NESTED_WORKTREE_SCAN_DEPTH,
        &mut discovered,
    );
    if let Some(external_root) = external_worktree_base_dir(&primary, None) {
        scan_worktree_tree_for_repos(&external_root, NESTED_WORKTREE_SCAN_DEPTH, &mut discovered);
    }
    if let Some(sibling_external) = primary.parent().map(|p| p.join(".tofu-worktrees")) {
        scan_worktree_tree_for_repos(
            &sibling_external,
            NESTED_WORKTREE_SCAN_DEPTH,
            &mut discovered,
        );
    }

    discovered.remove(&primary);
    let mut out = Vec::with_capacity(discovered.len() + 1);
    out.push(primary);
    out.extend(discovered);
    out
}

fn normalize_data_dir(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    let abs = if path.is_absolute() {
        path
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    if abs.file_name().is_some_and(|name| name == "data") {
        Some(abs)
    } else {
        Some(abs.join("data"))
    }
}

fn data_root_candidates(
    main_checkout: &Path,
    env: Option<&HashMap<String, String>>,
) -> Vec<PathBuf> {
    let mut data_roots = Vec::new();
    let explicit = match env {
        Some(map) => map.get("TOFU_DATA_DIR").cloned(),
        None => std::env::var("TOFU_DATA_DIR").ok(),
    };
    if let Some(dir) = explicit.as_deref().and_then(normalize_data_dir) {
        data_roots.push(dir);
    }
    let default_data = main_checkout.join("data");
    if !data_roots
        .iter()
        .any(|existing| canonicalize_lossy(existing) == canonicalize_lossy(&default_data))
    {
        data_roots.push(default_data);
    }
    data_roots
}

fn managed_worktree_roots(
    main_checkout: &Path,
    env: Option<&HashMap<String, String>>,
) -> Vec<(PathBuf, PathBuf)> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut push_root = |raw: PathBuf| {
        if !raw.is_dir() {
            return;
        }
        let real = canonicalize_lossy(&raw);
        if seen.insert(real.clone()) {
            roots.push((raw, real));
        }
    };
    for data_root in data_root_candidates(main_checkout, env) {
        for sub in ["integration/worktrees", "worktrees"] {
            push_root(data_root.join(sub));
        }
    }
    let primary = canonicalize_lossy(main_checkout);
    let mut external_candidates = Vec::new();
    if let Some(ext) = external_worktree_base_dir(&primary, env) {
        external_candidates.push(ext);
    }
    if let Some(sibling) = primary.parent().map(|p| p.join(".tofu-worktrees")) {
        external_candidates.push(sibling);
    }
    for ext in external_candidates {
        if !ext.is_dir() {
            continue;
        }
        push_root(ext.clone());
        if let Ok(entries) = fs::read_dir(&ext) {
            for entry in entries.flatten() {
                let p = entry.path();
                if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_dir()) {
                    push_root(p);
                }
            }
        }
    }
    roots
}

/// Liveness of the authoritative Worker assignment record that owns a managed
/// worker worktree. Only `Settled` may be reclaimed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerAssignmentState {
    Active,
    Unavailable,
    Settled,
}

fn worker_assignment_id(entry: &WorktreeEntry) -> Option<String> {
    if let Some(id) = entry
        .branch
        .as_deref()
        .and_then(|branch| branch.strip_prefix("refs/heads/worker/"))
        .filter(|id| id.starts_with(tofu_contracts::worker_assignment::LEGACY_KEY_PREFIX))
    {
        return Some(id.to_owned());
    }
    let name = entry.path.file_name()?.to_str()?;
    let parent = entry.path.parent()?;
    let parent_name = parent.file_name()?.to_str()?;
    let grandparent_name = parent
        .parent()
        .and_then(|gp| gp.file_name())
        .and_then(|s| s.to_str());
    if name.starts_with(tofu_contracts::worker_assignment::LEGACY_KEY_PREFIX)
        && (parent_name == "worktrees"
            || parent_name.starts_with("tofu-worktrees-")
            || parent_name == ".tofu-worktrees"
            || grandparent_name == Some(".tofu-worktrees"))
    {
        return Some(name.to_owned());
    }
    None
}

fn storage_connection_file(
    main_checkout: &Path,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let explicit = env
        .and_then(|map| map.get("TOFU_STORAGE_CONNECTION_FILE").cloned())
        .or_else(|| std::env::var("TOFU_STORAGE_CONNECTION_FILE").ok());
    if let Some(raw) = explicit.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(raw);
        let resolved = if path.is_absolute() {
            path
        } else {
            main_checkout.join(path)
        };
        if fs::symlink_metadata(&resolved).is_ok() {
            return Some(resolved);
        }
    }
    for data_root in data_root_candidates(main_checkout, env) {
        for name in ["native-storage-connection.json", "storage-connection.json"] {
            let path = data_root.join(name);
            if fs::symlink_metadata(&path).is_ok() {
                return Some(path);
            }
        }
    }
    None
}

fn record_get_payload(owner: u64, key: &str) -> serde_json::Map<String, Value> {
    let mut payload = serde_json::Map::new();
    payload.insert(
        "namespace".into(),
        json!(tofu_contracts::worker_assignment::NAMESPACE),
    );
    payload.insert("key".into(), json!(key));
    payload.insert("user_id".into(), json!(owner));
    payload
}

fn probe_worker_assignments(
    main_checkout: &Path,
    env: Option<&HashMap<String, String>>,
    entries: &[WorktreeEntry],
) -> HashMap<String, WorkerAssignmentState> {
    let mut ids: Vec<String> = entries.iter().filter_map(worker_assignment_id).collect();
    ids.sort();
    ids.dedup();
    let mut states = HashMap::new();
    if ids.is_empty() {
        return states;
    }
    let all_unavailable = |ids: &[String]| -> HashMap<String, WorkerAssignmentState> {
        ids.iter()
            .map(|id| (id.clone(), WorkerAssignmentState::Unavailable))
            .collect()
    };
    let Some(connection_file) = storage_connection_file(main_checkout, env) else {
        // No connection file means assignment liveness cannot be proven:
        // fail closed (Protected) instead of treating assignments as Settled.
        return all_unavailable(&ids);
    };
    let Ok(config) = tofu_storage_client::read_connection_file(&connection_file) else {
        return all_unavailable(&ids);
    };
    let Ok(client) = tofu_storage_client::StorageV2Client::new(config) else {
        return all_unavailable(&ids);
    };
    let owner = client.owner_id();
    let prefixed_payloads: Vec<(String, serde_json::Map<String, Value>)> = ids
        .iter()
        .map(|id| {
            (
                id.clone(),
                record_get_payload(owner, &format!("{owner}:{id}")),
            )
        })
        .collect();
    let requests: Vec<(&str, Option<&serde_json::Map<String, Value>>)> = prefixed_payloads
        .iter()
        .map(|(_, payload)| ("record.get", Some(payload)))
        .collect();
    let results = client.query_many_refs(&requests, None);
    let mut missing: Vec<String> = Vec::new();
    for (id, result) in ids.iter().zip(results) {
        match result {
            Err(_) => {
                states.insert(id.clone(), WorkerAssignmentState::Unavailable);
            }
            Ok(value) => match value.get("value").filter(|v| v.is_object()) {
                Some(doc) => {
                    let state =
                        if tofu_contracts::worker_assignment::assignment_record_is_active(doc) {
                            WorkerAssignmentState::Active
                        } else {
                            WorkerAssignmentState::Settled
                        };
                    states.insert(id.clone(), state);
                }
                None => missing.push(id.clone()),
            },
        }
    }
    if !missing.is_empty() {
        let legacy_payloads: Vec<(String, serde_json::Map<String, Value>)> = missing
            .iter()
            .map(|id| (id.clone(), record_get_payload(owner, id)))
            .collect();
        let legacy_requests: Vec<(&str, Option<&serde_json::Map<String, Value>>)> = legacy_payloads
            .iter()
            .map(|(_, payload)| ("record.get", Some(payload)))
            .collect();
        let legacy_results = client.query_many_refs(&legacy_requests, None);
        for (id, result) in missing.into_iter().zip(legacy_results) {
            match result {
                Err(_) => {
                    states.insert(id, WorkerAssignmentState::Unavailable);
                }
                Ok(value) => match value.get("value").filter(|v| v.is_object()) {
                    Some(doc) => {
                        let state =
                            if tofu_contracts::worker_assignment::assignment_record_is_active(doc) {
                                WorkerAssignmentState::Active
                            } else {
                                WorkerAssignmentState::Settled
                            };
                        states.insert(id, state);
                    }
                    // An absent record cannot prove the assignment settled (creation window).
                    None => {
                        states.insert(id, WorkerAssignmentState::Unavailable);
                    }
                },
            }
        }
    }
    states
}

fn active_assignment_reason(
    entry: &WorktreeEntry,
    assignment_states: &HashMap<String, WorkerAssignmentState>,
) -> Option<&'static str> {
    let id = worker_assignment_id(entry)?;
    match assignment_states
        .get(&id)
        .copied()
        .unwrap_or(WorkerAssignmentState::Unavailable)
    {
        WorkerAssignmentState::Settled => None,
        WorkerAssignmentState::Active => Some("active_worker_assignment"),
        WorkerAssignmentState::Unavailable => Some("worker_assignment_liveness_unavailable"),
    }
}

fn delete_merged_worker_branch(
    repo_main: &Path,
    branch_ref: Option<&str>,
    env: Option<&HashMap<String, String>>,
) -> bool {
    let Some(short_branch) = branch_ref.and_then(|r| r.strip_prefix("refs/heads/")) else {
        return false;
    };
    if !short_branch.starts_with("worker/asgn-") {
        return false;
    }
    // Lowercase `-d` is strictly fail-closed: Git refuses unless merged into HEAD.
    run_git(repo_main, &["branch", "-d", short_branch], env)
        .ok()
        .is_some_and(|out| out.status.success())
}

/// Parse `coordination_runtime.rs`'s staged removal rename format
/// `.removing-<name>-<unix_ms>` and reject malformed or future timestamps.
fn parse_removing_dir_name(name: &str, now_ms: u64) -> Option<(&str, u64)> {
    let rest = name.strip_prefix(REMOVING_PREFIX)?;
    let (original, ts_str) = rest.rsplit_once('-')?;
    if original.is_empty()
        || original.starts_with('.')
        || ts_str.is_empty()
        || !ts_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let ts_ms = ts_str.parse::<u64>().ok()?;
    if ts_ms < 1_000_000_000_000 || ts_ms > now_ms {
        return None;
    }
    Some((original, ts_ms))
}

fn live_process_open_fd_targets() -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let mut targets = Vec::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return targets;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name
                .to_str()
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
            let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                if let Ok(target) = fs::read_link(fd.path()) {
                    if target.is_absolute() {
                        targets.push(target);
                    }
                }
            }
        }
        targets
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

fn dir_or_lock_is_actively_held(path: &Path) -> bool {
    if has_active_lock_file(path) || has_active_lock_file(&path.join(".git")) {
        return true;
    }
    #[cfg(unix)]
    {
        if let Ok(dir_file) = File::open(path) {
            match dir_file.try_lock_exclusive() {
                Ok(()) => {
                    let _ = FileExt::unlock(&dir_file);
                }
                Err(_) => return true,
            }
        }
    }
    let dot_lock = path.join(".lock");
    if dot_lock.exists() {
        match File::options()
            .read(true)
            .write(true)
            .truncate(false)
            .open(&dot_lock)
        {
            Ok(file) => match file.try_lock_exclusive() {
                Ok(()) => {
                    let _ = FileExt::unlock(&file);
                }
                Err(_) => return true,
            },
            Err(_) => return true,
        }
    }
    false
}

fn removing_dir_protection_reason(
    path: &Path,
    canon: &Path,
    original_sibling: &Path,
    git_common_dir: &Path,
    caller_cwd: Option<&Path>,
    fresh_caller_cwd: Option<&Path>,
    proc_cwds: Result<&[PathBuf], &'static str>,
    proc_fds: &[PathBuf],
) -> Option<&'static str> {
    if caller_cwd
        .into_iter()
        .chain(fresh_caller_cwd)
        .any(|cwd| path_is_within_worktree(cwd, path, canon))
    {
        return Some("active_process");
    }
    match proc_cwds {
        Ok(cwds) => {
            if cwds
                .iter()
                .any(|cwd| path_is_within_worktree(cwd, path, canon))
            {
                return Some("active_process");
            }
        }
        Err(reason) => return Some(reason),
    }
    if proc_fds
        .iter()
        .any(|fd| path_is_within_worktree(fd, path, canon))
    {
        return Some("active_process");
    }
    if let Some(reason) = active_integration_lease_reason(git_common_dir, path, Some(canon), None)
        .or_else(|| active_integration_lease_reason(git_common_dir, original_sibling, None, None))
    {
        return Some(reason);
    }
    if dir_or_lock_is_actively_held(canon) {
        return Some("active_lock");
    }
    None
}

fn sweep_orphaned_removing_dirs<F>(
    managed_roots: &[(PathBuf, PathBuf)],
    git_common_dir: &Path,
    entries: &[WorktreeEntry],
    caller_cwd: Option<&Path>,
    proc_cwds_provider: &mut F,
    apply: bool,
    report: &mut PruneWorktreesReport,
) where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
{
    let mut candidates = Vec::new();
    for (_raw_root, real_root) in managed_roots {
        let Ok(read_dir) = fs::read_dir(real_root) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with(REMOVING_PREFIX) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                candidates.push((real_root.clone(), path, name_str.to_owned()));
            }
        }
    }
    if candidates.is_empty() {
        return;
    }
    candidates.sort_by(|a, b| a.1.cmp(&b.1));
    let fresh_caller_cwd = current_caller_cwd();
    let proc_cwds = proc_cwds_provider();
    let proc_fds = live_process_open_fd_targets();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let registered: HashSet<PathBuf> = entries
        .iter()
        .map(|entry| canonicalize_lossy(&entry.path))
        .collect();

    for (real_root, path, name_str) in candidates {
        // When the staged directory still carries a `.git` pointer to another
        // live repository, defer cleanup to that repository's own prune pass.
        if let Some(owner_common) = worktree_git_common_dir(&path) {
            if owner_common != git_common_dir {
                continue;
            }
        }
        let canon = canonicalize_lossy(&path);
        let path_str = path.to_string_lossy().into_owned();
        report.scanned += 1;

        let Some((original_name, _ts_ms)) = parse_removing_dir_name(&name_str, now_ms) else {
            report.protected += 1;
            report.entries.push(PruneWorktreeDecision {
                path: path_str,
                branch: None,
                head: None,
                status: "protected".into(),
                reason: "unsafe_removing_timestamp".into(),
                action: "keep".into(),
                error: None,
            });
            continue;
        };
        if registered.contains(&canon) {
            report.protected += 1;
            report.entries.push(PruneWorktreeDecision {
                path: path_str,
                branch: None,
                head: None,
                status: "protected".into(),
                reason: "registered_worktree".into(),
                action: "keep".into(),
                error: None,
            });
            continue;
        }
        let original_sibling = real_root.join(original_name);
        if let Some(reason) = removing_dir_protection_reason(
            &path,
            &canon,
            &original_sibling,
            git_common_dir,
            caller_cwd,
            fresh_caller_cwd.as_deref(),
            proc_cwds.as_deref().map_err(|err| *err),
            &proc_fds,
        ) {
            report.protected += 1;
            report.entries.push(PruneWorktreeDecision {
                path: path_str,
                branch: None,
                head: None,
                status: "protected".into(),
                reason: reason.into(),
                action: "keep".into(),
                error: None,
            });
            continue;
        }

        report.reclaimable += 1;
        if !apply {
            report.entries.push(PruneWorktreeDecision {
                path: path_str,
                branch: None,
                head: None,
                status: "reclaimable".into(),
                reason: "orphaned_removing_directory".into(),
                action: "would_remove".into(),
                error: None,
            });
            continue;
        }
        let recheck_caller_cwd = current_caller_cwd();
        let recheck_proc_cwds = proc_cwds_provider();
        let recheck_proc_fds = live_process_open_fd_targets();
        if let Some(reason) = removing_dir_protection_reason(
            &path,
            &canon,
            &original_sibling,
            git_common_dir,
            caller_cwd,
            recheck_caller_cwd.as_deref(),
            recheck_proc_cwds.as_deref().map_err(|err| *err),
            &recheck_proc_fds,
        ) {
            report.protected += 1;
            report.reclaimable = report.reclaimable.saturating_sub(1);
            report.entries.push(PruneWorktreeDecision {
                path: path_str,
                branch: None,
                head: None,
                status: "protected".into(),
                reason: reason.into(),
                action: "keep".into(),
                error: None,
            });
            continue;
        }
        match remove_dir_all_resilient(&canon) {
            Ok(()) => {
                report.removed += 1;
                report.entries.push(PruneWorktreeDecision {
                    path: path_str,
                    branch: None,
                    head: None,
                    status: "removed".into(),
                    reason: "orphaned_removing_directory".into(),
                    action: "removed".into(),
                    error: None,
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                report.reclaimable = report.reclaimable.saturating_sub(1);
            }
            Err(err) => {
                report.errors += 1;
                report.entries.push(PruneWorktreeDecision {
                    path: path_str,
                    branch: None,
                    head: None,
                    status: "error".into(),
                    reason: "orphaned_removing_directory".into(),
                    action: "remove_failed".into(),
                    error: Some(err.to_string()),
                });
            }
        }
    }
}

fn resolve_repo_roots(
    start: &Path,
    env: Option<&HashMap<String, String>>,
) -> ProjectResult<(PathBuf, PathBuf, Vec<WorktreeEntry>)> {
    let common_out = run_git(
        start,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        env,
    )
    .map_err(ProjectError::runtime)?;
    if !common_out.status.success() {
        return Err(ProjectError::runtime(format!(
            "{} is not inside a Git repository: {}",
            start.display(),
            String::from_utf8_lossy(&common_out.stderr).trim()
        )));
    }
    let common_raw = String::from_utf8(common_out.stdout)
        .map_err(|_| ProjectError::runtime("git common dir is not valid UTF-8"))?;
    let git_common_dir = canonicalize_lossy(Path::new(common_raw.trim_end()));

    let wt_out = run_git(start, &["worktree", "list", "--porcelain", "-z"], env)
        .map_err(ProjectError::runtime)?;
    if !wt_out.status.success() {
        return Err(ProjectError::runtime(format!(
            "failed to list git worktrees: {}",
            String::from_utf8_lossy(&wt_out.stderr).trim()
        )));
    }
    let wt_raw = String::from_utf8(wt_out.stdout)
        .map_err(|_| ProjectError::runtime("git worktree list output is not valid UTF-8"))?;
    let entries = parse_worktree_list_porcelain_z(&wt_raw);
    let main_checkout = entries
        .first()
        .map(|entry| canonicalize_lossy(&entry.path))
        .ok_or_else(|| ProjectError::runtime("git worktree list returned no primary checkout"))?;
    Ok((main_checkout, git_common_dir, entries))
}

pub(crate) fn current_caller_cwd() -> Option<PathBuf> {
    if let Ok(cwd) = std::env::current_dir() {
        return Some(canonicalize_lossy(&cwd));
    }
    #[cfg(target_os = "linux")]
    {
        // Fall back to `/proc/self/cwd` so a caller whose cwd sits inside a
        // deleted subdirectory (`<wt>/sub (deleted)`) is still detected even
        // though `getcwd(2)` returns `ENOENT`.
        if let Ok(target) = fs::read_link("/proc/self/cwd") {
            return Some(canonicalize_lossy(&target));
        }
    }
    None
}

fn path_is_within_worktree(path: &Path, raw_path: &Path, canonical_path: &Path) -> bool {
    path.starts_with(canonical_path) || (raw_path != canonical_path && path.starts_with(raw_path))
}

fn active_cwd_reason(
    initial_caller_cwd: Option<&Path>,
    fresh_caller_cwd: Option<&Path>,
    proc_cwds: Result<&[PathBuf], &'static str>,
    raw_path: &Path,
    canonical_path: &Path,
) -> Option<&'static str> {
    if initial_caller_cwd
        .into_iter()
        .chain(fresh_caller_cwd)
        .any(|cwd| path_is_within_worktree(cwd, raw_path, canonical_path))
    {
        return Some("current_working_directory");
    }
    match proc_cwds {
        Ok(cwds) => cwds
            .iter()
            .any(|cwd| path_is_within_worktree(cwd, raw_path, canonical_path))
            .then_some("active_process"),
        Err(reason) => Some(reason),
    }
}

pub(crate) fn live_process_cwds() -> Result<Vec<PathBuf>, &'static str> {
    #[cfg(target_os = "linux")]
    {
        // Sibling workers frequently share a checkout. Resolve each physical
        // directory once within this probe, never across cleanup decisions.
        let mut cwds = HashSet::new();
        let self_pid = std::process::id();
        let entries = fs::read_dir("/proc").map_err(|_| "active_process_probe_failed")?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if pid == self_pid {
                continue;
            }
            if let Ok(target) = fs::read_link(entry.path().join("cwd")) {
                if !cwds.contains(&target) {
                    cwds.insert(canonicalize_lossy(&target));
                    cwds.insert(target);
                }
            }
        }
        Ok(cwds.into_iter().collect())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(Vec::new())
    }
}

fn integration_lease_keys(raw_path: &Path, canonical_path: Option<&Path>) -> Vec<String> {
    let mut keys = Vec::new();
    for path in std::iter::once(raw_path).chain(canonical_path) {
        if let Some(text) = path.to_str() {
            let key = format!("{:x}", Sha256::digest(text.as_bytes()));
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

type IntegrationMetaListing = Result<Option<HashSet<OsString>>, &'static str>;

fn read_integration_meta_names(git_common_dir: &Path) -> IntegrationMetaListing {
    let meta_dir = git_common_dir.join("tofu-integration");
    match fs::metadata(&meta_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("active_integration_lease"),
    }
    let entries = fs::read_dir(&meta_dir).map_err(|_| "active_integration_lease")?;
    let mut names = HashSet::new();
    for entry in entries {
        names.insert(entry.map_err(|_| "active_integration_lease")?.file_name());
    }
    Ok(Some(names))
}

fn integration_lock_is_held(lock_path: &Path) -> bool {
    match File::options()
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
    {
        Ok(file) => match file.try_lock_exclusive() {
            Ok(()) => {
                let _ = FileExt::unlock(&file);
                false
            }
            Err(_) => true,
        },
        Err(_) => true,
    }
}

/// Returns `Some(reason)` if an active integration creation intent or held
/// exclusive writer lease exists for this worktree path. Classification passes
/// a directory listing captured once per sweep to avoid per-key probes on large
/// worktree sets; TOCTOU rechecks pass `None` for direct filesystem probes.
fn active_integration_lease_reason(
    git_common_dir: &Path,
    raw_path: &Path,
    canonical_path: Option<&Path>,
    preloaded_meta_names: Option<&IntegrationMetaListing>,
) -> Option<&'static str> {
    let meta_dir = git_common_dir.join("tofu-integration");
    if let Some(listing) = preloaded_meta_names {
        let names = match listing {
            Ok(Some(names)) => names,
            Ok(None) => return None,
            Err(reason) => return Some(reason),
        };
        if names.is_empty() {
            return None;
        }
        for key in integration_lease_keys(raw_path, canonical_path) {
            let intent_name = OsString::from(format!("{key}.create.json"));
            if names.contains(&intent_name) {
                match fs::symlink_metadata(meta_dir.join(&intent_name)) {
                    Ok(_) => return Some("active_integration_intent"),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Some("active_integration_intent"),
                }
            }
            let lock_name = OsString::from(format!("{key}.lock"));
            if !names.contains(&lock_name) {
                continue;
            }
            let lock_path = meta_dir.join(&lock_name);
            match fs::symlink_metadata(&lock_path) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Some("active_integration_lease"),
            }
            if integration_lock_is_held(&lock_path) {
                return Some("active_integration_lease");
            }
        }
        return None;
    }
    match fs::metadata(&meta_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return None,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some("active_integration_lease"),
    }
    for key in integration_lease_keys(raw_path, canonical_path) {
        let intent_path = meta_dir.join(format!("{key}.create.json"));
        match fs::symlink_metadata(&intent_path) {
            Ok(_) => return Some("active_integration_intent"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Some("active_integration_intent"),
        }
        let lock_path = meta_dir.join(format!("{key}.lock"));
        let lock_exists = match fs::symlink_metadata(&lock_path) {
            Ok(_) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Some("active_integration_lease"),
        };
        if lock_exists && integration_lock_is_held(&lock_path) {
            return Some("active_integration_lease");
        }
    }
    None
}

fn check_marker_exists(path: &Path) -> Result<bool, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("git_dir_probe_failed"),
    }
}

fn resolve_worktree_git_dir(
    wt_real: &Path,
    git_common_dir: &Path,
) -> Result<PathBuf, &'static str> {
    // Require a regular `.git` pointer file directly inside `wt_real` so Git
    // cannot walk up into a parent repository or accept a standalone `.git`
    // directory as a linked worktree.
    let dot_git = wt_real.join(".git");
    let dot_git_meta = fs::symlink_metadata(&dot_git).map_err(|_| "git_dir_probe_failed")?;
    if !dot_git_meta.file_type().is_file() {
        return Err("git_dir_probe_failed");
    }
    let git_dir_canon = worktree_git_dir_from_file(wt_real).ok_or("git_dir_probe_failed")?;
    let worktrees_dir = canonicalize_lossy(&git_common_dir.join("worktrees"));
    if !git_dir_canon.is_dir()
        || git_dir_canon == git_common_dir
        || git_dir_canon == worktrees_dir
        || !git_dir_canon.starts_with(&worktrees_dir)
    {
        return Err("git_dir_probe_failed");
    }
    if common_from_admin(&git_dir_canon).as_deref() != Some(git_common_dir) {
        return Err("git_dir_probe_failed");
    }
    verify_worktree_backlink(wt_real, &git_dir_canon)?;
    Ok(git_dir_canon)
}

fn verify_worktree_backlink(wt_real: &Path, git_dir_canon: &Path) -> Result<(), &'static str> {
    let dot_git = wt_real.join(".git");
    let back_raw = read_small_regular_file(&git_dir_canon.join("gitdir"), MAX_GIT_POINTER_BYTES)
        .ok_or("git_dir_probe_failed")?;
    let back_trimmed = back_raw.trim();
    if back_trimmed.is_empty() {
        return Err("git_dir_probe_failed");
    }
    let back_path = Path::new(back_trimmed);
    let back_abs = if back_path.is_absolute() {
        back_path.to_path_buf()
    } else {
        git_dir_canon.join(back_path)
    };
    let back_canon = fs::canonicalize(&back_abs).map_err(|_| "git_dir_probe_failed")?;
    let dot_git_canon = fs::canonicalize(&dot_git).map_err(|_| "git_dir_probe_failed")?;
    if back_canon != dot_git_canon {
        return Err("git_dir_probe_failed");
    }
    Ok(())
}

/// Worker cleanup already knows one branch and one authorized parent. Check
/// both directions of Git registration without scanning sibling worktrees.
pub(crate) fn check_worker_checkout(
    workspace: &Path,
    root: &Path,
    project: &Path,
    common: &Path,
    branch_ref: &str,
    cwds: &[PathBuf],
) -> Result<PathBuf, &'static str> {
    if !fs::symlink_metadata(workspace).is_ok_and(|meta| meta.is_dir()) {
        return Err("missing or linked worker path");
    }
    let real = fs::canonicalize(workspace).map_err(|_| "path_unreadable")?;
    if real.parent() != Some(root)
        || real == project
        || real
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(SPARE_PREFIX.as_bytes()))
    {
        return Err("outside managed worker root");
    }
    let admin = worktree_git_dir_from_file(&real).ok_or("git_dir_probe_failed")?;
    if admin.parent() != Some(common.join("worktrees").as_path())
        || common_from_admin(&admin).as_deref() != Some(common)
    {
        return Err("different worker repository");
    }
    verify_worktree_backlink(&real, &admin)?;
    let head = read_small_regular_file(&admin.join("HEAD"), MAX_GIT_POINTER_BYTES)
        .ok_or("missing_head")?;
    if head.trim_end().strip_prefix("ref: ") != Some(branch_ref) {
        return Err("worker branch changed");
    }
    if git_dir_is_locked(&admin)? || check_marker_exists(&admin.join("index.lock"))? {
        return Err("locked");
    }
    // Git can retain REBASE_HEAD after a successful rebase --continue.
    // HEAD is attached to the recorded branch above. Both active rebase
    // backends have their own state directory, checked even for discard.
    if git_dir_has_operation_state(&admin)? || check_marker_exists(&admin.join("sequencer"))? {
        return Err("in_progress_git_operation");
    }
    if let Some(reason) = active_integration_lease_reason(common, workspace, Some(&real), None) {
        return Err(reason);
    }

    if let Some(reason) = active_cwd_reason(
        None,
        current_caller_cwd().as_deref(),
        Ok(cwds),
        workspace,
        &real,
    ) {
        return Err(reason);
    }
    Ok(real)
}

fn git_dir_is_locked(git_dir: &Path) -> Result<bool, &'static str> {
    Ok(check_marker_exists(&git_dir.join("locked"))?
        || check_marker_exists(&git_dir.join("locked.lock"))?)
}

fn git_dir_has_in_progress_operation(git_dir: &Path) -> Result<bool, &'static str> {
    Ok(check_marker_exists(&git_dir.join("REBASE_HEAD"))? || git_dir_has_operation_state(git_dir)?)
}

fn git_dir_has_operation_state(git_dir: &Path) -> Result<bool, &'static str> {
    const MARKERS: &[&str] = &[
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ];
    for marker in MARKERS {
        if check_marker_exists(&git_dir.join(marker))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resolve_worktree_head_oid(
    wt_real: &Path,
    env: Option<&HashMap<String, String>>,
) -> Result<String, &'static str> {
    let out = run_git(wt_real, &["rev-parse", "--verify", "--quiet", "HEAD"], env)
        .map_err(|_| "missing_head")?;
    if !out.status.success() {
        return Err("missing_head");
    }
    let raw = String::from_utf8(out.stdout).map_err(|_| "missing_head")?;
    let trimmed = raw.trim();
    if is_valid_oid(trimmed) {
        Ok(trimmed.to_owned())
    } else {
        Err("missing_head")
    }
}

/// Returns `Ok(Some("refs/heads/..."))` when `HEAD` is symbolic, `Ok(None)` when
/// detached, and `Err("missing_head")` if Git fails to inspect `HEAD`.
fn resolve_worktree_symbolic_head(
    wt_real: &Path,
    env: Option<&HashMap<String, String>>,
) -> Result<Option<String>, &'static str> {
    let out = run_git(wt_real, &["symbolic-ref", "-q", "HEAD"], env).map_err(|_| "missing_head")?;
    match out.status.code() {
        Some(0) => {
            let raw = String::from_utf8(out.stdout).map_err(|_| "missing_head")?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err("missing_head")
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(1) => Ok(None),
        _ => Err("missing_head"),
    }
}

fn head_is_merged(
    main_checkout: &Path,
    head: &str,
    unmerged_batch: Option<&HashSet<String>>,
    also_accept_candidate_ref: bool,
    env: Option<&HashMap<String, String>>,
) -> Result<bool, &'static str> {
    let merged = if let Some(unmerged) = unmerged_batch {
        !unmerged.contains(head)
    } else {
        is_ancestor_of_ref(main_checkout, head, "HEAD", env)?
    };
    if merged {
        Ok(true)
    } else if also_accept_candidate_ref {
        Ok(matches!(
            is_ancestor_of_ref(main_checkout, head, "refs/tofu/candidate", env),
            Ok(true)
        ))
    } else {
        Ok(false)
    }
}

fn worktree_is_clean(
    wt_real: &Path,
    env: Option<&HashMap<String, String>>,
) -> Result<bool, &'static str> {
    // `normal` reports any non-empty untracked directory while avoiding a full
    // recursive listing; for the boolean emptiness check it is equivalent to
    // `all` (empty untracked directories are never reported by either).
    let out = run_git(
        wt_real,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        env,
    )
    .map_err(|_| "status_probe_failed")?;
    if !out.status.success() {
        return Err("status_probe_failed");
    }
    Ok(out.stdout.is_empty())
}

fn is_ancestor_of_ref(
    main_checkout: &Path,
    commit: &str,
    target_ref: &str,
    env: Option<&HashMap<String, String>>,
) -> Result<bool, &'static str> {
    let out = run_git(
        main_checkout,
        &["merge-base", "--is-ancestor", commit, target_ref],
        env,
    )
    .map_err(|_| "ancestry_probe_failed")?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err("ancestry_probe_failed"),
    }
}

/// Batch-compute the set of commits among `heads` that are NOT ancestors of
/// `HEAD` in a single `git rev-list --stdin --not HEAD` invocation.
/// Returns `None` if `HEAD` is unborn or git fails (callers fail closed).
fn batch_unmerged_commits(
    main_checkout: &Path,
    heads: &[&str],
    env: Option<&HashMap<String, String>>,
) -> Option<HashSet<String>> {
    if heads.is_empty() {
        return Some(HashSet::new());
    }
    // Verify HEAD exists first so unborn HEAD fails closed cleanly.
    let head_ok = run_git(
        main_checkout,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        env,
    )
    .ok()
    .is_some_and(|out| out.status.success());
    if !head_ok {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(main_checkout);
    cmd.args(["-c", "core.fsmonitor=false"]);
    cmd.args(["rev-list", "--stdin", "--not", "HEAD"]);
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    if let Some(map) = env {
        for (k, v) in map {
            if matches!(
                k.as_str(),
                "GIT_DIR"
                    | "GIT_WORK_TREE"
                    | "GIT_INDEX_FILE"
                    | "GIT_OBJECT_DIRECTORY"
                    | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                    | "GIT_COMMON_DIR"
            ) {
                continue;
            }
            cmd.env(k, v);
        }
    }
    let mut seen = HashSet::with_capacity(heads.len());
    let mut input = Vec::new();
    for head in heads {
        if seen.insert(*head) {
            input.extend_from_slice(head.as_bytes());
            input.push(b'\n');
        }
    }
    let out = crate::git_lanes_engine::git_output_with_input_bounded(
        &mut cmd,
        Some(&input),
        crate::git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
        crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    Some(
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn is_valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn prune_empty_ancestors_within(path: &Path, stop_root: &Path) {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == stop_root || !dir.starts_with(stop_root) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.file_type().is_file() {
        return meta.len();
    }
    if !meta.file_type().is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size_bytes(&entry.path()));
    }
    total
}

#[cfg(unix)]
fn make_tree_writable_for_removal(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.file_type().is_dir() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_tree_writable_for_removal(&entry.path());
            }
        }
    } else if meta.file_type().is_file() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn remove_dir_all_resilient(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            #[cfg(unix)]
            {
                make_tree_writable_for_removal(path);
                fs::remove_dir_all(path).or(Err(first_err))
            }
            #[cfg(not(unix))]
            {
                Err(first_err)
            }
        }
    }
}

/// Immediately reclaim a gitignored `target/` Cargo build cache inside a
/// verified settled/inactive worktree before removal.
///
/// Safety invariants (fail-closed, `ResourceClass::Retention` hygiene only):
/// - Never follows symlinks (returns 0 if `target` is a symlink or absent).
/// - Verifies `git check-ignore -q -- target` succeeds so a tracked `target/`
///   directory is never removed.
/// - Returns the reclaimed byte count (0 if nothing was removed).
pub fn reclaim_worktree_target_cache(wt_real: &Path, env: Option<&HashMap<String, String>>) -> u64 {
    let target_dir = wt_real.join("target");
    let Ok(meta) = fs::symlink_metadata(&target_dir) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return 0;
    }
    let ignored = run_git(wt_real, &["check-ignore", "-q", "--", "target"], env)
        .ok()
        .is_some_and(|out| out.status.success());
    if !ignored {
        return 0;
    }
    let bytes = dir_size_bytes(&target_dir);
    if remove_dir_all_resilient(&target_dir).is_ok() {
        bytes
    } else {
        0
    }
}

fn read_packed_ref_names(git_common_dir: &Path) -> HashSet<String> {
    let mut names = HashSet::new();
    let Ok(file) = crate::fs_compat::open_regular_nofollow(&git_common_dir.join("packed-refs"))
    else {
        return names;
    };
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            return HashSet::new();
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
            continue;
        }
        if let Some((_oid, ref_name)) = trimmed.split_once(' ') {
            let ref_name = ref_name.trim();
            if !ref_name.is_empty() {
                names.insert(ref_name.to_owned());
            }
        }
    }
    names
}

pub(crate) fn walk_regular_files_no_symlinks(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            walk_regular_files_no_symlinks(&path, out);
        } else if meta.file_type().is_file() {
            out.push((path, meta.len()));
        }
    }
}

pub(crate) fn has_active_lock_file(path: &Path) -> bool {
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os).exists()
}

pub(crate) fn prune_empty_ref_ancestors(path: &Path, refs_root: &Path) {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == refs_root || !dir.starts_with(refs_root) {
            break;
        }
        // Preserve standard top-level ref buckets (heads, tags, remotes).
        if dir.parent() == Some(refs_root)
            && matches!(
                dir.file_name().and_then(|n| n.to_str()),
                Some("heads" | "tags" | "remotes")
            )
        {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

/// Detect (and when `apply` is true, safely unlink) 0-byte corrupt loose refs
/// under `<git_common_dir>/refs/**` and orphaned 0-byte reflog files under
/// `<git_common_dir>/logs/refs/**` that break `git gc` / `git pack-refs`.
///
/// Safety invariants (fail-closed):
/// - Never follows symlinks.
/// - Never touches `*.lock` files or any ref/reflog with an active `.lock`
///   sibling (in-flight Git ref update).
/// - Only removes 0-byte loose ref files (a 0-byte loose ref can never encode
///   an OID or symbolic target; unlinking it restores `packed-refs` visibility
///   if present and unblocks `git gc`).
/// - For `logs/refs/**`, only removes 0-byte reflog files whose corresponding
///   ref does not exist in either `refs/` or `packed-refs`.
pub fn inspect_or_repair_corrupt_git_refs_in_common_dir(
    git_common_dir: &Path,
    apply: bool,
) -> CorruptGitRefsReport {
    let mut report = CorruptGitRefsReport {
        git_common_dir: git_common_dir.to_string_lossy().into_owned(),
        corrupt_refs: Vec::new(),
        repaired: 0,
        errors: 0,
    };
    let refs_dir = git_common_dir.join("refs");
    let logs_refs_dir = git_common_dir.join("logs/refs");
    let mut removed_rel_refs: HashSet<String> = HashSet::new();

    if refs_dir.is_dir() {
        let mut ref_files = Vec::new();
        walk_regular_files_no_symlinks(&refs_dir, &mut ref_files);
        for (file, len) in ref_files {
            if file
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".lock"))
            {
                continue;
            }
            if len != 0 || has_active_lock_file(&file) {
                continue;
            }
            let Ok(rel) = file.strip_prefix(&refs_dir) else {
                continue;
            };
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            let ref_name = format!("refs/{rel_posix}");
            let path_str = file.to_string_lossy().into_owned();
            if apply {
                let still_zero_regular = fs::symlink_metadata(&file)
                    .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == 0);
                if !still_zero_regular || has_active_lock_file(&file) {
                    continue;
                }
                match fs::remove_file(&file) {
                    Ok(()) => {
                        report.repaired += 1;
                        removed_rel_refs.insert(rel_posix.clone());
                        prune_empty_ref_ancestors(&file, &refs_dir);
                        // Also clean companion 0-byte reflog if present and unlocked.
                        let companion_log = logs_refs_dir.join(rel);
                        if !has_active_lock_file(&companion_log) {
                            if let Ok(log_meta) = fs::symlink_metadata(&companion_log) {
                                if log_meta.file_type().is_file()
                                    && log_meta.len() == 0
                                    && fs::remove_file(&companion_log).is_ok()
                                {
                                    prune_empty_ref_ancestors(&companion_log, &logs_refs_dir);
                                }
                            }
                        }
                        report.corrupt_refs.push(CorruptGitRef {
                            kind: "loose_ref".into(),
                            ref_name,
                            path: path_str,
                            size_bytes: 0,
                            action: "removed".into(),
                            error: None,
                        });
                    }
                    Err(err) => {
                        report.errors += 1;
                        report.corrupt_refs.push(CorruptGitRef {
                            kind: "loose_ref".into(),
                            ref_name,
                            path: path_str,
                            size_bytes: 0,
                            action: "remove_failed".into(),
                            error: Some(err.to_string()),
                        });
                    }
                }
            } else {
                report.corrupt_refs.push(CorruptGitRef {
                    kind: "loose_ref".into(),
                    ref_name,
                    path: path_str,
                    size_bytes: 0,
                    action: "would_remove".into(),
                    error: None,
                });
            }
        }
    }

    if logs_refs_dir.is_dir() {
        let mut packed_refs: Option<HashSet<String>> = None;
        let mut log_files = Vec::new();
        walk_regular_files_no_symlinks(&logs_refs_dir, &mut log_files);
        for (file, len) in log_files {
            if file
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".lock"))
            {
                continue;
            }
            if len != 0 || has_active_lock_file(&file) {
                continue;
            }
            let Ok(rel) = file.strip_prefix(&logs_refs_dir) else {
                continue;
            };
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            if removed_rel_refs.contains(&rel_posix) {
                continue;
            }
            let ref_name = format!("refs/{rel_posix}");
            let loose_exists = refs_dir.join(rel).exists();
            if loose_exists {
                continue;
            }
            let packed_names =
                packed_refs.get_or_insert_with(|| read_packed_ref_names(git_common_dir));
            if packed_names.contains(&ref_name) {
                continue;
            }
            let path_str = file.to_string_lossy().into_owned();
            if apply {
                let still_zero_regular = fs::symlink_metadata(&file)
                    .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == 0);
                if !still_zero_regular || has_active_lock_file(&file) {
                    continue;
                }
                match fs::remove_file(&file) {
                    Ok(()) => {
                        report.repaired += 1;
                        prune_empty_ref_ancestors(&file, &logs_refs_dir);
                        report.corrupt_refs.push(CorruptGitRef {
                            kind: "orphan_reflog".into(),
                            ref_name,
                            path: path_str,
                            size_bytes: 0,
                            action: "removed".into(),
                            error: None,
                        });
                    }
                    Err(err) => {
                        report.errors += 1;
                        report.corrupt_refs.push(CorruptGitRef {
                            kind: "orphan_reflog".into(),
                            ref_name,
                            path: path_str,
                            size_bytes: 0,
                            action: "remove_failed".into(),
                            error: Some(err.to_string()),
                        });
                    }
                }
            } else {
                report.corrupt_refs.push(CorruptGitRef {
                    kind: "orphan_reflog".into(),
                    ref_name,
                    path: path_str,
                    size_bytes: 0,
                    action: "would_remove".into(),
                    error: None,
                });
            }
        }
    }

    let pin_report = crate::git_landing_engine::queue::reconcile_merge_queue_pins_in_common_dir(
        git_common_dir,
        apply,
    );
    report.repaired += pin_report.repaired;
    report.errors += pin_report.errors;
    for pin in pin_report.entries {
        report.corrupt_refs.push(CorruptGitRef {
            kind: "merge_queue_orphan_pin".into(),
            ref_name: pin.ref_name,
            path: pin.path,
            size_bytes: pin.size_bytes,
            action: pin.action,
            error: pin.error,
        });
    }

    report
}

pub fn inspect_or_repair_corrupt_git_refs(
    checkout: &Path,
    apply: bool,
    env: Option<&HashMap<String, String>>,
) -> ProjectResult<CorruptGitRefsReport> {
    let (_main_checkout, git_common_dir, _entries) = resolve_repo_roots(checkout, env)?;
    Ok(inspect_or_repair_corrupt_git_refs_in_common_dir(
        &git_common_dir,
        apply,
    ))
}

#[derive(Debug, PartialEq, Eq)]
enum Classification {
    Protected(&'static str),
    MissingDirectory,
    MergedCleanSettled(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WorktreePathState {
    Missing,
    Unreadable,
    Canonical(PathBuf),
}

fn probe_worktree_path_state(path: &Path) -> WorktreePathState {
    if !path.exists() {
        return WorktreePathState::Missing;
    }
    match fs::canonicalize(path) {
        Ok(real) => WorktreePathState::Canonical(real),
        Err(_) => WorktreePathState::Unreadable,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PreCleanClassification {
    Protected(&'static str),
    MissingDirectory,
    NeedsCleanCheck(PathBuf),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExpectedWorktreeTarget<'a> {
    pub(crate) branch_ref: Option<&'a str>,
    pub(crate) detached_oid: Option<&'a str>,
}

impl ExpectedWorktreeTarget<'_> {
    fn matches(self, branch: Option<&str>, detached: bool, head: Option<&str>) -> bool {
        let branch_matches = self
            .branch_ref
            .is_some_and(|expected| branch == Some(expected));
        let detached_source_matches =
            detached && self.detached_oid.is_some_and(|src| head == Some(src));
        branch_matches || detached_source_matches
    }
}

pub(crate) struct PreRemovalContext<'a> {
    pub(crate) raw_path: &'a Path,
    pub(crate) wt_real: &'a Path,
    pub(crate) main_checkout: &'a Path,
    pub(crate) git_common_dir: &'a Path,
    pub(crate) required_root: Option<&'a Path>,
    pub(crate) also_accept_candidate_ref: bool,
    pub(crate) expected_target: Option<ExpectedWorktreeTarget<'a>>,
    pub(crate) env: Option<&'a HashMap<String, String>>,
}

struct VerifiedWorktreeState {
    branch: Option<String>,
}

pub(crate) enum LinkedWorktreeRemoval {
    Removed {
        reclaimed_target_bytes: u64,
        verified_branch: Option<String>,
    },
    Protected {
        reason: &'static str,
        reclaimed_target_bytes: u64,
    },
    Failed {
        reclaimed_target_bytes: u64,
        error: String,
        spawn_error: bool,
    },
}

fn recheck_worktree_metadata_and_activity<F>(
    ctx: &PreRemovalContext<'_>,
    caller_cwd: Option<&Path>,
    proc_cwds_provider: &mut F,
) -> Result<VerifiedWorktreeState, &'static str>
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
{
    let entry_meta = fs::symlink_metadata(ctx.raw_path).map_err(|_| "path_unreadable")?;
    if !entry_meta.file_type().is_dir() {
        return Err("path_unreadable");
    }
    let current_real = fs::canonicalize(ctx.raw_path).map_err(|_| "path_unreadable")?;
    if current_real == ctx.main_checkout {
        return Err("main_checkout");
    }
    if current_real != ctx.wt_real {
        return Err("path_unreadable");
    }
    if let Some(root_real) = ctx.required_root {
        if !current_real.starts_with(root_real) {
            return Err("path_unreadable");
        }
    }
    let git_dir = resolve_worktree_git_dir(&current_real, ctx.git_common_dir)?;
    if git_dir_is_locked(&git_dir)? {
        return Err("locked");
    }
    let fresh_caller_cwd = current_caller_cwd();
    let fresh_proc_cwds = proc_cwds_provider();
    if let Some(reason) = active_cwd_reason(
        caller_cwd,
        fresh_caller_cwd.as_deref(),
        fresh_proc_cwds.as_deref().map_err(|err| *err),
        ctx.raw_path,
        &current_real,
    ) {
        return Err(reason);
    }
    if current_real
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with(SPARE_PREFIX))
    {
        return Err("spare_pool_reserved");
    }
    if let Some(reason) =
        active_integration_lease_reason(ctx.git_common_dir, ctx.raw_path, Some(&current_real), None)
    {
        return Err(reason);
    }
    let current_head = resolve_worktree_head_oid(&current_real, ctx.env)?;
    if !head_is_merged(
        ctx.main_checkout,
        &current_head,
        None,
        ctx.also_accept_candidate_ref,
        ctx.env,
    )? {
        return Err("unmerged_commits");
    }
    let current_branch = resolve_worktree_symbolic_head(&current_real, ctx.env)?;
    if let Some(target) = ctx.expected_target {
        if !target.matches(
            current_branch.as_deref(),
            current_branch.is_none(),
            Some(&current_head),
        ) {
            return Err("target_head_changed");
        }
    }
    if git_dir_has_in_progress_operation(&git_dir)? {
        return Err("in_progress_git_operation");
    }
    Ok(VerifiedWorktreeState {
        branch: current_branch,
    })
}

fn verify_worktree_before_removal<F>(
    ctx: &PreRemovalContext<'_>,
    caller_cwd: Option<&Path>,
    proc_cwds_provider: &mut F,
) -> Result<VerifiedWorktreeState, &'static str>
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
{
    let _ = recheck_worktree_metadata_and_activity(ctx, caller_cwd, proc_cwds_provider)?;
    if !worktree_is_clean(ctx.wt_real, ctx.env)? {
        return Err("dirty_working_tree");
    }
    // Re-check fast metadata/activity once more after `git status` completes so
    // a process started, lock taken, lease acquired, or commit created while
    // `git status` ran on a slow filesystem is still caught before removal.
    recheck_worktree_metadata_and_activity(ctx, caller_cwd, proc_cwds_provider)
}

pub(crate) fn reclaim_verified_linked_worktree<F>(
    ctx: &PreRemovalContext<'_>,
    caller_cwd: Option<&Path>,
    proc_cwds_provider: &mut F,
) -> LinkedWorktreeRemoval
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
{
    let mut verified = match verify_worktree_before_removal(ctx, caller_cwd, proc_cwds_provider) {
        Ok(state) => state,
        Err(reason) => {
            return LinkedWorktreeRemoval::Protected {
                reason,
                reclaimed_target_bytes: 0,
            };
        }
    };
    // Immediately reclaim gitignored Cargo `target/` cache only after the fresh
    // pre-removal check succeeds.
    let had_target_dir = fs::symlink_metadata(ctx.wt_real.join("target"))
        .is_ok_and(|meta| meta.file_type().is_dir());
    let reclaimed_target_bytes = if had_target_dir {
        reclaim_worktree_target_cache(ctx.wt_real, ctx.env)
    } else {
        0
    };
    if had_target_dir {
        // Removing a large `target/` tree can take seconds; re-verify metadata
        // and active processes before invoking `git worktree remove`.
        match recheck_worktree_metadata_and_activity(ctx, caller_cwd, proc_cwds_provider) {
            Ok(state) => verified = state,
            Err(reason) => {
                return LinkedWorktreeRemoval::Protected {
                    reason,
                    reclaimed_target_bytes,
                };
            }
        }
    }
    let wt_arg = ctx.raw_path.to_string_lossy().into_owned();
    match run_git(
        ctx.main_checkout,
        &["worktree", "remove", "--", &wt_arg],
        ctx.env,
    ) {
        Ok(out) if out.status.success() => LinkedWorktreeRemoval::Removed {
            reclaimed_target_bytes,
            verified_branch: verified.branch,
        },
        Ok(out) => LinkedWorktreeRemoval::Failed {
            reclaimed_target_bytes,
            error: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            spawn_error: false,
        },
        Err(error) => LinkedWorktreeRemoval::Failed {
            reclaimed_target_bytes,
            error,
            spawn_error: true,
        },
    }
}

fn classify_linked_worktree_before_clean(
    entry: &WorktreeEntry,
    path_state: &WorktreePathState,
    main_checkout: &Path,
    git_common_dir: &Path,
    caller_cwd: Option<&Path>,
    proc_cwds: Result<&[PathBuf], &'static str>,
    unmerged_batch: Option<&HashSet<String>>,
    also_accept_candidate_ref: bool,
    env: Option<&HashMap<String, String>>,
    assignment_states: &HashMap<String, WorkerAssignmentState>,
    integration_meta_names: Option<&IntegrationMetaListing>,
) -> PreCleanClassification {
    if entry.bare {
        return PreCleanClassification::Protected("main_checkout");
    }
    if entry.locked {
        return PreCleanClassification::Protected("locked");
    }
    if let Some(reason) = active_assignment_reason(entry, assignment_states) {
        return PreCleanClassification::Protected(reason);
    }
    if entry.prunable || matches!(path_state, WorktreePathState::Missing) {
        if let Some(reason) = active_integration_lease_reason(
            git_common_dir,
            &entry.path,
            None,
            integration_meta_names,
        ) {
            return PreCleanClassification::Protected(reason);
        }
        return PreCleanClassification::MissingDirectory;
    }
    let wt_real = match path_state {
        WorktreePathState::Canonical(real) => real,
        WorktreePathState::Unreadable => {
            return PreCleanClassification::Protected("path_unreadable")
        }
        WorktreePathState::Missing => return PreCleanClassification::MissingDirectory,
    };
    if wt_real.as_path() == main_checkout {
        return PreCleanClassification::Protected("main_checkout");
    }
    if let Some(reason) =
        active_cwd_reason(caller_cwd, None, proc_cwds, &entry.path, wt_real.as_path())
    {
        return PreCleanClassification::Protected(reason);
    }
    if wt_real
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with(SPARE_PREFIX))
    {
        return PreCleanClassification::Protected("spare_pool_reserved");
    }
    if let Some(reason) = active_integration_lease_reason(
        git_common_dir,
        &entry.path,
        Some(wt_real.as_path()),
        integration_meta_names,
    ) {
        return PreCleanClassification::Protected(reason);
    }
    let Some(head) = entry.head.as_deref().filter(|h| is_valid_oid(h)) else {
        return PreCleanClassification::Protected("missing_head");
    };
    // Check ancestry before expensive `git status` when batch ancestry already
    // proves the worktree has unmerged commits.
    match head_is_merged(
        main_checkout,
        head,
        unmerged_batch,
        also_accept_candidate_ref,
        env,
    ) {
        Ok(true) => {}
        Ok(false) => return PreCleanClassification::Protected("unmerged_commits"),
        Err(reason) => return PreCleanClassification::Protected(reason),
    }
    let git_dir = match resolve_worktree_git_dir(wt_real.as_path(), git_common_dir) {
        Ok(dir) => dir,
        Err(reason) => return PreCleanClassification::Protected(reason),
    };
    match git_dir_is_locked(&git_dir) {
        Ok(true) => return PreCleanClassification::Protected("locked"),
        Ok(false) => {}
        Err(reason) => return PreCleanClassification::Protected(reason),
    }
    match git_dir_has_in_progress_operation(&git_dir) {
        Ok(true) => return PreCleanClassification::Protected("in_progress_git_operation"),
        Ok(false) => {}
        Err(reason) => return PreCleanClassification::Protected(reason),
    }
    PreCleanClassification::NeedsCleanCheck(wt_real.clone())
}

fn classify_linked_worktree(
    entry: &WorktreeEntry,
    path_state: &WorktreePathState,
    main_checkout: &Path,
    git_common_dir: &Path,
    caller_cwd: Option<&Path>,
    proc_cwds: Result<&[PathBuf], &'static str>,
    unmerged_batch: Option<&HashSet<String>>,
    also_accept_candidate_ref: bool,
    env: Option<&HashMap<String, String>>,
    assignment_states: &HashMap<String, WorkerAssignmentState>,
    integration_meta_names: Option<&IntegrationMetaListing>,
) -> Classification {
    match classify_linked_worktree_before_clean(
        entry,
        path_state,
        main_checkout,
        git_common_dir,
        caller_cwd,
        proc_cwds,
        unmerged_batch,
        also_accept_candidate_ref,
        env,
        assignment_states,
        integration_meta_names,
    ) {
        PreCleanClassification::Protected(reason) => Classification::Protected(reason),
        PreCleanClassification::MissingDirectory => Classification::MissingDirectory,
        PreCleanClassification::NeedsCleanCheck(wt_real) => {
            match worktree_is_clean(&wt_real, env) {
                Ok(true) => Classification::MergedCleanSettled(wt_real),
                Ok(false) => Classification::Protected("dirty_working_tree"),
                Err(reason) => Classification::Protected(reason),
            }
        }
    }
}

/// Inspect (and when `options.apply` is true, safely remove) settled or
/// disappeared Git worktrees while strictly preserving every active, dirty,
/// unmerged, locked, leased, or spare worktree.
pub fn prune_worktrees(
    checkout: &Path,
    options: PruneWorktreesOptions,
    env: Option<&HashMap<String, String>>,
) -> ProjectResult<PruneWorktreesReport> {
    prune_worktrees_with_hooks(checkout, options, env, live_process_cwds, |_| {})
}

fn prune_worktrees_with_hooks<F, H>(
    checkout: &Path,
    options: PruneWorktreesOptions,
    env: Option<&HashMap<String, String>>,
    mut proc_cwds_provider: F,
    mut on_before_recheck: H,
) -> ProjectResult<PruneWorktreesReport>
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
    H: FnMut(&Path),
{
    let (main_checkout, git_common_dir, entries) = resolve_repo_roots(checkout, env)?;
    let caller_cwd = current_caller_cwd();
    let proc_cwds = proc_cwds_provider();
    let managed_roots = managed_worktree_roots(&main_checkout, env);

    let path_states: Vec<WorktreePathState> = entries
        .iter()
        .map(|entry| probe_worktree_path_state(&entry.path))
        .collect();
    let integration_meta_names = read_integration_meta_names(&git_common_dir);
    let linked_heads: Vec<&str> = entries
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(idx, entry)| {
            !entry.locked
                && !entry.prunable
                && path_states
                    .get(*idx)
                    .is_some_and(|state| matches!(state, WorktreePathState::Canonical(_)))
        })
        .filter_map(|(_, entry)| entry.head.as_deref())
        .filter(|oid| is_valid_oid(oid))
        .collect();
    let unmerged_batch = batch_unmerged_commits(&main_checkout, &linked_heads, env);

    let mut report = PruneWorktreesReport {
        mode: if options.apply { "apply" } else { "dry-run" }.to_owned(),
        main_checkout: main_checkout.to_string_lossy().into_owned(),
        git_common_dir: git_common_dir.to_string_lossy().into_owned(),
        scanned: entries.len(),
        reclaimable: 0,
        removed: 0,
        pruned_metadata: 0,
        protected: 0,
        reclaimed_target_bytes: 0,
        corrupt_refs_found: 0,
        repaired_corrupt_refs: 0,
        errors: 0,
        entries: Vec::with_capacity(entries.len()),
        corrupt_refs: Vec::new(),
    };

    let mut need_metadata_prune = false;
    let assignment_states =
        probe_worker_assignments(&main_checkout, env, entries.get(1..).unwrap_or(&[]));
    let mut pre_classifications: Vec<Option<PreCleanClassification>> =
        Vec::with_capacity(entries.len());
    let mut clean_candidates: Vec<(usize, PathBuf)> = Vec::new();
    for (idx, (entry, state)) in entries.iter().zip(path_states.iter()).enumerate() {
        if idx == 0 {
            pre_classifications.push(None);
            continue;
        }
        let classification = classify_linked_worktree_before_clean(
            entry,
            state,
            &main_checkout,
            &git_common_dir,
            caller_cwd.as_deref(),
            proc_cwds.as_deref().map_err(|err| *err),
            unmerged_batch.as_ref(),
            false,
            env,
            &assignment_states,
            Some(&integration_meta_names),
        );
        if let PreCleanClassification::NeedsCleanCheck(wt_real) = &classification {
            clean_candidates.push((idx, wt_real.clone()));
        }
        pre_classifications.push(Some(classification));
    }
    let entry_count = entries.len();
    let clean_results: Vec<Option<Result<bool, &'static str>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = clean_candidates
            .iter()
            .map(|(idx, wt_real)| {
                let idx = *idx;
                let wt_real = wt_real.as_path();
                let handle = scope.spawn(move || worktree_is_clean(wt_real, env));
                (idx, handle)
            })
            .collect();
        let mut results: Vec<Option<Result<bool, &'static str>>> =
            (0..entry_count).map(|_| None).collect();
        for (idx, handle) in handles {
            let result = match handle.join() {
                Ok(result) => result,
                Err(_) => Err("status_probe_failed"),
            };
            if let Some(slot) = results.get_mut(idx) {
                *slot = Some(result);
            }
        }
        results
    });

    for (idx, entry) in entries.iter().enumerate() {
        let path_str = entry.path.to_string_lossy().into_owned();
        if idx == 0 {
            report.protected += 1;
            report.entries.push(PruneWorktreeDecision {
                path: path_str,
                branch: entry.branch.clone(),
                head: entry.head.clone(),
                status: "protected".into(),
                reason: "main_checkout".into(),
                action: "keep".into(),
                error: None,
            });
            continue;
        }

        let decision = match pre_classifications
            .get(idx)
            .and_then(|value| value.as_ref())
        {
            Some(PreCleanClassification::Protected(reason)) => Classification::Protected(reason),
            Some(PreCleanClassification::MissingDirectory) => Classification::MissingDirectory,
            Some(PreCleanClassification::NeedsCleanCheck(wt_real)) => {
                match clean_results.get(idx).copied().flatten() {
                    Some(Ok(true)) => Classification::MergedCleanSettled(wt_real.clone()),
                    Some(Ok(false)) => Classification::Protected("dirty_working_tree"),
                    Some(Err(reason)) => Classification::Protected(reason),
                    None => Classification::Protected("status_probe_failed"),
                }
            }
            None => Classification::Protected("path_unreadable"),
        };

        match decision {
            Classification::Protected(reason) => {
                report.protected += 1;
                report.entries.push(PruneWorktreeDecision {
                    path: path_str,
                    branch: entry.branch.clone(),
                    head: entry.head.clone(),
                    status: "protected".into(),
                    reason: reason.into(),
                    action: "keep".into(),
                    error: None,
                });
            }
            Classification::MissingDirectory => {
                report.reclaimable += 1;
                if options.apply {
                    need_metadata_prune = true;
                    report.pruned_metadata += 1;
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "pruned".into(),
                        reason: "missing_directory".into(),
                        action: "prune_metadata".into(),
                        error: None,
                    });
                } else {
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "reclaimable".into(),
                        reason: "missing_directory".into(),
                        action: "would_prune_metadata".into(),
                        error: None,
                    });
                }
            }
            Classification::MergedCleanSettled(wt_real) => {
                report.reclaimable += 1;
                if !options.apply {
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "reclaimable".into(),
                        reason: "merged_clean_settled".into(),
                        action: "would_remove".into(),
                        error: None,
                    });
                    continue;
                }
                // Re-read the authoritative assignment record immediately before
                // mutation so a worktree whose assignment became active after the
                // initial classification is never reclaimed.
                let fresh_states =
                    probe_worker_assignments(&main_checkout, env, std::slice::from_ref(entry));
                if let Some(reason) = active_assignment_reason(entry, &fresh_states) {
                    report.reclaimable = report.reclaimable.saturating_sub(1);
                    report.protected += 1;
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "protected".into(),
                        reason: reason.into(),
                        action: "keep".into(),
                        error: None,
                    });
                    continue;
                }
                on_before_recheck(&wt_real);
                // TOCTOU re-check immediately prior to target/ and worktree removal (never --force).
                let ctx = PreRemovalContext {
                    raw_path: &entry.path,
                    wt_real: &wt_real,
                    main_checkout: &main_checkout,
                    git_common_dir: &git_common_dir,
                    required_root: None,
                    also_accept_candidate_ref: false,
                    expected_target: None,
                    env,
                };
                match reclaim_verified_linked_worktree(
                    &ctx,
                    caller_cwd.as_deref(),
                    &mut proc_cwds_provider,
                ) {
                    LinkedWorktreeRemoval::Protected {
                        reason,
                        reclaimed_target_bytes,
                    } => {
                        report.reclaimed_target_bytes = report
                            .reclaimed_target_bytes
                            .saturating_add(reclaimed_target_bytes);
                        report.protected += 1;
                        report.reclaimable = report.reclaimable.saturating_sub(1);
                        report.entries.push(PruneWorktreeDecision {
                            path: path_str,
                            branch: entry.branch.clone(),
                            head: entry.head.clone(),
                            status: "protected".into(),
                            reason: reason.into(),
                            action: "keep".into(),
                            error: None,
                        });
                    }
                    LinkedWorktreeRemoval::Removed {
                        reclaimed_target_bytes,
                        verified_branch,
                    } => {
                        report.reclaimed_target_bytes = report
                            .reclaimed_target_bytes
                            .saturating_add(reclaimed_target_bytes);
                        report.removed += 1;
                        if let Some((_, root_real)) = managed_roots
                            .iter()
                            .find(|(_, root_real)| wt_real.starts_with(root_real))
                        {
                            prune_empty_ancestors_within(&wt_real, root_real);
                        }
                        let _ = delete_merged_worker_branch(
                            &main_checkout,
                            verified_branch.as_deref(),
                            env,
                        );
                        report.entries.push(PruneWorktreeDecision {
                            path: path_str,
                            branch: entry.branch.clone(),
                            head: entry.head.clone(),
                            status: "removed".into(),
                            reason: "merged_clean_settled".into(),
                            action: "removed".into(),
                            error: None,
                        });
                    }
                    LinkedWorktreeRemoval::Failed {
                        reclaimed_target_bytes,
                        error,
                        ..
                    } => {
                        report.reclaimed_target_bytes = report
                            .reclaimed_target_bytes
                            .saturating_add(reclaimed_target_bytes);
                        report.errors += 1;
                        report.entries.push(PruneWorktreeDecision {
                            path: path_str,
                            branch: entry.branch.clone(),
                            head: entry.head.clone(),
                            status: "error".into(),
                            reason: "merged_clean_settled".into(),
                            action: "remove_failed".into(),
                            error: Some(error),
                        });
                    }
                }
            }
        }
    }

    if options.apply && (need_metadata_prune || report.removed > 0) {
        let prune_out = run_git(&main_checkout, &["worktree", "prune", "--expire=now"], env);
        if let Ok(out) = prune_out {
            if !out.status.success() && need_metadata_prune {
                report.errors += 1;
            }
        } else if need_metadata_prune {
            report.errors += 1;
        }
    }

    sweep_orphaned_removing_dirs(
        &managed_roots,
        &git_common_dir,
        &entries,
        caller_cwd.as_deref(),
        &mut proc_cwds_provider,
        options.apply,
        &mut report,
    );

    let ref_report =
        inspect_or_repair_corrupt_git_refs_in_common_dir(&git_common_dir, options.apply);
    report.corrupt_refs_found = ref_report.corrupt_refs.len();
    report.repaired_corrupt_refs = ref_report.repaired;
    report.errors += ref_report.errors;
    report.corrupt_refs = ref_report.corrupt_refs;

    Ok(report)
}

/// Best-effort evict-only hygiene run after a branch or checkpoint lands into
/// `main_checkout`.
///
/// Only touches linked worktrees inside managed `integration/worktrees/` and
/// `worktrees/` roots derived from `TOFU_DATA_DIR` (when set) and
/// `<main_checkout>/data/`:
/// - Prunes metadata for disappeared managed worktree directories.
/// - Cleanly removes any unlocked, clean, unleased, inactive managed worktree
///   that directly settled via this landing (its checked-out branch is
///   `refs/heads/<branch>`, or it is detached at the exact landed `source`
///   commit distinct from `previous_head`), and safely deletes merged
///   `worker/asgn-*` branches via `git branch -d`.
pub fn reclaim_settled_integration_worktrees_on_land(
    main_checkout: &Path,
    branch: Option<&str>,
    landed_source: Option<&str>,
    previous_head: Option<&str>,
    env: &HashMap<String, String>,
) -> usize {
    reclaim_settled_integration_worktrees_on_land_with_hooks(
        main_checkout,
        branch,
        landed_source,
        previous_head,
        env,
        live_process_cwds,
        |_| {},
    )
}

fn reclaim_settled_integration_worktrees_on_land_with_hooks<F, H>(
    main_checkout: &Path,
    branch: Option<&str>,
    landed_source: Option<&str>,
    previous_head: Option<&str>,
    env: &HashMap<String, String>,
    mut proc_cwds_provider: F,
    mut on_before_recheck: H,
) -> usize
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
    H: FnMut(&Path),
{
    let managed_roots = managed_worktree_roots(main_checkout, Some(env));
    if managed_roots.is_empty() {
        return 0;
    }
    let Ok((repo_main, git_common_dir, entries)) = resolve_repo_roots(main_checkout, Some(env))
    else {
        return 0;
    };
    let caller_cwd = current_caller_cwd();
    let proc_cwds = proc_cwds_provider();
    let expected_branch_ref = branch.filter(|b| !b.is_empty()).map(|b| {
        if b.starts_with("refs/") {
            b.to_owned()
        } else {
            format!("refs/heads/{b}")
        }
    });
    let distinct_source = landed_source
        .filter(|src| is_valid_oid(src) && previous_head.is_none_or(|prev| prev != *src));
    let expected_target = ExpectedWorktreeTarget {
        branch_ref: expected_branch_ref.as_deref(),
        detached_oid: distinct_source,
    };
    let assignment_states =
        probe_worker_assignments(&repo_main, Some(env), entries.get(1..).unwrap_or(&[]));

    let mut reclaimed = 0usize;
    let mut need_prune = false;

    for entry in entries.iter().skip(1) {
        let path_state = probe_worktree_path_state(&entry.path);
        let entry_path_for_prefix = match &path_state {
            WorktreePathState::Canonical(real) => real.clone(),
            WorktreePathState::Missing | WorktreePathState::Unreadable => entry.path.clone(),
        };
        let Some((_, matched_root_real)) = managed_roots.iter().find(|(raw, real)| {
            entry_path_for_prefix.starts_with(real) || entry.path.starts_with(raw)
        }) else {
            continue;
        };
        if entry.prunable || matches!(path_state, WorktreePathState::Missing) {
            if !entry.locked
                && active_integration_lease_reason(&git_common_dir, &entry.path, None, None)
                    .is_none()
            {
                need_prune = true;
            }
            continue;
        }
        if !expected_target.matches(
            entry.branch.as_deref(),
            entry.detached,
            entry.head.as_deref(),
        ) {
            continue;
        }
        let Classification::MergedCleanSettled(wt_real) = classify_linked_worktree(
            entry,
            &path_state,
            &repo_main,
            &git_common_dir,
            caller_cwd.as_deref(),
            proc_cwds.as_deref().map_err(|err| *err),
            None,
            false,
            Some(env),
            &assignment_states,
            None,
        ) else {
            continue;
        };
        if !wt_real.starts_with(matched_root_real) {
            continue;
        }
        on_before_recheck(&wt_real);
        let ctx = PreRemovalContext {
            raw_path: &entry.path,
            wt_real: &wt_real,
            main_checkout: &repo_main,
            git_common_dir: &git_common_dir,
            required_root: Some(matched_root_real),
            also_accept_candidate_ref: false,
            expected_target: Some(expected_target),
            env: Some(env),
        };
        if let LinkedWorktreeRemoval::Removed {
            verified_branch, ..
        } =
            reclaim_verified_linked_worktree(&ctx, caller_cwd.as_deref(), &mut proc_cwds_provider)
        {
            reclaimed += 1;
            need_prune = true;
            prune_empty_ancestors_within(&wt_real, matched_root_real);
            let _ = delete_merged_worker_branch(&repo_main, verified_branch.as_deref(), Some(env));
        }
    }

    if need_prune {
        let _ = run_git(
            &repo_main,
            &["worktree", "prune", "--expire=now"],
            Some(env),
        );
    }
    reclaimed
}

/// Safely reclaim a specific managed integration worktree under `managed_root`
/// (e.g. `data/integration/worktrees/`) after it has been explicitly discarded
/// or cancelled.
///
/// Enforces all fail-closed safety guards: never touches paths outside
/// `managed_root`, never deletes dirty, unmerged (beyond `HEAD` and
/// `refs/tofu/candidate`), locked, leased, or in-use worktrees.
pub fn reclaim_managed_integration_worktree(
    project: &Path,
    managed_root: &Path,
    workspace_path: &Path,
) -> ProjectResult<bool> {
    reclaim_managed_integration_worktree_with_hooks(
        project,
        managed_root,
        workspace_path,
        live_process_cwds,
        |_| {},
    )
}

fn reclaim_managed_integration_worktree_with_hooks<F, H>(
    project: &Path,
    managed_root: &Path,
    workspace_path: &Path,
    mut proc_cwds_provider: F,
    mut on_before_recheck: H,
) -> ProjectResult<bool>
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
    H: FnMut(&Path),
{
    let managed_root_real = canonicalize_lossy(managed_root);
    let (repo_main, git_common_dir, entries) = resolve_repo_roots(project, None)?;
    let target_canon = if workspace_path.exists() {
        canonicalize_lossy(workspace_path)
    } else {
        workspace_path.to_path_buf()
    };
    if !target_canon.starts_with(&managed_root_real) && !workspace_path.starts_with(managed_root) {
        return Ok(false);
    }
    let found = entries.iter().skip(1).find_map(|entry| {
        let path_state = probe_worktree_path_state(&entry.path);
        let matches_target = entry.path == workspace_path
            || matches!(&path_state, WorktreePathState::Canonical(real) if real == &target_canon);
        matches_target.then_some((entry, path_state))
    });
    let Some((entry, path_state)) = found else {
        if !workspace_path.exists() {
            let _ = run_git(&repo_main, &["worktree", "prune", "--expire=now"], None);
        }
        return Ok(false);
    };

    let caller_cwd = current_caller_cwd();
    let proc_cwds = proc_cwds_provider();
    let assignment_states = probe_worker_assignments(&repo_main, None, std::slice::from_ref(entry));
    match classify_linked_worktree(
        entry,
        &path_state,
        &repo_main,
        &git_common_dir,
        caller_cwd.as_deref(),
        proc_cwds.as_deref().map_err(|err| *err),
        None,
        true,
        None,
        &assignment_states,
        None,
    ) {
        Classification::MissingDirectory => {
            let _ = run_git(&repo_main, &["worktree", "prune", "--expire=now"], None);
            prune_empty_ancestors_within(workspace_path, &managed_root_real);
            Ok(true)
        }
        Classification::MergedCleanSettled(wt_real) => {
            if !wt_real.starts_with(&managed_root_real) {
                return Ok(false);
            }
            on_before_recheck(&wt_real);
            let ctx = PreRemovalContext {
                raw_path: &entry.path,
                wt_real: &wt_real,
                main_checkout: &repo_main,
                git_common_dir: &git_common_dir,
                required_root: Some(&managed_root_real),
                also_accept_candidate_ref: true,
                expected_target: None,
                env: None,
            };
            match reclaim_verified_linked_worktree(
                &ctx,
                caller_cwd.as_deref(),
                &mut proc_cwds_provider,
            ) {
                LinkedWorktreeRemoval::Removed { .. } => {
                    let _ = run_git(&repo_main, &["worktree", "prune", "--expire=now"], None);
                    prune_empty_ancestors_within(&wt_real, &managed_root_real);
                    Ok(true)
                }
                LinkedWorktreeRemoval::Protected { .. }
                | LinkedWorktreeRemoval::Failed {
                    spawn_error: false, ..
                } => Ok(false),
                LinkedWorktreeRemoval::Failed {
                    spawn_error: true,
                    error,
                    ..
                } => Err(ProjectError::runtime(error)),
            }
        }
        Classification::Protected(_) => Ok(false),
    }
}

pub fn format_prune_report_human(report: &PruneWorktreesReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "Worktree prune ({}) — repo: {}",
        report.mode, report.main_checkout
    ));
    lines.push(format!(
        "  scanned={} reclaimable={} removed={} pruned_metadata={} protected={} reclaimed_target_bytes={} corrupt_refs={} repaired_corrupt_refs={} errors={}",
        report.scanned,
        report.reclaimable,
        report.removed,
        report.pruned_metadata,
        report.protected,
        report.reclaimed_target_bytes,
        report.corrupt_refs_found,
        report.repaired_corrupt_refs,
        report.errors
    ));
    for entry in &report.entries {
        if entry.reason == "main_checkout" {
            continue;
        }
        let branch = entry.branch.as_deref().unwrap_or("(detached)");
        if let Some(err) = &entry.error {
            lines.push(format!(
                "  [{:<11}] {} ({}) — {} [{}]: {}",
                entry.status, entry.path, branch, entry.reason, entry.action, err
            ));
        } else {
            lines.push(format!(
                "  [{:<11}] {} ({}) — {} [{}]",
                entry.status, entry.path, branch, entry.reason, entry.action
            ));
        }
    }
    for cref in &report.corrupt_refs {
        if let Some(err) = &cref.error {
            lines.push(format!(
                "  [corrupt_ref] {} ({}) [{}]: {}",
                cref.ref_name, cref.kind, cref.action, err
            ));
        } else {
            lines.push(format!(
                "  [corrupt_ref] {} ({}) [{}]",
                cref.ref_name, cref.kind, cref.action
            ));
        }
    }
    lines.join("\n")
}

pub fn report_to_json(report: &PruneWorktreesReport) -> Value {
    json!(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_landing_engine::publication::land;
    use crate::git_lanes_engine::create_integration_writer;
    use crate::tempdir_guard::TempDirGuard;

    fn git(root: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=Prune Test",
                "-c",
                "user.email=prune@test.local",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn init_repo() -> TempDirGuard {
        let dir = TempDirGuard::new("tofu-worktree-prune-").unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("README.md"), "base\n").unwrap();
        git(root, &["add", "README.md"]);
        git(root, &["commit", "-m", "initial"]);
        dir
    }

    /// Publish a loopback connection file whose storage peer answers every
    /// `record.get` with a settled worker-assignment record.
    fn write_settled_storage_connection(path: &Path) {
        use std::net::{TcpListener, TcpStream};

        use tofu_contracts::storage_protocol::{read_frame, write_frame, Message, Response};

        fn response(
            request: &tofu_contracts::storage_protocol::Request,
            payload: Vec<u8>,
        ) -> Message {
            Message::Response(Response {
                correlation_id: request.correlation_id,
                schema_id: request.schema_id,
                payload,
                status: 0,
                error_code: None,
                error_message: None,
                retryable: false,
            })
        }

        fn serve(stream: TcpStream) {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
                return;
            };
            let ack = Message::Response(Response {
                correlation_id: hello.correlation_id,
                schema_id: hello.schema_ids[0],
                payload: Vec::new(),
                status: 0,
                error_code: None,
                error_message: None,
                retryable: false,
            });
            if write_frame(&mut writer, &ack).is_err() {
                return;
            }
            while let Ok(Message::Request(request)) = read_frame(&mut reader) {
                let payload = serde_json::to_vec(&json!({
                    "value": {
                        "status": "completed",
                        "attempt_id": "att-settled",
                        "settled_attempt_id": "att-settled"
                    }
                }))
                .unwrap();
                if write_frame(&mut writer, &response(&request, payload)).is_err() {
                    return;
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || serve(stream));
            }
        });
        fs::write(
            path,
            serde_json::to_vec(&json!({
                "host": "127.0.0.1",
                "port": port,
                "owner_user_id": 1,
                "token": "0123456789abcdef0123456789abcdef"
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn run_fs_probe_without_blocking<T, F>(label: &str, fifo: &Path, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(value) => value,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(fifo);
                panic!("{label} blocked on FIFO {}", fifo.display());
            }
        }
    }

    #[test]
    fn prune_worktrees_dry_run_and_apply_preserve_dirty_unmerged_locked_and_leased_worktrees() {
        let repo = init_repo();
        let root = repo.path();
        let base_head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-worktree-prune-linked-").unwrap();

        // 1. Merged & clean worktree -> MUST be reclaimed.
        let merged_clean = wts.path().join("merged-clean");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "settled-topic",
                merged_clean.to_str().unwrap(),
                &base_head,
            ],
        );

        // 2. Missing directory worktree -> MUST be pruned from metadata.
        let missing_dir = wts.path().join("missing-dir");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                missing_dir.to_str().unwrap(),
                &base_head,
            ],
        );
        fs::remove_dir_all(&missing_dir).unwrap();

        // 3. Dirty (untracked file) merged worktree -> MUST be protected.
        let dirty_untracked = wts.path().join("dirty-untracked");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                dirty_untracked.to_str().unwrap(),
                &base_head,
            ],
        );
        fs::write(dirty_untracked.join("wip.txt"), "do not delete\n").unwrap();

        // 4. Dirty (modified tracked file) merged worktree -> MUST be protected.
        let dirty_modified = wts.path().join("dirty-modified");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                dirty_modified.to_str().unwrap(),
                &base_head,
            ],
        );
        fs::write(dirty_modified.join("README.md"), "modified\n").unwrap();

        // 5. Unmerged commit worktree -> MUST be protected.
        let unmerged_wt = wts.path().join("unmerged-wt");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "unmerged-feature",
                unmerged_wt.to_str().unwrap(),
                &base_head,
            ],
        );
        fs::write(unmerged_wt.join("feature.txt"), "unmerged work\n").unwrap();
        git(&unmerged_wt, &["add", "feature.txt"]);
        git(&unmerged_wt, &["commit", "-m", "unmerged commit"]);

        // 6. Locked merged clean worktree -> MUST be protected.
        let locked_wt = wts.path().join("locked-wt");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                locked_wt.to_str().unwrap(),
                &base_head,
            ],
        );
        git(root, &["worktree", "lock", locked_wt.to_str().unwrap()]);

        // 7. Active integration writer (unconfirmed intent + held exclusive lease) -> MUST be protected.
        let managed_root = root.join("data/integration/worktrees");
        let active_writer =
            create_integration_writer(root, &managed_root, 1, "active-lease-worker").unwrap();
        let active_writer_path = active_writer.checkout.clone();

        // Dry-run must report exact classifications without mutating anything.
        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        assert_eq!(dry.mode, "dry-run");
        assert_eq!(dry.reclaimable, 2, "{dry:?}");
        assert_eq!(dry.removed, 0);
        assert_eq!(dry.pruned_metadata, 0);
        assert!(merged_clean.exists(), "dry-run must not delete directories");

        let reason_for = |report: &PruneWorktreesReport, target: &Path| -> String {
            let target_s = target.to_string_lossy();
            let target_canon = canonicalize_lossy(target).to_string_lossy().into_owned();
            report
                .entries
                .iter()
                .find(|e| e.path == target_s || e.path == target_canon)
                .map(|e| format!("{}:{}", e.status, e.reason))
                .unwrap_or_else(|| format!("missing entry for {}", target.display()))
        };
        assert_eq!(
            reason_for(&dry, &merged_clean),
            "reclaimable:merged_clean_settled"
        );
        assert_eq!(
            reason_for(&dry, &missing_dir),
            "reclaimable:missing_directory"
        );
        assert_eq!(
            reason_for(&dry, &dirty_untracked),
            "protected:dirty_working_tree"
        );
        assert_eq!(
            reason_for(&dry, &dirty_modified),
            "protected:dirty_working_tree"
        );
        assert_eq!(reason_for(&dry, &unmerged_wt), "protected:unmerged_commits");
        assert_eq!(reason_for(&dry, &locked_wt), "protected:locked");
        assert_eq!(
            reason_for(&dry, &active_writer_path),
            "protected:active_integration_intent"
        );

        // Apply must remove ONLY merged_clean and prune missing_dir metadata.
        let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(applied.mode, "apply");
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(applied.removed, 1, "{applied:?}");
        assert_eq!(applied.pruned_metadata, 1, "{applied:?}");

        assert!(
            !merged_clean.exists(),
            "merged clean worktree must be removed"
        );
        assert!(dirty_untracked.join("wip.txt").is_file());
        assert_eq!(
            fs::read_to_string(dirty_modified.join("README.md")).unwrap(),
            "modified\n"
        );
        assert!(unmerged_wt.join("feature.txt").is_file());
        assert!(locked_wt.exists());
        assert!(active_writer_path.exists());

        let inventory = git(root, &["worktree", "list", "--porcelain"]);
        assert!(!inventory.contains(merged_clean.to_str().unwrap()));
        assert!(!inventory.contains(missing_dir.to_str().unwrap()));
        assert!(inventory.contains(dirty_untracked.to_str().unwrap()));
        assert!(inventory.contains(dirty_modified.to_str().unwrap()));
        assert!(inventory.contains(unmerged_wt.to_str().unwrap()));
        assert!(inventory.contains(locked_wt.to_str().unwrap()));
        assert!(inventory.contains(active_writer_path.to_str().unwrap()));

        drop(active_writer);
    }

    #[test]
    fn landing_and_discard_reclaim_settled_integration_worktrees_without_touching_active_siblings()
    {
        let repo = init_repo();
        let root = repo.path();
        let managed_root = root.join("data/integration/worktrees");

        // Create two managed integration worktrees.
        let settled_writer =
            create_integration_writer(root, &managed_root, 1, "settled-task").unwrap();
        let settled_path = settled_writer.checkout.clone();
        settled_writer.confirm().unwrap();

        let sibling_writer =
            create_integration_writer(root, &managed_root, 1, "fresh-sibling").unwrap();
        let sibling_path = sibling_writer.checkout.clone();
        sibling_writer.confirm().unwrap();

        // Commit work on a branch inside settled_path, then land it into main.
        git(&settled_path, &["switch", "-c", "worker-settled-branch"]);
        fs::write(settled_path.join("shipped.txt"), "landed!\n").unwrap();
        git(&settled_path, &["add", "shipped.txt"]);
        git(&settled_path, &["commit", "-m", "worker deliverable"]);

        let env: HashMap<String, String> = std::env::vars().collect();
        let receipt = land(root, "worker-settled-branch", &env).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");

        // Settled worktree under data/integration/worktrees/ was automatically reclaimed!
        assert!(
            !settled_path.exists(),
            "landed managed integration worktree should be reclaimed"
        );
        // Fresh clean sibling sitting at previous HEAD was NOT touched!
        assert!(
            sibling_path.exists(),
            "unrelated fresh sibling integration worktree must be preserved"
        );

        // Discarding sibling_path reclaims it safely when clean & merged.
        assert!(reclaim_managed_integration_worktree(root, &managed_root, &sibling_path).unwrap());
        assert!(!sibling_path.exists());

        // Discarding a dirty managed integration worktree refuses to delete uncommitted edits.
        let dirty_writer =
            create_integration_writer(root, &managed_root, 1, "dirty-discard").unwrap();
        let dirty_path = dirty_writer.checkout.clone();
        dirty_writer.confirm().unwrap();
        fs::write(dirty_path.join("unsaved.txt"), "keep me\n").unwrap();
        assert!(!reclaim_managed_integration_worktree(root, &managed_root, &dirty_path).unwrap());
        assert!(dirty_path.join("unsaved.txt").is_file());
    }

    #[test]
    fn corrupt_zero_byte_refs_and_subworktree_target_cache_are_detected_and_repaired_safely() {
        let repo = init_repo();
        let root = repo.path();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        git(root, &["add", ".gitignore"]);
        git(root, &["commit", "-m", "ignore target"]);
        let head = git(root, &["rev-parse", "HEAD"]);

        // Create a settled linked worktree containing a gitignored target/ build cache
        // (including a read-only artifact to prove resilient cleanup).
        let wts = TempDirGuard::new("tofu-wt-target-").unwrap();
        let settled = wts.path().join("settled-with-target");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                settled.to_str().unwrap(),
                &head,
            ],
        );
        let target_cache = settled.join("target/debug/deps");
        fs::create_dir_all(&target_cache).unwrap();
        let artifact = target_cache.join("libexample.rlib");
        fs::write(&artifact, vec![b'a'; 4096]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&artifact, fs::Permissions::from_mode(0o444)).unwrap();
        }

        // Plant a 0-byte corrupt loose ref (like `.git/refs/heads/worker/asgn-*`),
        // a locked 0-byte ref (must NOT be touched), and a 0-byte orphan reflog.
        let git_common = PathBuf::from(git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ));
        let corrupt_ref = git_common.join("refs/heads/worker/asgn-corrupt-zero");
        fs::create_dir_all(corrupt_ref.parent().unwrap()).unwrap();
        fs::write(&corrupt_ref, b"").unwrap();

        let locked_ref = git_common.join("refs/heads/worker/asgn-in-flight");
        fs::write(&locked_ref, b"").unwrap();
        let locked_ref_lock = git_common.join("refs/heads/worker/asgn-in-flight.lock");
        fs::write(&locked_ref_lock, b"").unwrap();

        let orphan_log = git_common.join("logs/refs/heads/worker/asgn-orphan-log");
        fs::create_dir_all(orphan_log.parent().unwrap()).unwrap();
        fs::write(&orphan_log, b"").unwrap();

        // Dry-run reports corrupt refs + reclaimable worktree without mutating anything.
        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        assert_eq!(dry.errors, 0, "{dry:?}");
        assert_eq!(dry.reclaimable, 1, "{dry:?}");
        assert_eq!(dry.corrupt_refs_found, 2, "{dry:?}");
        assert_eq!(dry.repaired_corrupt_refs, 0, "{dry:?}");
        assert!(corrupt_ref.exists());
        assert!(locked_ref.exists());
        assert!(orphan_log.exists());
        assert!(artifact.exists());

        // Apply removes settled worktree + target cache, repairs unlocked 0-byte refs,
        // and preserves the actively locked ref so `git gc` is unblocked.
        let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(applied.removed, 1, "{applied:?}");
        assert!(applied.reclaimed_target_bytes >= 4096, "{applied:?}");
        assert_eq!(applied.corrupt_refs_found, 2, "{applied:?}");
        assert_eq!(applied.repaired_corrupt_refs, 2, "{applied:?}");
        assert!(!settled.exists());
        assert!(!corrupt_ref.exists());
        assert!(!orphan_log.exists());
        assert!(
            locked_ref.exists(),
            "ref with active .lock must be preserved"
        );
        // Remove the synthetic lock + locked ref and verify `git gc` succeeds cleanly.
        fs::remove_file(&locked_ref_lock).unwrap();
        let applied2 = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(applied2.repaired_corrupt_refs, 1, "{applied2:?}");
        assert!(!locked_ref.exists());
        git(root, &["gc", "--prune=now"]);
    }

    #[test]
    fn prune_worktrees_reconciles_orphan_merge_queue_pins_and_is_reentrant() {
        let repo = init_repo();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let git_common = PathBuf::from(git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ));
        let keep_branch = "worker/keep-pin";
        let keep_key = crate::radar_queue_core::mq_fingerprint("", keep_branch, "");
        fs::write(
            git_common.join("tofu-merge-queue.json"),
            json!({
                "version": 1,
                "targetRef": "refs/heads/main",
                "records": { keep_branch: { "branch": keep_branch, "sourceTip": head } }
            })
            .to_string(),
        )
        .unwrap();
        let live_ref = git_common.join(format!("refs/tofu/merge-queue/{keep_key}/{head}"));
        fs::create_dir_all(live_ref.parent().unwrap()).unwrap();
        fs::write(&live_ref, format!("{head}\n")).unwrap();
        let orphan_ref =
            git_common.join(format!("refs/tofu/merge-queue/{}/{head}", "9".repeat(64)));
        fs::create_dir_all(orphan_ref.parent().unwrap()).unwrap();
        fs::write(&orphan_ref, format!("{head}\n")).unwrap();
        let zero_ref = git_common.join(format!("refs/tofu/merge-queue/{}/{head}", "8".repeat(64)));
        fs::create_dir_all(zero_ref.parent().unwrap()).unwrap();
        fs::write(&zero_ref, b"").unwrap();

        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        assert_eq!(dry.errors, 0, "{dry:?}");
        assert_eq!(dry.corrupt_refs_found, 2, "{dry:?}");
        assert_eq!(dry.repaired_corrupt_refs, 0, "{dry:?}");
        assert!(zero_ref.exists() && orphan_ref.exists() && live_ref.exists());

        let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(applied.corrupt_refs_found, 2, "{applied:?}");
        assert_eq!(applied.repaired_corrupt_refs, 2, "{applied:?}");
        assert!(!zero_ref.exists());
        assert!(!orphan_ref.exists());
        assert!(
            live_ref.exists(),
            "live pin from queue records must be preserved"
        );
        assert_eq!(fs::metadata(&live_ref).unwrap().len(), 41);

        let again = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(again.errors, 0, "{again:?}");
        assert_eq!(again.repaired_corrupt_refs, 0, "{again:?}");
        assert!(live_ref.exists());
    }

    #[test]
    fn discover_worktree_parent_repos_finds_multiple_repos_across_managed_trees() {
        let main_repo = init_repo();
        let repo_b = init_repo();
        let repo_c = init_repo();
        let repo_d = init_repo();
        let data_root = main_repo.path().join("data");
        fs::create_dir_all(data_root.join("worktrees")).unwrap();
        fs::create_dir_all(data_root.join("worktrees/swarm/u1/session-1")).unwrap();
        fs::create_dir_all(data_root.join("integration/worktrees/abcd/u1")).unwrap();

        let wt_b1 = data_root.join("worktrees/asgn-b1");
        let wt_b2 = data_root.join("worktrees/asgn-b2");
        let wt_c = data_root.join("worktrees/swarm/u1/session-1/worker-c");
        let wt_d = data_root.join("integration/worktrees/abcd/u1/worker-d");
        git(
            repo_b.path(),
            &[
                "worktree",
                "add",
                "--detach",
                wt_b1.to_str().unwrap(),
                "HEAD",
            ],
        );
        git(
            repo_b.path(),
            &[
                "worktree",
                "add",
                "--detach",
                wt_b2.to_str().unwrap(),
                "HEAD",
            ],
        );
        git(
            repo_c.path(),
            &[
                "worktree",
                "add",
                "--detach",
                wt_c.to_str().unwrap(),
                "HEAD",
            ],
        );
        git(
            repo_d.path(),
            &[
                "worktree",
                "add",
                "--detach",
                wt_d.to_str().unwrap(),
                "HEAD",
            ],
        );

        let found = discover_worktree_parent_repos(&data_root, main_repo.path());
        assert_eq!(found[0], canonicalize_lossy(main_repo.path()));
        let mut expected_rest = vec![
            canonicalize_lossy(repo_b.path()),
            canonicalize_lossy(repo_c.path()),
            canonicalize_lossy(repo_d.path()),
        ];
        expected_rest.sort();
        assert_eq!(&found[1..], expected_rest.as_slice(), "{found:?}");

        // Also discovers repos from sibling `<main_parent>/.tofu-worktrees/<repo_hash>/asgn-*`.
        let repo_ext = init_repo();
        let ext_root = canonicalize_lossy(main_repo.path())
            .parent()
            .unwrap()
            .join(".tofu-worktrees")
            .join("0123456789abcdef");
        fs::create_dir_all(&ext_root).unwrap();
        let wt_ext = ext_root.join("asgn-ext1");
        git(
            repo_ext.path(),
            &[
                "worktree",
                "add",
                "--detach",
                wt_ext.to_str().unwrap(),
                "HEAD",
            ],
        );
        let found_with_ext = discover_worktree_parent_repos(&data_root, main_repo.path());
        assert!(
            found_with_ext.contains(&canonicalize_lossy(repo_ext.path())),
            "external .tofu-worktrees repo must be discovered: {found_with_ext:?}"
        );
        let _ = fs::remove_dir_all(
            canonicalize_lossy(main_repo.path())
                .parent()
                .unwrap()
                .join(".tofu-worktrees"),
        );
    }

    #[test]
    fn reclaim_on_land_covers_data_worktrees_and_deletes_merged_worker_branch_only() {
        let repo = init_repo();
        let root = repo.path();
        let shared_data = TempDirGuard::new("tofu-shared-data-").unwrap();
        let data_dir = shared_data.path().join("data");
        let wt_root = data_dir.join("worktrees");
        fs::create_dir_all(&wt_root).unwrap();

        let branch_exists = |name: &str| -> bool {
            Command::new("git")
                .arg("-C")
                .arg(root)
                .args([
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{name}"),
                ])
                .status()
                .unwrap()
                .success()
        };

        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert(
            "TOFU_DATA_DIR".into(),
            data_dir.to_string_lossy().into_owned(),
        );
        write_settled_storage_connection(&data_dir.join("native-storage-connection.json"));

        // 1. Clean worker/asgn-* under TOFU_DATA_DIR/worktrees -> removed + branch deleted on land.
        let clean_wt = wt_root.join("asgn-clean");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-clean",
                clean_wt.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::write(clean_wt.join("clean.txt"), "ok\n").unwrap();
        git(&clean_wt, &["add", "clean.txt"]);
        git(&clean_wt, &["commit", "-m", "clean"]);
        assert_eq!(
            land(root, "worker/asgn-clean", &env).unwrap()["status"],
            "landed"
        );
        assert!(!clean_wt.exists());
        assert!(!branch_exists("worker/asgn-clean"));

        // 2. Dirty worker/asgn-* -> preserved + branch preserved on land.
        let dirty_wt = wt_root.join("asgn-dirty");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-dirty",
                dirty_wt.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::write(dirty_wt.join("dirty.txt"), "ok\n").unwrap();
        git(&dirty_wt, &["add", "dirty.txt"]);
        git(&dirty_wt, &["commit", "-m", "dirty"]);
        fs::write(dirty_wt.join("wip.txt"), "uncommitted\n").unwrap();
        assert_eq!(
            land(root, "worker/asgn-dirty", &env).unwrap()["status"],
            "landed"
        );
        assert!(dirty_wt.join("wip.txt").is_file());
        assert!(branch_exists("worker/asgn-dirty"));

        // 3. Unmerged worker/asgn-* sibling -> preserved.
        let unmerged_wt = wt_root.join("asgn-unmerged");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-unmerged",
                unmerged_wt.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::write(unmerged_wt.join("unmerged.txt"), "keep\n").unwrap();
        git(&unmerged_wt, &["add", "unmerged.txt"]);
        git(&unmerged_wt, &["commit", "-m", "unmerged"]);
        let head = git(root, &["rev-parse", "HEAD"]);
        assert_eq!(
            reclaim_settled_integration_worktrees_on_land(
                root,
                Some("worker/asgn-unmerged"),
                None,
                Some(&head),
                &env
            ),
            0
        );
        assert!(unmerged_wt.is_dir());
        assert!(branch_exists("worker/asgn-unmerged"));

        // 4. Non-worker branch -> worktree removed, branch preserved.
        let feat_wt = wt_root.join("feat-wt");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "feat/keep-branch",
                feat_wt.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::write(feat_wt.join("feat.txt"), "ok\n").unwrap();
        git(&feat_wt, &["add", "feat.txt"]);
        git(&feat_wt, &["commit", "-m", "feat"]);
        assert_eq!(
            land(root, "feat/keep-branch", &env).unwrap()["status"],
            "landed"
        );
        assert!(!feat_wt.exists());
        assert!(branch_exists("feat/keep-branch"));
    }

    #[test]
    fn prune_worktrees_sweeps_orphaned_removing_dirs_and_preserves_unsafe_or_locked() {
        let repo = init_repo();
        let other_repo = init_repo();
        let root = repo.path();
        let wt_root = root.join("data/worktrees");
        fs::create_dir_all(&wt_root).unwrap();

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let orphan = wt_root.join(".removing-asgn-1-1700000000000");
        let future = wt_root.join(format!(".removing-asgn-2-{}", now_ms + 3_600_000));
        let malformed = wt_root.join(".removing-asgn-3-notats");
        let locked = wt_root.join(".removing-asgn-4-1700000000001");
        let foreign = wt_root.join(".removing-asgn-5-1700000000002");
        for d in [&orphan, &future, &malformed, &locked, &foreign] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("payload"), b"x").unwrap();
        }
        fs::write(wt_root.join(".removing-asgn-4-1700000000001.lock"), b"").unwrap();
        let other_common = git(
            other_repo.path(),
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        fs::write(
            foreign.join(".git"),
            format!("gitdir: {other_common}/worktrees/asgn-5\n"),
        )
        .unwrap();

        #[cfg(target_os = "linux")]
        let (_open_fd, busy) = {
            let busy = wt_root.join(".removing-asgn-6-1700000000003");
            fs::create_dir_all(&busy).unwrap();
            let f = File::create(busy.join("held")).unwrap();
            (f, busy)
        };

        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        assert_eq!(dry.reclaimable, 1, "{dry:?}");
        assert!(orphan.is_dir());

        let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(applied.removed, 1, "{applied:?}");
        assert!(!orphan.exists());
        assert!(future.is_dir());
        assert!(malformed.is_dir());
        assert!(locked.is_dir());
        assert!(foreign.is_dir());
        #[cfg(target_os = "linux")]
        assert!(busy.is_dir());
    }

    fn init_repo_ignoring_target() -> TempDirGuard {
        let repo = init_repo();
        let root = repo.path();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        git(root, &["add", ".gitignore"]);
        git(root, &["commit", "-m", "ignore target"]);
        repo
    }

    fn seed_target_artifact(wt: &Path) -> PathBuf {
        let artifact = wt.join("target/debug/marker.rlib");
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, vec![b'k'; 4096]).unwrap();
        artifact
    }

    fn decision_for(report: &PruneWorktreesReport, target: &Path) -> String {
        let target_s = target.to_string_lossy();
        let target_canon = canonicalize_lossy(target).to_string_lossy().into_owned();
        report
            .entries
            .iter()
            .find(|e| e.path == target_s || e.path == target_canon)
            .map(|e| format!("{}:{}:{}", e.status, e.reason, e.action))
            .unwrap_or_else(|| format!("missing entry for {}", target.display()))
    }

    fn integration_key_for(path: &Path) -> String {
        format!("{:x}", Sha256::digest(path.to_str().unwrap().as_bytes()))
    }

    #[test]
    fn toctou_active_process_cwd_after_snapshot_protects_prune_land_and_managed_reclaim() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let repo = init_repo_ignoring_target();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-toctou-cwd-").unwrap();

        // 1. `prune_worktrees --apply`: cwd appears after the initial snapshot.
        let prune_wt = wts.path().join("prune-cwd-race");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                prune_wt.to_str().unwrap(),
                &head,
            ],
        );
        let prune_artifact = seed_target_artifact(&prune_wt);
        let prune_wt_canon = canonicalize_lossy(&prune_wt);
        let calls = AtomicUsize::new(0);
        let report = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(Vec::new())
                } else {
                    Ok(vec![prune_wt_canon.clone()])
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(report.errors, 0, "{report:?}");
        assert_eq!(report.removed, 0, "{report:?}");
        assert_eq!(report.reclaimable, 0, "{report:?}");
        assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
        assert_eq!(
            decision_for(&report, &prune_wt),
            "protected:active_process:keep"
        );
        assert!(prune_wt.is_dir(), "worktree must survive cwd TOCTOU");
        assert!(
            prune_artifact.is_file(),
            "target/ cache must survive cwd TOCTOU"
        );

        // 2. `reclaim_settled_integration_worktrees_on_land`: cwd in subdir appears after snapshot.
        let managed_root = root.join("data/integration/worktrees");
        fs::create_dir_all(&managed_root).unwrap();
        let land_wt = managed_root.join("land-cwd-race");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-land-cwd",
                land_wt.to_str().unwrap(),
                &head,
            ],
        );
        fs::write(land_wt.join("done.txt"), "ok\n").unwrap();
        git(&land_wt, &["add", "done.txt"]);
        git(&land_wt, &["commit", "-m", "done"]);
        let env: HashMap<String, String> = std::env::vars().collect();
        let landed_head = git(&land_wt, &["rev-parse", "HEAD"]);
        git(root, &["merge", "--ff-only", "worker/asgn-land-cwd"]);
        let land_artifact = seed_target_artifact(&land_wt);
        let land_wt_canon = canonicalize_lossy(&land_wt);
        let land_calls = AtomicUsize::new(0);
        let reclaimed = reclaim_settled_integration_worktrees_on_land_with_hooks(
            root,
            Some("worker/asgn-land-cwd"),
            Some(&landed_head),
            Some(&head),
            &env,
            || {
                if land_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Vec::new())
                } else {
                    Ok(vec![land_wt_canon.join("nested")])
                }
            },
            |_| {},
        );
        assert_eq!(reclaimed, 0);
        assert!(land_wt.is_dir(), "landed worktree must survive cwd TOCTOU");
        assert!(
            land_artifact.is_file(),
            "landed worktree target/ must survive cwd TOCTOU"
        );

        // 3. `reclaim_managed_integration_worktree`: cwd appears after classification.
        let managed_wt = managed_root.join("managed-cwd-race");
        let cur_head = git(root, &["rev-parse", "HEAD"]);
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                managed_wt.to_str().unwrap(),
                &cur_head,
            ],
        );
        let managed_artifact = seed_target_artifact(&managed_wt);
        let managed_wt_canon = canonicalize_lossy(&managed_wt);
        let entered = AtomicBool::new(false);
        let removed = reclaim_managed_integration_worktree_with_hooks(
            root,
            &managed_root,
            &managed_wt,
            || {
                if entered.load(Ordering::SeqCst) {
                    Ok(vec![managed_wt_canon.clone()])
                } else {
                    Ok(Vec::new())
                }
            },
            |_| {
                entered.store(true, Ordering::SeqCst);
            },
        )
        .unwrap();
        assert!(!removed);
        assert!(managed_wt.is_dir());
        assert!(managed_artifact.is_file());
    }

    #[test]
    fn toctou_lock_after_snapshot_protects_worktree_and_target() {
        let repo = init_repo_ignoring_target();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-toctou-lock-").unwrap();
        let wt = wts.path().join("locked-race");
        git(
            root,
            &["worktree", "add", "--detach", wt.to_str().unwrap(), &head],
        );
        let artifact = seed_target_artifact(&wt);

        let report = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || Ok(Vec::new()),
            |candidate| {
                git(root, &["worktree", "lock", candidate.to_str().unwrap()]);
            },
        )
        .unwrap();
        assert_eq!(report.errors, 0, "{report:?}");
        assert_eq!(report.removed, 0, "{report:?}");
        assert_eq!(report.reclaimable, 0, "{report:?}");
        assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
        assert_eq!(decision_for(&report, &wt), "protected:locked:keep");
        assert!(wt.is_dir());
        assert!(artifact.is_file());
    }

    #[test]
    fn toctou_clean_unmerged_commit_after_snapshot_protects_worktree_and_target() {
        let repo = init_repo_ignoring_target();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-toctou-commit-").unwrap();
        let wt = wts.path().join("commit-race");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "late-commit",
                wt.to_str().unwrap(),
                &head,
            ],
        );
        let artifact = seed_target_artifact(&wt);

        let report = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || Ok(Vec::new()),
            |candidate| {
                fs::write(candidate.join("new_work.txt"), "valuable\n").unwrap();
                git(candidate, &["add", "new_work.txt"]);
                git(candidate, &["commit", "-m", "late clean commit"]);
            },
        )
        .unwrap();
        assert_eq!(report.errors, 0, "{report:?}");
        assert_eq!(report.removed, 0, "{report:?}");
        assert_eq!(report.reclaimable, 0, "{report:?}");
        assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
        assert_eq!(
            decision_for(&report, &wt),
            "protected:unmerged_commits:keep"
        );
        assert!(wt.join("new_work.txt").is_file());
        assert!(artifact.is_file());
    }

    #[test]
    fn toctou_integration_intent_and_lease_after_snapshot_protect_worktree_and_target() {
        let repo = init_repo_ignoring_target();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let git_common = PathBuf::from(git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ));
        let meta_dir = git_common.join("tofu-integration");
        let wts = TempDirGuard::new("tofu-wt-toctou-lease-").unwrap();

        let intent_wt = wts.path().join("intent-race");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                intent_wt.to_str().unwrap(),
                &head,
            ],
        );
        let intent_artifact = seed_target_artifact(&intent_wt);
        let intent_canon = canonicalize_lossy(&intent_wt);

        let lease_wt = wts.path().join("lease-race");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                lease_wt.to_str().unwrap(),
                &head,
            ],
        );
        let lease_artifact = seed_target_artifact(&lease_wt);
        let lease_canon = canonicalize_lossy(&lease_wt);

        let mut held_locks: Vec<File> = Vec::new();
        let report = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || Ok(Vec::new()),
            |candidate| {
                fs::create_dir_all(&meta_dir).unwrap();
                let key = integration_key_for(candidate);
                if candidate == intent_canon {
                    fs::write(meta_dir.join(format!("{key}.create.json")), "{}\n").unwrap();
                } else if candidate == lease_canon {
                    let lock = File::options()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(meta_dir.join(format!("{key}.lock")))
                        .unwrap();
                    lock.try_lock_exclusive().unwrap();
                    held_locks.push(lock);
                }
            },
        )
        .unwrap();
        assert_eq!(report.errors, 0, "{report:?}");
        assert_eq!(report.removed, 0, "{report:?}");
        assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
        assert_eq!(
            decision_for(&report, &intent_wt),
            "protected:active_integration_intent:keep"
        );
        assert_eq!(
            decision_for(&report, &lease_wt),
            "protected:active_integration_lease:keep"
        );
        assert!(intent_artifact.is_file());
        assert!(lease_artifact.is_file());
        drop(held_locks);
    }

    #[test]
    fn toctou_in_progress_git_op_and_dirty_and_land_target_drift_are_protected() {
        let repo = init_repo_ignoring_target();
        let root = repo.path();
        let base_head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-toctou-op-").unwrap();

        // 1. In-progress MERGE_HEAD appears mid-sweep.
        let merge_wt = wts.path().join("merge-race");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                merge_wt.to_str().unwrap(),
                &base_head,
            ],
        );
        let merge_artifact = seed_target_artifact(&merge_wt);
        let merge_git_dir = PathBuf::from(git(&merge_wt, &["rev-parse", "--git-dir"]));
        let report = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || Ok(Vec::new()),
            |_| {
                fs::write(merge_git_dir.join("MERGE_HEAD"), format!("{base_head}\n")).unwrap();
            },
        )
        .unwrap();
        assert_eq!(report.removed, 0, "{report:?}");
        assert_eq!(report.reclaimed_target_bytes, 0, "{report:?}");
        assert_eq!(
            decision_for(&report, &merge_wt),
            "protected:in_progress_git_operation:keep"
        );
        assert!(merge_artifact.is_file());

        // 2. Land reclaim: worktree switches to another (still-merged) branch or becomes dirty,
        //    or detached worktree switches to a different (still-merged) commit.
        let managed_root = root.join("data/integration/worktrees");
        fs::create_dir_all(&managed_root).unwrap();
        let env: HashMap<String, String> = std::env::vars().collect();

        let branch_wt = managed_root.join("branch-drift");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-drift",
                branch_wt.to_str().unwrap(),
                &base_head,
            ],
        );
        fs::write(branch_wt.join("b.txt"), "b\n").unwrap();
        git(&branch_wt, &["add", "b.txt"]);
        git(&branch_wt, &["commit", "-m", "b"]);
        let landed_oid = git(&branch_wt, &["rev-parse", "HEAD"]);
        git(root, &["merge", "--ff-only", "worker/asgn-drift"]);
        git(root, &["branch", "other-merged", &landed_oid]);
        let branch_artifact = seed_target_artifact(&branch_wt);
        let reclaimed = reclaim_settled_integration_worktrees_on_land_with_hooks(
            root,
            Some("worker/asgn-drift"),
            Some(&landed_oid),
            Some(&base_head),
            &env,
            || Ok(Vec::new()),
            |candidate| {
                git(candidate, &["switch", "other-merged"]);
            },
        );
        assert_eq!(reclaimed, 0);
        assert!(branch_wt.is_dir());
        assert!(branch_artifact.is_file());

        let detached_wt = managed_root.join("detached-drift");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                detached_wt.to_str().unwrap(),
                &landed_oid,
            ],
        );
        let detached_artifact = seed_target_artifact(&detached_wt);
        let reclaimed_det = reclaim_settled_integration_worktrees_on_land_with_hooks(
            root,
            None,
            Some(&landed_oid),
            Some(&base_head),
            &env,
            || Ok(Vec::new()),
            |candidate| {
                git(candidate, &["checkout", "--detach", &base_head]);
            },
        );
        assert_eq!(reclaimed_det, 0);
        assert!(detached_wt.is_dir());
        assert!(detached_artifact.is_file());

        let dirty_land_wt = managed_root.join("dirty-land-race");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-dirty-land",
                dirty_land_wt.to_str().unwrap(),
                &landed_oid,
            ],
        );
        let dirty_artifact = seed_target_artifact(&dirty_land_wt);
        let reclaimed_dirty = reclaim_settled_integration_worktrees_on_land_with_hooks(
            root,
            Some("worker/asgn-dirty-land"),
            Some(&landed_oid),
            Some(&base_head),
            &env,
            || Ok(Vec::new()),
            |candidate| {
                fs::write(candidate.join("late.txt"), "unsaved\n").unwrap();
            },
        );
        assert_eq!(reclaimed_dirty, 0);
        assert!(dirty_land_wt.is_dir());
        assert!(dirty_artifact.is_file());
    }

    #[test]
    fn toctou_settled_worktree_removed_and_cwd_matching_and_probe_error_fail_closed() {
        let repo = init_repo_ignoring_target();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-toctou-ok-").unwrap();

        let settled = wts.path().join("wt");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                settled.to_str().unwrap(),
                &head,
            ],
        );
        seed_target_artifact(&settled);
        let settled_canon = canonicalize_lossy(&settled);

        let sub_deleted = wts.path().join("wt-sub-del");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                sub_deleted.to_str().unwrap(),
                &head,
            ],
        );
        let sub_deleted_canon = canonicalize_lossy(&sub_deleted);

        // Sibling prefix (`wt-other`) and unlinked root name (`wt (deleted)`) must NOT block `wt`,
        // while a deleted subdirectory (`wt-sub-del/sub (deleted)`) MUST block `wt-sub-del`.
        let sibling_prefix = wts.path().join("wt-other");
        let deleted_root_name = wts.path().join("wt (deleted)");
        let cwds = vec![
            sibling_prefix,
            deleted_root_name,
            sub_deleted_canon.join("sub (deleted)"),
        ];
        let report = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || Ok(cwds.clone()),
            |_| {},
        )
        .unwrap();
        assert_eq!(report.errors, 0, "{report:?}");
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(report.reclaimed_target_bytes >= 4096, "{report:?}");
        assert!(!settled.exists(), "{settled_canon:?} should be removed");
        assert_eq!(
            decision_for(&report, &sub_deleted),
            "protected:active_process:keep"
        );
        assert!(sub_deleted.is_dir());

        // Probe error on `/proc` scan after snapshot must fail closed.
        let probe_wt = wts.path().join("probe-err");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                probe_wt.to_str().unwrap(),
                &head,
            ],
        );
        let probe_artifact = seed_target_artifact(&probe_wt);
        let mut called = false;
        let report_err = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || {
                if !called {
                    called = true;
                    Ok(Vec::new())
                } else {
                    Err("active_process_probe_failed")
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(report_err.removed, 0, "{report_err:?}");
        assert_eq!(report_err.reclaimed_target_bytes, 0, "{report_err:?}");
        assert_eq!(
            decision_for(&report_err, &probe_wt),
            "protected:active_process_probe_failed:keep"
        );
        assert!(probe_wt.is_dir());
        assert!(probe_artifact.is_file());
    }

    #[test]
    fn toctou_caller_cwd_symlink_parent_missing_gitfile_mid_target_and_removing_dir() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let repo = init_repo_ignoring_target();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let root_canon = canonicalize_lossy(root);
        let git_common = canonicalize_lossy(Path::new(&git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )));

        // 1. Path containment checks both raw symlinked parent and canonical path
        //    on whole path components without matching sibling prefixes.
        let raw = Path::new("/mnt/link/wt");
        let canon = Path::new("/mnt/real/wt");
        assert!(path_is_within_worktree(
            Path::new("/mnt/link/wt"),
            raw,
            canon
        ));
        assert!(path_is_within_worktree(
            Path::new("/mnt/link/wt/src"),
            raw,
            canon
        ));
        assert!(path_is_within_worktree(
            Path::new("/mnt/real/wt/src"),
            raw,
            canon
        ));
        assert!(!path_is_within_worktree(
            Path::new("/mnt/link/wt-2"),
            raw,
            canon
        ));
        assert!(!path_is_within_worktree(
            Path::new("/mnt/real/wt (deleted)"),
            raw,
            canon
        ));

        // 2. `caller_cwd` inside the candidate fails closed with `current_working_directory`,
        //    and removing `.git` on a nested worktree fails closed with `git_dir_probe_failed`
        //    instead of walking up into the parent repo's `.git`.
        let nested_root = root.join("data/worktrees");
        fs::create_dir_all(&nested_root).unwrap();
        let nested_wt = nested_root.join("nested-guard");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                nested_wt.to_str().unwrap(),
                &head,
            ],
        );
        let nested_canon = canonicalize_lossy(&nested_wt);
        let ctx = PreRemovalContext {
            raw_path: &nested_wt,
            wt_real: &nested_canon,
            main_checkout: &root_canon,
            git_common_dir: &git_common,
            required_root: None,
            also_accept_candidate_ref: false,
            expected_target: None,
            env: None,
        };
        let mut empty_cwds = || Ok(Vec::new());
        let err = verify_worktree_before_removal(&ctx, Some(&nested_canon), &mut empty_cwds)
            .err()
            .expect("caller cwd inside worktree must be rejected");
        assert_eq!(err, "current_working_directory");

        let nested_artifact = seed_target_artifact(&nested_wt);
        let report_no_git = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || Ok(Vec::new()),
            |candidate| {
                fs::remove_file(candidate.join(".git")).unwrap();
            },
        )
        .unwrap();
        assert_eq!(report_no_git.removed, 0, "{report_no_git:?}");
        assert_eq!(report_no_git.reclaimed_target_bytes, 0, "{report_no_git:?}");
        assert_eq!(
            decision_for(&report_no_git, &nested_wt),
            "protected:git_dir_probe_failed:keep"
        );
        assert!(nested_artifact.is_file());

        // 3. A process entering `wt` while `target/` is being reclaimed stops `git worktree remove`.
        let mid_repo = init_repo_ignoring_target();
        let mid_root = mid_repo.path();
        let mid_head = git(mid_root, &["rev-parse", "HEAD"]);
        let mid_wts = TempDirGuard::new("tofu-wt-toctou-mid-").unwrap();
        let mid_wt = mid_wts.path().join("mid-target");
        git(
            mid_root,
            &[
                "worktree",
                "add",
                "--detach",
                mid_wt.to_str().unwrap(),
                &mid_head,
            ],
        );
        let mid_artifact = seed_target_artifact(&mid_wt);
        let mid_canon = canonicalize_lossy(&mid_wt);
        let mid_report = prune_worktrees_with_hooks(
            mid_root,
            PruneWorktreesOptions { apply: true },
            None,
            || {
                if mid_artifact.exists() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![mid_canon.clone()])
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(mid_report.errors, 0, "{mid_report:?}");
        assert_eq!(mid_report.removed, 0, "{mid_report:?}");
        assert!(mid_report.reclaimed_target_bytes >= 4096, "{mid_report:?}");
        assert_eq!(
            decision_for(&mid_report, &mid_wt),
            "protected:active_process:keep"
        );
        assert!(mid_wt.is_dir());

        // 4. Orphaned `.removing-*` sweep refreshes `proc_cwds` after the initial snapshot.
        let rem_repo = init_repo();
        let rem_root = rem_repo.path();
        let rem_parent = rem_root.join("data/worktrees");
        fs::create_dir_all(&rem_parent).unwrap();
        let rem_dir = rem_parent.join(".removing-asgn-race-1700000000000");
        fs::create_dir_all(&rem_dir).unwrap();
        let rem_canon = canonicalize_lossy(&rem_dir);
        let rem_calls = AtomicUsize::new(0);
        let rem_report = prune_worktrees_with_hooks(
            rem_root,
            PruneWorktreesOptions { apply: true },
            None,
            || {
                if rem_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Vec::new())
                } else {
                    Ok(vec![rem_canon.clone()])
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(rem_report.removed, 0, "{rem_report:?}");
        assert_eq!(
            decision_for(&rem_report, &rem_dir),
            "protected:active_process:keep"
        );
        assert!(rem_dir.is_dir());

        assert!(live_process_cwds().is_ok());
    }

    #[test]
    fn batch_unmerged_commits_deduplicates_and_fails_closed_on_invalid_oid() {
        let repo = init_repo();
        let root = repo.path();
        let base = git(root, &["rev-parse", "HEAD"]);
        git(root, &["checkout", "-qb", "topic"]);
        fs::write(root.join("topic.txt"), "change\n").unwrap();
        git(root, &["add", "topic.txt"]);
        git(root, &["commit", "-qm", "topic"]);
        let tip = git(root, &["rev-parse", "HEAD"]);
        git(root, &["checkout", "-q", "main"]);

        let unmerged = batch_unmerged_commits(root, &[&tip, &tip, &base, &base], None)
            .expect("batch_unmerged_commits");
        assert_eq!(unmerged, HashSet::from([tip]));

        assert_eq!(
            batch_unmerged_commits(root, &["not-a-valid-oid"], None),
            None
        );
    }

    #[test]
    fn prune_worktrees_preserves_worker_worktree_until_assignment_record_settles() {
        let repo = init_repo();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wt_root = root.join("data/worktrees");
        fs::create_dir_all(&wt_root).unwrap();
        let active_wt = wt_root.join("asgn-active");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-active",
                active_wt.to_str().unwrap(),
                &head,
            ],
        );
        let entry = WorktreeEntry {
            path: active_wt.clone(),
            head: Some(head.clone()),
            branch: Some("refs/heads/worker/asgn-active".into()),
            bare: false,
            detached: false,
            locked: false,
            prunable: false,
        };
        assert_eq!(worker_assignment_id(&entry).as_deref(), Some("asgn-active"));
        let active_states =
            HashMap::from([("asgn-active".to_owned(), WorkerAssignmentState::Active)]);
        assert_eq!(
            active_assignment_reason(&entry, &active_states),
            Some("active_worker_assignment")
        );
        let settled_states =
            HashMap::from([("asgn-active".to_owned(), WorkerAssignmentState::Settled)]);
        assert_eq!(active_assignment_reason(&entry, &settled_states), None);
        assert!(
            tofu_contracts::worker_assignment::assignment_record_is_active(&json!({
                "status": "running",
                "attempt_id": "att-1"
            }))
        );
        assert!(
            tofu_contracts::worker_assignment::assignment_record_is_active(&json!({
                "status": "completed",
                "attempt_id": "att-2",
                "settled_attempt_id": "att-1"
            }))
        );
        assert!(
            !tofu_contracts::worker_assignment::assignment_record_is_active(&json!({
                "status": "completed",
                "attempt_id": "att-2",
                "settled_attempt_id": "att-2"
            }))
        );

        // An unreadable authoritative storage connection fails closed: the
        // clean worker worktree (HEAD is an ancestor of main) is NOT reclaimed.
        fs::write(
            root.join("data/native-storage-connection.json"),
            b"{ not-a-valid-storage-connection",
        )
        .unwrap();
        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        assert_eq!(
            decision_for(&dry, &active_wt),
            "protected:worker_assignment_liveness_unavailable:keep"
        );
        let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(applied.removed, 0, "{applied:?}");
        assert_eq!(
            decision_for(&applied, &active_wt),
            "protected:worker_assignment_liveness_unavailable:keep"
        );
        assert!(active_wt.is_dir());
    }

    #[test]
    fn prune_worktrees_without_storage_connection_fails_closed_protecting_worker_worktree() {
        let repo = init_repo();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wt_root = root.join("data/worktrees");
        fs::create_dir_all(&wt_root).unwrap();
        let worker_wt = wt_root.join("asgn-no-connection");
        git(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "worker/asgn-no-connection",
                worker_wt.to_str().unwrap(),
                &head,
            ],
        );
        assert!(!root.join("data/native-storage-connection.json").exists());
        assert!(!root.join("data/storage-connection.json").exists());

        // No connection file anywhere -> assignment liveness is Unavailable, so
        // the clean merged worker worktree must be Protected, never reclaimed.
        let env = HashMap::new();
        let dry =
            prune_worktrees(root, PruneWorktreesOptions { apply: false }, Some(&env)).unwrap();
        assert_eq!(
            decision_for(&dry, &worker_wt),
            "protected:worker_assignment_liveness_unavailable:keep"
        );
        let applied =
            prune_worktrees(root, PruneWorktreesOptions { apply: true }, Some(&env)).unwrap();
        assert_eq!(applied.removed, 0, "{applied:?}");
        assert_eq!(
            decision_for(&applied, &worker_wt),
            "protected:worker_assignment_liveness_unavailable:keep"
        );
        assert!(worker_wt.is_dir());
    }

    #[test]
    fn storage_connection_file_prefers_explicit_env_over_data_roots() {
        let repo = init_repo();
        let root = repo.path();
        let explicit = root.join("external/native-connection.json");
        fs::create_dir_all(explicit.parent().unwrap()).unwrap();
        fs::write(&explicit, b"{}").unwrap();
        let mut env = HashMap::new();
        env.insert(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            explicit.to_string_lossy().into_owned(),
        );
        assert_eq!(
            storage_connection_file(root, Some(&env)),
            Some(explicit.clone())
        );
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data/native-storage-connection.json"), b"{}").unwrap();
        assert_eq!(storage_connection_file(root, Some(&env)), Some(explicit));
    }

    #[test]
    fn prune_protects_nested_untracked_files_and_reclaims_empty_untracked_dirs() {
        let repo = init_repo();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-untracked-shape-").unwrap();
        let nested = wts.path().join("nested-untracked");
        let empty = wts.path().join("empty-untracked-dir");
        for path in [&nested, &empty] {
            git(
                root,
                &["worktree", "add", "--detach", path.to_str().unwrap(), &head],
            );
        }
        fs::create_dir_all(nested.join("sub")).unwrap();
        fs::write(nested.join("sub/nested.txt"), "keep\n").unwrap();
        fs::create_dir_all(empty.join("empty-dir")).unwrap();

        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        assert_eq!(
            decision_for(&dry, &nested),
            "protected:dirty_working_tree:keep"
        );
        assert_eq!(
            decision_for(&dry, &empty),
            "reclaimable:merged_clean_settled:would_remove"
        );

        let applied = prune_worktrees(root, PruneWorktreesOptions { apply: true }, None).unwrap();
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(
            decision_for(&applied, &nested),
            "protected:dirty_working_tree:keep"
        );
        assert_eq!(
            decision_for(&applied, &empty),
            "removed:merged_clean_settled:removed"
        );
        assert!(nested.join("sub/nested.txt").is_file());
        assert!(!empty.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_rejects_linked_git_metadata_and_fifo_pointers_without_blocking() {
        use std::os::unix::fs::symlink;

        let repo = init_repo();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-nofollow-git-").unwrap();

        let sym_wt = wts.path().join("sym-dotgit");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                sym_wt.to_str().unwrap(),
                &head,
            ],
        );
        let pointer_copy = wts.path().join("valid-dotgit-pointer");
        fs::write(&pointer_copy, fs::read(sym_wt.join(".git")).unwrap()).unwrap();
        fs::remove_file(sym_wt.join(".git")).unwrap();
        symlink(&pointer_copy, sym_wt.join(".git")).unwrap();

        let back_wt = wts.path().join("sym-admin-gitdir");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                back_wt.to_str().unwrap(),
                &head,
            ],
        );
        let admin = PathBuf::from(git(&back_wt, &["rev-parse", "--absolute-git-dir"]));
        let backlink = admin.join("gitdir");
        let backlink_copy = wts.path().join("saved-admin-gitdir");
        fs::rename(&backlink, &backlink_copy).unwrap();
        symlink(&backlink_copy, &backlink).unwrap();

        let fifo_wt = wts.path().join("fifo-dotgit");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                fifo_wt.to_str().unwrap(),
                &head,
            ],
        );
        let fifo_git = fifo_wt.join(".git");
        fs::remove_file(&fifo_git).unwrap();
        crate::fs_compat::make_fifo(&fifo_git);

        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        for (path, label) in [
            (&sym_wt, "symlinked .git"),
            (&back_wt, "symlinked admin gitdir"),
            (&fifo_wt, "FIFO .git"),
        ] {
            assert_eq!(
                decision_for(&dry, path),
                "protected:git_dir_probe_failed:keep",
                "{label}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn packed_refs_rejects_symlink_and_fifo_and_streams_large_regular_files() {
        use std::os::unix::fs::symlink;

        let repo = init_repo();
        let root = repo.path();
        let common = canonicalize_lossy(Path::new(&git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )));
        let wts = TempDirGuard::new("tofu-wt-packed-refs-").unwrap();
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let target = wts.path().join("packed-target");
        fs::write(&target, format!("{oid} refs/heads/from-symlink\n")).unwrap();
        let packed = common.join("packed-refs");
        symlink(&target, &packed).unwrap();
        assert!(
            read_packed_ref_names(&common).is_empty(),
            "symlinked packed-refs must be rejected"
        );
        fs::remove_file(&packed).unwrap();

        crate::fs_compat::make_fifo(&packed);
        let common_for_fifo = common.clone();
        let packed_for_fifo = packed.clone();
        let names =
            run_fs_probe_without_blocking("packed-refs FIFO", &packed_for_fifo, move || {
                read_packed_ref_names(&common_for_fifo)
            });
        assert!(names.is_empty());
        fs::remove_file(&packed).unwrap();

        let mut large = vec![b'#'; tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1];
        large.push(b'\n');
        large.extend_from_slice(format!("{oid} refs/heads/after-large\n").as_bytes());
        fs::write(&packed, &large).unwrap();
        assert!(
            read_packed_ref_names(&common).contains("refs/heads/after-large"),
            "packed-refs must stream without a size clamp"
        );
    }

    #[test]
    fn prune_parallel_scan_preserves_entry_order_and_catches_late_integration_locks() {
        let repo = init_repo();
        let root = repo.path();
        let head = git(root, &["rev-parse", "HEAD"]);
        let wts = TempDirGuard::new("tofu-wt-parallel-order-").unwrap();
        let paths: Vec<PathBuf> = ["wt-a-intent", "wt-b-dirty", "wt-c-lock", "wt-d-remove"]
            .into_iter()
            .map(|name| wts.path().join(name))
            .collect();
        for path in &paths {
            git(
                root,
                &["worktree", "add", "--detach", path.to_str().unwrap(), &head],
            );
        }
        fs::create_dir_all(paths[1].join("nested")).unwrap();
        fs::write(paths[1].join("nested/dirty.txt"), "keep\n").unwrap();

        let (_main, common, entries) = resolve_repo_roots(root, None).unwrap();
        let expected_paths: Vec<String> = entries
            .iter()
            .map(|entry| entry.path.to_string_lossy().into_owned())
            .collect();
        let dry = prune_worktrees(root, PruneWorktreesOptions { apply: false }, None).unwrap();
        assert_eq!(
            dry.entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>(),
            expected_paths,
            "dry-run entries must preserve worktree list order"
        );
        assert_eq!(
            decision_for(&dry, &paths[0]),
            "reclaimable:merged_clean_settled:would_remove"
        );
        assert_eq!(
            decision_for(&dry, &paths[1]),
            "protected:dirty_working_tree:keep"
        );
        assert_eq!(
            decision_for(&dry, &paths[2]),
            "reclaimable:merged_clean_settled:would_remove"
        );
        assert_eq!(
            decision_for(&dry, &paths[3]),
            "reclaimable:merged_clean_settled:would_remove"
        );

        let intent_canon = canonicalize_lossy(&paths[0]);
        let lock_canon = canonicalize_lossy(&paths[2]);
        let meta_dir = common.join("tofu-integration");
        let mut held_locks: Vec<File> = Vec::new();
        let applied = prune_worktrees_with_hooks(
            root,
            PruneWorktreesOptions { apply: true },
            None,
            || Ok(Vec::new()),
            |candidate| {
                fs::create_dir_all(&meta_dir).unwrap();
                let key = integration_key_for(candidate);
                if candidate == intent_canon {
                    fs::write(meta_dir.join(format!("{key}.create.json")), "{}\n").unwrap();
                } else if candidate == lock_canon {
                    let lock = File::options()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(meta_dir.join(format!("{key}.lock")))
                        .unwrap();
                    lock.try_lock_exclusive().unwrap();
                    held_locks.push(lock);
                }
            },
        )
        .unwrap();
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(
            applied
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>(),
            expected_paths,
            "apply entries must preserve worktree list order"
        );
        assert_eq!(
            decision_for(&applied, &paths[0]),
            "protected:active_integration_intent:keep"
        );
        assert_eq!(
            decision_for(&applied, &paths[1]),
            "protected:dirty_working_tree:keep"
        );
        assert_eq!(
            decision_for(&applied, &paths[2]),
            "protected:active_integration_lease:keep"
        );
        assert_eq!(
            decision_for(&applied, &paths[3]),
            "removed:merged_clean_settled:removed"
        );
        assert!(paths[0].is_dir());
        assert!(paths[1].join("nested/dirty.txt").is_file());
        assert!(paths[2].is_dir());
        assert!(!paths[3].exists());
        drop(held_locks);
    }
}
