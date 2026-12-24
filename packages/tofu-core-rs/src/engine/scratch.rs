//! Owner-bound scratch for commands run by the resident engine.
//!
//! Responsibility: every `run_command` child gets `TMPDIR`/`TMP`/`TEMP` in a
//! short, kernel-identity-stamped directory under the data root, never the
//! host's `/tmp` or `/dev/shm`. A directory is reclaimed only after the owner
//! process (the resident engine) or the last command using it is proven gone;
//! elapsed time alone never deletes a live owner's scratch.
//!
//! Entry points: [`ScratchRoot::open`], [`ScratchRoot::acquire`],
//! [`ScratchLease::environment`], [`ScratchRoot::sweep`].
//! Dependencies: [`tofu_process_identity`] for kernel process identity.
//!
//! Layout:
//!
//! ```text
//! <data-root>/scratch/
//!   engine-<pid>-<start-ticks>/          one per resident engine incarnation
//!     .tofu-scratch.json                 owner identity (0700)
//!     <12-hex task digest>/              one per Turn attempt
//!       .tofu-scratch.json               task + workspace evidence
//!       .lease.lock                      flock held for the lifetime of a lease
//! ```
//!
//! The digest keeps Unix-domain socket paths short enough for Chromium and
//! Python multiprocessing (`sun_path` is 108 bytes). A live lease holds an
//! exclusive flock; a sweep never removes a locked directory.

use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const ENGINE_MARKER: &str = ".tofu-scratch.json";
pub const LEASE_LOCK: &str = ".lease.lock";
const ENGINE_PREFIX: &str = "engine-";

#[cfg(test)]
static TASK_SUFFIX: AtomicU64 = AtomicU64::new(0);

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

fn write_private_json(path: &Path, value: &Value) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp)?;
    serde_json::to_writer(&mut file, value).map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

fn read_json(path: &Path) -> Option<Value> {
    let raw = fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn task_digest(owner_user_id: u64, task_id: &str, workspace: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(owner_user_id.to_le_bytes());
    hasher.update([0]);
    hasher.update(task_id.as_bytes());
    hasher.update([0]);
    hasher.update(workspace.as_os_str().as_encoded_bytes());
    let digest = format!("{:x}", hasher.finalize());
    digest[..12].to_owned()
}

fn try_lock(file: &File) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: flock only needs a valid descriptor and integer operation.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }
    #[cfg(not(unix))]
    {
        fs2::FileExt::try_lock_exclusive(file).is_ok()
    }
}

fn unlock_file(file: &File) {
    #[cfg(unix)]
    {
        // SAFETY: releasing an advisory flock we hold; failure changes nothing.
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = fs2::FileExt::unlock(file);
    }
}

fn is_locked(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    if !try_lock(&file) {
        return true;
    }
    unlock_file(&file);
    false
}

fn capture_engine_identity() -> io::Result<Value> {
    #[cfg(windows)]
    {
        let pid = std::process::id();
        let start = crate::engine::win32::process_start_ticks(pid)
            .ok_or_else(|| io::Error::other("kernel process identity unavailable"))?;
        Ok(json!({
            "platform": "windows",
            "pid": pid,
            "start_ticks": start,
        }))
    }
    #[cfg(not(windows))]
    {
        tofu_process_identity::checkpoint_writer::capture()
            .ok_or_else(|| io::Error::other("kernel process identity unavailable"))
    }
}

fn engine_identity_quiescent(marker: &Value) -> bool {
    #[cfg(windows)]
    {
        if marker.get("platform").and_then(Value::as_str) != Some("windows") {
            return false;
        }
        let Some(pid) = marker
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return false;
        };
        let Some(expected_start) = marker.get("start_ticks").and_then(Value::as_u64) else {
            return false;
        };
        if !crate::engine::win32::pid_is_alive(pid) {
            return true;
        }
        crate::engine::win32::process_start_ticks(pid)
            .is_some_and(|current| current != expected_start)
    }
    #[cfg(not(windows))]
    {
        tofu_process_identity::checkpoint_writer::quiescent(marker).unwrap_or(false)
    }
}

fn is_or_under(candidate: &Path, root: &Path) -> bool {
    if candidate == root {
        return true;
    }
    candidate
        .strip_prefix(root)
        .is_ok_and(|suffix| suffix.components().next().is_some())
}

/// How a tool host obtains managed scratch. `None` keeps the historical
/// inherited environment for tests and non-resident compositions.
#[derive(Clone, Debug)]
pub enum ScratchBinding {
    Ready(Arc<ScratchRoot>),
    Unavailable(String),
}

/// One resident engine incarnation's scratch root.
#[derive(Clone, Debug)]
pub struct ScratchRoot {
    root: PathBuf,
    engine_dir: PathBuf,
    identity: Value,
    sweep_in_flight: Arc<std::sync::atomic::AtomicBool>,
}

/// A task-scoped scratch directory held for the lifetime of one tool host.
#[derive(Debug)]
pub struct ScratchLease {
    path: PathBuf,
    lock: Mutex<Option<File>>,
}

impl ScratchRoot {
    /// Open the managed root under `<data-root>/scratch`, reclaim quiescent
    /// engine incarnations, and publish this incarnation's owner marker.
    pub fn open(data_root: &Path) -> io::Result<Self> {
        let root = std::env::var_os("TOFU_LOCAL_DIR")
            .filter(|value| !value.is_empty())
            .map(|value| PathBuf::from(value).join("scratch"))
            .unwrap_or_else(|| data_root.join("scratch"));
        Self::open_at(root)
    }

    /// Test/operator entry point with an explicit root; no environment knob.
    pub fn open_at(root: PathBuf) -> io::Result<Self> {
        create_private_dir(&root)?;
        let identity = capture_engine_identity()?;
        let pid = identity["pid"].as_u64().unwrap_or(0);
        let start = identity["start_ticks"].as_u64().unwrap_or(0);
        if pid == 0 || start == 0 {
            return Err(io::Error::other("kernel process identity incomplete"));
        }
        let engine_dir = root.join(format!("{ENGINE_PREFIX}{pid}-{start}"));
        create_private_dir(&engine_dir)?;
        write_private_json(
            &engine_dir.join(ENGINE_MARKER),
            &json!({"kind": "engine", "identity": identity, "created_unix": now_unix()}),
        )?;
        let scratch = Self {
            root,
            engine_dir,
            identity,
            sweep_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        scratch.sweep_engines();
        Ok(scratch)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn engine_dir(&self) -> &Path {
        &self.engine_dir
    }

    pub fn identity(&self) -> &Value {
        &self.identity
    }

    /// Allocate (or reattach to) the task directory for this Turn attempt.
    /// The returned lease holds an exclusive advisory lock, so a concurrent
    /// acquisition for the same task gets a distinct suffixed directory.
    pub fn acquire(
        &self,
        owner_user_id: u64,
        task_id: &str,
        workspace: &Path,
    ) -> io::Result<ScratchLease> {
        if task_id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scratch requires a non-empty task id",
            ));
        }

        let digest = task_digest(owner_user_id, task_id, workspace);
        for attempt in 0..16u64 {
            let name = if attempt == 0 {
                digest.clone()
            } else {
                format!("{digest}-{attempt}")
            };
            let path = self.engine_dir.join(name);
            create_private_dir(&path)?;
            let mut lock_opts = OpenOptions::new();
            lock_opts
                .create(true)
                .truncate(false)
                .read(true)
                .write(true);
            #[cfg(unix)]
            lock_opts.mode(0o600);
            let lock = lock_opts.open(path.join(LEASE_LOCK))?;
            if !try_lock(&lock) {
                continue;
            }
            write_private_json(
                &path.join(ENGINE_MARKER),
                &json!({
                    "kind": "task",
                    "task_id": task_id,
                    "owner_user_id": owner_user_id,
                    "workspace": workspace,
                    "engine": self.identity,
                    "created_unix": now_unix(),
                }),
            )?;
            // Reclaim stale sibling task directories asynchronously and
            // coalesced so `acquire()` never stalls Turn startup or first tool
            // execution behind `/proc` reference walks and FUSE `remove_dir_all`.
            self.trigger_background_sweep();
            return Ok(ScratchLease {
                path,
                lock: Mutex::new(Some(lock)),
            });
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "scratch directory for this task is already leased",
        ))
    }

    fn trigger_background_sweep(&self) {
        use std::sync::atomic::Ordering;
        if self
            .sweep_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let scratch = self.clone();
        let spawned = std::thread::Builder::new()
            .name("tofu-scratch-sweep".into())
            .spawn(move || {
                scratch.sweep_tasks();
                scratch.sweep_in_flight.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.sweep_in_flight.store(false, Ordering::Release);
        }
    }

    /// Remove engine incarnations whose kernel process identity is gone.
    /// A missing or unreadable marker is left for an operator.
    pub fn sweep_engines(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with(ENGINE_PREFIX) || entry.path() == self.engine_dir {
                continue;
            }
            let marker = read_json(&entry.path().join(ENGINE_MARKER));
            let Some(marker) = marker
                .as_ref()
                .filter(|marker| marker["kind"] == "engine")
                .and_then(|marker| marker.get("identity"))
            else {
                continue;
            };
            if engine_identity_quiescent(marker)
                && !tofu_process_identity::path_reference::references(&entry.path())
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Remove task directories that are not leased and no process references.
    /// Called before a new lease so a long-lived engine stays bounded even
    /// after a background command outlives its Turn.
    pub fn sweep_tasks(&self) {
        let Ok(entries) = fs::read_dir(&self.engine_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || is_locked(&path.join(LEASE_LOCK)) {
                continue;
            }
            // A concurrent acquisition may have just created the directory and
            // not yet taken its lock; leave newborns to the next sweep.
            if entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < std::time::Duration::from_secs(60))
            {
                continue;
            }
            if !tofu_process_identity::path_reference::references(&path) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

impl ScratchLease {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The variables every command child must inherit. `TMP`/`TEMP` cover
    /// Windows-oriented tools; the path shape is already short for AF_UNIX.
    pub fn environment(&self) -> [(&'static str, String); 3] {
        let value = self.path.to_string_lossy().into_owned();
        [
            ("TMPDIR", value.clone()),
            ("TMP", value.clone()),
            ("TEMP", value),
        ]
    }

    /// Remove this directory if no command from its Turn can still use it.
    /// A live background command keeps the lease's bytes until the next sweep
    /// sees its `TMPDIR` in `/proc/<pid>/environ`.
    pub fn release_if_idle(&self, live_commands: bool) {
        if live_commands {
            return;
        }
        #[cfg(unix)]
        {
            let _ = fs::remove_dir_all(&self.path);
            if let Some(file) = self
                .lock
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take()
            {
                unlock_file(&file);
            }
        }
        #[cfg(not(unix))]
        {
            if let Some(file) = self
                .lock
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take()
            {
                unlock_file(&file);
                drop(file);
            }
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Confine a path to the scratch root for callers that log or validate it.
pub fn is_within(root: &Path, candidate: &Path) -> bool {
    is_or_under(candidate, root)
        && candidate
            .components()
            .all(|component| !matches!(component, Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn temp_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tofu-scratch-test-{label}-{}-{}",
            std::process::id(),
            TASK_SUFFIX.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    #[test]
    fn acquire_is_short_private_and_releasable() {
        let root = temp_root("acquire");
        let scratch = ScratchRoot::open_at(root.clone()).unwrap();
        let workspace = Path::new("/mnt/a-very-long-workspace-path/with/a/checkout");
        let lease = scratch
            .acquire(
                7,
                "conversation-attempt:a-very-long-attempt-identifier",
                workspace,
            )
            .unwrap();
        let path = lease.path();
        assert!(path.starts_with(scratch.engine_dir()));
        assert_eq!(
            path.components().count(),
            scratch.engine_dir().components().count() + 1
        );
        assert_eq!(path.file_name().unwrap().to_string_lossy().len(), 12);
        #[cfg(unix)]
        {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        fs::write(path.join("fixture"), b"bytes").unwrap();
        lease.release_if_idle(false);
        assert!(!path.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_second_lease_for_the_same_task_gets_its_own_directory() {
        let root = temp_root("concurrent");
        let scratch = ScratchRoot::open_at(root.clone()).unwrap();
        let workspace = Path::new("/tmp/work");
        let first = scratch.acquire(7, "task", workspace).unwrap();
        let second = scratch.acquire(7, "task", workspace).unwrap();
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir());
        assert!(second.path().is_dir());
        drop(first);
        drop(second);
        scratch.sweep_tasks();
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_task_directory_referenced_by_a_child_tmpdir_is_kept_until_exit() {
        let root = temp_root("live");
        let scratch = ScratchRoot::open_at(root.clone()).unwrap();
        let lease = scratch.acquire(7, "task", Path::new("/tmp/work")).unwrap();
        let path = lease.path().to_path_buf();
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .env("TMPDIR", &path)
            .spawn()
            .unwrap();
        scratch.sweep_tasks();
        assert!(path.is_dir(), "a live child must keep its scratch");
        let _ = child.kill();
        let _ = child.wait();
        // The lease still holds the flock; release it, then a sweep removes.
        lease.release_if_idle(false);
        assert!(!path.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_recycled_engine_incarnation_is_reclaimed() {
        let root = temp_root("stale-engine");
        let scratch = ScratchRoot::open_at(root.clone()).unwrap();
        let mut stale = scratch.identity().clone();
        let pid = stale["pid"].as_u64().unwrap();
        let start = stale["start_ticks"]
            .as_u64()
            .unwrap()
            .checked_add(1)
            .unwrap();
        stale["start_ticks"] = json!(start);
        let stale_dir = root.join(format!("engine-{pid}-{start}"));
        create_private_dir(&stale_dir).unwrap();
        write_private_json(
            &stale_dir.join(ENGINE_MARKER),
            &json!({"kind": "engine", "identity": stale}),
        )
        .unwrap();
        scratch.sweep_engines();
        assert!(!stale_dir.exists());
        assert!(scratch.engine_dir().is_dir());
        let _ = fs::remove_dir_all(root);
    }
}
