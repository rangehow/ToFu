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
//!   (`git status --porcelain=v1 -z --untracked-files=all` must be empty).
//! - Never touches worktrees whose `HEAD` has unmerged commits not reachable from
//!   the destination branch `HEAD` (`git merge-base --is-ancestor`).
//! - Never invokes `git worktree remove --force`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use fs2::FileExt;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{ProjectError, ProjectResult};

const SPARE_PREFIX: &str = ".spare-";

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
    cmd.output()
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

fn live_process_cwds() -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let mut cwds = Vec::new();
        let self_pid = std::process::id();
        let Ok(entries) = fs::read_dir("/proc") else {
            return cwds;
        };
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
                cwds.push(canonicalize_lossy(&target));
            }
        }
        cwds
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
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

/// Returns `Some(reason)` if an active integration creation intent or held
/// exclusive writer lease exists for this worktree path.
fn active_integration_lease_reason(
    git_common_dir: &Path,
    raw_path: &Path,
    canonical_path: Option<&Path>,
) -> Option<&'static str> {
    let meta_dir = git_common_dir.join("tofu-integration");
    if !meta_dir.is_dir() {
        return None;
    }
    for key in integration_lease_keys(raw_path, canonical_path) {
        if meta_dir.join(format!("{key}.create.json")).exists() {
            return Some("active_integration_intent");
        }
        let lock_path = meta_dir.join(format!("{key}.lock"));
        if lock_path.exists() {
            match File::options()
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
            {
                Ok(file) => match file.try_lock_exclusive() {
                    Ok(()) => {
                        let _ = FileExt::unlock(&file);
                    }
                    Err(_) => return Some("active_integration_lease"),
                },
                Err(_) => return Some("active_integration_lease"),
            }
        }
    }
    None
}

fn has_in_progress_git_operation(
    wt_real: &Path,
    env: Option<&HashMap<String, String>>,
) -> Result<bool, &'static str> {
    let out =
        run_git(wt_real, &["rev-parse", "--git-dir"], env).map_err(|_| "git_dir_probe_failed")?;
    if !out.status.success() {
        return Err("git_dir_probe_failed");
    }
    let raw = String::from_utf8(out.stdout).map_err(|_| "git_dir_probe_failed")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("git_dir_probe_failed");
    }
    let git_dir_path = Path::new(trimmed);
    let git_dir = if git_dir_path.is_absolute() {
        git_dir_path.to_path_buf()
    } else {
        wt_real.join(git_dir_path)
    };
    const MARKERS: &[&str] = &[
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ];
    Ok(MARKERS.iter().any(|marker| git_dir.join(marker).exists()))
}

fn worktree_is_clean(
    wt_real: &Path,
    env: Option<&HashMap<String, String>>,
) -> Result<bool, &'static str> {
    let out = run_git(
        wt_real,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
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
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut seen = HashSet::new();
        for head in heads {
            if seen.insert(*head) && writeln!(stdin, "{head}").is_err() {
                break;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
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
    let Ok(text) = fs::read_to_string(git_common_dir.join("packed-refs")) else {
        return names;
    };
    for line in text.lines() {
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

fn walk_regular_files_no_symlinks(dir: &Path, out: &mut Vec<PathBuf>) {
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
            out.push(path);
        }
    }
}

fn has_active_lock_file(path: &Path) -> bool {
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os).exists()
}

fn prune_empty_ref_ancestors(path: &Path, refs_root: &Path) {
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
        for file in ref_files {
            if file
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".lock"))
            {
                continue;
            }
            if has_active_lock_file(&file) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&file) else {
                continue;
            };
            if !meta.file_type().is_file() || meta.len() != 0 {
                continue;
            }
            let Ok(rel) = file.strip_prefix(&refs_dir) else {
                continue;
            };
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            let ref_name = format!("refs/{rel_posix}");
            let path_str = file.to_string_lossy().into_owned();
            if apply {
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
        let packed_refs = read_packed_ref_names(git_common_dir);
        let mut log_files = Vec::new();
        walk_regular_files_no_symlinks(&logs_refs_dir, &mut log_files);
        for file in log_files {
            if file
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".lock"))
            {
                continue;
            }
            if has_active_lock_file(&file) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&file) else {
                continue;
            };
            if !meta.file_type().is_file() || meta.len() != 0 {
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
            if loose_exists || packed_refs.contains(&ref_name) {
                continue;
            }
            let path_str = file.to_string_lossy().into_owned();
            if apply {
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

fn classify_linked_worktree(
    entry: &WorktreeEntry,
    main_checkout: &Path,
    git_common_dir: &Path,
    caller_cwd: Option<&Path>,
    proc_cwds: &[PathBuf],
    unmerged_batch: Option<&HashSet<String>>,
    also_accept_candidate_ref: bool,
    env: Option<&HashMap<String, String>>,
) -> Classification {
    if entry.bare {
        return Classification::Protected("main_checkout");
    }
    if entry.locked {
        return Classification::Protected("locked");
    }
    if entry.prunable || !entry.path.exists() {
        if let Some(reason) = active_integration_lease_reason(git_common_dir, &entry.path, None) {
            return Classification::Protected(reason);
        }
        return Classification::MissingDirectory;
    }
    let Ok(wt_real) = fs::canonicalize(&entry.path) else {
        return Classification::Protected("path_unreadable");
    };
    if wt_real == main_checkout {
        return Classification::Protected("main_checkout");
    }
    if let Some(cwd) = caller_cwd {
        if cwd == wt_real || cwd.starts_with(&wt_real) {
            return Classification::Protected("current_working_directory");
        }
    }
    if proc_cwds
        .iter()
        .any(|cwd| cwd == &wt_real || cwd.starts_with(&wt_real))
    {
        return Classification::Protected("active_process");
    }
    if wt_real
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with(SPARE_PREFIX))
    {
        return Classification::Protected("spare_pool_reserved");
    }
    if let Some(reason) =
        active_integration_lease_reason(git_common_dir, &entry.path, Some(&wt_real))
    {
        return Classification::Protected(reason);
    }
    let Some(head) = entry.head.as_deref().filter(|h| is_valid_oid(h)) else {
        return Classification::Protected("missing_head");
    };
    // Check ancestry before expensive `git status` when batch ancestry already
    // proves the worktree has unmerged commits.
    let merged = if let Some(unmerged) = unmerged_batch {
        !unmerged.contains(head)
    } else {
        match is_ancestor_of_ref(main_checkout, head, "HEAD", env) {
            Ok(val) => val,
            Err(reason) => return Classification::Protected(reason),
        }
    };
    let merged = if merged {
        true
    } else if also_accept_candidate_ref {
        matches!(
            is_ancestor_of_ref(main_checkout, head, "refs/tofu/candidate", env),
            Ok(true)
        )
    } else {
        false
    };
    if !merged {
        return Classification::Protected("unmerged_commits");
    }
    match has_in_progress_git_operation(&wt_real, env) {
        Ok(true) => return Classification::Protected("in_progress_git_operation"),
        Ok(false) => {}
        Err(reason) => return Classification::Protected(reason),
    }
    match worktree_is_clean(&wt_real, env) {
        Ok(true) => Classification::MergedCleanSettled(wt_real),
        Ok(false) => Classification::Protected("dirty_working_tree"),
        Err(reason) => Classification::Protected(reason),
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
    let (main_checkout, git_common_dir, entries) = resolve_repo_roots(checkout, env)?;
    let caller_cwd = std::env::current_dir().ok().map(|p| canonicalize_lossy(&p));
    let proc_cwds = live_process_cwds();
    let integration_root = canonicalize_lossy(&main_checkout.join("data/integration/worktrees"));

    let linked_heads: Vec<&str> = entries
        .iter()
        .skip(1)
        .filter(|entry| !entry.locked && !entry.prunable && entry.path.exists())
        .filter_map(|entry| entry.head.as_deref())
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

        let decision = classify_linked_worktree(
            entry,
            &main_checkout,
            &git_common_dir,
            caller_cwd.as_deref(),
            &proc_cwds,
            unmerged_batch.as_ref(),
            false,
            env,
        );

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
                // TOCTOU re-check immediately prior to removal (never --force).
                if !matches!(worktree_is_clean(&wt_real, env), Ok(true)) {
                    report.protected += 1;
                    report.reclaimable = report.reclaimable.saturating_sub(1);
                    report.entries.push(PruneWorktreeDecision {
                        path: path_str,
                        branch: entry.branch.clone(),
                        head: entry.head.clone(),
                        status: "protected".into(),
                        reason: "dirty_working_tree".into(),
                        action: "keep".into(),
                        error: None,
                    });
                    continue;
                }
                // Immediately reclaim gitignored Cargo `target/` cache before removing worktree.
                report.reclaimed_target_bytes = report
                    .reclaimed_target_bytes
                    .saturating_add(reclaim_worktree_target_cache(&wt_real, env));
                let wt_arg = entry.path.to_string_lossy().into_owned();
                match run_git(&main_checkout, &["worktree", "remove", "--", &wt_arg], env) {
                    Ok(out) if out.status.success() => {
                        report.removed += 1;
                        if wt_real.starts_with(&integration_root) {
                            prune_empty_ancestors_within(&wt_real, &integration_root);
                        }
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
                    Ok(out) => {
                        report.errors += 1;
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                        report.entries.push(PruneWorktreeDecision {
                            path: path_str,
                            branch: entry.branch.clone(),
                            head: entry.head.clone(),
                            status: "error".into(),
                            reason: "merged_clean_settled".into(),
                            action: "remove_failed".into(),
                            error: Some(stderr),
                        });
                    }
                    Err(err) => {
                        report.errors += 1;
                        report.entries.push(PruneWorktreeDecision {
                            path: path_str,
                            branch: entry.branch.clone(),
                            head: entry.head.clone(),
                            status: "error".into(),
                            reason: "merged_clean_settled".into(),
                            action: "remove_failed".into(),
                            error: Some(err),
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
/// Only touches linked worktrees inside `<main_checkout>/data/integration/worktrees/`:
/// - Prunes metadata for disappeared integration worktree directories.
/// - Cleanly removes any unlocked, clean, unleased, inactive integration
///   worktree that directly settled via this landing (its checked-out branch is
///   `refs/heads/<branch>`, or it is detached at the exact landed `source`
///   commit distinct from `previous_head`).
pub fn reclaim_settled_integration_worktrees_on_land(
    main_checkout: &Path,
    branch: Option<&str>,
    landed_source: Option<&str>,
    previous_head: Option<&str>,
    env: &HashMap<String, String>,
) -> usize {
    let managed_root = main_checkout.join("data/integration/worktrees");
    if !managed_root.exists() {
        return 0;
    }
    let managed_root_real = canonicalize_lossy(&managed_root);
    let Ok((repo_main, git_common_dir, entries)) = resolve_repo_roots(main_checkout, Some(env))
    else {
        return 0;
    };
    let caller_cwd = std::env::current_dir().ok().map(|p| canonicalize_lossy(&p));
    let proc_cwds = live_process_cwds();
    let expected_branch_ref = branch.filter(|b| !b.is_empty()).map(|b| {
        if b.starts_with("refs/") {
            b.to_owned()
        } else {
            format!("refs/heads/{b}")
        }
    });
    let distinct_source = landed_source
        .filter(|src| is_valid_oid(src) && previous_head.is_none_or(|prev| prev != *src));

    let mut reclaimed = 0usize;
    let mut need_prune = false;

    for entry in entries.iter().skip(1) {
        let entry_path_for_prefix = if entry.path.exists() {
            canonicalize_lossy(&entry.path)
        } else {
            entry.path.clone()
        };
        let under_managed = entry_path_for_prefix.starts_with(&managed_root_real)
            || entry.path.starts_with(&managed_root);
        if !under_managed {
            continue;
        }
        if entry.prunable || !entry.path.exists() {
            if !entry.locked
                && active_integration_lease_reason(&git_common_dir, &entry.path, None).is_none()
            {
                need_prune = true;
            }
            continue;
        }
        let branch_matches = expected_branch_ref
            .as_deref()
            .is_some_and(|expected| entry.branch.as_deref() == Some(expected));
        let detached_source_matches =
            entry.detached && distinct_source.is_some_and(|src| entry.head.as_deref() == Some(src));
        if !branch_matches && !detached_source_matches {
            continue;
        }
        let Classification::MergedCleanSettled(wt_real) = classify_linked_worktree(
            entry,
            &repo_main,
            &git_common_dir,
            caller_cwd.as_deref(),
            &proc_cwds,
            None,
            false,
            Some(env),
        ) else {
            continue;
        };
        if !wt_real.starts_with(&managed_root_real) {
            continue;
        }
        let _ = reclaim_worktree_target_cache(&wt_real, Some(env));
        let wt_arg = entry.path.to_string_lossy().into_owned();
        if let Ok(out) = run_git(
            &repo_main,
            &["worktree", "remove", "--", &wt_arg],
            Some(env),
        ) {
            if out.status.success() {
                reclaimed += 1;
                need_prune = true;
                prune_empty_ancestors_within(&wt_real, &managed_root_real);
            }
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
    let Some(entry) = entries.iter().skip(1).find(|entry| {
        entry.path == workspace_path
            || (entry.path.exists() && canonicalize_lossy(&entry.path) == target_canon)
    }) else {
        if !workspace_path.exists() {
            let _ = run_git(&repo_main, &["worktree", "prune", "--expire=now"], None);
        }
        return Ok(false);
    };

    let caller_cwd = std::env::current_dir().ok().map(|p| canonicalize_lossy(&p));
    let proc_cwds = live_process_cwds();
    match classify_linked_worktree(
        entry,
        &repo_main,
        &git_common_dir,
        caller_cwd.as_deref(),
        &proc_cwds,
        None,
        true,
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
            let _ = reclaim_worktree_target_cache(&wt_real, None);
            let wt_arg = entry.path.to_string_lossy().into_owned();
            let out = run_git(&repo_main, &["worktree", "remove", "--", &wt_arg], None)
                .map_err(ProjectError::runtime)?;
            if !out.status.success() {
                return Ok(false);
            }
            let _ = run_git(&repo_main, &["worktree", "prune", "--expire=now"], None);
            prune_empty_ancestors_within(&wt_real, &managed_root_real);
            Ok(true)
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
}
