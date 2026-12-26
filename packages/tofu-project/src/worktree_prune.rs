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

/// Liveness and explicit terminal disposition of the authoritative Worker
/// assignment record that owns a managed worker worktree.
///
/// - `Active` / `Unavailable`: fail-closed (`Protected`).
/// - `Settled`: terminal assignment (`retain_for_review` / default); worktree
///   is reclaimable only once merged and clean.
/// - `Disposed(reason)`: terminal assignment with explicit non-retaining
///   disposition (`disposed`, `rejected`, `cancelled`, `read_only_settled`);
///   worktree is reclaimable when clean and unleased even if unmerged, with
///   zero age/time heuristics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerAssignmentState {
    Active,
    Unavailable,
    Settled,
    Disposed(&'static str),
}

fn classify_worker_assignment_doc(doc: &Value) -> WorkerAssignmentState {
    if tofu_contracts::worker_assignment::assignment_record_is_active(doc) {
        return WorkerAssignmentState::Active;
    }
    let disposition = doc
        .get("worktree_disposition")
        .or_else(|| doc.get("worktreeDisposition"))
        .and_then(Value::as_str)
        .map(str::trim);
    match disposition {
        Some("retain_for_review") => return WorkerAssignmentState::Settled,
        Some("disposed" | "discarded") => {
            return WorkerAssignmentState::Disposed("disposed_worker_assignment");
        }
        Some("rejected") => {
            return WorkerAssignmentState::Disposed("rejected_worker_assignment");
        }
        Some("cancelled" | "canceled") => {
            return WorkerAssignmentState::Disposed("cancelled_worker_assignment");
        }
        Some("read_only_settled") => {
            return WorkerAssignmentState::Disposed("read_only_settled_worker_assignment");
        }
        _ => {}
    }
    if doc.get("status").and_then(Value::as_str) == Some("cancelled") {
        return WorkerAssignmentState::Disposed("cancelled_worker_assignment");
    }
    if doc
        .get("review_decision")
        .or_else(|| doc.get("reviewDecision"))
        .and_then(Value::as_str)
        == Some("rejected")
    {
        return WorkerAssignmentState::Disposed("rejected_worker_assignment");
    }
    WorkerAssignmentState::Settled
}

/// Public declarative classifier for a Worker assignment record's terminal
/// worktree disposition (`active`, `retain_for_review`, `disposed`, `rejected`,
/// `cancelled`, or `read_only_settled`). Pure state predicate — zero age heuristics.
pub fn classify_worker_assignment_disposition(doc: &Value) -> &'static str {
    match classify_worker_assignment_doc(doc) {
        WorkerAssignmentState::Active => "active",
        WorkerAssignmentState::Unavailable => "unavailable",
        WorkerAssignmentState::Settled => "retain_for_review",
        WorkerAssignmentState::Disposed("disposed_worker_assignment") => "disposed",
        WorkerAssignmentState::Disposed("rejected_worker_assignment") => "rejected",
        WorkerAssignmentState::Disposed("cancelled_worker_assignment") => "cancelled",
        WorkerAssignmentState::Disposed("read_only_settled_worker_assignment") => {
            "read_only_settled"
        }
        WorkerAssignmentState::Disposed(_) => "disposed",
    }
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
                    states.insert(id.clone(), classify_worker_assignment_doc(doc));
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
                        states.insert(id, classify_worker_assignment_doc(doc));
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
        WorkerAssignmentState::Settled | WorkerAssignmentState::Disposed(_) => None,
        WorkerAssignmentState::Active => Some("active_worker_assignment"),
        WorkerAssignmentState::Unavailable => Some("worker_assignment_liveness_unavailable"),
    }
}

fn disposed_assignment_reason(
    entry: &WorktreeEntry,
    assignment_states: &HashMap<String, WorkerAssignmentState>,
) -> Option<&'static str> {
    let id = worker_assignment_id(entry)?;
    match assignment_states.get(&id).copied() {
        Some(WorkerAssignmentState::Disposed(reason)) => Some(reason),
        _ => None,
    }
}

fn delete_disposed_worker_branch(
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
    run_git(repo_main, &["branch", "-D", "--", short_branch], env)
        .ok()
        .is_some_and(|out| out.status.success())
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
    DisposedCleanSettled {
        wt_real: PathBuf,
        reason: &'static str,
    },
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
    NeedsCleanCheck {
        wt_real: PathBuf,
        disposed_reason: Option<&'static str>,
    },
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
    allow_unmerged_disposed: bool,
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
    if !allow_unmerged_disposed
        && !head_is_merged(
            ctx.main_checkout,
            &current_head,
            None,
            ctx.also_accept_candidate_ref,
            ctx.env,
        )?
    {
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
    allow_unmerged_disposed: bool,
    caller_cwd: Option<&Path>,
    proc_cwds_provider: &mut F,
) -> Result<VerifiedWorktreeState, &'static str>
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
{
    let _ = recheck_worktree_metadata_and_activity(
        ctx,
        allow_unmerged_disposed,
        caller_cwd,
        proc_cwds_provider,
    )?;
    if !worktree_is_clean(ctx.wt_real, ctx.env)? {
        return Err("dirty_working_tree");
    }
    // Re-check fast metadata/activity once more after `git status` completes so
    // a process started, lock taken, lease acquired, or commit created while
    // `git status` ran on a slow filesystem is still caught before removal.
    recheck_worktree_metadata_and_activity(
        ctx,
        allow_unmerged_disposed,
        caller_cwd,
        proc_cwds_provider,
    )
}

pub(crate) fn reclaim_verified_linked_worktree<F>(
    ctx: &PreRemovalContext<'_>,
    caller_cwd: Option<&Path>,
    proc_cwds_provider: &mut F,
) -> LinkedWorktreeRemoval
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
{
    reclaim_verified_linked_worktree_inner(ctx, false, caller_cwd, proc_cwds_provider)
}

fn reclaim_verified_linked_worktree_inner<F>(
    ctx: &PreRemovalContext<'_>,
    allow_unmerged_disposed: bool,
    caller_cwd: Option<&Path>,
    proc_cwds_provider: &mut F,
) -> LinkedWorktreeRemoval
where
    F: FnMut() -> Result<Vec<PathBuf>, &'static str>,
{
    let mut verified = match verify_worktree_before_removal(
        ctx,
        allow_unmerged_disposed,
        caller_cwd,
        proc_cwds_provider,
    ) {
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
        match recheck_worktree_metadata_and_activity(
            ctx,
            allow_unmerged_disposed,
            caller_cwd,
            proc_cwds_provider,
        ) {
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
    // proves the worktree has unmerged commits, unless the authoritative Worker
    // assignment carries an explicit non-retaining terminal disposition.
    let disposed_reason = match head_is_merged(
        main_checkout,
        head,
        unmerged_batch,
        also_accept_candidate_ref,
        env,
    ) {
        Ok(true) => None,
        Ok(false) => match disposed_assignment_reason(entry, assignment_states) {
            Some(reason) => Some(reason),
            None => return PreCleanClassification::Protected("unmerged_commits"),
        },
        Err(reason) => return PreCleanClassification::Protected(reason),
    };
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
    PreCleanClassification::NeedsCleanCheck {
        wt_real: wt_real.clone(),
        disposed_reason,
    }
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
        PreCleanClassification::NeedsCleanCheck {
            wt_real,
            disposed_reason,
        } => match worktree_is_clean(&wt_real, env) {
            Ok(true) => match disposed_reason {
                Some(reason) => Classification::DisposedCleanSettled { wt_real, reason },
                None => Classification::MergedCleanSettled(wt_real),
            },
            Ok(false) => Classification::Protected("dirty_working_tree"),
            Err(reason) => Classification::Protected(reason),
        },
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
        if let PreCleanClassification::NeedsCleanCheck { wt_real, .. } = &classification {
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
            Some(PreCleanClassification::NeedsCleanCheck {
                wt_real,
                disposed_reason,
            }) => match clean_results.get(idx).copied().flatten() {
                Some(Ok(true)) => match disposed_reason {
                    Some(reason) => Classification::DisposedCleanSettled {
                        wt_real: wt_real.clone(),
                        reason,
                    },
                    None => Classification::MergedCleanSettled(wt_real.clone()),
                },
                Some(Ok(false)) => Classification::Protected("dirty_working_tree"),
                Some(Err(reason)) => Classification::Protected(reason),
                None => Classification::Protected("status_probe_failed"),
            },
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
            Classification::DisposedCleanSettled { wt_real, reason } => {
                report.reclaimable += 1;
                if !options.apply {
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "reclaimable".into(),
                        reason: reason.into(),
                        action: "would_remove".into(),
                        error: None,
                    });
                    continue;
                }
                let fresh_states =
                    probe_worker_assignments(&main_checkout, env, std::slice::from_ref(entry));
                if let Some(active_reason) = active_assignment_reason(entry, &fresh_states) {
                    report.reclaimable = report.reclaimable.saturating_sub(1);
                    report.protected += 1;
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "protected".into(),
                        reason: active_reason.into(),
                        action: "keep".into(),
                        error: None,
                    });
                    continue;
                }
                if disposed_assignment_reason(entry, &fresh_states).is_none() {
                    report.reclaimable = report.reclaimable.saturating_sub(1);
                    report.protected += 1;
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "protected".into(),
                        reason: "unmerged_commits".into(),
                        action: "keep".into(),
                        error: None,
                    });
                    continue;
                }
                on_before_recheck(&wt_real);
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
                match reclaim_verified_linked_worktree_inner(
                    &ctx,
                    true,
                    caller_cwd.as_deref(),
                    &mut proc_cwds_provider,
                ) {
                    LinkedWorktreeRemoval::Protected {
                        reason: prot_reason,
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
                            reason: prot_reason.into(),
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
                        let _ = delete_disposed_worker_branch(
                            &main_checkout,
                            verified_branch.as_deref(),
                            env,
                        );
                        report.entries.push(PruneWorktreeDecision {
                            path: path_str,
                            branch: entry.branch.clone(),
                            head: entry.head.clone(),
                            status: "removed".into(),
                            reason: reason.into(),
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
                            reason: reason.into(),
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
        Classification::MergedCleanSettled(wt_real)
        | Classification::DisposedCleanSettled { wt_real, .. } => {
            if !wt_real.starts_with(&managed_root_real) {
                return Ok(false);
            }
            let allow_unmerged = disposed_assignment_reason(entry, &assignment_states).is_some();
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
            match reclaim_verified_linked_worktree_inner(
                &ctx,
                allow_unmerged,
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
#[path = "worktree_prune_tests.rs"]
mod tests;
