//! Owned close-on-exec file lock lease (`flock` on Unix, `LockFileEx` on Windows).

#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

/// An owned close-on-exec handle holding an advisory file lock lease.
///
/// On Unix, explicitly calls `flock(LOCK_UN)` before closing so releasing a
/// lease never lingers through a concurrent thread's brief `fork()`-before-
/// `exec()` window. On Windows, explicitly calls `UnlockFileEx` before drop.
#[derive(Debug)]
pub struct FlockLease {
    #[cfg(unix)]
    inner: OwnedFd,
    #[cfg(windows)]
    inner: std::fs::File,
}

#[cfg(unix)]
impl FlockLease {
    pub fn from_owned(fd: OwnedFd) -> Self {
        FlockLease { inner: fd }
    }
}

#[cfg(windows)]
impl FlockLease {
    pub fn from_file(file: std::fs::File) -> Self {
        FlockLease { inner: file }
    }
}

#[cfg(unix)]
impl AsRawFd for FlockLease {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

impl Drop for FlockLease {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: `self.inner` is a valid open descriptor owned by this lease.
        unsafe {
            libc::flock(self.inner.as_raw_fd(), libc::LOCK_UN);
        }
        #[cfg(windows)]
        {
            let _ = crate::win32::unlock_file(&self.inner);
        }
    }
}
