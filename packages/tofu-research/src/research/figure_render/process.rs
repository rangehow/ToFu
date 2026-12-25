//! Bounded subprocess execution with Unix process-group isolation and atomic output staging.

use super::FigureRenderError;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAX_SUBPROCESS_BYTES: usize = 1_048_576;
const POLL_MS: u64 = 10;
const PIPE_REAP_GRACE: Duration = Duration::from_millis(500);
const POST_KILL_REAP_GRACE: Duration = Duration::from_millis(200);
#[cfg(unix)]
const KILL_WAIT_GRACE: Duration = Duration::from_secs(2);
#[cfg(unix)]
const KILL_POLL_INTERVAL: Duration = Duration::from_millis(10);
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct TempWorkspace {
    pub(super) path: PathBuf,
}

impl TempWorkspace {
    pub(super) fn new(tag: &str) -> Result<Self, FigureRenderError> {
        let base = std::env::temp_dir();
        let digest = crc32fast::hash(tag.as_bytes());
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("tofu-figure-render-{pid}-{digest:08x}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(FigureRenderError::new(
                        "io_error",
                        format!(
                            "cannot create temporary workspace {}: {err}",
                            path.display()
                        ),
                    ))
                }
            }
        }
        Err(FigureRenderError::new(
            "io_error",
            "cannot allocate a unique temporary workspace after 64 attempts",
        ))
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), FigureRenderError> {
    if path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .is_none()
    {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!("output path {} has no parent directory", path.display()),
        ));
    }
    if path.file_name().and_then(|n| n.to_str()).is_none() {
        return Err(FigureRenderError::new(
            "invalid_request",
            "output path has no file name",
        ));
    }
    tofu_bytes_util::fs_safe::write_file_atomic(path, bytes).map_err(|err| {
        FigureRenderError::new(
            "io_error",
            format!("cannot publish output {}: {err}", path.display()),
        )
    })
}

pub(super) struct BoundedRun {
    pub(super) status: Option<i32>,
    #[allow(dead_code)]
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) timed_out: bool,
}

#[cfg(any(unix, test))]
pub(super) fn should_signal_process_group(
    pgid: u32,
    self_pid: u32,
    caller_pgid: Option<u32>,
) -> bool {
    pgid > 1
        && pgid <= i32::MAX as u32
        && pgid != self_pid
        && matches!(caller_pgid, Some(cur) if cur != pgid)
}

#[cfg(any(unix, test))]
pub(super) fn unix_kill_args(pgid: u32) -> Option<[String; 4]> {
    if pgid <= 1 || pgid > i32::MAX as u32 {
        return None;
    }
    // Always include `--` before `-<pgid>`: procps-ng `kill -9 -1582490` without
    // `--` parses `-1582490` as `-1` and broadcasts SIGKILL to every user process.
    Some([
        "-s".to_string(),
        "KILL".to_string(),
        "--".to_string(),
        format!("-{pgid}"),
    ])
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_pgid(stat: &str) -> Option<u32> {
    let after_comm = stat.rfind(')')?.checked_add(1)?;
    stat.get(after_comm..)?
        .split_whitespace()
        .nth(2)?
        .parse::<u32>()
        .ok()
}

#[cfg(target_os = "linux")]
fn current_process_group_id() -> Option<u32> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    parse_proc_stat_pgid(&stat)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_process_group_id() -> Option<u32> {
    let output = Command::new("/bin/ps")
        .args(["-o", "pgid=", "-p", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(unix)]
fn unix_kill_program() -> Option<&'static str> {
    if Path::new("/bin/kill").is_file() {
        Some("/bin/kill")
    } else if Path::new("/usr/bin/kill").is_file() {
        Some("/usr/bin/kill")
    } else {
        None
    }
}

#[cfg(unix)]
fn wait_killer_bounded(child: &mut std::process::Child) {
    let deadline = Instant::now() + KILL_WAIT_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(remaining.min(KILL_POLL_INTERVAL));
            }
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: u32) {
    if !should_signal_process_group(pgid, std::process::id(), current_process_group_id()) {
        return;
    }
    let Some(args) = unix_kill_args(pgid) else {
        return;
    };
    let Some(program) = unix_kill_program() else {
        return;
    };
    let Ok(mut killer) = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    wait_killer_bounded(&mut killer);
}

struct ProcessGroupGuard {
    child: std::process::Child,
    #[cfg(unix)]
    pgid: u32,
    reaped: bool,
    group_killed: bool,
}

impl ProcessGroupGuard {
    fn new(child: std::process::Child) -> Self {
        #[cfg(unix)]
        let pgid = child.id();
        Self {
            child,
            #[cfg(unix)]
            pgid,
            reaped: false,
            group_killed: false,
        }
    }

    fn kill_group_and_reap(&mut self) {
        if !self.group_killed {
            #[cfg(unix)]
            kill_process_group(self.pgid);
            self.group_killed = true;
        }
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_group_and_reap();
    }
}

fn spawn_pipe_reader(pipe: Option<Box<dyn std::io::Read + Send>>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = pipe {
            let mut limited = pipe.take(MAX_SUBPROCESS_BYTES as u64 + 1);
            let _ = limited.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

fn recv_pipe_bounded(
    rx: &mpsc::Receiver<Vec<u8>>,
    deadline: Instant,
    guard: &mut ProcessGroupGuard,
) -> Vec<u8> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(bytes) => bytes,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // An orphaned grandchild is still holding the pipe write-end open:
            // terminate the isolated process group and allow a brief bounded reap grace.
            guard.kill_group_and_reap();
            rx.recv_timeout(POST_KILL_REAP_GRACE).unwrap_or_default()
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Vec::new(),
    }
}

pub(super) fn run_bounded(command: &mut Command, timeout: Duration) -> std::io::Result<BoundedRun> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut guard = ProcessGroupGuard::new(command.spawn()?);
    let stdout_pipe = guard.child.stdout.take();
    let stderr_pipe = guard.child.stderr.take();
    let stdout_rx =
        spawn_pipe_reader(stdout_pipe.map(|p| Box::new(p) as Box<dyn std::io::Read + Send>));
    let stderr_rx =
        spawn_pipe_reader(stderr_pipe.map(|p| Box::new(p) as Box<dyn std::io::Read + Send>));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut status = None;
    loop {
        match guard.child.try_wait() {
            Ok(Some(exit)) => {
                status = exit.code();
                guard.reaped = true;
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    guard.kill_group_and_reap();
                    break;
                }
                std::thread::sleep(Duration::from_millis(POLL_MS));
            }
            Err(err) => {
                guard.kill_group_and_reap();
                return Err(err);
            }
        }
    }
    let reap_deadline = Instant::now() + PIPE_REAP_GRACE;
    let stdout = recv_pipe_bounded(&stdout_rx, reap_deadline, &mut guard);
    let stderr = recv_pipe_bounded(&stderr_rx, reap_deadline, &mut guard);
    Ok(BoundedRun {
        status,
        stdout,
        stderr,
        timed_out,
    })
}
