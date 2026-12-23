//! Unified, fail-closed `ResourceClass::Retention` hygiene reclamation
//! (`tofu maintenance prune [--dry-run] [--apply] [--json] [--project PATH]`).
//!
//! Strictly reclaims evict-only build caches and stale temporary artifacts:
//! 1. Settled Git worktrees, their gitignored `target/` build caches, and
//!    0-byte corrupt loose Git refs/reflogs (via `tofu_project::worktree_prune`).
//! 2. Orphan unregistered `target/` directories under `data/integration/worktrees/`.
//! 3. Stale `target/release/*.bak-*` backups and dead-PID `.multicall-tmp.<pid>`
//!    residuals (verifying `/proc/*/exe` liveness first).
//! 4. Unreferenced build artifacts (`data/releases/<64-hex>` slots beyond
//!    `current` + 3 newest, dead-PID `data/scratch/ship/*`, and unreferenced
//!    hashed assets under `static/vite/assets/` outside both `manifest.json`
//!    and `previous-manifest.json`).
//! 5. Unreferenced Tofu-owned `$TMPDIR` scratch leftovers (`tofu-*` / `tofu_*`)
//!    that hold no live process, no live PID token, no registered worktree,
//!    and no active checkout.
//!
//! Hardware never limits work (AGENTS.md Principle 3); no arbitrary age/size
//! tuning knobs are added (Principle 5); never deletes live processes, active
//! worktrees, uncommitted changes, or durable user data.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tofu_manager::json::python_pretty;
use tofu_project::worktree_prune::{
    discover_worktree_parent_repos, prune_worktrees, report_to_json, PruneWorktreesOptions,
    PruneWorktreesReport,
};

#[derive(Clone, Debug)]
pub struct MaintenancePruneOptions {
    pub project: PathBuf,
    pub apply: bool,
    pub json: bool,
    pub tmpdir_override: Option<PathBuf>,
    pub target_dir_override: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimItem {
    pub category: String,
    pub path: String,
    pub bytes: u64,
    pub action: String,
    pub error: Option<String>,
}

impl ReclaimItem {
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("category".into(), json!(self.category));
        obj.insert("path".into(), json!(self.path));
        obj.insert("bytes".into(), json!(self.bytes));
        obj.insert("action".into(), json!(self.action));
        if let Some(err) = &self.error {
            obj.insert("error".into(), json!(err));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug)]
pub struct MaintenancePruneReport {
    pub mode: String,
    pub resource_class: &'static str,
    pub project_path: String,
    pub worktrees: Option<Value>,
    pub worktree_repos: Vec<Value>,
    pub items: Vec<ReclaimItem>,
    pub candidate_count: usize,
    pub reclaimed_count: usize,
    pub candidate_bytes: u64,
    pub reclaimed_bytes: u64,
    pub corrupt_refs_found: usize,
    pub repaired_corrupt_refs: usize,
    pub errors: usize,
}

impl MaintenancePruneReport {
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "resourceClass": self.resource_class,
            "projectPath": self.project_path,
            "worktrees": self.worktrees,
            "worktreeRepos": self.worktree_repos,
            "items": self.items.iter().map(ReclaimItem::to_json).collect::<Vec<_>>(),
            "candidateCount": self.candidate_count,
            "reclaimedCount": self.reclaimed_count,
            "candidateBytes": self.candidate_bytes,
            "reclaimedBytes": self.reclaimed_bytes,
            "corruptRefsFound": self.corrupt_refs_found,
            "repairedCorruptRefs": self.repaired_corrupt_refs,
            "errors": self.errors,
        })
    }
}

fn canonical_lossy(path: &Path) -> PathBuf {
    tofu_manager::win32::canonical_path(path)
}

fn entry_size_bytes(path: &Path) -> u64 {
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
        total = total.saturating_add(entry_size_bytes(&entry.path()));
    }
    total
}

#[cfg(unix)]
fn make_writable_recursive(path: &Path) {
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
                make_writable_recursive(&entry.path());
            }
        }
    } else if meta.file_type().is_file() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn remove_path_resilient(path: &Path, is_dir: bool) -> std::io::Result<()> {
    if is_dir {
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(first) => {
                #[cfg(unix)]
                {
                    make_writable_recursive(path);
                    fs::remove_dir_all(path).or(Err(first))
                }
                #[cfg(not(unix))]
                {
                    Err(first)
                }
            }
        }
    } else {
        fs::remove_file(path)
    }
}

struct LiveProcessSnapshot {
    pids: HashSet<u32>,
    cwds: Vec<PathBuf>,
    exes: HashSet<PathBuf>,
    cmdlines: Vec<String>,
}

fn collect_live_processes() -> LiveProcessSnapshot {
    let mut snap = LiveProcessSnapshot {
        pids: HashSet::new(),
        cwds: Vec::new(),
        exes: HashSet::new(),
        cmdlines: Vec::new(),
    };
    let self_pid = std::process::id();
    #[cfg(target_os = "linux")]
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            snap.pids.insert(pid);
            if pid == self_pid {
                continue;
            }
            let proc_dir = entry.path();
            if let Ok(cwd) = fs::read_link(proc_dir.join("cwd")) {
                snap.cwds.push(canonical_lossy(&cwd));
            }
            if let Ok(exe) = fs::read_link(proc_dir.join("exe")) {
                snap.exes.insert(canonical_lossy(&exe));
            }
            if let Ok(raw) = fs::read(proc_dir.join("cmdline")) {
                if !raw.is_empty() {
                    let text = String::from_utf8_lossy(&raw).replace('\0', " ");
                    snap.cmdlines.push(text);
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        snap.pids.insert(self_pid);
    }
    snap
}

fn path_overlaps(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn path_has_live_process(path: &Path, procs: &LiveProcessSnapshot) -> bool {
    let canon = canonical_lossy(path);
    if procs
        .cwds
        .iter()
        .any(|cwd| cwd == &canon || cwd.starts_with(&canon))
    {
        return true;
    }
    let path_str = canon.to_string_lossy();
    let raw_str = path.to_string_lossy();
    procs.cmdlines.iter().any(|cmd| {
        (!path_str.is_empty() && cmd.contains(path_str.as_ref()))
            || (!raw_str.is_empty() && cmd.contains(raw_str.as_ref()))
    })
}

fn name_has_live_pid(name: &str, procs: &LiveProcessSnapshot) -> bool {
    for token in name.split(['-', '_', '.']) {
        if token.len() >= 2 && token.len() <= 7 && token.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(pid) = token.parse::<u32>() {
                if pid > 1 && procs.pids.contains(&pid) {
                    return true;
                }
            }
        }
    }
    false
}

fn record_reclaim_candidate(
    items: &mut Vec<ReclaimItem>,
    category: &str,
    path: &Path,
    is_dir: bool,
    apply: bool,
    errors: &mut usize,
    reclaimed_count: &mut usize,
    reclaimed_bytes: &mut u64,
    candidate_bytes: &mut u64,
) {
    let bytes = entry_size_bytes(path);
    *candidate_bytes = candidate_bytes.saturating_add(bytes);
    let path_str = path.to_string_lossy().into_owned();
    if !apply {
        items.push(ReclaimItem {
            category: category.into(),
            path: path_str,
            bytes,
            action: "would_remove".into(),
            error: None,
        });
        return;
    }
    match remove_path_resilient(path, is_dir) {
        Ok(()) => {
            *reclaimed_count += 1;
            *reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
            items.push(ReclaimItem {
                category: category.into(),
                path: path_str,
                bytes,
                action: "removed".into(),
                error: None,
            });
        }
        Err(err) => {
            *errors += 1;
            items.push(ReclaimItem {
                category: category.into(),
                path: path_str,
                bytes,
                action: "remove_failed".into(),
                error: Some(err.to_string()),
            });
        }
    }
}

fn scan_orphan_integration_targets(
    project: &Path,
    registered_worktrees: &HashSet<PathBuf>,
    protected_roots: &[PathBuf],
    procs: &LiveProcessSnapshot,
    apply: bool,
    items: &mut Vec<ReclaimItem>,
    errors: &mut usize,
    reclaimed_count: &mut usize,
    reclaimed_bytes: &mut u64,
    candidate_bytes: &mut u64,
) {
    let managed_root = project.join("data/integration/worktrees");
    if !managed_root.is_dir() {
        return;
    }
    let managed_canon = canonical_lossy(&managed_root);
    let mut stack = vec![managed_root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut child_paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        child_paths.sort();
        for path in child_paths {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(".spare-") {
                continue;
            }
            let canon = canonical_lossy(&path);
            if registered_worktrees.contains(&canon)
                || path.join(".git").exists()
                || protected_roots
                    .iter()
                    .any(|r| r == &canon || r.starts_with(&canon))
                || path_has_live_process(&canon, procs)
            {
                continue;
            }
            if name == "target" {
                record_reclaim_candidate(
                    items,
                    "orphan_worktree_target",
                    &path,
                    true,
                    apply,
                    errors,
                    reclaimed_count,
                    reclaimed_bytes,
                    candidate_bytes,
                );
                if apply {
                    let mut cur = path.parent();
                    while let Some(parent) = cur {
                        let parent_canon = canonical_lossy(parent);
                        if parent_canon == managed_canon
                            || !parent_canon.starts_with(&managed_canon)
                        {
                            break;
                        }
                        if fs::remove_dir(parent).is_err() {
                            break;
                        }
                        cur = parent.parent();
                    }
                }
            } else {
                stack.push(path);
            }
        }
    }
}

fn scan_stale_release_backups(
    release_dir: &Path,
    procs: &LiveProcessSnapshot,
    apply: bool,
    items: &mut Vec<ReclaimItem>,
    errors: &mut usize,
    reclaimed_count: &mut usize,
    reclaimed_bytes: &mut u64,
    candidate_bytes: &mut u64,
) {
    if !release_dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(release_dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_bak = name.contains(".bak-");
        let is_dead_tmp = (name.contains(".multicall-tmp.") || name.contains(".tmp."))
            && !name_has_live_pid(name, procs);
        if !is_bak && !is_dead_tmp {
            continue;
        }
        let canon = canonical_lossy(&path);
        if procs.exes.contains(&canon) {
            continue;
        }
        record_reclaim_candidate(
            items,
            "stale_release_backup",
            &path,
            false,
            apply,
            errors,
            reclaimed_count,
            reclaimed_bytes,
            candidate_bytes,
        );
    }
}

fn scan_unreferenced_releases_and_scratch(
    project: &Path,
    procs: &LiveProcessSnapshot,
    apply: bool,
    items: &mut Vec<ReclaimItem>,
    errors: &mut usize,
    reclaimed_count: &mut usize,
    reclaimed_bytes: &mut u64,
    candidate_bytes: &mut u64,
) {
    // 1. Old release slots beyond `current` + 3 newest (matches `prune_old_releases`).
    let releases = project.join("data").join("releases");
    if let Ok(current) =
        fs::canonicalize(releases.join("current")).map(tofu_manager::win32::normalize_path)
    {
        if let Ok(entries) = fs::read_dir(&releases) {
            let mut slots: Vec<(PathBuf, std::time::SystemTime)> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                        let path = entry.path();
                        if path.is_dir() {
                            let mtime = entry
                                .metadata()
                                .and_then(|m| m.modified())
                                .unwrap_or(std::time::UNIX_EPOCH);
                            return Some((path, mtime));
                        }
                    }
                    None
                })
                .collect();
            slots.sort_by_key(|a| std::cmp::Reverse(a.1));
            let mut keep = BTreeSet::new();
            keep.insert(current);
            for (path, _) in slots.iter().take(3) {
                if let Ok(real) = fs::canonicalize(path).map(tofu_manager::win32::normalize_path) {
                    keep.insert(real);
                }
            }
            for (path, _) in slots {
                let real = canonical_lossy(&path);
                if keep.contains(&real) || path_has_live_process(&real, procs) {
                    continue;
                }
                if procs.exes.iter().any(|exe| exe.starts_with(&real)) {
                    continue;
                }
                record_reclaim_candidate(
                    items,
                    "stale_release_slot",
                    &path,
                    true,
                    apply,
                    errors,
                    reclaimed_count,
                    reclaimed_bytes,
                    candidate_bytes,
                );
            }
        }
    }

    // 1b. Old manager release slots beyond `manager-current` + 3 newest (current + previous 2).
    if let Ok(mgr_current) =
        fs::canonicalize(releases.join("manager-current")).map(tofu_manager::win32::normalize_path)
    {
        let manager_dir = releases.join("manager");
        if let Ok(entries) = fs::read_dir(&manager_dir) {
            let mut slots: Vec<(PathBuf, std::time::SystemTime)> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                        let path = entry.path();
                        let meta = fs::symlink_metadata(&path).ok()?;
                        if meta.file_type().is_dir() {
                            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                            return Some((path, mtime));
                        }
                    }
                    None
                })
                .collect();
            slots.sort_by_key(|a| std::cmp::Reverse(a.1));
            let mut keep = BTreeSet::new();
            keep.insert(mgr_current);
            for (path, _) in slots.iter().take(3) {
                if let Ok(real) = fs::canonicalize(path).map(tofu_manager::win32::normalize_path) {
                    keep.insert(real);
                }
            }
            for (path, _) in slots {
                let real = canonical_lossy(&path);
                if keep.contains(&real)
                    || path_has_live_process(&real, procs)
                    || procs.exes.iter().any(|exe| exe.starts_with(&real))
                {
                    continue;
                }
                record_reclaim_candidate(
                    items,
                    "stale_manager_release_slot",
                    &path,
                    true,
                    apply,
                    errors,
                    reclaimed_count,
                    reclaimed_bytes,
                    candidate_bytes,
                );
            }
        }
    }

    // 2. Dead-PID ship scratch directories under `data/scratch/ship/`.
    let ship_scratch = project.join("data/scratch/ship");
    if let Ok(entries) = fs::read_dir(&ship_scratch) {
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name_has_live_pid(name, procs) || path_has_live_process(&path, procs) {
                continue;
            }
            record_reclaim_candidate(
                items,
                "stale_ship_scratch",
                &path,
                true,
                apply,
                errors,
                reclaimed_count,
                reclaimed_bytes,
                candidate_bytes,
            );
        }
    }

    // 3. Unreferenced hashed assets under `static/vite/assets/` (fail-closed on
    // missing/corrupt `manifest.json` or `previous-manifest.json`).
    scan_unreferenced_vite_assets(
        project,
        apply,
        items,
        errors,
        reclaimed_count,
        reclaimed_bytes,
        candidate_bytes,
    );
}

fn collect_manifest_refs(path: &Path) -> Option<BTreeSet<String>> {
    let text = fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let obj = parsed.as_object()?;
    let mut keep = BTreeSet::new();
    let normalize = |raw: &str| -> Option<String> {
        let norm = raw.replace('\\', "/");
        let trimmed = norm.trim_start_matches('/');
        if trimmed.is_empty() || trimmed.split('/').any(|s| s.is_empty() || s == "..") {
            return None;
        }
        Some(trimmed.to_owned())
    };
    for entry in obj.values() {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        if let Some(rel) = entry_obj
            .get("file")
            .and_then(Value::as_str)
            .and_then(normalize)
        {
            keep.insert(rel);
        }
        for key in ["css", "assets"] {
            if let Some(arr) = entry_obj.get(key).and_then(Value::as_array) {
                for item in arr {
                    if let Some(rel) = item.as_str().and_then(normalize) {
                        keep.insert(rel);
                    }
                }
            }
        }
    }
    Some(keep)
}

fn scan_unreferenced_vite_assets(
    project: &Path,
    apply: bool,
    items: &mut Vec<ReclaimItem>,
    errors: &mut usize,
    reclaimed_count: &mut usize,
    reclaimed_bytes: &mut u64,
    candidate_bytes: &mut u64,
) {
    let vite_dir = project.join("static/vite");
    let assets_dir = vite_dir.join("assets");
    if !assets_dir.is_dir() {
        return;
    }
    let Some(mut keep) = collect_manifest_refs(&vite_dir.join("manifest.json")) else {
        return;
    };
    if keep.is_empty() {
        return;
    }
    let prev_path = vite_dir.join("previous-manifest.json");
    if prev_path.exists() {
        let Some(prev_refs) = collect_manifest_refs(&prev_path) else {
            return;
        };
        keep.extend(prev_refs);
    }

    let mut stack = vec![assets_dir];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(p);
            } else if meta.file_type().is_file() {
                files.push(p);
            }
        }
    }
    files.sort();
    for file in files {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.contains(".publish-") {
            continue;
        }
        let Ok(rel) = file.strip_prefix(&vite_dir) else {
            continue;
        };
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        if keep.contains(&rel_posix) {
            continue;
        }
        record_reclaim_candidate(
            items,
            "unreferenced_frontend_asset",
            &file,
            false,
            apply,
            errors,
            reclaimed_count,
            reclaimed_bytes,
            candidate_bytes,
        );
    }
}

fn contains_git_checkout_shallow(dir: &Path) -> bool {
    if dir.join(".git").exists() {
        return true;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_dir() && p.join(".git").exists() {
                return true;
            }
        }
    }
    false
}

fn scan_expired_tmpdir_leftovers(
    tmpdir: &Path,
    registered_worktrees: &HashSet<PathBuf>,
    protected_roots: &[PathBuf],
    procs: &LiveProcessSnapshot,
    apply: bool,
    items: &mut Vec<ReclaimItem>,
    errors: &mut usize,
    reclaimed_count: &mut usize,
    reclaimed_bytes: &mut u64,
    candidate_bytes: &mut u64,
) {
    if !tmpdir.is_dir() {
        return;
    }
    #[cfg(unix)]
    let current_uid = unsafe { libc::geteuid() };

    let Ok(entries) = fs::read_dir(tmpdir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("tofu-") && !name.starts_with("tofu_") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != current_uid {
                continue;
            }
        }
        let canon = canonical_lossy(&path);
        if protected_roots.iter().any(|r| path_overlaps(r, &canon)) {
            continue;
        }
        if registered_worktrees
            .iter()
            .any(|wt| path_overlaps(wt, &canon))
        {
            continue;
        }
        if name_has_live_pid(name, procs) || path_has_live_process(&canon, procs) {
            continue;
        }
        // Fail-closed: never remove a directory containing an unregistered Git checkout.
        if contains_git_checkout_shallow(&canon) {
            continue;
        }
        record_reclaim_candidate(
            items,
            "expired_tmpdir_leftover",
            &path,
            true,
            apply,
            errors,
            reclaimed_count,
            reclaimed_bytes,
            candidate_bytes,
        );
    }
}

pub fn run_maintenance_prune(opts: &MaintenancePruneOptions) -> MaintenancePruneReport {
    let project = canonical_lossy(&opts.project);
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let procs = collect_live_processes();

    let mut protected_roots: Vec<PathBuf> = vec![project.clone()];
    if let Ok(cwd) = std::env::current_dir() {
        protected_roots.push(canonical_lossy(&cwd));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            protected_roots.push(canonical_lossy(parent));
        }
    }
    if let Some(ref td) = opts.target_dir_override {
        protected_roots.push(canonical_lossy(td));
    } else if let Ok(td) = std::env::var("CARGO_TARGET_DIR") {
        let trimmed = td.trim();
        if !trimmed.is_empty() {
            protected_roots.push(canonical_lossy(Path::new(trimmed)));
        }
    }

    let default_project = canonical_lossy(&crate::resolve_project_root(None));
    let explicit_project_scope = project != default_project;
    let project_data = project.join("data");
    let mut data_roots = vec![project_data.clone()];
    if !explicit_project_scope {
        if let Some(explicit) = env_map
            .get("TOFU_DATA_DIR")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let p = PathBuf::from(explicit);
            let normalized = if p.file_name().is_some_and(|n| n == "data") {
                p
            } else {
                p.join("data")
            };
            if canonical_lossy(&normalized) != canonical_lossy(&data_roots[0]) {
                data_roots.push(normalized);
            }
        }
    }
    let mut parent_repos: Vec<PathBuf> = Vec::new();
    let mut seen_repos: HashSet<PathBuf> = HashSet::new();
    for data_root in &data_roots {
        for repo in discover_worktree_parent_repos(data_root, &project) {
            if seen_repos.insert(repo.clone()) {
                parent_repos.push(repo);
            }
        }
    }

    let mut wt_report: Option<PruneWorktreesReport> = None;
    let mut worktree_repo_reports: Vec<Value> = Vec::new();
    let mut registered_worktrees = HashSet::new();
    let mut errors = 0usize;
    let mut corrupt_refs_found = 0usize;
    let mut repaired_corrupt_refs = 0usize;
    let mut reclaimed_count = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut candidate_bytes = 0u64;

    let mut repo_env = env_map.clone();
    if explicit_project_scope {
        repo_env.insert(
            "TOFU_DATA_DIR".into(),
            project_data.to_string_lossy().into_owned(),
        );
        repo_env.remove("TOFU_STORAGE_CONNECTION_FILE");
        repo_env.remove("TOFU_WORKTREE_ROOT");
    } else if repo_env
        .get("TOFU_DATA_DIR")
        .map(|s| s.trim())
        .unwrap_or("")
        .is_empty()
    {
        repo_env.insert(
            "TOFU_DATA_DIR".into(),
            data_roots[0].to_string_lossy().into_owned(),
        );
    }

    for repo in &parent_repos {
        if !repo.join(".git").exists() && !repo.join("HEAD").is_file() {
            continue;
        }
        let Ok(wt) = prune_worktrees(
            repo,
            PruneWorktreesOptions { apply: opts.apply },
            Some(&repo_env),
        ) else {
            continue;
        };
        errors += wt.errors;
        corrupt_refs_found += wt.corrupt_refs_found;
        repaired_corrupt_refs += wt.repaired_corrupt_refs;
        reclaimed_bytes = reclaimed_bytes.saturating_add(wt.reclaimed_target_bytes);
        candidate_bytes = candidate_bytes.saturating_add(wt.reclaimed_target_bytes);
        for entry in &wt.entries {
            if entry.status != "removed" && entry.status != "pruned" {
                registered_worktrees.insert(canonical_lossy(Path::new(&entry.path)));
            }
        }
        worktree_repo_reports.push(report_to_json(&wt));
        if repo == &project && wt_report.is_none() {
            wt_report = Some(wt);
        }
    }

    let mut items = Vec::new();
    scan_orphan_integration_targets(
        &project,
        &registered_worktrees,
        &protected_roots,
        &procs,
        opts.apply,
        &mut items,
        &mut errors,
        &mut reclaimed_count,
        &mut reclaimed_bytes,
        &mut candidate_bytes,
    );

    let release_dir = opts
        .target_dir_override
        .clone()
        .or_else(|| {
            std::env::var("CARGO_TARGET_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| project.join("target"))
        .join("release");
    scan_stale_release_backups(
        &release_dir,
        &procs,
        opts.apply,
        &mut items,
        &mut errors,
        &mut reclaimed_count,
        &mut reclaimed_bytes,
        &mut candidate_bytes,
    );

    scan_unreferenced_releases_and_scratch(
        &project,
        &procs,
        opts.apply,
        &mut items,
        &mut errors,
        &mut reclaimed_count,
        &mut reclaimed_bytes,
        &mut candidate_bytes,
    );

    let tmpdir = opts
        .tmpdir_override
        .clone()
        .unwrap_or_else(std::env::temp_dir);
    scan_expired_tmpdir_leftovers(
        &tmpdir,
        &registered_worktrees,
        &protected_roots,
        &procs,
        opts.apply,
        &mut items,
        &mut errors,
        &mut reclaimed_count,
        &mut reclaimed_bytes,
        &mut candidate_bytes,
    );

    let candidate_count = items.len();
    MaintenancePruneReport {
        mode: if opts.apply { "apply" } else { "dry-run" }.into(),
        resource_class: "retention",
        project_path: project.to_string_lossy().into_owned(),
        worktrees: wt_report.as_ref().map(report_to_json),
        worktree_repos: worktree_repo_reports,
        items,
        candidate_count,
        reclaimed_count,
        candidate_bytes,
        reclaimed_bytes,
        corrupt_refs_found,
        repaired_corrupt_refs,
        errors,
    }
}

fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn print_usage() {
    println!(
        "\
Usage: tofu maintenance prune [--dry-run | --apply] [--project PATH] [--json]

Unified ResourceClass::Retention hygiene reclamation (safe dry-run by default):
  - Settled Git worktrees, gitignored sub-worktree target/ caches, and 0-byte corrupt refs
  - Orphan unregistered target/ caches under data/integration/worktrees/
  - Stale target/release/*.bak-* backups and dead-PID temporary binaries
  - Unreferenced old release slots, dead-PID ship scratch, and stale static/vite/assets/
  - Expired Tofu-owned $TMPDIR scratch leftovers (never live processes or active checkouts)"
    );
}

pub fn run(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        print_usage();
        return 0;
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_usage();
        return 0;
    }
    if sub != "prune" {
        eprintln!("error: unknown `tofu maintenance` action `{sub}`");
        print_usage();
        return 2;
    }

    let mut dry_run = false;
    let mut apply = false;
    let mut json_output = false;
    let mut explicit_project: Option<PathBuf> = None;
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--apply" => {
                apply = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--project" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --project requires a path");
                    return 2;
                };
                explicit_project = Some(PathBuf::from(val));
                i += 2;
            }
            s if s.starts_with("--project=") => {
                explicit_project = Some(PathBuf::from(&s["--project=".len()..]));
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu maintenance prune`");
                return 2;
            }
        }
    }
    if dry_run && apply {
        eprintln!("error: `tofu maintenance prune` accepts either --dry-run or --apply, not both");
        return 2;
    }

    let project = crate::resolve_project_root(explicit_project.as_deref());
    let report = run_maintenance_prune(&MaintenancePruneOptions {
        project,
        apply,
        json: json_output,
        tmpdir_override: None,
        target_dir_override: None,
    });
    if json_output {
        println!("{}", python_pretty(&report.to_json()));
    } else {
        println!(
            "Tofu maintenance prune ({}, class={}) — project: {}",
            report.mode, report.resource_class, report.project_path
        );
        if report.worktree_repos.len() > 1 {
            for wt in &report.worktree_repos {
                println!(
                    "  worktrees ({}): scanned={} reclaimable={} removed={} corrupt_refs={} repaired_corrupt_refs={}",
                    wt["mainCheckout"].as_str().unwrap_or(""),
                    wt["scanned"].as_u64().unwrap_or(0),
                    wt["reclaimable"].as_u64().unwrap_or(0),
                    wt["removed"].as_u64().unwrap_or(0),
                    wt["corruptRefsFound"].as_u64().unwrap_or(0),
                    wt["repairedCorruptRefs"].as_u64().unwrap_or(0),
                );
            }
        } else if let Some(wt) = &report.worktrees {
            println!(
                "  worktrees: scanned={} reclaimable={} removed={} corrupt_refs={} repaired_corrupt_refs={}",
                wt["scanned"].as_u64().unwrap_or(0),
                wt["reclaimable"].as_u64().unwrap_or(0),
                wt["removed"].as_u64().unwrap_or(0),
                wt["corruptRefsFound"].as_u64().unwrap_or(0),
                wt["repairedCorruptRefs"].as_u64().unwrap_or(0),
            );
        }
        println!(
            "  hygiene  : candidates={} ({}) reclaimed={} ({}) errors={}",
            report.candidate_count,
            format_bytes(report.candidate_bytes),
            report.reclaimed_count,
            format_bytes(report.reclaimed_bytes),
            report.errors
        );
        for item in &report.items {
            println!(
                "  [{:<27}] {:<12} {:>10}  {}",
                item.category,
                item.action,
                format_bytes(item.bytes),
                item.path
            );
        }
    }
    if report.errors == 0 {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=Maintenance Test",
                "-c",
                "user.email=maint@test.local",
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
    }

    #[test]
    fn maintenance_prune_dry_run_and_apply_reclaim_only_retention_caches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let tmp_sandbox = dir.path().join("tmpdir");
        let target_sandbox = dir.path().join("target_dir");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&tmp_sandbox).unwrap();
        fs::create_dir_all(target_sandbox.join("release")).unwrap();

        git(&root, &["init", "-b", "main"]);
        fs::write(root.join("README.md"), "ok\n").unwrap();
        git(&root, &["add", "README.md"]);
        git(&root, &["commit", "-m", "init"]);

        // 1. Corrupt 0-byte loose ref.
        let corrupt_ref = root.join(".git/refs/heads/worker/asgn-stale-zero");
        fs::create_dir_all(corrupt_ref.parent().unwrap()).unwrap();
        fs::write(&corrupt_ref, b"").unwrap();

        // 2. Orphan unregistered worktree target/ cache under data/integration/worktrees/.
        let orphan_target = root.join("data/integration/worktrees/dead-lane/target/debug");
        fs::create_dir_all(&orphan_target).unwrap();
        fs::write(orphan_target.join("cache.rlib"), vec![b'x'; 2048]).unwrap();

        // 3. Stale target/release/tofu-db.bak-20261215 + live binary that must stay.
        let bak = target_sandbox.join("release/tofu-db.bak-20261215");
        let active_bin = target_sandbox.join("release/tofu-db");
        fs::write(&bak, vec![b'b'; 1024]).unwrap();
        fs::write(&active_bin, b"real-binary").unwrap();

        // 4. Stale dead-PID ship scratch + live-PID ship scratch (current process PID).
        let dead_ship = root.join("data/scratch/ship/1700000000-9999999");
        let live_ship = root.join(format!(
            "data/scratch/ship/1700000000-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dead_ship).unwrap();
        fs::create_dir_all(&live_ship).unwrap();
        fs::write(dead_ship.join("tmp"), b"dead").unwrap();
        fs::write(live_ship.join("tmp"), b"live").unwrap();

        // 5. Expired Tofu-owned tmpdir leftover vs live-PID tmpdir vs non-Tofu dir.
        let expired_tmp = tmp_sandbox.join("tofu-stale-scratch-dead");
        let live_pid_tmp = tmp_sandbox.join(format!("tofu-live-{}", std::process::id()));
        let non_tofu_tmp = tmp_sandbox.join("other-app-dir");
        fs::create_dir_all(&expired_tmp).unwrap();
        fs::create_dir_all(&live_pid_tmp).unwrap();
        fs::create_dir_all(&non_tofu_tmp).unwrap();
        fs::write(expired_tmp.join("junk"), vec![b'z'; 512]).unwrap();
        fs::write(live_pid_tmp.join("keep"), b"keep").unwrap();
        fs::write(non_tofu_tmp.join("keep"), b"keep").unwrap();

        // Dry run must leave every file intact while counting candidates.
        let dry = run_maintenance_prune(&MaintenancePruneOptions {
            project: root.clone(),
            apply: false,
            json: false,
            tmpdir_override: Some(tmp_sandbox.clone()),
            target_dir_override: Some(target_sandbox.clone()),
        });
        assert_eq!(dry.errors, 0, "{dry:?}");
        assert_eq!(dry.mode, "dry-run");
        assert_eq!(dry.corrupt_refs_found, 1);
        assert_eq!(dry.repaired_corrupt_refs, 0);
        assert_eq!(dry.reclaimed_count, 0);
        assert!(dry.candidate_count >= 4, "{dry:?}");
        assert!(corrupt_ref.exists());
        assert!(orphan_target.exists());
        assert!(bak.exists());
        assert!(dead_ship.exists());
        assert!(expired_tmp.exists());

        // Apply reclaims strictly retention hygiene caches and preserves active/live items.
        let applied = run_maintenance_prune(&MaintenancePruneOptions {
            project: root.clone(),
            apply: true,
            json: false,
            tmpdir_override: Some(tmp_sandbox.clone()),
            target_dir_override: Some(target_sandbox.clone()),
        });
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(applied.mode, "apply");
        assert_eq!(applied.repaired_corrupt_refs, 1);
        assert!(applied.reclaimed_count >= 4, "{applied:?}");
        assert!(!corrupt_ref.exists());
        assert!(!orphan_target.exists());
        assert!(!bak.exists());
        assert!(
            active_bin.exists(),
            "active release binary must be preserved"
        );
        assert!(!dead_ship.exists());
        assert!(
            live_ship.exists(),
            "live-PID ship scratch must be preserved"
        );
        assert!(!expired_tmp.exists());
        assert!(live_pid_tmp.exists(), "live-PID tmpdir must be preserved");
        assert!(non_tofu_tmp.exists(), "non-Tofu tmpdir must be preserved");
    }

    #[cfg(unix)]
    #[test]
    fn maintenance_prune_covers_discovered_secondary_repos_and_old_manager_releases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let secondary = dir.path().join("secondary");
        let tmp_sandbox = dir.path().join("tmpdir");
        let target_sandbox = dir.path().join("target_dir");
        for d in [&root, &secondary, &tmp_sandbox, &target_sandbox] {
            fs::create_dir_all(d).unwrap();
        }
        for repo in [&root, &secondary] {
            git(repo, &["init", "-b", "main"]);
            fs::write(repo.join("README.md"), "ok\n").unwrap();
            git(repo, &["add", "README.md"]);
            git(repo, &["commit", "-m", "init"]);
        }

        let worktrees = root.join("data/worktrees");
        fs::create_dir_all(&worktrees).unwrap();
        let sec_clean = worktrees.join("sec-clean");
        let sec_dirty = worktrees.join("sec-dirty");
        git(
            &secondary,
            &[
                "worktree",
                "add",
                "-b",
                "feature/sec-clean",
                sec_clean.to_str().unwrap(),
                "HEAD",
            ],
        );
        git(
            &secondary,
            &[
                "worktree",
                "add",
                "-b",
                "feature/sec-dirty",
                sec_dirty.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::write(sec_dirty.join("wip.txt"), "keep\n").unwrap();

        // Populate 5 manager releases; keep manager-current (newest) + 2 previous.
        let mgr_dir = root.join("data/releases/manager");
        fs::create_dir_all(&mgr_dir).unwrap();
        let base = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let mut slots = Vec::new();
        for (i, ch) in ['1', '2', '3', '4', '5'].into_iter().enumerate() {
            let slot = mgr_dir.join(ch.to_string().repeat(64));
            fs::create_dir_all(&slot).unwrap();
            fs::File::open(&slot)
                .unwrap()
                .set_modified(base + std::time::Duration::from_secs((i as u64) * 60))
                .unwrap();
            slots.push(slot);
        }
        std::os::unix::fs::symlink(&slots[4], root.join("data/releases/manager-current")).unwrap();

        let applied = run_maintenance_prune(&MaintenancePruneOptions {
            project: root.clone(),
            apply: true,
            json: false,
            tmpdir_override: Some(tmp_sandbox),
            target_dir_override: Some(target_sandbox),
        });
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(applied.worktree_repos.len(), 2, "{applied:?}");
        assert!(!sec_clean.exists());
        assert!(sec_dirty.join("wip.txt").is_file());
        assert!(!slots[0].exists());
        assert!(!slots[1].exists());
        assert!(slots[2].is_dir());
        assert!(slots[3].is_dir());
        assert!(slots[4].is_dir());
    }
}
