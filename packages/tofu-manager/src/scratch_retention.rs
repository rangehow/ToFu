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

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// `/dev/shm` is RAM; reclaim abandoned legacy directories sooner.
pub const SHM_GRACE: Duration = Duration::from_secs(2 * 60 * 60);
/// `/tmp` and `/var/tmp` live on disk; keep a day-scale migration grace.
pub const TMP_GRACE: Duration = Duration::from_secs(12 * 60 * 60);
/// One host sweep per hour; the manager calls this from its existing monitor.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

const LEGACY_PREFIX: &str = "tofu-";

static RUNNING: AtomicBool = AtomicBool::new(false);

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

/// Request one detached host sweep. Returns false when a sweep is already in
/// flight, so a slow cleanup never stacks monitor passes.
pub fn request_sweep() -> bool {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name("tofu-scratch-sweep".into())
        .spawn(|| {
            let report = sweep_legacy(SystemTime::now());
            if !report.is_empty() {
                eprintln!(
                    "tofu-manager scratch: removed={} kept_live={} kept_young={} failed={}",
                    report.removed, report.kept_live, report.kept_young, report.failed
                );
            }
            RUNNING.store(false, Ordering::SeqCst);
        });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::SeqCst);
        eprintln!("tofu-manager scratch: sweep thread could not start");
    }
    spawned.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
