//! Small shared primitives: a stop signal, digests, wall clock, jittered backoff.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Timeout for short local OS/toolchain probes (moved from `commands::egress`'s
/// 5-second `scutil --proxy` cap).
pub(crate) const SHORT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
// Matches the existing `child.try_wait()` cadence in `companion.rs` and `post_install.rs`.
const CHILD_WAIT_POLL: Duration = Duration::from_millis(50);

/// A settable, waitable stop signal (Python `threading.Event`).
#[derive(Clone, Default)]
pub struct Stop(Arc<(Mutex<bool>, Condvar)>);

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self) {
        let (lock, cond) = &*self.0;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cond.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *self.0 .0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait up to `timeout`; returns whether the signal is set.
    pub fn wait(&self, timeout: Duration) -> bool {
        let (lock, cond) = &*self.0;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cond
            .wait_timeout_while(guard, timeout, |set| !*set)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

pub use tofu_bytes_util::sha256_hex;

pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// A uniform random number in [0, 1) from the OS generator (via uuid v4).
pub fn random_unit() -> f64 {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[..8]);
    (u64::from_le_bytes(word) >> 11) as f64 / (1u64 << 53) as f64
}

/// Reconnect backoff of `packages/tofu-node/src/_runtime.retry_delay`: exponential
/// in consecutive failures, capped at 60 s, jittered over its upper half.
pub fn retry_delay(interval: f64, failures: u32) -> Duration {
    let ceiling = (interval.max(0.001) * 2f64.powi(failures.min(8) as i32)).min(60.0);
    Duration::from_secs_f64(ceiling / 2.0 + random_unit() * ceiling / 2.0)
}

/// `sys.platform` of the Python node, which the Home stores and shows.
pub fn python_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

/// Truncate to at most `max` characters (Python slicing on code points).
pub use tofu_bytes_util::truncate_chars;

/// Output captured by [`run_bounded_output`] and [`run_bounded_output_with_timeout`].
#[derive(Debug)]
pub(crate) struct BoundedOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) timed_out: bool,
    /// True when stdout or stderr exceeded `max_bytes` and excess bytes were discarded.
    #[allow(dead_code)]
    pub(crate) truncated: bool,
}

impl BoundedOutput {
    pub(crate) fn success(&self) -> bool {
        !self.timed_out && self.status.success()
    }
}

fn drain_bounded<R: Read>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let _ = reader
        .by_ref()
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut kept);
    let truncated = kept.len() > max_bytes;
    if truncated {
        kept.truncate(max_bytes);
        let _ = io::copy(&mut reader, &mut io::sink());
    }
    (kept, truncated)
}

fn spawn_drain<R: Read + Send + 'static>(
    reader: Option<R>,
    remaining: Arc<AtomicU8>,
    pipes_closed: Stop,
    max_bytes: usize,
) -> io::Result<std::thread::JoinHandle<(Vec<u8>, bool)>> {
    std::thread::Builder::new().spawn(move || {
        let out = reader
            .map(|r| drain_bounded(r, max_bytes))
            .unwrap_or_default();
        if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            pipes_closed.set();
        }
        out
    })
}

/// Run `cmd` with `stdin(Stdio::null())`, piped stdout/stderr drained
/// concurrently (each capped at `max_bytes` retained bytes while draining
/// excess bytes to EOF), and a wall-clock `timeout`.
///
/// On timeout, the child is killed and reaped via `child.kill()` and
/// `child.wait()`, and both drain threads are joined once the pipes close.
pub(crate) fn run_bounded_output(
    cmd: Command,
    timeout: Duration,
    max_bytes: usize,
) -> io::Result<BoundedOutput> {
    run_bounded_output_with_timeout(cmd, Some(timeout), max_bytes)
}

/// Run `cmd` with `stdin(Stdio::null())`, piped stdout/stderr drained
/// concurrently (each capped at `max_bytes` retained bytes while draining
/// excess bytes to EOF), and an optional wall-clock `timeout`.
///
/// When `timeout` is `None`, the child is allowed to run to completion while
/// both streams remain bounded in memory and drained to EOF. On timeout, the
/// child is killed and reaped via `child.kill()` and `child.wait()`, and both
/// drain threads are joined once the pipes close.
pub(crate) fn run_bounded_output_with_timeout(
    mut cmd: Command,
    timeout: Option<Duration>,
    max_bytes: usize,
) -> io::Result<BoundedOutput> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let remaining = Arc::new(AtomicU8::new(2));
    let pipes_closed = Stop::new();
    let stdout_handle =
        match spawn_drain(stdout, remaining.clone(), pipes_closed.clone(), max_bytes) {
            Ok(handle) => handle,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };
    let stderr_handle =
        match spawn_drain(stderr, remaining.clone(), pipes_closed.clone(), max_bytes) {
            Ok(handle) => handle,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    pipes_closed.set();
                }
                if pipes_closed.wait(CHILD_WAIT_POLL) {
                    let _ = stdout_handle.join();
                }
                return Err(err);
            }
        };

    let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
    let mut timed_out = false;
    let mut status = None;
    let mut yielded_after_close = false;
    loop {
        match child.try_wait() {
            Ok(Some(exit)) => {
                status = Some(exit);
                break;
            }
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                if pipes_closed.wait(CHILD_WAIT_POLL) {
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                }
                return Err(err);
            }
        }
        let step = if let Some(deadline) = deadline {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                timed_out = true;
                break;
            };
            if rem.is_zero() {
                timed_out = true;
                break;
            }
            rem.min(CHILD_WAIT_POLL)
        } else {
            CHILD_WAIT_POLL
        };
        if pipes_closed.is_set() {
            if !yielded_after_close {
                yielded_after_close = true;
                std::thread::yield_now();
            } else {
                std::thread::sleep(step);
            }
        } else {
            pipes_closed.wait(step);
        }
    }

    let status = if let Some(exit) = status {
        exit
    } else {
        let _ = child.kill();
        child.wait()?
    };
    let collect = !timed_out || pipes_closed.wait(CHILD_WAIT_POLL);
    let (stdout, stderr, truncated) = if collect {
        let (out, out_trunc) = stdout_handle.join().unwrap_or_default();
        let (err, err_trunc) = stderr_handle.join().unwrap_or_default();
        (out, err, out_trunc || err_trunc)
    } else {
        (Vec::new(), Vec::new(), false)
    };
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        timed_out,
        truncated,
    })
}

/// Run a short local probe bounded by [`SHORT_PROBE_TIMEOUT`] and the bridge
/// contract's `stream_bytes_floor`.
pub(crate) fn run_short_probe(cmd: Command) -> io::Result<BoundedOutput> {
    run_bounded_output(
        cmd,
        SHORT_PROBE_TIMEOUT,
        crate::contract::limit("stream_bytes_floor"),
    )
}

/// Open `path` for reading without following a final symlink or blocking on a
/// FIFO, verifying that the opened descriptor refers to a regular file.
pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok(file)
}

/// Read an already-open regular `file`, rejecting sizes strictly above `max_bytes`.
pub(crate) fn read_file_bounded(file: &mut File, max_bytes: u64) -> io::Result<Vec<u8>> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    (&mut *file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// Open `path` with [`open_regular_nofollow`] and read at most `max_bytes`.
pub(crate) fn read_regular_nofollow_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut file = open_regular_nofollow(path)?;
    read_file_bounded(&mut file, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_capped_and_jittered() {
        for failures in 0..20 {
            let delay = retry_delay(1.0, failures).as_secs_f64();
            let ceiling = (2f64.powi(failures.min(8) as i32)).min(60.0);
            assert!(
                delay >= ceiling / 2.0 && delay <= ceiling,
                "{failures}: {delay}"
            );
        }
    }

    #[test]
    fn stop_wakes_waiters() {
        let stop = Stop::new();
        let other = stop.clone();
        let handle = std::thread::spawn(move || other.wait(Duration::from_secs(30)));
        stop.set();
        assert!(handle.join().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_output_captures_normal_stdout_and_stderr() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "printf 'hello out'; printf 'hello err' >&2"]);
        let out = run_bounded_output(cmd, Duration::from_secs(5), 1024).unwrap();
        assert!(out.success());
        assert!(!out.timed_out);
        assert!(!out.truncated);
        assert_eq!(out.stdout, b"hello out");
        assert_eq!(out.stderr, b"hello err");
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_output_kills_hanging_process_promptly() {
        let started = std::time::Instant::now();
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("60");
        let out = run_bounded_output(cmd, Duration::from_millis(150), 1024).unwrap();
        let elapsed = started.elapsed();
        assert!(out.timed_out, "expected timed_out=true, got {out:?}");
        assert!(!out.success());
        assert!(
            elapsed < Duration::from_secs(3),
            "hanging child took too long to terminate: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_output_caps_runaway_stdout_and_stderr_without_deadlock() {
        let started = std::time::Instant::now();
        let mut cmd = std::process::Command::new("sh");
        // Write 256 KiB (> typical 64 KiB pipe buffer) to stderr first, then stdout,
        // so sequential reading of stdout-before-stderr would deadlock.
        cmd.args([
            "-c",
            "dd if=/dev/zero bs=65536 count=4 >&2 2>/dev/null; dd if=/dev/zero bs=65536 count=4 2>/dev/null",
        ]);
        let out = run_bounded_output(cmd, Duration::from_secs(5), 1024).unwrap();
        assert!(out.success(), "expected clean exit, got {out:?}");
        assert!(!out.timed_out);
        assert!(out.truncated);
        assert_eq!(out.stdout.len(), 1024);
        assert_eq!(out.stderr.len(), 1024);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn w30_run_bounded_output_with_timeout_none_caps_and_drains_without_deadlock() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args([
            "-c",
            "cat >/dev/null; dd if=/dev/zero bs=65536 count=4 >&2 2>/dev/null; dd if=/dev/zero bs=65536 count=4 2>/dev/null",
        ]);
        let out = run_bounded_output_with_timeout(cmd, None, 1024).unwrap();
        assert!(out.success(), "expected clean exit, got {out:?}");
        assert!(!out.timed_out);
        assert!(out.truncated);
        assert_eq!(out.stdout.len(), 1024);
        assert_eq!(out.stderr.len(), 1024);
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_output_exact_cap_and_closed_pipes_hang() {
        let mut exact = std::process::Command::new("sh");
        exact.args(["-c", "printf '12345'; printf 'abcde' >&2"]);
        let out = run_bounded_output(exact, Duration::from_secs(5), 5).unwrap();
        assert!(out.success() && !out.truncated);
        assert_eq!(out.stdout, b"12345");
        assert_eq!(out.stderr, b"abcde");

        let started = Instant::now();
        let mut silent = std::process::Command::new("sh");
        silent.args(["-c", "exec >/dev/null 2>&1; exec sleep 60"]);
        let out = run_bounded_output(silent, Duration::from_millis(150), 64).unwrap();
        assert!(out.timed_out && !out.success());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_nofollow_bounded_rejects_symlinks_dirs_fifos_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("ok.txt");
        std::fs::write(&regular, b"12345").unwrap();
        assert_eq!(
            read_regular_nofollow_bounded(&regular, 5).unwrap(),
            b"12345"
        );
        assert_eq!(
            read_regular_nofollow_bounded(&regular, 4)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_regular_nofollow_bounded(&dir.path().join("missing"), 5)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let subdir = dir.path().join("sub");
        std::fs::create_dir(&subdir).unwrap();
        assert!(read_regular_nofollow_bounded(&subdir, 5).is_err());

        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert!(read_regular_nofollow_bounded(&link, 5).is_err());

        let fifo = dir.path().join("pipe");
        if Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(open_regular_nofollow(&fifo).is_err());
        }
    }
}
