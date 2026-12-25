//! Zero-unsafe subprocess process-group isolation, safe single-component filename
//! validation, and collision-free RAII temporary file allocation for `motion::cinema`.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const KILL_WAIT_GRACE: Duration = Duration::from_millis(200);
const KILL_POLL_INTERVAL: Duration = Duration::from_millis(10);
const TEMP_CREATE_ATTEMPTS: usize = 256;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Place `cmd` into its own Unix process group (`pgid == child_pid`) so timeouts,
/// aborts, and RAII teardown can terminate the entire descendant tree cleanly.
#[cfg(unix)]
pub(super) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
pub(super) fn configure_isolated_process_group(_cmd: &mut Command) {}

#[cfg(any(unix, test))]
pub(super) fn should_signal_process_group(
    pid: u32,
    self_pid: u32,
    caller_pgid: Option<u32>,
) -> bool {
    // Reject 0 (caller's group), 1 (`-1` broadcasts), values outside `pid_t`,
    // our own PID, and our own process group.
    pid > 1
        && pid <= i32::MAX as u32
        && pid != self_pid
        && matches!(caller_pgid, Some(pgid) if pgid != pid)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_stat_pgid(stat: &str) -> Option<u32> {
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
fn wait_killer_bounded(child: &mut Child) {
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
                thread::sleep(remaining.min(KILL_POLL_INTERVAL));
            }
        }
    }
}

/// Send `SIGKILL` to the owned process group `-<pid>` without `unsafe` code.
#[cfg(unix)]
pub(super) fn kill_process_group_if_owned(pid: u32) {
    if !should_signal_process_group(pid, std::process::id(), current_process_group_id()) {
        return;
    }
    let Some(program) = unix_kill_program() else {
        return;
    };
    let Ok(mut killer) = Command::new(program)
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    wait_killer_bounded(&mut killer);
}

#[cfg(not(unix))]
pub(super) fn kill_process_group_if_owned(_pid: u32) {}

/// Validate that `raw` is a single safe filename component (rejecting empty,
/// surrounding whitespace, `/`, `\`, `..`, `.`, `\0`, `:`, and control chars).
pub(super) fn validate_safe_filename_component(raw: &str, label: &str) -> io::Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {label}: must be a single safe filename component"),
        ));
    }
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {label}: must be a single safe filename component"),
        )),
    }
}

/// Collision-free sibling temporary file created exclusively (`O_CREAT | O_EXCL | O_NOFOLLOW`)
/// with guaranteed RAII cleanup on drop unless persisted via [`UniqueTempFile::persist_to`].
pub(super) struct UniqueTempFile {
    path: PathBuf,
    armed: bool,
}

impl UniqueTempFile {
    pub(super) fn create(parent: &Path, prefix: &str, ext: &str) -> io::Result<Self> {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        fs::create_dir_all(dir)?;
        let safe_prefix: String = prefix
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        let safe_prefix = if safe_prefix.is_empty() {
            "tmp".to_owned()
        } else {
            safe_prefix
        };
        let safe_ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let pid = std::process::id();

        for _ in 0..TEMP_CREATE_ATTEMPTS {
            let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = if safe_ext.is_empty() {
                format!(".{safe_prefix}.{pid}.{seq}.tmp")
            } else {
                format!(".{safe_prefix}.{pid}.{seq}.tmp.{safe_ext}")
            };
            let candidate = dir.join(name);
            let res = Self::create_exclusive(&candidate);
            match res {
                Ok(()) => {
                    return Ok(Self {
                        path: candidate,
                        armed: true,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        ))
    }

    #[cfg(unix)]
    fn create_exclusive(path: &Path) -> io::Result<()> {
        use rustix::fs::{open, Mode, OFlags};
        use rustix::io::Errno;
        match open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(_fd) => Ok(()),
            Err(Errno::EXIST) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "temp file exists",
            )),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    #[cfg(not(unix))]
    fn create_exclusive(path: &Path) -> io::Result<()> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn persist_to(mut self, target: &Path) -> io::Result<()> {
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&self.path, target)?;
        self.armed = false;
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        tofu_bytes_util::fs_safe::sync_parent_dir(parent)
    }
}

impl Drop for UniqueTempFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}
