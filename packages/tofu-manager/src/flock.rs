//! Owned close-on-exec `flock` lease.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};

/// An owned `O_CLOEXEC` file descriptor holding an `flock` lease.
///
/// Explicitly calls `flock(LOCK_UN)` before closing so releasing a lease never
/// lingers through a concurrent thread's brief `fork()`-before-`exec()` window.
#[derive(Debug)]
pub struct FlockLease(OwnedFd);

impl FlockLease {
    pub fn from_owned(fd: OwnedFd) -> Self {
        FlockLease(fd)
    }
}

impl AsRawFd for FlockLease {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Drop for FlockLease {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid open descriptor owned by this lease.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
