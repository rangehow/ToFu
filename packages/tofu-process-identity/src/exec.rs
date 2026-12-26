//! Unified bounded subprocess execution with Unix process-group isolation,
//! `-pgid` SIGTERM -> SIGKILL reaping, bounded pipe draining, and detached-
//! grandchild pipe-join protection.
//!
//! Shared across `tofu-core-rs`, `tofu-manager`, and `tofu-cli` so short-lived
//! verification, git, probe, and pre-boot subprocesses never leak orphan
//! grandchildren or hang on inherited stdout/stderr file descriptors.

use std::io::{self, Read};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const TERM_TO_KILL_GRACE: Duration = Duration::from_millis(200);
const PIPE_CHUNK_BYTES: usize = 4096;

/// Place the child into its own Unix process group (`pgid == child_pid`) so
/// timeout or abort reaping can signal `-pgid` atomically.
#[cfg(unix)]
pub fn configure_isolated_process_group(cmd: &mut Command) {
    cmd.process_group(0);
}

/// Start the child in a new Unix session (`setsid`), isolating both session and
/// process group from the caller's controlling terminal.
#[cfg(unix)]
pub fn configure_new_session(cmd: &mut Command) {
    // SAFETY: `libc::setsid` is async-signal-safe and accesses no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

/// Send `sig` to the entire Unix process group `-pid` (no-op if `pid == 0` or
/// out of `pid_t` range).
#[cfg(unix)]
pub fn signal_process_group(pid: u32, sig: libc::c_int) {
    if pid > 0 && pid <= i32::MAX as u32 {
        // SAFETY: sending a signal to `-pgid` is a standard POSIX syscall with
        // no Rust aliasing invariants.
        unsafe {
            libc::kill(-(pid as libc::pid_t), sig);
        }
    }
}

/// Captured outcome of [`run_bounded_process_group`].
#[derive(Debug)]
pub struct BoundedExecOutcome {
    pub status: Option<ExitStatus>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl BoundedExecOutcome {
    /// True when the child exited cleanly within its deadline (exit code 0).
    pub fn success(&self) -> bool {
        !self.timed_out && self.status.is_some_and(|st| st.success())
    }
}

struct PipeBufferState {
    kept: Vec<u8>,
    truncated: bool,
    finished: bool,
}

struct BoundedPipeTask {
    state: Arc<(Mutex<PipeBufferState>, Condvar)>,
}

impl BoundedPipeTask {
    fn spawn<R: Read + Send + 'static>(mut reader: R, max_bytes: usize) -> Self {
        let state = Arc::new((
            Mutex::new(PipeBufferState {
                kept: Vec::new(),
                truncated: false,
                finished: false,
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&state);
        let spawn_res = thread::Builder::new()
            .name("tofu-pipe-drain".into())
            .spawn(move || {
                let mut buf = [0u8; PIPE_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let (lock, _) = &*bg;
                            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.kept.len() < max_bytes {
                                let room = max_bytes - guard.kept.len();
                                let take = n.min(room);
                                guard.kept.extend_from_slice(&buf[..take]);
                                if take < n {
                                    guard.truncated = true;
                                }
                            } else {
                                guard.truncated = true;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let (lock, cvar) = &*bg;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.finished = true;
                cvar.notify_all();
            });
        if spawn_res.is_err() {
            let (lock, cvar) = &*state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.finished = true;
            cvar.notify_all();
        }
        Self { state }
    }

    fn join_until(self, deadline: Instant) -> (Vec<u8>, bool) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.finished {
                return (std::mem::take(&mut guard.kept), guard.truncated);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // A detached grandchild may still hold the write end open;
                // return all bytes captured so far instead of discarding them.
                return (std::mem::take(&mut guard.kept), guard.truncated);
            }
            let (next, timeout_res) = cvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
            if timeout_res.timed_out() {
                return (std::mem::take(&mut guard.kept), guard.truncated);
            }
        }
    }
}

fn reap_child_with_grace(child: &mut std::process::Child, grace: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                thread::sleep(remaining.min(POLL_INTERVAL));
            }
            Err(_) => return None,
        }
    }
}

fn terminate_process_group_and_reap(
    child: &mut std::process::Child,
    reap_grace: Duration,
) -> Option<ExitStatus> {
    #[cfg(unix)]
    {
        let pid = child.id();
        signal_process_group(pid, libc::SIGTERM);
        let term_grace = reap_grace.min(TERM_TO_KILL_GRACE);
        if let Some(st) = reap_child_with_grace(child, term_grace) {
            return Some(st);
        }
        signal_process_group(pid, libc::SIGKILL);
        let _ = child.kill();
        reap_child_with_grace(child, reap_grace)
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        reap_child_with_grace(child, reap_grace)
    }
}

/// Spawn `cmd` in an isolated Unix process group with `Stdio::null()` stdin,
/// bounded concurrent stdout/stderr draining, wall-clock timeout enforcement,
/// and `-pgid` SIGTERM -> SIGKILL reaping.
pub fn run_bounded_process_group(
    cmd: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    reap_grace: Duration,
) -> io::Result<BoundedExecOutcome> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    configure_isolated_process_group(cmd);

    let deadline = Instant::now() + timeout;
    let mut child = cmd.spawn()?;
    let stdout_task = child
        .stdout
        .take()
        .map(|out| BoundedPipeTask::spawn(out, max_stream_bytes));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| BoundedPipeTask::spawn(err, max_stream_bytes));

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    timed_out = true;
                    break terminate_process_group_and_reap(&mut child, reap_grace);
                }
                thread::sleep(remaining.min(POLL_INTERVAL));
            }
            Err(err) => {
                let _ = terminate_process_group_and_reap(&mut child, reap_grace);
                let join_deadline = Instant::now() + reap_grace;
                if let Some(task) = stdout_task {
                    let _ = task.join_until(join_deadline);
                }
                if let Some(task) = stderr_task {
                    let _ = task.join_until(join_deadline);
                }
                return Err(err);
            }
        }
    };

    let join_deadline = Instant::now() + reap_grace;
    let (stdout, stdout_truncated) = stdout_task
        .map(|task| task.join_until(join_deadline))
        .unwrap_or_default();
    let (stderr, stderr_truncated) = stderr_task
        .map(|task| task.join_until(join_deadline))
        .unwrap_or_default();

    Ok(BoundedExecOutcome {
        status,
        timed_out,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

/// Convenience wrapper over [`run_bounded_process_group`] returning a standard
/// [`std::process::Output`] or `io::ErrorKind::TimedOut` when the deadline elapses.
pub fn run_bounded_output(
    cmd: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    reap_grace: Duration,
    context: &str,
) -> io::Result<Output> {
    let outcome = run_bounded_process_group(cmd, timeout, max_stream_bytes, reap_grace)?;
    if outcome.timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{context} timed out"),
        ));
    }
    let Some(status) = outcome.status else {
        return Err(io::Error::other(format!("{context} exited without status")));
    };
    Ok(Output {
        status,
        stdout: outcome.stdout,
        stderr: outcome.stderr,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn normal_exit_and_bounded_stream_truncation() {
        let mut ok_cmd = Command::new("/bin/sh");
        ok_cmd.args(["-c", "printf 'hello'; printf 'warn' >&2"]);
        let res = run_bounded_process_group(
            &mut ok_cmd,
            Duration::from_secs(5),
            64,
            Duration::from_millis(500),
        )
        .expect("normal command succeeds");
        assert!(res.success());
        assert!(!res.stdout_truncated);
        assert!(!res.stderr_truncated);
        assert_eq!(res.stdout, b"hello");
        assert_eq!(res.stderr, b"warn");

        let mut chatty = Command::new("/bin/sh");
        chatty.args([
            "-c",
            "dd if=/dev/zero bs=4096 count=16 2>/dev/null | tr '\\0' 'a'; dd if=/dev/zero bs=4096 count=16 2>/dev/null | tr '\\0' 'b' >&2",
        ]);
        let capped = run_bounded_process_group(
            &mut chatty,
            Duration::from_secs(5),
            256,
            Duration::from_millis(500),
        )
        .expect("chatty child must drain without deadlocking");
        assert!(capped.success());
        assert!(capped.stdout_truncated);
        assert!(capped.stderr_truncated);
        assert_eq!(capped.stdout.len(), 256);
        assert_eq!(capped.stderr.len(), 256);
    }

    #[test]
    fn timeout_reaps_entire_process_group_including_children() {
        let dir = tempfile::tempdir().unwrap();
        let child_pid_file = dir.path().join("child.pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            &format!("sleep 30 & echo $! > '{}'; wait", child_pid_file.display()),
        ]);
        let started = Instant::now();
        let res = run_bounded_process_group(
            &mut cmd,
            Duration::from_millis(180),
            1024,
            Duration::from_millis(400),
        )
        .expect("timed out command returns bounded outcome");
        assert!(res.timed_out);
        assert!(!res.success());
        assert!(started.elapsed() < Duration::from_secs(3));

        if let Ok(raw_pid) = std::fs::read_to_string(&child_pid_file) {
            if let Ok(pid) = raw_pid.trim().parse::<libc::pid_t>() {
                // Give the OS a brief moment to clean up the killed grandchild.
                let mut alive = true;
                for _ in 0..20 {
                    // SAFETY: kill(pid, 0) checks liveness only.
                    if unsafe { libc::kill(pid, 0) } != 0 {
                        alive = false;
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                assert!(
                    !alive,
                    "grandchild pid {pid} should have been reaped via -pgid"
                );
            }
        }
    }

    #[test]
    fn detached_grandchild_holding_stdout_does_not_hang_caller() {
        let dir = tempfile::tempdir().unwrap();
        let sleeper_pid_file = dir.path().join("sleeper.pid");
        let mut cmd = Command::new("/bin/sh");
        // Intentionally leave stdout inherited by the background sleeper so the
        // pipe stays open past `reap_grace`; the caller must return promptly AND
        // retain bytes already written before detachment.
        cmd.args([
            "-c",
            &format!(
                "printf 'ok'; sleep 10 </dev/null 2>/dev/null & echo $! > '{}'",
                sleeper_pid_file.display()
            ),
        ]);
        let started = Instant::now();
        let res = run_bounded_process_group(
            &mut cmd,
            Duration::from_secs(5),
            1024,
            Duration::from_millis(250),
        )
        .expect("caller must return promptly even if grandchild survives");
        assert!(res.success());
        assert_eq!(res.stdout, b"ok");
        assert!(started.elapsed() < Duration::from_secs(3));

        if let Ok(raw_pid) = std::fs::read_to_string(&sleeper_pid_file) {
            if let Ok(pid) = raw_pid.trim().parse::<libc::pid_t>() {
                // SAFETY: clean up test background sleeper.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}
