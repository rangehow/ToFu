//! The one instance lock every launcher already agrees on.
//!
//! `tofu-manager`, `tofu ctl`, `stop.sh` and the native server entrypoint all
//! read `<data root>/.server.lock`, whose first line is `<pid>@<host>`. A
//! `tofu-server` process must publish that document or the manager cannot
//! attribute the listener to its worker and a second start would not be
//! refused. The kernel exclusive lock (released on process death) is the
//! liveness proof; the line is the human/manager identity.
//!
//! `TOFU_SKIP_LOCK=1` is the established explicit bypass. Without it a busy
//! lock is a typed startup refusal, never a second serving instance.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use fs2::FileExt;

/// File name shared with the Python entrypoint, manager and stop script.
pub const INSTANCE_LOCK_FILE: &str = ".server.lock";
/// The established explicit bypass.
pub const SKIP_ENV: &str = "TOFU_SKIP_LOCK";

#[derive(Debug)]
pub enum LockError {
    /// Another live process holds the exclusive region.
    Busy { owner: String },
    /// The lock path could not be opened or written.
    Io(String),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy { owner } => write!(
                formatter,
                "another Tofu server instance already holds this data root (owner {owner}); \
                 set TOFU_SKIP_LOCK=1 only when that is deliberate"
            ),
            Self::Io(detail) => write!(formatter, "instance lock: {detail}"),
        }
    }
}

impl std::error::Error for LockError {}

/// Held for the process lifetime; dropping releases the kernel lock and removes
/// the identity line only when this process still owns the file.
#[derive(Debug)]
pub struct InstanceLock {
    path: PathBuf,
    #[cfg(not(unix))]
    lock_path: PathBuf,
    file: Option<File>,
    owner: String,
    skipped: bool,
}

impl InstanceLock {
    /// Acquire `<data_dir>/.server.lock`.
    pub fn acquire(data_dir: &Path) -> Result<Self, LockError> {
        let path = data_dir.join(INSTANCE_LOCK_FILE);
        #[cfg(not(unix))]
        let lock_path = data_dir.join(format!("{INSTANCE_LOCK_FILE}.lck"));
        if skip_requested() {
            return Ok(Self {
                path,
                #[cfg(not(unix))]
                lock_path,
                file: None,
                owner: format!("{}@{} (lock skipped)", std::process::id(), hostname()),
                skipped: true,
            });
        }
        std::fs::create_dir_all(data_dir)
            .map_err(|error| LockError::Io(format!("create {}: {error}", data_dir.display())))?;
        #[cfg(unix)]
        {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)
                .map_err(|error| LockError::Io(format!("open {}: {error}", path.display())))?;
            if FileExt::try_lock_exclusive(&file).is_err() {
                let mut prior = String::new();
                let _ = file.read_to_string(&mut prior);
                return Err(LockError::Busy {
                    owner: prior.lines().next().unwrap_or("unknown").trim().to_owned(),
                });
            }
            let owner = format!("{}@{}", std::process::id(), hostname());
            file.set_len(0)
                .map_err(|error| LockError::Io(format!("truncate {}: {error}", path.display())))?;
            file.seek(SeekFrom::Start(0))
                .map_err(|error| LockError::Io(format!("seek {}: {error}", path.display())))?;
            file.write_all(format!("{owner}\n").as_bytes())
                .map_err(|error| LockError::Io(format!("write {}: {error}", path.display())))?;
            file.flush()
                .map_err(|error| LockError::Io(format!("flush {}: {error}", path.display())))?;
            Ok(Self {
                path,
                file: Some(file),
                owner,
                skipped: false,
            })
        }
        #[cfg(not(unix))]
        {
            // On Windows, kernel byte-range locks are mandatory: locking
            // `.server.lock` directly would prevent `tofu-manager` and
            // `tofu doctor` from reading the `<pid>@<host>` owner line.
            // Hold the kernel exclusive lock on a sibling `.server.lock.lck`
            // sentinel and keep `.server.lock` readable at all times.
            let lock_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .map_err(|error| LockError::Io(format!("open {}: {error}", lock_path.display())))?;
            if FileExt::try_lock_exclusive(&lock_file).is_err() {
                let prior = std::fs::read_to_string(&path).unwrap_or_default();
                let owner = prior
                    .lines()
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_owned();
                return Err(LockError::Busy { owner });
            }
            let owner = format!("{}@{}", std::process::id(), hostname());
            let mut identity = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .map_err(|error| LockError::Io(format!("open {}: {error}", path.display())))?;
            identity
                .write_all(format!("{owner}\n").as_bytes())
                .map_err(|error| LockError::Io(format!("write {}: {error}", path.display())))?;
            identity
                .flush()
                .map_err(|error| LockError::Io(format!("flush {}: {error}", path.display())))?;
            drop(identity);
            Ok(Self {
                path,
                lock_path,
                file: Some(lock_file),
                owner,
                skipped: false,
            })
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn skipped(&self) -> bool {
        self.skipped
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if self.skipped {
            return;
        }
        // Remove only when this process still owns the identity line; a
        // replacement may already have rewritten it after an unclean exit.
        #[cfg(unix)]
        {
            let mut current = String::new();
            if let Some(mut file) = self.file.take() {
                let _ = file.seek(SeekFrom::Start(0));
                let _ = file.read_to_string(&mut current);
                if current.lines().next().map(str::trim) == Some(self.owner.as_str()) {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
        #[cfg(not(unix))]
        {
            if let Some(lock_file) = self.file.take() {
                if let Ok(current) = std::fs::read_to_string(&self.path) {
                    if current.lines().next().map(str::trim) == Some(self.owner.as_str()) {
                        let _ = std::fs::remove_file(&self.path);
                    }
                }
                let _ = FileExt::unlock(&lock_file);
                drop(lock_file);
                let _ = std::fs::remove_file(&self.lock_path);
            }
        }
    }
}

fn skip_requested() -> bool {
    std::env::var(SKIP_ENV)
        .ok()
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            std::env::var("COMPUTERNAME")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("tofu-server-lock-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn writes_the_owner_line_and_removes_it_on_drop() {
        let dir = scratch("owner");
        let lock = InstanceLock::acquire(&dir).expect("acquire");
        let text = std::fs::read_to_string(dir.join(INSTANCE_LOCK_FILE)).unwrap();
        assert_eq!(text.trim(), lock.owner());
        assert!(lock.owner().starts_with(&std::process::id().to_string()));
        drop(lock);
        assert!(!dir.join(INSTANCE_LOCK_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_holder_is_refused_with_the_owner() {
        let dir = scratch("busy");
        let first = InstanceLock::acquire(&dir).expect("first acquires");
        let error = InstanceLock::acquire(&dir).expect_err("second must fail");
        match error {
            LockError::Busy { owner } => assert_eq!(owner, first.owner()),
            other => panic!("expected Busy, got {other}"),
        }
        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_file_without_a_live_lock_is_reclaimed() {
        let dir = scratch("stale");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(INSTANCE_LOCK_FILE), "999999@stale-host\n").unwrap();
        let lock = InstanceLock::acquire(&dir).expect("stale lock is reusable");
        let text = std::fs::read_to_string(dir.join(INSTANCE_LOCK_FILE)).unwrap();
        assert_eq!(text.trim(), lock.owner());
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
