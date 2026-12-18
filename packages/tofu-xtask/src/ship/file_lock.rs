//! Cross-platform exclusive advisory file lock for the `ship` lifecycle.
//!
//! The workspace declares `rust-version = "1.85"`, while
//! `std::fs::File::{lock, try_lock, unlock}` only stabilized in Rust 1.89.
//! `fs2::FileExt` provides the same exclusive advisory semantics on every
//! supported platform (`flock(2)` on Unix, `LockFileEx` on Windows), matches
//! the lock abstraction used across the rest of the workspace, and compiles on
//! Rust 1.85.

use std::fs::File;
use std::io;
use std::path::Path;

/// Try to take the exclusive lock without blocking.
///
/// Returns `Ok(true)` when acquired, `Ok(false)` when another handle holds it.
pub(super) fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    loop {
        match fs2::FileExt::try_lock_exclusive(file) {
            Ok(()) => return Ok(true),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(err) => return Err(err),
        }
    }
}

/// Take the exclusive lock, waiting until the current holder releases it.
pub(super) fn lock_exclusive(file: &File, path: &Path) -> Result<(), String> {
    loop {
        match fs2::FileExt::lock_exclusive(file) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("lock {}: {err}", path.display())),
        }
    }
}

/// Explicitly release an exclusive lock held by this handle.
pub(super) fn unlock(file: &File) -> io::Result<()> {
    fs2::FileExt::unlock(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};

    fn open_rw(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    #[test]
    fn exclusive_lock_reports_contention_and_releases_on_unlock_and_close() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join(".test.lock");
        fs::write(&lock_path, b"").unwrap();

        let holder = open_rw(&lock_path);
        let probe = open_rw(&lock_path);
        assert!(try_lock_exclusive(&holder).unwrap());
        assert!(
            !try_lock_exclusive(&probe).unwrap(),
            "second handle must observe contention while the lock is held"
        );
        unlock(&holder).unwrap();
        assert!(
            try_lock_exclusive(&probe).unwrap(),
            "explicit unlock must release the lock for another handle"
        );
        drop(probe);

        // Closing the last holder releases the lock (unlock on close).
        let holder = open_rw(&lock_path);
        assert!(try_lock_exclusive(&holder).unwrap());
        drop(holder);
        let probe = open_rw(&lock_path);
        assert!(
            try_lock_exclusive(&probe).unwrap(),
            "closing the holding handle must release the lock"
        );
    }
}
