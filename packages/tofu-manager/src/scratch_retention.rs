//! Legacy scratch reclamation for the host lifecycle manager.
//!
//! The resident engine now owns managed scratch under `<data-root>/scratch`
//! (`tofu-core-rs::engine::scratch`). Directories that predate that owner have
//! no kernel-identity marker, so this migration pass removes only this user's
//! top-level `tofu-*` directories that are:
//!
//! * older than a legacy grace period (scratch created before the managed
//!   root existed), and
//! * not referenced by any live process (`cwd`, open fd, or
//!   `TMPDIR`/`TMP`/`TEMP`).
//!
//! It never runs on a timer inside the request path: the manager requests one
//! detached sweep per maintenance interval, and a running sweep is never
//! duplicated. Once the managed root is the only producer, this module has
//! nothing to remove.

use crate::child::{self, CaptureError, CaptureSpec};
use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// `/dev/shm` is RAM; reclaim abandoned legacy directories sooner.
pub const SHM_GRACE: Duration = Duration::from_secs(2 * 60 * 60);
/// `/tmp` and `/var/tmp` live on disk; keep a day-scale migration grace.
pub const TMP_GRACE: Duration = Duration::from_secs(12 * 60 * 60);
/// One host sweep per hour; the manager calls this from its existing monitor.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

const LEGACY_PREFIX: &str = "tofu-";
/// Sidecar metadata written by `checkpoint_git.rs` inside each shadow-checkpoint store.
pub const SHADOW_WORKSPACE_META_FILE: &str = "workspace.json";
const MAX_GIT_POINTER_BYTES: u64 = 4096;
const MAX_SHADOW_META_BYTES: u64 = 16 * 1024;
const NESTED_WORKTREE_SCAN_DEPTH: usize = 4;
/// Matches `data/releases/` retention (`current` + 3 newest = current + previous 2 when current is newest).
const RELEASE_HISTORY_KEEP: usize = 3;

static RUNNING: AtomicBool = AtomicBool::new(false);

fn active_project_sweeps() -> &'static Mutex<HashSet<PathBuf>> {
    static ACTIVE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepReport {
    pub removed: usize,
    pub kept_live: usize,
    pub kept_young: usize,
    pub failed: usize,
}

impl SweepReport {
    pub fn is_empty(&self) -> bool {
        self.removed == 0 && self.failed == 0
    }
}

fn owned_by_current_user(_metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        _metadata.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_placement_root_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(LEGACY_PREFIX) else {
        return false;
    };
    let Some((uid, tail)) = rest.split_once('-') else {
        return false;
    };
    !uid.is_empty() && uid.bytes().all(|byte| byte.is_ascii_digit()) && !tail.is_empty()
}

fn contains_git_marker(path: &Path) -> bool {
    fn walk(path: &Path, depth: usize) -> bool {
        if path.join(".git").exists() || path.join(".repository").exists() {
            return true;
        }
        if depth >= 3 {
            return false;
        }
        let Ok(entries) = fs::read_dir(path) else {
            return false;
        };
        entries.flatten().any(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir()) && walk(&entry.path(), depth + 1)
        })
    }
    walk(path, 0)
}

/// Only shapes that are provably reconstructible: a Cargo cache directory, a
/// `tempfile`-suffixed scratch directory, or a parent holding one of those.
/// A task checkout, lane spare, registered workspace root, or alert state
/// directory is never a candidate.
fn looks_reclaimable(path: &Path, name: &str) -> bool {
    if name.starts_with("tofu-oob-alert-") || name.starts_with("tofu-test-bundle-cache-") {
        return false;
    }
    if is_placement_root_name(name) {
        return false;
    }
    let tagged = path.join("CACHEDIR.TAG").is_file()
        || fs::read_dir(path).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().join("CACHEDIR.TAG").is_file())
        });
    let tempfile_suffix = name.rsplit_once('.').is_some_and(|(_, suffix)| {
        suffix.len() == 6 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    });
    if !tagged && !tempfile_suffix {
        return false;
    }
    !contains_git_marker(path)
}

fn candidate(entry: &fs::DirEntry, now: SystemTime, grace: Duration) -> Option<bool> {
    let name = entry.file_name();
    let name = name.to_str()?;
    if !name.starts_with(LEGACY_PREFIX) {
        return None;
    }
    if !looks_reclaimable(&entry.path(), name) {
        return None;
    }
    let metadata = entry.metadata().ok()?;
    if !metadata.is_dir() || !owned_by_current_user(&metadata) {
        return None;
    }
    let modified = metadata.modified().ok()?;
    let age = now.duration_since(modified).unwrap_or_default();
    if age < grace {
        return Some(false);
    }
    Some(!tofu_process_identity::path_reference::references(
        &entry.path(),
    ))
}

/// Remove abandoned legacy `tofu-*` directories under one root.
pub fn sweep_root(root: &Path, now: SystemTime, grace: Duration) -> SweepReport {
    let mut report = SweepReport::default();
    let Ok(entries) = fs::read_dir(root) else {
        return report;
    };
    for entry in entries.flatten() {
        match candidate(&entry, now, grace) {
            Some(true) => {
                if fs::remove_dir_all(entry.path()).is_ok() {
                    report.removed += 1;
                } else {
                    report.failed += 1;
                }
            }
            Some(false) => {
                if tofu_process_identity::path_reference::references(&entry.path()) {
                    report.kept_live += 1;
                } else {
                    report.kept_young += 1;
                }
            }
            None => {}
        }
    }
    report
}

/// The host's legacy roots: tmpfs first (RAM pressure), then disk temporaries.
pub fn legacy_roots() -> Vec<(PathBuf, Duration)> {
    let mut roots = Vec::new();
    for (path, grace) in [
        ("/dev/shm", SHM_GRACE),
        ("/tmp", TMP_GRACE),
        ("/var/tmp", TMP_GRACE),
    ] {
        let path = PathBuf::from(path);
        if path.is_dir() {
            roots.push((path, grace));
        }
    }
    roots
}

/// Sweep every host legacy root once. Returns the combined report.
pub fn sweep_legacy(now: SystemTime) -> SweepReport {
    let mut total = SweepReport::default();
    for (root, grace) in legacy_roots() {
        let report = sweep_root(&root, now, grace);
        total.removed += report.removed;
        total.kept_live += report.kept_live;
        total.kept_young += report.kept_young;
        total.failed += report.failed;
    }
    total
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ShadowCheckpointSweepReport {
    pub removed: usize,
    pub kept_live: usize,
    pub kept_unknown: usize,
    pub compacted: usize,
    pub failed: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ManagerReleaseSweepReport {
    pub removed: usize,
    pub kept: usize,
    pub failed: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeSweepReport {
    pub repos_scanned: usize,
    pub scanned: usize,
    pub protected: usize,
    pub removed: usize,
    pub pruned_metadata: usize,
    pub repaired_corrupt_refs: usize,
    pub errors: usize,
    pub cli_missing: bool,
}

fn canonicalize_lossy(path: &Path) -> PathBuf {
    crate::win32::canonical_path(path)
}

fn read_small_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
    crate::json::read_regular_nofollow_bounded(path, max_bytes)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

/// Compute the 32-hex shadow-checkpoint directory name for `workspace`
/// (matches `checkpoint_git::shadow_store_dir`).
pub fn shadow_workspace_hash(workspace: &str) -> String {
    let digest = Sha256::digest(workspace.as_bytes());
    hex::encode(&digest[..16])
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn store_lock_is_held(store_dir: &Path) -> bool {
    let lock_path = store_dir.join(".lock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        if !file.metadata().is_ok_and(|meta| meta.file_type().is_file()) {
            return true;
        }
        // SAFETY: `file` is a valid open descriptor owned by this scope.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            false
        } else {
            true
        }
    }
    #[cfg(windows)]
    {
        match fs::symlink_metadata(&lock_path) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
        let file = match File::options().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        if !file.metadata().is_ok_and(|meta| meta.file_type().is_file()) {
            return true;
        }
        crate::win32::lock_file(&file, true, true).is_err()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = lock_path;
        false
    }
}

fn shadow_git_dir_has_transient_activity(git_dir: &Path) -> bool {
    if git_dir.join("gc.pid").exists() {
        return true;
    }
    fs::read_dir(git_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.starts_with("tmp-idx-")
                    || name.starts_with("tmp-http-idx-")
                    || name.ends_with(".lock")
            })
        })
    })
}

fn compact_shadow_git_dir(
    git_program: &OsStr,
    git_dir: &Path,
    timeout: f64,
    git_available: &mut bool,
) -> bool {
    if !*git_available {
        return false;
    }
    match child::run_captured(CaptureSpec {
        program: git_program,
        args: vec![
            OsString::from("-c"),
            OsString::from("gc.autoDetach=false"),
            OsString::from("--git-dir"),
            git_dir.as_os_str().to_os_string(),
            OsString::from("gc"),
            OsString::from("--auto"),
            OsString::from("--quiet"),
        ],
        cwd: None,
        env_clear: false,
        envs: vec![
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
            (
                OsString::from("GIT_CONFIG_GLOBAL"),
                OsString::from("/dev/null"),
            ),
            (OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")),
        ],
        timeout,
        stdin: None,
        cancel: None,
    }) {
        Ok(out) => out.status.success(),
        Err(CaptureError::Spawn(err)) if err.kind() == io::ErrorKind::NotFound => {
            *git_available = false;
            false
        }
        Err(_) => false,
    }
}

/// Fail-closed sweep of `<data_root>/shadow-checkpoints/<32-hex>`.
///
/// Deletes an entry ONLY when:
/// - `workspace.json` is a direct regular file naming an absolute `workspace`
///   whose `sha256[..16]` hex equals the entry's directory name,
/// - `workspace` does not overlap `store_dir` and is not `/`,
/// - no live process references `store_dir` and `.lock` is not held, and
/// - `symlink_metadata(workspace)` reports `ErrorKind::NotFound`.
///
/// Entries without a verified `workspace.json` are skipped untouched
/// (`kept_unknown`). Entries whose workspace still exists are preserved and
/// compacted fail-soft via `git -c gc.autoDetach=false gc --auto --quiet`.
pub fn sweep_shadow_checkpoints(data_root: &Path) -> ShadowCheckpointSweepReport {
    let mut report = ShadowCheckpointSweepReport::default();
    let root = data_root.join("shadow-checkpoints");
    let Ok(entries) = fs::read_dir(&root) else {
        return report;
    };
    let mut git_available = true;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let store_dir = entry.path();
        let Ok(meta) = fs::symlink_metadata(&store_dir) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        if !is_lower_hex(name_str, 32) {
            report.kept_unknown += 1;
            continue;
        }
        let Some(meta_text) = read_small_regular_file(
            &store_dir.join(SHADOW_WORKSPACE_META_FILE),
            MAX_SHADOW_META_BYTES,
        ) else {
            report.kept_unknown += 1;
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&meta_text) else {
            report.kept_unknown += 1;
            continue;
        };
        let Some(workspace_str) = parsed
            .get("workspace")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            report.kept_unknown += 1;
            continue;
        };
        if shadow_workspace_hash(workspace_str) != name_str {
            report.kept_unknown += 1;
            continue;
        }
        let ws_path = Path::new(workspace_str);
        if !ws_path.is_absolute() || ws_path == Path::new("/") {
            report.kept_unknown += 1;
            continue;
        }
        let canon_store = canonicalize_lossy(&store_dir);
        if tofu_process_identity::path_reference::references(&store_dir)
            || store_lock_is_held(&store_dir)
        {
            report.kept_live += 1;
            continue;
        }
        match fs::symlink_metadata(ws_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if canon_store.starts_with(ws_path) {
                    report.kept_unknown += 1;
                    continue;
                }
                if store_lock_is_held(&store_dir) {
                    report.kept_live += 1;
                    continue;
                }
                match fs::remove_dir_all(&store_dir) {
                    Ok(()) => report.removed += 1,
                    Err(_) => report.failed += 1,
                }
            }
            Ok(_) => {
                report.kept_live += 1;
                let git_dir = store_dir.join("git");
                if git_available
                    && git_dir.join("HEAD").is_file()
                    && !shadow_git_dir_has_transient_activity(&git_dir)
                    && compact_shadow_git_dir(
                        OsStr::new("git"),
                        &git_dir,
                        crate::native_engine::GIT_TIMEOUT_SECS,
                        &mut git_available,
                    )
                {
                    report.compacted += 1;
                }
            }
            Err(_) => {
                // Fail closed on EACCES/EIO/etc.
                report.kept_live += 1;
            }
        }
    }
    report
}

fn live_process_exe_paths() -> HashSet<PathBuf> {
    let mut exes = HashSet::new();
    #[cfg(target_os = "linux")]
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            {
                if let Ok(target) = fs::read_link(entry.path().join("exe")) {
                    exes.insert(canonicalize_lossy(&target));
                }
            }
        }
    }
    exes
}

fn sweep_manager_releases_with_running(
    data_root: &Path,
    running_dir: Option<&Path>,
) -> ManagerReleaseSweepReport {
    let mut report = ManagerReleaseSweepReport::default();
    let releases = data_root.join("releases");
    let Ok(current) =
        fs::canonicalize(releases.join("manager-current")).map(crate::win32::normalize_path)
    else {
        return report;
    };
    let manager_dir = releases.join("manager");
    let Ok(entries) = fs::read_dir(&manager_dir) else {
        return report;
    };
    let mut slots: Vec<(PathBuf, SystemTime)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            if !is_hex(name_str, 64) {
                return None;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            if !meta.file_type().is_dir() {
                return None;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            Some((path, mtime))
        })
        .collect();
    if slots.is_empty() {
        return report;
    }
    slots.sort_by_key(|a| std::cmp::Reverse(a.1));
    let mut keep = BTreeSet::new();
    keep.insert(current);
    if let Some(dir) = running_dir {
        keep.insert(canonicalize_lossy(dir));
    }
    for (path, _) in slots.iter().take(RELEASE_HISTORY_KEEP) {
        keep.insert(canonicalize_lossy(path));
    }
    let live_exes = live_process_exe_paths();
    for (path, _) in slots {
        let real = canonicalize_lossy(&path);
        if keep.contains(&real)
            || tofu_process_identity::path_reference::references(&real)
            || live_exes.iter().any(|exe| exe.starts_with(&real))
        {
            report.kept += 1;
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => report.removed += 1,
            Err(_) => report.failed += 1,
        }
    }
    report
}

/// Trim old `<data_root>/releases/manager/<64-hex>` directories, preserving
/// `manager-current`, the executing manager's own directory, the 3 newest
/// slots (current + previous 2 when current is newest), and any directory
/// referenced by a live process.
pub fn sweep_manager_releases(data_root: &Path) -> ManagerReleaseSweepReport {
    let running_path = &crate::self_image::SelfImage::current().path;
    let running_dir = (!running_path.is_empty())
        .then(|| Path::new(running_path).parent())
        .flatten();
    sweep_manager_releases_with_running(data_root, running_dir)
}

fn worktree_parent_repo_from_gitfile(wt_dir: &Path) -> Option<PathBuf> {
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
    let common = if let Some(common_raw) =
        read_small_regular_file(&resolved_gitdir.join("commondir"), MAX_GIT_POINTER_BYTES)
    {
        let trimmed = common_raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let common_path = Path::new(trimmed);
        let resolved = if common_path.is_absolute() {
            canonicalize_lossy(common_path)
        } else {
            canonicalize_lossy(&resolved_gitdir.join(common_path))
        };
        resolved.is_dir().then_some(resolved)?
    } else if resolved_gitdir
        .parent()
        .and_then(|parent| parent.file_name())
        .is_some_and(|name| name == "worktrees")
    {
        let parent = resolved_gitdir.parent()?.parent()?;
        parent.is_dir().then(|| canonicalize_lossy(parent))?
    } else {
        return None;
    };
    if common.file_name().is_some_and(|name| name == ".git") {
        let repo = common.parent()?;
        repo.is_dir().then(|| canonicalize_lossy(repo))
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
        if name_str.starts_with(".removing-")
            || name_str.starts_with(".spare-")
            || matches!(name_str, ".git" | "target" | "node_modules")
        {
            continue;
        }
        if path.join(".git").exists() {
            if let Some(repo) = worktree_parent_repo_from_gitfile(&path) {
                repos.insert(repo);
            }
            continue;
        }
        scan_worktree_tree_for_repos(&path, remaining_depth - 1, repos);
    }
}

/// Discover every distinct parent Git repo referenced under `data_root`
/// (mirrors `tofu_project::worktree_prune::discover_worktree_parent_repos`
/// without pulling `tofu-project` into `tofu-manager`'s minimal dependency graph).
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
                || name_str.starts_with(".removing-")
                || name_str.starts_with(".spare-")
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
    if let Some(parent) = primary.parent() {
        scan_worktree_tree_for_repos(
            &parent.join(".tofu-worktrees"),
            NESTED_WORKTREE_SCAN_DEPTH,
            &mut discovered,
        );
    }
    if let Some(data_parent) = canonicalize_lossy(data_root).parent() {
        let sibling_wt = data_parent.join(".tofu-worktrees");
        if primary
            .parent()
            .is_none_or(|p| p.join(".tofu-worktrees") != sibling_wt)
        {
            scan_worktree_tree_for_repos(&sibling_wt, NESTED_WORKTREE_SCAN_DEPTH, &mut discovered);
        }
    }
    discovered.remove(&primary);
    let mut out = Vec::with_capacity(discovered.len() + 1);
    out.push(primary);
    out.extend(discovered);
    out
}

fn run_worktree_prune(
    binary: &Path,
    prefix_args: &[&str],
    repo: &Path,
    envs: &[(OsString, OsString)],
    timeout: f64,
    report: &mut WorktreeSweepReport,
) {
    let mut args: Vec<OsString> = prefix_args.iter().map(OsString::from).collect();
    args.extend([
        OsString::from("prune-worktrees"),
        OsString::from("--apply"),
        OsString::from("--into"),
        repo.as_os_str().to_os_string(),
        OsString::from("--json"),
    ]);
    match child::run_captured(CaptureSpec {
        program: binary.as_os_str(),
        args,
        cwd: None,
        env_clear: true,
        envs: envs.to_vec(),
        timeout,
        stdin: None,
        cancel: None,
    }) {
        Ok(out) if out.status.success() => {
            if let Ok(parsed) = serde_json::from_slice::<Value>(&out.stdout) {
                report.scanned +=
                    parsed.get("scanned").and_then(Value::as_u64).unwrap_or(0) as usize;
                report.protected +=
                    parsed.get("protected").and_then(Value::as_u64).unwrap_or(0) as usize;
                report.removed +=
                    parsed.get("removed").and_then(Value::as_u64).unwrap_or(0) as usize;
                report.pruned_metadata += parsed
                    .get("prunedMetadata")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                report.repaired_corrupt_refs += parsed
                    .get("repairedCorruptRefs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                report.errors += parsed.get("errors").and_then(Value::as_u64).unwrap_or(0) as usize;
            }
        }
        Ok(out) => {
            report.errors += 1;
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            crate::mlog!(
                Warning,
                "worktree prune sweep failed for repo={} (exit {:?}): {stderr}",
                repo.display(),
                out.status.code()
            );
        }
        Err(CaptureError::Spawn(err) | CaptureError::Setup(err)) => {
            report.errors += 1;
            crate::mlog!(
                Warning,
                "worktree prune sweep could not spawn {} for repo={}: {err}",
                binary.display(),
                repo.display()
            );
        }
        Err(err) => {
            report.errors += 1;
            crate::mlog!(
                Warning,
                "worktree prune sweep failed for {} on repo={}: {err}",
                binary.display(),
                repo.display()
            );
        }
    }
}

/// Run fail-closed multi-repo `prune-worktrees --apply` via `tofu-project-cli`
/// (falling back to `tofu project`). Always fail-soft.
pub fn sweep_worktrees(
    project: &Path,
    source_root: &Path,
    data_root: &Path,
) -> WorktreeSweepReport {
    let mut report = WorktreeSweepReport::default();
    let repos: Vec<PathBuf> = discover_worktree_parent_repos(data_root, project)
        .into_iter()
        .filter(|repo| repo.join(".git").exists() || repo.join("HEAD").is_file())
        .collect();
    if repos.is_empty() {
        return report;
    }
    let mut env = crate::envpolicy::process_environment();
    env.insert(
        "TOFU_DATA_DIR".to_owned(),
        data_root.to_string_lossy().into_owned(),
    );
    let (binary, prefix_args): (PathBuf, &[&str]) =
        if let Some(cli) = crate::server_binary::discover_project_cli(project, source_root, &env) {
            (cli, &[])
        } else if let Some(tofu) = crate::server_binary::discover_tofu(project, source_root, &env) {
            (tofu, &["project"])
        } else {
            report.cli_missing = true;
            return report;
        };

    let env_pairs: Vec<(OsString, OsString)> = env
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
    for repo in repos {
        report.repos_scanned += 1;
        run_worktree_prune(
            &binary,
            prefix_args,
            &repo,
            &env_pairs,
            crate::native_engine::GIT_TIMEOUT_SECS,
            &mut report,
        );
    }
    report
}

struct LegacySweepGuard;
impl Drop for LegacySweepGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

struct ProjectSweepGuard(PathBuf);
impl Drop for ProjectSweepGuard {
    fn drop(&mut self) {
        active_project_sweeps()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

fn run_legacy_sweep_once() {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _guard = LegacySweepGuard;
    let report = sweep_legacy(SystemTime::now());
    if !report.is_empty() {
        crate::mlog!(
            Info,
            "scratch sweep: removed={} kept_live={} kept_young={} failed={}",
            report.removed,
            report.kept_live,
            report.kept_young,
            report.failed
        );
    }
}

/// Request one detached host sweep. Returns false when a sweep is already in
/// flight, so a slow cleanup never stacks monitor passes.
pub fn request_sweep() -> bool {
    if RUNNING.load(Ordering::SeqCst) {
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name("tofu-scratch-sweep".into())
        .spawn(run_legacy_sweep_once);
    if spawned.is_err() {
        crate::mlog!(Warning, "scratch sweep thread could not start");
    }
    spawned.is_ok()
}

/// Request one detached maintenance sweep for a managed project on the
/// existing `SCRATCH_MAINTENANCE_SECONDS` cadence: legacy `/tmp` scratch,
/// fail-closed multi-repo `prune-worktrees`, `shadow-checkpoints` cleanup/GC,
/// and old `data/releases/manager/` trimming. Returns `false` when a sweep for
/// the same `data_root` is already in flight.
pub fn request_project_sweep(
    project: PathBuf,
    source_root: PathBuf,
    data_root: PathBuf,
    releases_data_root: PathBuf,
) -> bool {
    let key = canonicalize_lossy(&data_root);
    {
        let mut active = active_project_sweeps()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !active.insert(key.clone()) {
            return false;
        }
    }
    let guard_key = key.clone();
    let spawned = std::thread::Builder::new()
        .name("tofu-scratch-sweep".into())
        .spawn(move || {
            let _guard = ProjectSweepGuard(guard_key);
            run_legacy_sweep_once();

            let wt = sweep_worktrees(&project, &source_root, &data_root);
            if wt.cli_missing {
                crate::mlog!(
                    Warning,
                    "worktree prune sweep skipped: neither tofu-project-cli nor tofu binary found for {}",
                    project.display()
                );
            } else if wt.repos_scanned > 0
                || wt.scanned > 0
                || wt.protected > 0
                || wt.removed > 0
                || wt.pruned_metadata > 0
                || wt.repaired_corrupt_refs > 0
                || wt.errors > 0
            {
                crate::mlog!(
                    Info,
                    "worktree prune sweep: repos={} scanned={} protected={} removed={} pruned_metadata={} repaired_corrupt_refs={} errors={}",
                    wt.repos_scanned,
                    wt.scanned,
                    wt.protected,
                    wt.removed,
                    wt.pruned_metadata,
                    wt.repaired_corrupt_refs,
                    wt.errors
                );
            }

            let shadows = sweep_shadow_checkpoints(&data_root);
            if shadows.removed > 0 || shadows.failed > 0 {
                crate::mlog!(
                    Info,
                    "shadow-checkpoints sweep: removed={} kept_live={} kept_unknown={} compacted={} failed={}",
                    shadows.removed,
                    shadows.kept_live,
                    shadows.kept_unknown,
                    shadows.compacted,
                    shadows.failed
                );
            }

            let mgr_releases = sweep_manager_releases(&releases_data_root);
            if mgr_releases.removed > 0 || mgr_releases.failed > 0 {
                crate::mlog!(
                    Info,
                    "manager-releases sweep: removed={} kept={} failed={}",
                    mgr_releases.removed,
                    mgr_releases.kept,
                    mgr_releases.failed
                );
            }
        });
    if spawned.is_err() {
        active_project_sweeps()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
        crate::mlog!(Warning, "scratch sweep thread could not start");
    }
    spawned.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tofu-legacy-sweep-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn old_dir(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("artifact"), b"bytes").unwrap();
        fs::write(
            path.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let old = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
        let file = fs::File::open(&path).unwrap();
        file.set_modified(old).unwrap();
        path
    }

    #[test]
    fn only_old_unreferenced_tofu_directories_are_removed() {
        let root = temp_root("remove");
        let old = old_dir(&root, "tofu-old");
        let other = old_dir(&root, "keep-old");
        let young = root.join("tofu-young");
        fs::create_dir_all(&young).unwrap();
        let report = sweep_root(&root, SystemTime::now(), TMP_GRACE);
        assert_eq!(report.removed, 1);
        assert!(!old.exists());
        assert!(other.exists());
        assert!(young.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_live_tmpdir_keeps_its_legacy_directory() {
        let root = temp_root("live");
        let live = old_dir(&root, "tofu-live");
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .env("TMPDIR", &live)
            .spawn()
            .unwrap();
        let report = sweep_root(&root, SystemTime::now(), TMP_GRACE);
        assert_eq!(report.removed, 0);
        assert_eq!(report.kept_live, 1);
        assert!(live.exists());
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn worktrees_and_placement_roots_are_never_removed() {
        let root = temp_root("protected");
        let worktree = old_dir(&root, "tofu-worktree.ABC123");
        fs::write(worktree.join(".git"), b"gitdir: elsewhere\n").unwrap();
        let placement = old_dir(&root, "tofu-1000-workspaces");
        let checkout = placement.join("u1");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join(".git"), b"gitdir: elsewhere\n").unwrap();
        let report = sweep_root(&root, SystemTime::now(), TMP_GRACE);
        assert_eq!(report.removed, 0);
        assert!(worktree.exists());
        assert!(placement.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_parent_of_cargo_targets_is_reclaimable_without_its_own_tag() {
        let root = temp_root("parent-target");
        let parent = root.join("tofu-native-outbox-server");
        let debug = parent.join("debug");
        fs::create_dir_all(&debug).unwrap();
        fs::write(
            debug.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let old = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
        let file = fs::File::open(&parent).unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        let report = sweep_root(&root, SystemTime::now(), TMP_GRACE);
        assert_eq!(report.removed, 1);
        assert!(!parent.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sweep_shadow_checkpoints_removes_deleted_workspace_and_preserves_live_and_unknown() {
        let root = temp_root("shadow-checkpoints");
        let data_root = root.join("data");
        let shadows = data_root.join("shadow-checkpoints");
        fs::create_dir_all(&shadows).unwrap();

        let write_entry = |ws: &Path| -> PathBuf {
            let ws_str = ws.to_string_lossy().into_owned();
            let dir = shadows.join(shadow_workspace_hash(&ws_str));
            fs::create_dir_all(dir.join("git")).unwrap();
            let _ = Command::new("git")
                .args(["init", "--bare", "--quiet"])
                .arg(dir.join("git"))
                .status();
            fs::write(dir.join("checkpoints.json"), b"[]").unwrap();
            fs::write(
                dir.join(SHADOW_WORKSPACE_META_FILE),
                serde_json::json!({"workspace": ws_str, "updated_at_ms": 1_700_000_000_000u64})
                    .to_string(),
            )
            .unwrap();
            dir
        };

        // 1. Live workspace -> preserved and compacted (when git is present).
        let live_ws = root.join("live-ws");
        fs::create_dir_all(&live_ws).unwrap();
        let live_entry = write_entry(&live_ws);

        // 2. Self-contained live workspace (contains data_root itself, like ToFu) -> preserved.
        let self_entry = write_entry(&root);

        // 3. Deleted workspace -> removed.
        let dead_ws = root.join("deleted-ws");
        let dead_entry = write_entry(&dead_ws);

        // 4. Legacy entry without workspace.json -> preserved (fail-closed).
        let legacy_entry = shadows.join("0123456789abcdef0123456789abcdef");
        fs::create_dir_all(&legacy_entry).unwrap();
        fs::write(legacy_entry.join("checkpoints.json"), b"[]").unwrap();

        // 5. Hash-mismatched workspace.json pointing at missing path -> preserved (fail-closed).
        let spoof_entry = shadows.join("fedcba9876543210fedcba9876543210");
        fs::create_dir_all(&spoof_entry).unwrap();
        fs::write(
            spoof_entry.join(SHADOW_WORKSPACE_META_FILE),
            serde_json::json!({"workspace": dead_ws.to_string_lossy()}).to_string(),
        )
        .unwrap();

        // 6. Locked deleted workspace -> preserved.
        #[cfg(unix)]
        let (_lock_file, locked_entry) = {
            use std::os::unix::io::AsRawFd;
            let locked_ws = root.join("locked-deleted-ws");
            let entry = write_entry(&locked_ws);
            let f = fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(entry.join(".lock"))
                .unwrap();
            assert_eq!(
                unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
            (f, entry)
        };

        let report = sweep_shadow_checkpoints(&data_root);
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(report.kept_unknown, 2, "{report:?}");
        assert!(!dead_entry.exists());
        assert!(live_entry.is_dir());
        assert!(self_entry.is_dir());
        assert!(legacy_entry.is_dir());
        assert!(spoof_entry.is_dir());
        #[cfg(unix)]
        assert!(locked_entry.is_dir());

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn sweep_manager_releases_keeps_current_running_and_newest_three() {
        let root = temp_root("mgr-releases");
        let data_root = root.join("data");
        let mgr_dir = data_root.join("releases/manager");
        fs::create_dir_all(&mgr_dir).unwrap();
        let non_hex = mgr_dir.join("notes");
        fs::create_dir_all(&non_hex).unwrap();

        let base = SystemTime::now() - Duration::from_secs(3600);
        let mut slots = Vec::new();
        for (idx, ch) in ['a', 'b', 'c', 'd', 'e', 'f'].into_iter().enumerate() {
            let slot = mgr_dir.join(ch.to_string().repeat(64));
            fs::create_dir_all(&slot).unwrap();
            let f = fs::File::open(&slot).unwrap();
            f.set_modified(base + Duration::from_secs((idx as u64) * 60))
                .unwrap();
            slots.push(slot);
        }
        // `manager-current` points at slot `b` (older), `running_dir` is `a` (oldest);
        // `d`, `e`, `f` are the 3 newest -> only `c` is removed.
        std::os::unix::fs::symlink(&slots[1], data_root.join("releases/manager-current")).unwrap();
        let report = sweep_manager_releases_with_running(&data_root, Some(&slots[0]));
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.kept, 5, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(slots[0].is_dir());
        assert!(slots[1].is_dir());
        assert!(!slots[2].exists());
        assert!(slots[3].is_dir());
        assert!(slots[4].is_dir());
        assert!(slots[5].is_dir());
        assert!(non_hex.is_dir());

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn shadow_git_gc_latches_not_found_and_survives_timeout() {
        let root = temp_root("shadow-git-gc");
        let git_dir = root.join("git");
        fs::create_dir_all(&git_dir).unwrap();

        let mut git_available = true;
        assert!(!compact_shadow_git_dir(
            OsStr::new("/nonexistent/tofu-missing-git"),
            &git_dir,
            5.0,
            &mut git_available,
        ));
        assert!(
            !git_available,
            "ErrorKind::NotFound must flip git_available to false"
        );

        let marker = root.join("should-not-run");
        let fake_git = root.join("fake-git");
        crate::write_executable(
            &fake_git,
            &format!("#!/bin/sh\ntouch {}\n", marker.display()),
        );
        assert!(!compact_shadow_git_dir(
            fake_git.as_os_str(),
            &git_dir,
            5.0,
            &mut git_available,
        ));
        assert!(!marker.exists(), "git_available=false must skip spawning");

        let hanging_git = root.join("hanging-git");
        crate::write_executable(&hanging_git, "#!/bin/sh\nsleep 60 &\nwait\n");
        let mut available_after_timeout = true;
        assert!(!compact_shadow_git_dir(
            hanging_git.as_os_str(),
            &git_dir,
            0.25,
            &mut available_after_timeout,
        ));
        assert!(
            available_after_timeout,
            "timeout must not latch git_available to false"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_prune_separates_stderr_preserves_env_clear_and_times_out() {
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let root = temp_root("worktree-prune");
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let cli = root.join("fake-cli");
        crate::write_executable(
            &cli,
            concat!(
                "#!/bin/sh\n",
                "echo 'warning: unrelated stderr' >&2\n",
                "if [ -n \"${CARGO_PKG_NAME:-}\" ] || [ -n \"${HOME:-}\" ] || [ \"${TOFU_DATA_DIR:-}\" != \"/expected/data\" ]; then exit 7; fi\n",
                "printf '{\"removed\":2,\"prunedMetadata\":1,\"repairedCorruptRefs\":3,\"errors\":0}\\n'\n",
            ),
        );
        let envs = vec![(
            OsString::from("TOFU_DATA_DIR"),
            OsString::from("/expected/data"),
        )];
        let mut report = WorktreeSweepReport::default();
        run_worktree_prune(&cli, &[], &repo, &envs, 5.0, &mut report);
        assert_eq!(report.removed, 2, "{report:?}");
        assert_eq!(report.pruned_metadata, 1, "{report:?}");
        assert_eq!(report.repaired_corrupt_refs, 3, "{report:?}");
        assert_eq!(report.errors, 0, "{report:?}");

        let hanging_cli = root.join("hanging-cli");
        crate::write_executable(&hanging_cli, "#!/bin/sh\nsleep 60 &\nwait\n");
        let started = std::time::Instant::now();
        run_worktree_prune(&hanging_cli, &[], &repo, &envs, 0.25, &mut report);
        assert!(started.elapsed().as_secs_f64() < 5.0);
        assert_eq!(report.errors, 1, "{report:?}");

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn read_small_regular_file_rejects_symlink_fifo_and_oversized() {
        let root = temp_root("small-regular-file");
        let regular = root.join("regular.txt");
        fs::write(&regular, "ok").unwrap();
        assert_eq!(read_small_regular_file(&regular, 2).as_deref(), Some("ok"));
        assert_eq!(read_small_regular_file(&regular, 1), None);

        let link = root.join("link.txt");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert_eq!(read_small_regular_file(&link, 16), None);

        let fifo = root.join("pipe.txt");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        assert_eq!(read_small_regular_file(&fifo, 16), None);

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn store_lock_is_held_rejects_symlink_and_does_not_block_on_fifo() {
        let root = temp_root("store-lock-special");

        let empty_dir = root.join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        assert!(!store_lock_is_held(&empty_dir));

        let unlocked_dir = root.join("unlocked");
        fs::create_dir_all(&unlocked_dir).unwrap();
        fs::write(unlocked_dir.join(".lock"), b"").unwrap();
        assert!(!store_lock_is_held(&unlocked_dir));

        let dir_lock = root.join("dir-lock");
        fs::create_dir_all(dir_lock.join(".lock")).unwrap();
        assert!(
            store_lock_is_held(&dir_lock),
            "directory .lock must be treated conservatively as held"
        );

        let regular_target = root.join("unlocked-target");
        fs::write(&regular_target, b"").unwrap();
        let sym_dir = root.join("sym");
        fs::create_dir_all(&sym_dir).unwrap();
        std::os::unix::fs::symlink(&regular_target, sym_dir.join(".lock")).unwrap();
        assert!(
            store_lock_is_held(&sym_dir),
            "symlink .lock must be treated conservatively as held"
        );

        let dangling_dir = root.join("dangling");
        fs::create_dir_all(&dangling_dir).unwrap();
        std::os::unix::fs::symlink(root.join("does-not-exist"), dangling_dir.join(".lock"))
            .unwrap();
        assert!(
            store_lock_is_held(&dangling_dir),
            "dangling symlink .lock must be treated conservatively as held"
        );

        let fifo_dir = root.join("fifo");
        fs::create_dir_all(&fifo_dir).unwrap();
        let fifo = fifo_dir.join(".lock");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let fifo_dir_clone = fifo_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(store_lock_is_held(&fifo_dir_clone));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            let _ = fs::OpenOptions::new().write(true).open(&fifo);
        }
        handle.join().unwrap();
        let held = outcome.expect("store_lock_is_held blocked on FIFO");
        assert!(held, "FIFO .lock must be treated conservatively as held");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discover_worktree_parent_repos_includes_sibling_dot_tofu_worktrees() {
        let root = temp_root("sibling-tofu-worktrees");
        let main_checkout = root.join("main-repo");
        let other_repo = root.join("other-repo");
        let sibling_wt = root.join(".tofu-worktrees/feature-a");
        let data_root = main_checkout.join("data");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(other_repo.join(".git/worktrees/feature-a")).unwrap();
        fs::create_dir_all(&sibling_wt).unwrap();
        fs::write(
            sibling_wt.join(".git"),
            format!(
                "gitdir: {}\n",
                other_repo.join(".git/worktrees/feature-a").display()
            ),
        )
        .unwrap();

        let repos = discover_worktree_parent_repos(&data_root, &main_checkout);
        let expected_other = canonicalize_lossy(&other_repo);
        assert!(
            repos.contains(&expected_other),
            "expected sibling ../.tofu-worktrees parent repo {expected_other:?} in {repos:?}"
        );

        let _ = fs::remove_dir_all(root);
    }
}
