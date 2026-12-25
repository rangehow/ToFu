//! SSH/SFTP-style transport for machines with no Tofu client.
//!
//! The adapter uses the system OpenSSH client with a registered host, a
//! pinned known-hosts file, batch mode and strict host-key checking. Paths,
//! patterns and commands are base64 operands inside fixed shell scripts, so no
//! model-controlled byte is ever interpolated into shell syntax.
//!
//! Writes are version-checked before a same-directory temp file is renamed
//! over the target. A transport failure after the write is sent is `Unknown`,
//! never a silent replay.

use super::{TransportError, WorkspaceTransport, WriteResult};
use crate::access::{AccessKind, SshAccess};
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ResourceId};
use crate::inventory::{resource_id_for, RootProjection, SshHostProjection};
use crate::path::RootPath;
use crate::versioning::{FileVersion, VersionAuthority};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::io::Write;
use std::process::{Command, Stdio};

const EXIT_BAD_ARGUMENT: i32 = 90;
const EXIT_REMOTE_ERROR: i32 = 91;
const EXIT_WRITE_FAILED: i32 = 92;
const EXIT_VERSION_CONFLICT: i32 = 42;
const EXIT_NOT_FOUND: i32 = 44;

const READ_SCRIPT: &str = r#"p=$(printf %s "$1" | base64 -d) || exit 90; exec cat -- "$p""#;

const STAT_SCRIPT: &str = r#"p=$(printf %s "$1" | base64 -d) || exit 90
if [ ! -e "$p" ]; then exit 44; fi
h=$(sha256sum -- "$p" 2>/dev/null | cut -d" " -f1)
[ -n "$h" ] || h=$(shasum -a 256 -- "$p" 2>/dev/null | cut -d" " -f1)
[ -n "$h" ] || exit 91
size=$(wc -c < "$p") || exit 91
m=$(stat -c %Y -- "$p" 2>/dev/null || stat -f %m -- "$p" 2>/dev/null) || exit 91
printf "%s %s %s\n" "$h" "$size" "$m""#;

const WRITE_SCRIPT: &str = r#"p=$(printf %s "$1" | base64 -d) || exit 90
want=$(printf %s "$2" | base64 -d) || exit 90
if [ -L "$p" ]; then printf "symlink_target_refused" >&2; exit 90; fi
if [ -e "$p" ]; then
  got=$(sha256sum -- "$p" 2>/dev/null | cut -d" " -f1)
  [ -n "$got" ] || got=$(shasum -a 256 -- "$p" 2>/dev/null | cut -d" " -f1)
else
  got=absent
fi
if [ -z "$want" ]; then
  [ "$got" = absent ] || { printf "version_conflict %s" "$got" >&2; exit 42; }
else
  [ "$want" = "$got" ] || { printf "version_conflict %s" "$got" >&2; exit 42; }
fi
d=$(dirname -- "$p") || exit 91
t="$d/.tofu-write.$$"
cat > "$t" || { rm -f -- "$t"; exit 91; }
[ -e "$p" ] && chmod --reference="$p" "$t" 2>/dev/null || true
mv -f -- "$t" "$p" || { rm -f -- "$t"; exit 92; }
h=$(sha256sum -- "$p" 2>/dev/null | cut -d" " -f1)
[ -n "$h" ] || h=$(shasum -a 256 -- "$p" 2>/dev/null | cut -d" " -f1)
size=$(wc -c < "$p") || exit 91
m=$(stat -c %Y -- "$p" 2>/dev/null || stat -f %m -- "$p" 2>/dev/null) || exit 91
printf "%s %s %s\n" "$h" "$size" "$m""#;

const GREP_SCRIPT: &str = r#"r=$(printf %s "$1" | base64 -d) || exit 90
pat=$(printf %s "$2" | base64 -d) || exit 90
exec grep -R -n --binary-files=without-match -e "$pat" -- "$r""#;

const RUN_SCRIPT: &str = r#"r=$(printf %s "$1" | base64 -d) || exit 90
c=$(printf %s "$2" | base64 -d) || exit 90
cd -- "$r" || exit 91
exec sh -c "$c""#;

const LIST_DIR_SCRIPT: &str = r#"p=$(printf %s "$1" | base64 -d) || exit 90
if [ ! -d "$p" ]; then exit 44; fi
exec ls -1Ap -- "$p""#;

const FIND_FILES_SCRIPT: &str = r#"r=$(printf %s "$1" | base64 -d) || exit 90
pat=$(printf %s "$2" | base64 -d) || exit 90
if [ ! -d "$r" ]; then exit 44; fi
if [ -z "$pat" ]; then
  exec find "$r" -maxdepth 6 -not -path "*/.git/*"
else
  exec find "$r" -maxdepth 6 -not -path "*/.git/*" -name "$pat"
fi"#;

/// Read-only POSIX discovery script for SSH-only (agentless) hosts.
/// Reads OS/arch/CPU/RAM/toolchains via standard local OS commands only;
/// never inspects credentials, environment variables or arbitrary user files.
const DISCOVER_SCRIPT: &str = r#"os=$(uname -s 2>/dev/null | tr A-Z a-z)
arch=$(uname -m 2>/dev/null)
cpus=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo "")
mem_kb=$(awk "/MemTotal:/ {print \$2; exit}" /proc/meminfo 2>/dev/null || echo "")
if [ -z "$mem_kb" ] && command -v sysctl >/dev/null 2>&1; then
  mem_b=$(sysctl -n hw.memsize 2>/dev/null || echo "")
  [ -n "$mem_b" ] && mem_kb=$((mem_b / 1024))
fi
printf "os=%s\narch=%s\ncpus=%s\nmem_kb=%s\n" "$os" "$arch" "$cpus" "$mem_kb"
for tool in python3 python uv node npm git cargo rustc java docker nvidia-smi; do
  if command -v "$tool" >/dev/null 2>&1; then
    printf "tool=%s\n" "$tool"
  fi
done
if command -v nvidia-smi >/dev/null 2>&1; then
  gpu_csv=$(nvidia-smi --query-gpu=name,memory.total,memory.free --format=csv,noheader,nounits 2>/dev/null) || gpu_csv=
  if [ -n "$gpu_csv" ]; then
    printf "%s\n" "$gpu_csv" | while IFS=, read -r gname gtot gfree; do
      [ -n "$gname" ] && printf "gpu=%s|%s|%s\n" "$gname" "$gtot" "$gfree"
    done
  fi
fi
index=0
for encoded in "$@"; do
  root=$(printf %s "$encoded" | base64 -d) || exit 90
  if [ -d "$root" ]; then
    device=$(stat -c %d -- "$root" 2>/dev/null || stat -f %d -- "$root" 2>/dev/null || true)
    [ -n "$device" ] || device=unknown
    capacity=$(df -Pk -- "$root" 2>/dev/null | {
      read -r header
      read -r origin total used free remainder && printf "%s %s" "$total" "$free"
    })
    printf "storage=%s %s %s\n" "$index" "$device" "$capacity"
  fi
  index=$((index+1))
done"#;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum RemoteOp {
    ReadFile {
        path: String,
    },
    StatFile {
        path: String,
    },
    WriteFile {
        path: String,
        /// Expected content digest; `None` means the file must not exist.
        expected_sha256: Option<String>,
    },
    ListDir {
        path: String,
    },
    FindFiles {
        root: String,
        pattern: String,
    },
    Grep {
        root: String,
        pattern: String,
    },
    Run {
        root: String,
        command: String,
    },
    Discover {},
    DiscoverStorage {
        roots: Vec<String>,
    },
}

impl RemoteOp {
    fn script_and_args(&self) -> (String, Vec<String>, Option<Vec<u8>>) {
        match self {
            Self::ReadFile { path } => (
                READ_SCRIPT.to_string(),
                vec![BASE64.encode(path.as_bytes())],
                None,
            ),
            Self::StatFile { path } => (
                STAT_SCRIPT.to_string(),
                vec![BASE64.encode(path.as_bytes())],
                None,
            ),
            Self::WriteFile {
                path,
                expected_sha256,
            } => (
                WRITE_SCRIPT.to_string(),
                vec![
                    BASE64.encode(path.as_bytes()),
                    BASE64.encode(expected_sha256.as_deref().unwrap_or("").as_bytes()),
                ],
                None,
            ),
            Self::ListDir { path } => (
                LIST_DIR_SCRIPT.to_string(),
                vec![BASE64.encode(path.as_bytes())],
                None,
            ),
            Self::FindFiles { root, pattern } => (
                FIND_FILES_SCRIPT.to_string(),
                vec![
                    BASE64.encode(root.as_bytes()),
                    BASE64.encode(pattern.as_bytes()),
                ],
                None,
            ),
            Self::Grep { root, pattern } => (
                GREP_SCRIPT.to_string(),
                vec![
                    BASE64.encode(root.as_bytes()),
                    BASE64.encode(pattern.as_bytes()),
                ],
                None,
            ),
            Self::Run { root, command } => (
                RUN_SCRIPT.to_string(),
                vec![
                    BASE64.encode(root.as_bytes()),
                    BASE64.encode(command.as_bytes()),
                ],
                None,
            ),
            Self::Discover {} => (DISCOVER_SCRIPT.to_string(), Vec::new(), None),
            Self::DiscoverStorage { roots } => (
                DISCOVER_SCRIPT.to_string(),
                roots
                    .iter()
                    .map(|root| BASE64.encode(root.as_bytes()))
                    .collect(),
                None,
            ),
        }
    }
}

pub(crate) struct PinnedHost {
    pub(crate) access: SshAccess,
    _trust_dir: tempfile::TempDir,
}

/// Liveness polling cadence matching `tofu-core-rs` `tools::command::COMMAND_POLL_MS`.
const CHILD_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);
/// Bounded post-kill reap/drain grace matching `tofu-core-rs` `tools::command::REAP_GRACE_MS`.
pub(crate) const CHILD_REAP_GRACE: std::time::Duration = std::time::Duration::from_millis(200);

/// POSIX `sockaddr_un.sun_path` capacity including the trailing NUL byte.
#[cfg(all(unix, target_os = "linux"))]
const UNIX_SUN_PATH_MAX_BYTES: usize = 108;
#[cfg(all(unix, not(target_os = "linux")))]
const UNIX_SUN_PATH_MAX_BYTES: usize = 104;
/// OpenSSH `%C` expands to a 40-character lowercase SHA-1 hex digest.
#[cfg(unix)]
const OPENSSH_CONTROL_HASH_BYTES: usize = 40;
/// OpenSSH `muxserver_listen` binds `<ControlPath>.<16-random-chars>` before linking.
#[cfg(unix)]
const OPENSSH_CONTROL_TEMP_SUFFIX_BYTES: usize = 1 + 16;
/// Maximum byte length of the ControlMaster directory so `<dir>/<40-hex>.<16-rand>\0`
/// always fits inside `sockaddr_un.sun_path`.
#[cfg(unix)]
const MAX_CONTROL_DIR_BYTES: usize = UNIX_SUN_PATH_MAX_BYTES
    - 1
    - 1
    - OPENSSH_CONTROL_HASH_BYTES
    - OPENSSH_CONTROL_TEMP_SUFFIX_BYTES;

fn wait_child_reap_bounded(child: &mut std::process::Child) {
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                let Some(remaining) = CHILD_REAP_GRACE.checked_sub(started.elapsed()) else {
                    return;
                };
                if remaining.is_zero() {
                    return;
                }
                std::thread::sleep(remaining.min(CHILD_POLL_INTERVAL));
            }
        }
    }
}

fn read_bounded_and_drain(
    mut reader: impl std::io::Read,
    max_bytes: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining > 0 {
                    out.extend_from_slice(&buf[..n.min(remaining)]);
                }
                if n > remaining {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok((out, truncated))
}

fn read_unbounded(mut reader: impl std::io::Read) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    Ok((out, false))
}

/// RAII guard that kills and boundedly reaps a spawned child on early return,
/// error, or drop unless it has already been waited to completion.
pub(crate) struct KillOnDropChild {
    child: Option<std::process::Child>,
}

impl KillOnDropChild {
    pub(crate) fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    pub(crate) fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.as_mut().and_then(|child| child.stdin.take())
    }

    pub(crate) fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.as_mut().and_then(|child| child.stdout.take())
    }

    pub(crate) fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.as_mut().and_then(|child| child.stderr.take())
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => {
                let status = child.try_wait()?;
                if status.is_some() {
                    self.child = None;
                }
                Ok(status)
            }
            None => Err(std::io::Error::other("child process already reaped")),
        }
    }

    pub(crate) fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| std::io::Error::other("child process already reaped"))?;
        match child.wait() {
            Ok(status) => Ok(status),
            Err(err) => {
                let _ = child.kill();
                wait_child_reap_bounded(&mut child);
                Err(err)
            }
        }
    }

    pub(crate) fn wait_timeout(
        &mut self,
        timeout: Option<std::time::Duration>,
    ) -> std::io::Result<std::process::ExitStatus> {
        let Some(timeout) = timeout else {
            return self.wait();
        };
        let started = std::time::Instant::now();
        loop {
            match self.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => {
                    let remaining = timeout.checked_sub(started.elapsed());
                    let Some(remaining) = remaining.filter(|dur| !dur.is_zero()) else {
                        self.kill_and_reap();
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "subprocess timed out",
                        ));
                    };
                    std::thread::sleep(remaining.min(CHILD_POLL_INTERVAL));
                }
                Err(err) => {
                    self.kill_and_reap();
                    return Err(err);
                }
            }
        }
    }

    pub(crate) fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            wait_child_reap_bounded(&mut child);
        }
    }
}

impl Drop for KillOnDropChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Concurrent reader that drains a child pipe to EOF (retaining at most
/// `max_bytes` when bounded) and joins with a bounded grace deadline so a
/// lingering grandchild holding the descriptor open cannot stall the caller.
pub(crate) struct PipeDrain {
    rx: std::sync::mpsc::Receiver<std::io::Result<(Vec<u8>, bool)>>,
    handle: std::thread::JoinHandle<()>,
}

impl PipeDrain {
    pub(crate) fn spawn(
        reader: impl std::io::Read + Send + 'static,
        max_bytes: Option<usize>,
    ) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::Builder::new()
            .name("tofu-pipe-drain".into())
            .spawn(move || {
                let result = match max_bytes {
                    Some(limit) => read_bounded_and_drain(reader, limit),
                    None => read_unbounded(reader),
                };
                let _ = tx.send(result);
            })?;
        Ok(Self { rx, handle })
    }

    pub(crate) fn finish_by(
        self,
        deadline: std::time::Instant,
    ) -> std::io::Result<(Vec<u8>, bool)> {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match self.rx.recv_timeout(remaining) {
            Ok(result) => {
                let _ = self.handle.join();
                result
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "subprocess output pipe did not close within grace window",
            )),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(std::io::Error::other(
                "subprocess output reader exited unexpectedly",
            )),
        }
    }

    pub(crate) fn finish_best_effort_by(self, deadline: std::time::Instant) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if self.rx.recv_timeout(remaining).is_ok() {
            let _ = self.handle.join();
        }
    }
}

pub(crate) enum StdinSource {
    Null,
    Bytes(Vec<u8>),
    #[cfg(unix)]
    Stdio(Stdio),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamCapture {
    Null,
    Bounded(usize),
    Unbounded,
}

impl StreamCapture {
    fn stdio(self) -> Stdio {
        match self {
            Self::Null => Stdio::null(),
            Self::Bounded(_) | Self::Unbounded => Stdio::piped(),
        }
    }

    fn limit(self) -> Option<Option<usize>> {
        match self {
            Self::Null => None,
            Self::Bounded(limit) => Some(Some(limit)),
            Self::Unbounded => Some(None),
        }
    }
}

pub(crate) struct BoundedOutput {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr: Vec<u8>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) stderr_truncated: bool,
    pub(crate) stdin_error: Option<std::io::Error>,
}

pub(crate) enum BoundedRunError {
    Spawn(std::io::Error),
    Wait(std::io::Error),
}

impl BoundedRunError {
    pub(crate) fn into_io(self) -> std::io::Error {
        match self {
            Self::Spawn(err) | Self::Wait(err) => err,
        }
    }
}

fn finish_stdin_best_effort(
    feeder: Option<(
        std::sync::mpsc::Receiver<Option<std::io::Error>>,
        std::thread::JoinHandle<()>,
    )>,
    deadline: std::time::Instant,
) {
    if let Some((rx, handle)) = feeder {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if rx.recv_timeout(remaining).is_ok() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn run_command_bounded(
    mut command: Command,
    stdin: StdinSource,
    stdout_capture: StreamCapture,
    stderr_capture: StreamCapture,
    timeout: Option<std::time::Duration>,
) -> std::result::Result<BoundedOutput, BoundedRunError> {
    let stdin_body = match stdin {
        StdinSource::Null => {
            command.stdin(Stdio::null());
            None
        }
        StdinSource::Bytes(body) if body.is_empty() => {
            command.stdin(Stdio::null());
            None
        }
        StdinSource::Bytes(body) => {
            command.stdin(Stdio::piped());
            Some(body)
        }
        #[cfg(unix)]
        StdinSource::Stdio(stdio) => {
            command.stdin(stdio);
            None
        }
    };
    command
        .stdout(stdout_capture.stdio())
        .stderr(stderr_capture.stdio());

    let spawned = command.spawn();
    // Drop `command` immediately so any attached `Stdio` descriptor (such as an
    // upstream sender's stdout pipe) closes in the parent right after spawn.
    drop(command);
    let mut child = KillOnDropChild::new(spawned.map_err(BoundedRunError::Spawn)?);

    let stdout_drain = match stdout_capture.limit() {
        Some(limit) => {
            let stdout = child.take_stdout().ok_or_else(|| {
                BoundedRunError::Wait(std::io::Error::other("subprocess stdout pipe unavailable"))
            })?;
            Some(PipeDrain::spawn(stdout, limit).map_err(BoundedRunError::Wait)?)
        }
        None => None,
    };
    let stderr_drain = match stderr_capture.limit() {
        Some(limit) => {
            let stderr = match child.take_stderr() {
                Some(stderr) => stderr,
                None => {
                    child.kill_and_reap();
                    if let Some(drain) = stdout_drain {
                        drain.finish_best_effort_by(std::time::Instant::now() + CHILD_REAP_GRACE);
                    }
                    return Err(BoundedRunError::Wait(std::io::Error::other(
                        "subprocess stderr pipe unavailable",
                    )));
                }
            };
            match PipeDrain::spawn(stderr, limit) {
                Ok(drain) => Some(drain),
                Err(err) => {
                    child.kill_and_reap();
                    if let Some(drain) = stdout_drain {
                        drain.finish_best_effort_by(std::time::Instant::now() + CHILD_REAP_GRACE);
                    }
                    return Err(BoundedRunError::Wait(err));
                }
            }
        }
        None => None,
    };
    let stdin_feeder = match stdin_body {
        Some(body) => {
            let pipe = match child.take_stdin() {
                Some(pipe) => pipe,
                None => {
                    child.kill_and_reap();
                    let deadline = std::time::Instant::now() + CHILD_REAP_GRACE;
                    if let Some(drain) = stdout_drain {
                        drain.finish_best_effort_by(deadline);
                    }
                    if let Some(drain) = stderr_drain {
                        drain.finish_best_effort_by(deadline);
                    }
                    return Err(BoundedRunError::Wait(std::io::Error::other(
                        "subprocess stdin pipe unavailable",
                    )));
                }
            };
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let handle = match std::thread::Builder::new()
                .name("tofu-pipe-write".into())
                .spawn(move || {
                    let mut pipe = pipe;
                    let err = pipe.write_all(&body).and_then(|()| pipe.flush()).err();
                    drop(pipe);
                    let _ = tx.send(err);
                }) {
                Ok(handle) => handle,
                Err(err) => {
                    child.kill_and_reap();
                    let deadline = std::time::Instant::now() + CHILD_REAP_GRACE;
                    if let Some(drain) = stdout_drain {
                        drain.finish_best_effort_by(deadline);
                    }
                    if let Some(drain) = stderr_drain {
                        drain.finish_best_effort_by(deadline);
                    }
                    return Err(BoundedRunError::Wait(err));
                }
            };
            Some((rx, handle))
        }
        None => None,
    };

    let status = match child.wait_timeout(timeout) {
        Ok(status) => status,
        Err(err) => {
            let deadline = std::time::Instant::now() + CHILD_REAP_GRACE;
            if let Some(drain) = stdout_drain {
                drain.finish_best_effort_by(deadline);
            }
            if let Some(drain) = stderr_drain {
                drain.finish_best_effort_by(deadline);
            }
            finish_stdin_best_effort(stdin_feeder, deadline);
            return Err(BoundedRunError::Wait(err));
        }
    };

    let deadline = std::time::Instant::now() + CHILD_REAP_GRACE;
    let stdin_error = match stdin_feeder {
        Some((rx, handle)) => {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(err) => {
                    let _ = handle.join();
                    err
                }
                Err(_) => Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "subprocess stdin pipe did not close within grace window",
                )),
            }
        }
        None => None,
    };
    let stdout_res = stdout_drain.map(|drain| drain.finish_by(deadline));
    let stderr_res = stderr_drain.map(|drain| drain.finish_by(deadline));
    let (stdout, stdout_truncated) = match stdout_res {
        Some(res) => res.map_err(BoundedRunError::Wait)?,
        None => (Vec::new(), false),
    };
    let (stderr, stderr_truncated) = match stderr_res {
        Some(res) => res.map_err(BoundedRunError::Wait)?,
        None => (Vec::new(), false),
    };
    Ok(BoundedOutput {
        status,
        stdout,
        stdout_truncated,
        stderr,
        stderr_truncated,
        stdin_error,
    })
}

fn run_ssh_keygen_lookup(
    program: &std::ffi::OsStr,
    host_pattern: &str,
    known_hosts: &str,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    use std::io;

    let mut command = Command::new(program);
    command.args(["-F", host_pattern, "-f", known_hosts]);
    let output = run_command_bounded(
        command,
        StdinSource::Null,
        StreamCapture::Bounded(max_bytes),
        StreamCapture::Null,
        Some(timeout),
    )
    .map_err(BoundedRunError::into_io)?;
    if output.stdout_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ssh-keygen output exceeded byte limit",
        ));
    }
    match output.status.code() {
        // OpenSSH `ssh-keygen -F` exits 0 when a host entry matches and 1 when absent.
        Some(0 | 1) => Ok(output.stdout),
        _ => Err(io::Error::other("ssh-keygen failed reading known_hosts")),
    }
}

#[cfg(unix)]
fn create_private_trust_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use rustix::fs::{fchmod, open, Mode, OFlags};

    let mode = Mode::RUSR | Mode::WUSR;
    let fd = open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )
    .map_err(std::io::Error::from)?;
    fchmod(&fd, mode).map_err(std::io::Error::from)?;
    Ok(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn create_private_trust_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

// Use a file containing only the exact registered key. Strict host checking
// against the original file alone would also accept its other trusted keys.
pub(crate) fn pin_host(mut access: SshAccess) -> std::result::Result<PinnedHost, TransportError> {
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use sha2::{Digest, Sha256};
    access.validate().map_err(|error| TransportError::Refused {
        detail: error.message,
    })?;
    let host = access.host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() || host.starts_with('-') {
        return Err(TransportError::Refused {
            detail: "ssh host must not be empty or start with '-'".into(),
        });
    }
    let host_pattern = if access.port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{}", access.port)
    };
    let timeout = std::time::Duration::from_secs(u64::from(
        access
            .connect_timeout_s
            .min(crate::access::default_connect_timeout_s()),
    ));
    let keys_stdout = run_ssh_keygen_lookup(
        std::ffi::OsStr::new("ssh-keygen"),
        &host_pattern,
        &access.known_hosts,
        timeout,
        crate::workspace_file::HARD_READ_MAX_BYTES,
    )
    .map_err(|_| TransportError::Refused {
        detail: "Could not read the registered SSH trust file".into(),
    })?;
    let public_keys = String::from_utf8_lossy(&keys_stdout);
    if public_keys
        .lines()
        .any(|line| line.starts_with("@revoked "))
    {
        return Err(TransportError::Refused {
            detail: "The SSH host key has been revoked".into(),
        });
    }
    let matching = public_keys
        .lines()
        .find_map(|line| {
            let mut columns = line.split_ascii_whitespace();
            let pattern = columns.next()?;
            if pattern.starts_with(['#', '@']) {
                return None;
            }
            let key_type = columns.next()?;
            let encoded = columns.next()?;
            let bytes = BASE64.decode(encoded).ok()?;
            let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&bytes)));
            (fingerprint == access.host_key_sha256).then_some((key_type, encoded))
        })
        .ok_or_else(|| TransportError::Refused {
            detail: "The registered SSH fingerprint is missing from the trust file".into(),
        })?;
    let mut dir_builder = tempfile::Builder::new();
    dir_builder.prefix("tofu-ssh-trust-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        dir_builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let trust_dir = dir_builder.tempdir().map_err(|_| TransportError::Refused {
        detail: "Could not prepare the SSH trust file".into(),
    })?;
    let known_hosts_path = trust_dir.path().join("known_hosts");
    let mut pinned =
        create_private_trust_file(&known_hosts_path).map_err(|_| TransportError::Refused {
            detail: "Could not prepare the SSH trust file".into(),
        })?;
    writeln!(pinned, "{host_pattern} {} {}", matching.0, matching.1).map_err(|_| {
        TransportError::Refused {
            detail: "Could not pin the SSH host key".into(),
        }
    })?;
    drop(pinned);
    access.known_hosts = known_hosts_path.to_string_lossy().into_owned();
    Ok(PinnedHost {
        access,
        _trust_dir: trust_dir,
    })
}

pub fn discover_host(
    access: SshAccess,
    node_id: NodeId,
    name: &str,
) -> std::result::Result<crate::discovery::NodeManifest, TransportError> {
    discover_registered(access, node_id, name, &[])
}

pub fn discover_configured_host(
    host: SshHostProjection,
) -> std::result::Result<crate::NodeManifest, TransportError> {
    discover_registered(host.ssh, host.node_id, &host.name, &host.roots)
}

fn discover_registered(
    access: SshAccess,
    node_id: NodeId,
    name: &str,
    roots: &[RootProjection],
) -> std::result::Result<crate::NodeManifest, TransportError> {
    let required_root = RootPath::parse("/").map_err(|error| TransportError::Refused {
        detail: error.message,
    })?;
    let discovery_id =
        ResourceId::parse("ssh.discovery").map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
    let transport = SshTransport::new(access, required_root, node_id, discovery_id, "discovery")
        .map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
    transport.discover_with_roots(name, None, crate::discovery::MANIFEST_TTL_SECONDS, roots)
}

fn parse_gpu_mib(raw: &str) -> Option<f64> {
    let value = raw.trim().parse::<f64>().ok()?;
    (value.is_finite() && value >= 0.0 && value <= u64::MAX as f64).then_some(value)
}

fn parse_gpu_total_mib(raw: &str) -> Option<u64> {
    parse_gpu_mib(raw)
        .filter(|mib| *mib > 0.0)
        .map(|mib| mib.round() as u64)
        .filter(|mib| *mib > 0)
}

/// A storage probe line is an observation only when it names a registered
/// root index and a device token; an empty `storage=` or bare index is not.
fn storage_line_observes_fact(value: &str) -> bool {
    let mut fields = value.split_ascii_whitespace();
    let Some(index) = fields.next() else {
        return false;
    };
    index.parse::<usize>().is_ok() && fields.next().is_some_and(|device| !device.is_empty())
}

/// Parse the key=value stdout emitted by `DISCOVER_SCRIPT` into a basic
/// `NodeManifest` for an SSH-only (agentless) host.
pub fn parse_discovery_output(
    node_id: NodeId,
    name: impl Into<String>,
    stdout: &str,
    collected_at: f64,
    ttl_seconds: f64,
) -> Result<crate::discovery::NodeManifest> {
    use crate::discovery::{
        AcceleratorFact, ComputeFacts, DiscoveryPolicy, DiscoveryScope, DiscoverySource,
        DiscoveryState, InventoryMeta, ManifestNodeKind, NetworkExportPolicy, NodeIdentityFacts,
        NodeManifest, RuntimeFacts, ToolchainFact, MANIFEST_SCHEMA,
    };
    use std::collections::{BTreeMap, BTreeSet};

    let mut platform = String::from("linux");
    let mut architecture = String::from("unknown");
    let mut cpu_cores: Option<u32> = None;
    let mut memory_gib: Option<f64> = None;
    let mut toolchains: BTreeMap<String, ToolchainFact> = BTreeMap::new();
    let mut gpu_groups: BTreeMap<(String, Option<u64>), u32> = BTreeMap::new();
    let mut total_free_vram_mib: f64 = 0.0;
    let mut gpu_rows_present = false;
    let mut free_vram_complete = true;
    let mut saw_probe_fact = false;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key {
            "os" => {
                if !value.is_empty() {
                    platform = value.to_string();
                    saw_probe_fact = true;
                }
            }
            "arch" => {
                if !value.is_empty() {
                    architecture = value.to_string();
                    saw_probe_fact = true;
                }
            }
            "cpus" => {
                if let Ok(n) = value.parse::<u32>() {
                    if n >= 1 {
                        cpu_cores = Some(n);
                        saw_probe_fact = true;
                    }
                }
            }
            "mem_kb" => {
                if let Ok(kb) = value.parse::<u64>() {
                    if kb > 0 {
                        memory_gib = Some(((kb as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0);
                        saw_probe_fact = true;
                    }
                }
            }
            "tool" => {
                if value.is_empty() {
                    continue;
                }
                let canonical = match value {
                    "python3" | "python" => "python",
                    "nvidia-smi" => "cuda",
                    other => other,
                };
                toolchains.insert(
                    canonical.to_string(),
                    ToolchainFact {
                        available: true,
                        version: None,
                    },
                );
                saw_probe_fact = true;
            }
            "gpu" => {
                gpu_rows_present = true;
                let mut row_complete = false;
                let parts: Vec<&str> = value.split('|').collect();
                if parts.len() == 3 {
                    let model = parts[0].trim();
                    if !model.is_empty() {
                        let total_mib = parse_gpu_total_mib(parts[1]);
                        let free_mib = parse_gpu_mib(parts[2])
                            .filter(|free| total_mib.is_none_or(|total| *free <= total as f64));
                        let has_evidence =
                            total_mib.is_some() || free_mib.is_some_and(|free_mib| free_mib > 0.0);
                        if has_evidence {
                            saw_probe_fact = true;
                            *gpu_groups.entry((model.to_owned(), total_mib)).or_insert(0) += 1;
                        }
                        if has_evidence {
                            if let Some(free_mib) = free_mib {
                                total_free_vram_mib += free_mib;
                                row_complete = true;
                            }
                        }
                    }
                }
                if !row_complete {
                    free_vram_complete = false;
                }
            }
            "storage" if storage_line_observes_fact(value) => {
                saw_probe_fact = true;
            }
            _ => {}
        }
    }
    if !saw_probe_fact {
        return Err(FabricError::new(
            codes::INVALID,
            "SSH discovery output contained no observed probe facts",
        ));
    }

    let mut accelerators = Vec::new();
    for ((model, mem_mib), count) in gpu_groups {
        accelerators.push(AcceleratorFact {
            kind: "gpu".into(),
            model: Some(model),
            count,
            memory_gib_per_device: mem_mib.map(|mib| ((mib as f64 / 1024.0) * 10.0).round() / 10.0),
        });
    }
    let dynamic_state =
        (gpu_rows_present && free_vram_complete).then(|| crate::discovery::DynamicState {
            cpu_load_1m: None,
            memory_available_gib: None,
            accelerator_free_gib: Some(((total_free_vram_mib / 1024.0) * 10.0).round() / 10.0),
            active_tasks: None,
            observed_at: collected_at,
        });
    let manifest = NodeManifest {
        schema: MANIFEST_SCHEMA.into(),
        protocol: None,
        node: NodeIdentityFacts {
            id: node_id,
            name: name.into(),
            kind: ManifestNodeKind::SshHost,
            platform,
            architecture,
            boot_id: None,
            home_id: None,
        },
        inventory: InventoryMeta {
            generation: 1,
            discovery_state: DiscoveryState::Basic,
            discovery_source: DiscoverySource::Ssh,
            collected_at,
            ttl_seconds,
        },
        compute: Some(ComputeFacts {
            cpu_cores,
            memory_gib,
            accelerators,
        }),
        storage: None,
        runtime: Some(RuntimeFacts {
            toolchains,
            shells: vec!["sh".into()],
        }),
        network: None,
        models: Vec::new(),
        services: Vec::new(),
        interaction: None,
        dynamic_state,
        capabilities: BTreeSet::from([
            crate::capability::capability(crate::capability::WORKSPACE_READ),
            crate::capability::capability(crate::capability::WORKSPACE_SEARCH),
        ]),
        policy: Some(DiscoveryPolicy {
            network_export: NetworkExportPolicy::Disabled,
            discovery_scope: DiscoveryScope::RegisteredResources,
        }),
    };
    manifest.validate()?;
    Ok(manifest)
}

/// A fully built local invocation. `stdin` is the file body for a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshCommand {
    pub argv: Vec<String>,
    pub stdin: Option<Vec<u8>>,
}

/// Build the local `ssh` invocation for one remote operation.
///
/// The remote command string is `sh -c '<fixed script>' tofu-fabric <b64>…`.
/// Operands are base64 (no spaces, quotes, expansion or glob characters), and
/// the scripts use no single quotes, so the fixed single-quoted wrapper cannot
/// be escaped by data.
pub fn build_command(access: &SshAccess, op: &RemoteOp) -> Result<SshCommand> {
    access.validate()?;
    let (script, args, _) = op.script_and_args();
    fixed_command(access, &script, &args)
}

#[cfg(unix)]
fn verify_private_dir(
    path: &std::path::Path,
    expected_uid: u32,
    require_exact_0700: bool,
) -> std::io::Result<()> {
    use rustix::fs::{fstat, open, FileType, Mode, OFlags};
    use std::io;

    let fd = open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let stat = fstat(&fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a directory",
        ));
    }
    let bad_mode = if require_exact_0700 {
        (stat.st_mode & 0o7777) != 0o700
    } else {
        (stat.st_mode & 0o077) != 0
    };
    if stat.st_uid != expected_uid || bad_mode {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "expected uid {expected_uid} with private mode 0700, found uid {} mode {:04o}",
                stat.st_uid,
                stat.st_mode & 0o7777
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_private_dir(path: &std::path::Path, expected_uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    verify_private_dir(path, expected_uid, false)
}

#[cfg(unix)]
fn resolve_ssh_control_dir_with_limit(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    temp_dir: &std::path::Path,
    uid: u32,
    max_dir_bytes: usize,
) -> Result<Option<String>> {
    let mut first_err: Option<FabricError> = None;
    if let Some(raw) = xdg_runtime_dir.filter(|raw| !raw.is_empty()) {
        let xdg = std::path::Path::new(raw);
        if xdg.is_absolute() && verify_private_dir(xdg, uid, true).is_ok() {
            let candidate = xdg.join("tofu-ssh-ctl");
            if candidate.as_os_str().as_encoded_bytes().len() <= max_dir_bytes {
                if let Some(utf8) = candidate.to_str() {
                    match ensure_private_dir(&candidate, uid) {
                        Ok(()) => return Ok(Some(utf8.to_owned())),
                        Err(err) => {
                            // Never use or chmod an unverified directory (e.g. a legacy 0775
                            // dir left by an older build under umask 0002 or a symlink); try
                            // the UID-scoped fallback and retain the error if none succeeds.
                            first_err = Some(FabricError::new(
                                codes::PATH_INVALID,
                                format!(
                                    "refusing unsafe SSH ControlMaster directory {}: {err}",
                                    candidate.display()
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }

    let candidate = temp_dir.join(format!("tofu-ssh-ctl-{uid}"));
    if candidate.as_os_str().as_encoded_bytes().len() > max_dir_bytes {
        return match first_err {
            Some(err) => Err(err),
            None => Ok(None),
        };
    }
    let Some(utf8) = candidate.to_str() else {
        return match first_err {
            Some(err) => Err(err),
            None => Ok(None),
        };
    };
    ensure_private_dir(&candidate, uid).map_err(|err| {
        first_err.unwrap_or_else(|| {
            FabricError::new(
                codes::PATH_INVALID,
                format!(
                    "refusing unsafe SSH ControlMaster directory {}: {err}",
                    candidate.display()
                ),
            )
        })
    })?;
    Ok(Some(utf8.to_owned()))
}

#[cfg(unix)]
fn resolve_ssh_control_dir_from(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    temp_dir: &std::path::Path,
    uid: u32,
) -> Result<Option<String>> {
    resolve_ssh_control_dir_with_limit(xdg_runtime_dir, temp_dir, uid, MAX_CONTROL_DIR_BYTES)
}

pub(crate) fn fixed_command(
    access: &SshAccess,
    script: &str,
    args: &[String],
) -> Result<SshCommand> {
    if script.contains('\'') {
        return Err(FabricError::new(
            codes::INVALID,
            "remote script must not contain a single quote",
        ));
    }
    for arg in args {
        if !arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        {
            return Err(FabricError::new(
                codes::INVALID,
                "remote operand is not base64",
            ));
        }
    }
    let mut argv: Vec<String> = vec![
        "-F".into(),
        "/dev/null".into(),
        "-T".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=yes".into(),
        "-o".into(),
        "GlobalKnownHostsFile=/dev/null".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", access.known_hosts),
        "-o".into(),
        format!("ConnectTimeout={}", access.connect_timeout_s),
    ];
    if let Some(identity) = &access.identity {
        argv.push("-i".into());
        argv.push(identity.clone());
        argv.push("-o".into());
        argv.push("IdentitiesOnly=yes".into());
    }
    if let Some(jump) = &access.proxy_jump {
        argv.push("-J".into());
        argv.push(jump.trim().to_owned());
    }
    #[cfg(unix)]
    {
        let persist_s = access.control_persist_s.unwrap_or(120);
        if persist_s > 0 {
            let uid = rustix::process::getuid().as_raw();
            let xdg = std::env::var_os("XDG_RUNTIME_DIR");
            let temp_dir = std::env::temp_dir();
            // Fail closed on verification failure or oversized sun_path by disabling
            // ControlMaster cleanly (matching `control_persist_s = Some(0)`), never
            // emitting an unverified ControlPath or letting a shared-host collision DoS ssh.
            if let Ok(Some(ctl_dir)) = resolve_ssh_control_dir_from(xdg.as_deref(), &temp_dir, uid)
            {
                argv.push("-o".into());
                argv.push("ControlMaster=auto".into());
                argv.push("-o".into());
                argv.push(format!("ControlPersist={persist_s}"));
                argv.push("-o".into());
                argv.push(format!("ControlPath={ctl_dir}/%C"));
            }
        }
    }
    argv.push("-p".into());
    argv.push(access.port.to_string());
    argv.push(format!("{}@{}", access.user, access.host));
    let mut remote = format!("sh -c '{script}' tofu-fabric");
    if !args.is_empty() {
        remote.push(' ');
        remote.push_str(&args.join(" "));
    }
    argv.push(remote);
    Ok(SshCommand { argv, stdin: None })
}

fn write_command(access: &SshAccess, op: &RemoteOp, body: &[u8]) -> Result<SshCommand> {
    let mut command = build_command(access, op)?;
    command.stdin = Some(body.to_vec());
    Ok(command)
}

fn checked_path(root: &RootPath, absolute_path: &str) -> Result<()> {
    let root_path = root.path.trim_end_matches('/');
    let inside = if root_path.is_empty() {
        absolute_path.starts_with('/')
    } else if absolute_path == root_path {
        true
    } else {
        absolute_path
            .strip_prefix(root_path)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    if !inside {
        return Err(FabricError::new(
            codes::PATH_ESCAPE,
            format!("{absolute_path:?} is outside the registered SSH root"),
        ));
    }
    if absolute_path
        .replace('\\', "/")
        .split('/')
        .any(|part| part == "..")
    {
        return Err(FabricError::new(
            codes::PATH_ESCAPE,
            format!("{absolute_path:?} contains '..'"),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SshTransport {
    access: SshAccess,
    root: RootPath,
    node_id: NodeId,
    resource_id: ResourceId,
    filesystem_id: String,
}

impl SshTransport {
    pub fn new(
        access: SshAccess,
        root: RootPath,
        node_id: NodeId,
        resource_id: ResourceId,
        filesystem_id: impl Into<String>,
    ) -> Result<Self> {
        access.validate()?;
        if !matches!(root.platform, crate::path::RootPlatform::Posix) {
            return Err(FabricError::new(
                codes::INVALID,
                "the SSH adapter targets POSIX roots; register a native node for Windows",
            ));
        }
        Ok(Self {
            access,
            root,
            node_id,
            resource_id,
            filesystem_id: filesystem_id.into(),
        })
    }

    fn run(
        &self,
        op: &RemoteOp,
        stdin: Option<&[u8]>,
    ) -> std::result::Result<(i32, Vec<u8>, String), TransportError> {
        let pinned = pin_host(self.access.clone())?;
        let command = match stdin {
            Some(body) => write_command(&pinned.access, op, body),
            None => build_command(&pinned.access, op),
        }
        .map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (stdout_capture, reject_stdout_truncation, timeout) = run_policy(op);
        let mut cmd = Command::new("ssh");
        cmd.args(&command.argv);
        let stdin_source = match command.stdin {
            Some(body) => StdinSource::Bytes(body),
            None => StdinSource::Null,
        };
        let output = run_command_bounded(
            cmd,
            stdin_source,
            stdout_capture,
            StreamCapture::Bounded(crate::workspace_file::HARD_READ_MAX_BYTES),
            timeout,
        )
        .map_err(|error| match error {
            BoundedRunError::Spawn(err) => TransportError::NotSent {
                detail: format!("could not start ssh: {err}"),
                retryable: true,
            },
            BoundedRunError::Wait(err) => TransportError::Unknown {
                detail: format!("ssh exited without a readable result: {err}"),
            },
        })?;
        let code = output
            .status
            .code()
            .ok_or_else(|| TransportError::Unknown {
                detail: "ssh was terminated by a signal".into(),
            })?;
        if let Some(error) = output.stdin_error {
            // Preserve typed remote refusals (e.g. version conflict before
            // reading the body); any other incomplete write stays `Unknown`.
            if !matches!(
                code,
                EXIT_VERSION_CONFLICT | EXIT_NOT_FOUND | EXIT_BAD_ARGUMENT
            ) {
                return Err(TransportError::Unknown {
                    detail: format!("sending the write body failed: {error}"),
                });
            }
        }
        if reject_stdout_truncation && output.stdout_truncated {
            return Err(TransportError::Unknown {
                detail: "ssh stdout exceeded byte limit".into(),
            });
        }
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        Ok((code, output.stdout, stderr))
    }

    fn version(&self, stdout: &[u8]) -> std::result::Result<FileVersion, TransportError> {
        let text = String::from_utf8_lossy(stdout);
        let line = text.lines().next().unwrap_or("").trim();
        let mut parts = line.split_whitespace();
        let hash = parts.next().unwrap_or("");
        let size = parts.next().unwrap_or("");
        let seconds = parts.next().unwrap_or("");
        let (Ok(parsed_size), Ok(parsed_seconds)) = (size.parse::<u64>(), seconds.parse::<i64>())
        else {
            return Err(TransportError::Unknown {
                detail: format!("unparseable remote version line: {line:?}"),
            });
        };
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(TransportError::Unknown {
                detail: format!("unparseable remote version line: {line:?}"),
            });
        }
        Ok(FileVersion {
            node_id: self.node_id.clone(),
            resource_id: self.resource_id.clone(),
            filesystem_id: self.filesystem_id.clone(),
            relative: String::new(),
            size: parsed_size,
            mtime_ms: parsed_seconds * 1000,
            content_sha256: Some(hash.to_string()),
            generation: None,
            authority: VersionAuthority::Ssh,
        })
    }
}

/// Return `(stdout_capture, reject_stdout_truncation, timeout)` for each SSH op.
///
/// Short control/metadata ops are bounded by `PAGE_REQUEST_TIMEOUT` and
/// `HARD_READ_MAX_BYTES` (failing closed on truncated structured output).
/// `ReadFile` keeps stdout unbounded so legitimate `> 1 MiB` file reads are not
/// truncated, `WriteFile` sends the full stdin body while bounding its single-line
/// version reply, and `ReadFile`/`WriteFile`/`Run` omit a wall-clock timeout
/// because callers supply no execution timeout (SSH `ConnectTimeout` still applies).
fn run_policy(op: &RemoteOp) -> (StreamCapture, bool, Option<std::time::Duration>) {
    let cap = StreamCapture::Bounded(crate::workspace_file::HARD_READ_MAX_BYTES);
    let control_timeout = Some(crate::network::public_page::PAGE_REQUEST_TIMEOUT);
    match op {
        RemoteOp::StatFile { .. }
        | RemoteOp::ListDir { .. }
        | RemoteOp::FindFiles { .. }
        | RemoteOp::Grep { .. }
        | RemoteOp::Discover {}
        | RemoteOp::DiscoverStorage { .. } => (cap, true, control_timeout),
        RemoteOp::WriteFile { .. } => (cap, true, None),
        RemoteOp::ReadFile { .. } => (StreamCapture::Unbounded, false, None),
        RemoteOp::Run { .. } => (cap, false, None),
    }
}

fn map_exit(
    code: i32,
    stderr: &str,
    allowed_no_match: bool,
) -> std::result::Result<(), TransportError> {
    match code {
        0 => Ok(()),
        EXIT_VERSION_CONFLICT => {
            let current_digest = stderr
                .trim()
                .strip_prefix("version_conflict ")
                .map(str::to_string);
            Err(TransportError::VersionConflict { current_digest })
        }
        EXIT_NOT_FOUND => Err(TransportError::NotSent {
            detail: "the remote path does not exist".into(),
            retryable: false,
        }),
        EXIT_BAD_ARGUMENT => Err(TransportError::Refused {
            detail: format!("the remote adapter refused the request: {}", stderr.trim()),
        }),
        EXIT_REMOTE_ERROR | EXIT_WRITE_FAILED => Err(TransportError::ExecutedThenFailed {
            detail: format!("the remote command failed (exit {code}): {}", stderr.trim()),
        }),
        1 if allowed_no_match => Ok(()),
        _ => Err(TransportError::ExecutedThenFailed {
            detail: format!("the remote command failed (exit {code}): {}", stderr.trim()),
        }),
    }
}

impl WorkspaceTransport for SshTransport {
    fn access_kind(&self) -> AccessKind {
        AccessKind::Ssh
    }

    fn read(&self, absolute_path: &str) -> std::result::Result<Vec<u8>, TransportError> {
        checked_path(&self.root, absolute_path).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::ReadFile {
                path: absolute_path.into(),
            },
            None,
        )?;
        map_exit(code, &stderr, false)?;
        Ok(stdout)
    }

    fn stat(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<Option<FileVersion>, TransportError> {
        checked_path(&self.root, absolute_path).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::StatFile {
                path: absolute_path.into(),
            },
            None,
        )?;
        if code == EXIT_NOT_FOUND {
            return Ok(None);
        }
        map_exit(code, &stderr, false)?;
        let mut version = self.version(&stdout)?;
        version.relative = absolute_path
            .strip_prefix(&self.root.path)
            .unwrap_or(absolute_path)
            .trim_start_matches('/')
            .to_string();
        Ok(Some(version))
    }

    fn write(
        &self,
        absolute_path: &str,
        expected: Option<&FileVersion>,
        bytes: &[u8],
    ) -> std::result::Result<WriteResult, TransportError> {
        checked_path(&self.root, absolute_path).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        if let Some(expected) = expected {
            if !crate::workspace::same_absolute(
                &format!(
                    "{}/{}",
                    self.root.path.trim_end_matches('/'),
                    expected.relative
                ),
                absolute_path,
            ) {
                return Err(TransportError::Refused {
                    detail: "the version token names another file".into(),
                });
            }
        }
        let (code, stdout, stderr) = self.run(
            &RemoteOp::WriteFile {
                path: absolute_path.into(),
                expected_sha256: expected.and_then(|version| version.content_sha256.clone()),
            },
            Some(bytes),
        )?;
        map_exit(code, &stderr, false)?;
        let mut version = self.version(&stdout)?;
        version.relative = absolute_path
            .strip_prefix(&self.root.path)
            .unwrap_or(absolute_path)
            .trim_start_matches('/')
            .to_string();
        Ok(WriteResult {
            version,
            created: expected.is_none(),
        })
    }
}

impl SshTransport {
    pub fn list_dir(
        &self,
        absolute_path: &str,
    ) -> std::result::Result<Vec<String>, TransportError> {
        checked_path(&self.root, absolute_path).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::ListDir {
                path: absolute_path.into(),
            },
            None,
        )?;
        map_exit(code, &stderr, false)?;
        Ok(String::from_utf8_lossy(&stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub fn find_files(
        &self,
        absolute_root: &str,
        pattern: &str,
    ) -> std::result::Result<Vec<String>, TransportError> {
        checked_path(&self.root, absolute_root).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::FindFiles {
                root: absolute_root.into(),
                pattern: pattern.into(),
            },
            None,
        )?;
        map_exit(code, &stderr, false)?;
        Ok(String::from_utf8_lossy(&stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub fn grep(
        &self,
        absolute_root: &str,
        pattern: &str,
    ) -> std::result::Result<String, TransportError> {
        checked_path(&self.root, absolute_root).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::Grep {
                root: absolute_root.into(),
                pattern: pattern.into(),
            },
            None,
        )?;
        map_exit(code, &stderr, true)?;
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }

    pub fn run_command(
        &self,
        absolute_root: &str,
        command: &str,
    ) -> std::result::Result<(i32, String, String), TransportError> {
        checked_path(&self.root, absolute_root).map_err(|error| TransportError::Refused {
            detail: error.message,
        })?;
        let (code, stdout, stderr) = self.run(
            &RemoteOp::Run {
                root: absolute_root.into(),
                command: command.into(),
            },
            None,
        )?;
        Ok((code, String::from_utf8_lossy(&stdout).into_owned(), stderr))
    }

    pub fn discover(
        &self,
        name: &str,
        collected_at: f64,
        ttl_seconds: f64,
    ) -> std::result::Result<crate::discovery::NodeManifest, TransportError> {
        self.discover_with_roots(name, Some(collected_at), ttl_seconds, &[])
    }

    /// Discover through one probe and stamp the observation when the probe
    /// completes, so a slow SSH session does not backdate manifest freshness.
    pub fn discover_now(
        &self,
        name: &str,
        ttl_seconds: f64,
    ) -> std::result::Result<crate::discovery::NodeManifest, TransportError> {
        self.discover_with_roots(name, None, ttl_seconds, &[])
    }

    fn discover_with_roots(
        &self,
        name: &str,
        collected_at: Option<f64>,
        ttl_seconds: f64,
        roots: &[RootProjection],
    ) -> std::result::Result<crate::NodeManifest, TransportError> {
        let refused = |error: FabricError| TransportError::Refused {
            detail: error.message,
        };
        let operation = if roots.is_empty() {
            RemoteOp::Discover {}
        } else {
            let roots = roots
                .iter()
                .map(|root| {
                    let path = RootPath::parse(&root.path)?;
                    checked_path(&self.root, &path.path)?;
                    Ok(path.path)
                })
                .collect::<Result<_>>()
                .map_err(refused)?;
            RemoteOp::DiscoverStorage { roots }
        };
        let (code, stdout, stderr) = self.run(&operation, None)?;
        map_exit(code, &stderr, false)?;
        let collected_at = match collected_at {
            Some(collected_at) => collected_at,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs_f64())
                .map_err(|_| TransportError::Refused {
                    detail: "System time unavailable".into(),
                })?,
        };
        let text = String::from_utf8_lossy(&stdout);
        let mut manifest =
            parse_discovery_output(self.node_id.clone(), name, &text, collected_at, ttl_seconds)
                .map_err(refused)?;
        if !roots.is_empty() {
            manifest.storage =
                Some(observed_storage(&self.node_id, roots, &text).map_err(refused)?);
            manifest.validate().map_err(refused)?;
        }
        Ok(manifest)
    }
}

fn observed_storage(
    node: &NodeId,
    roots: &[RootProjection],
    output: &str,
) -> Result<crate::discovery::StorageFacts> {
    use crate::discovery::{DiscoveredRoot, RootAccess, StorageFacts};
    let mut storage = StorageFacts::default();
    let mut capacities = std::collections::BTreeMap::new();
    for line in output
        .lines()
        .filter_map(|line| line.strip_prefix("storage="))
    {
        let mut fields = line.split_ascii_whitespace();
        let Some(index) = fields.next().and_then(|index| index.parse::<usize>().ok()) else {
            continue;
        };
        let Some(root) = roots.get(index) else {
            continue;
        };
        let id = resource_id_for(node, &root.name, root.resource_id.as_ref())?;
        if storage.roots.iter().any(|found| found.id == id) {
            continue;
        }
        let device = fields.next().and_then(|device| device.parse::<u64>().ok());
        let filesystem_id = root.filesystem_id.clone().unwrap_or_else(|| match device {
            Some(device) => format!("{node}:dev-{device}"),
            None => format!("{node}:{id}"),
        });
        let total = fields.next().and_then(|value| value.parse::<u64>().ok());
        let free = fields.next().and_then(|value| value.parse::<u64>().ok());
        if let (Some(total), Some(free)) = (total, free) {
            if total > 0 && free <= total {
                capacities.insert(filesystem_id.clone(), (total, free));
            }
        }
        storage.roots.push(DiscoveredRoot {
            id,
            name: Some(root.name.clone()),
            path: root.path.clone(),
            filesystem_id,
            access: if root.read_only {
                RootAccess::ReadOnly
            } else {
                RootAccess::ReadWrite
            },
            git_workspace: false,
            project_types: Vec::new(),
        });
    }
    if capacities.len() == 1 {
        if let Some((total, free)) = capacities.into_values().next() {
            const KIB_PER_GIB: f64 = (1024 * 1024) as f64;
            storage.disk_total_gib = Some(total as f64 / KIB_PER_GIB);
            storage.disk_free_gib = Some(free as f64 / KIB_PER_GIB);
        }
    }
    Ok(storage)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access() -> SshAccess {
        SshAccess {
            host: "gpu.example.com".into(),
            port: 2222,
            user: "dev".into(),
            known_hosts: "/home/owner/.ssh/known_hosts".into(),
            identity: Some("/home/owner/.ssh/id_ed25519".into()),
            host_key_sha256: "SHA256:abcdefghijklmnop".into(),
            connect_timeout_s: 15,
            proxy_jump: None,
            control_persist_s: None,
        }
    }

    #[test]
    fn argv_pins_host_key_and_batch_mode() {
        // A long host TMPDIR can legitimately disable multiplexing. Run the
        // positive case in a private working directory with a short socket
        // path, without changing the environment of concurrent tests.
        #[cfg(unix)]
        if std::env::var_os("TOFU_TEST_SSH_ARGV_CHILD").is_none() {
            use std::os::unix::fs::PermissionsExt;

            let cwd = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            let module = module_path!().split_once("::").unwrap().1;
            let result = Command::new(std::env::current_exe().unwrap())
                .current_dir(cwd.path())
                .env_remove("XDG_RUNTIME_DIR")
                .env("TMPDIR", ".")
                .env("TOFU_TEST_SSH_ARGV_CHILD", "1")
                .args([
                    "--exact",
                    &format!("{module}::argv_pins_host_key_and_batch_mode"),
                ])
                .status()
                .unwrap();
            assert!(result.success());
            let uid = rustix::process::getuid().as_raw();
            assert!(cwd.path().join(format!("tofu-ssh-ctl-{uid}")).is_dir());
            return;
        }
        let command = build_command(
            &access(),
            &RemoteOp::ReadFile {
                path: "/projects/backend/src/main.py".into(),
            },
        )
        .unwrap();
        let joined = command.argv.join(" ");
        assert!(joined.contains("BatchMode=yes"));
        assert!(joined.contains("StrictHostKeyChecking=yes"));
        assert!(joined.contains("UserKnownHostsFile=/home/owner/.ssh/known_hosts"));
        assert!(joined.contains("GlobalKnownHostsFile=/dev/null"));
        assert!(joined.contains("-p 2222"));
        assert!(joined.contains("dev@gpu.example.com"));
        #[cfg(unix)]
        {
            assert!(joined.contains("ControlMaster=auto"));
            assert!(joined.contains("ControlPersist=120"));
            assert!(joined.contains("ControlPath="));
        }
        assert!(command.argv.last().unwrap().starts_with("sh -c '"));

        // ProxyJump bastion & explicit GPU discovery telemetry parsing
        let mut via_bastion = access();
        via_bastion.proxy_jump = Some("ops@bastion.internal:2200".into());
        via_bastion.control_persist_s = Some(0);
        let bastion_cmd = build_command(
            &via_bastion,
            &RemoteOp::ReadFile {
                path: "/projects/backend/src/main.py".into(),
            },
        )
        .unwrap();
        let bastion_joined = bastion_cmd.argv.join(" ");
        assert!(bastion_joined.contains("-J ops@bastion.internal:2200"));
        assert!(!bastion_joined.contains("ControlMaster=auto"));

        let parsed = parse_discovery_output(
            NodeId::parse("ssh-gpu-1").unwrap(),
            "GPU Box",
            "os=linux\narch=x86_64\ncpus=32\nmem_kb=134217728\ntool=nvidia-smi\ngpu=NVIDIA H100 80GB|81920|65536\n",
            1_700_000_000.0,
            300.0,
        )
        .unwrap();
        let acc = &parsed.compute.as_ref().unwrap().accelerators;
        assert_eq!(acc.len(), 1);
        assert_eq!(acc[0].model.as_deref(), Some("NVIDIA H100 80GB"));
        assert_eq!(acc[0].memory_gib_per_device, Some(80.0));
        assert_eq!(
            parsed.dynamic_state.as_ref().unwrap().accelerator_free_gib,
            Some(64.0)
        );
    }

    #[test]
    fn a_known_host_requires_the_registered_fingerprint_before_connecting() {
        let trust = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            trust.path(),
            "[gpu.example.com]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n",
        ).unwrap();
        let mut access = access();
        access.known_hosts = trust.path().to_str().unwrap().into();
        let node = NodeId::parse("gpu").unwrap();
        let transport = SshTransport::new(
            access.clone(),
            RootPath::parse("/registered").unwrap(),
            node.clone(),
            ResourceId::parse("workspace").unwrap(),
            "gpu:workspace",
        )
        .unwrap();
        let read = transport.run(
            &RemoteOp::ReadFile {
                path: "/registered/data".into(),
            },
            None,
        );
        assert!(
            matches!(read, Err(TransportError::Refused { detail }) if detail.contains("registered SSH fingerprint"))
        );
        let result = discover_host(access, node, "GPU");
        assert!(
            matches!(result, Err(TransportError::Refused { detail }) if detail.contains("registered SSH fingerprint"))
        );
    }

    #[test]
    fn operands_are_base64_and_cannot_escape_the_script() {
        let hostile = "/tmp/x'; rm -rf ~; echo '";
        let command = build_command(
            &access(),
            &RemoteOp::Grep {
                root: "/projects".into(),
                pattern: hostile.into(),
            },
        )
        .unwrap();
        let remote = command.argv.last().unwrap();
        assert!(!remote.contains("rm -rf"), "{remote}");
        assert!(remote.contains("sh -c '"));
        // Exactly one script wrapper: base64 operands contain no quotes.
        assert_eq!(remote.matches('\'').count(), 2);
    }

    #[test]
    fn a_write_body_travels_on_stdin() {
        let command = write_command(
            &access(),
            &RemoteOp::WriteFile {
                path: "/projects/backend/a.py".into(),
                expected_sha256: Some("a".repeat(64)),
            },
            b"print('hello')",
        )
        .unwrap();
        assert_eq!(command.stdin.as_deref(), Some(&b"print('hello')"[..]));
        assert!(command.argv.last().unwrap().contains("cat >"));
    }

    #[test]
    fn exit_codes_map_to_receipt_classes() {
        assert!(matches!(
            map_exit(EXIT_VERSION_CONFLICT, "version_conflict abc", false),
            Err(TransportError::VersionConflict {
                current_digest: Some(_)
            })
        ));
        assert!(matches!(
            map_exit(EXIT_NOT_FOUND, "", false),
            Err(TransportError::NotSent {
                retryable: false,
                ..
            })
        ));
        assert!(matches!(
            map_exit(EXIT_WRITE_FAILED, "", false),
            Err(TransportError::ExecutedThenFailed { .. })
        ));
        assert!(map_exit(1, "", true).is_ok());
    }

    #[test]
    fn a_path_outside_the_registered_root_is_refused() {
        let root = RootPath::parse("/projects/backend").unwrap();
        assert_eq!(checked_path(&root, "/projects/backend/src/main.py"), Ok(()));
        for bad in [
            "/projects/frontend/src/main.ts",
            "/projects/backend-evil/main.py",
            "/projects/backend/../etc/passwd",
        ] {
            let err = checked_path(&root, bad).expect_err(&format!("{bad} must be refused"));
            assert_eq!(err.code, codes::PATH_ESCAPE, "{bad}");
        }
    }

    #[cfg(unix)]
    fn run_script(script: &str, args: &[String], stdin: Option<&[u8]>) -> (i32, String, String) {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("tofu-fabric")
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(body) = stdin {
            child.stdin.as_mut().unwrap().write_all(body).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_write_script_refuses_a_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, b"one").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (code, _stdout, stderr) = run_script(
            WRITE_SCRIPT,
            &[
                BASE64.encode(link.to_string_lossy().as_bytes()),
                BASE64.encode(b""),
            ],
            Some(b"two"),
        );
        assert_eq!(code, EXIT_BAD_ARGUMENT, "{stderr}");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"one");
    }

    #[cfg(unix)]
    #[test]
    fn the_write_script_is_atomic_versioned_and_conflict_safe() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("main.py");
        std::fs::write(&target, b"one").unwrap();
        let digest = format!("{:x}", Sha256::digest(std::fs::read(&target).unwrap()));
        let path_arg = BASE64.encode(target.to_string_lossy().as_bytes());

        let (code, _stdout, stderr) = run_script(
            WRITE_SCRIPT,
            &[path_arg.clone(), BASE64.encode(digest.as_bytes())],
            Some(b"two"),
        );
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(std::fs::read(&target).unwrap(), b"two");

        // The old digest is now stale: refuse without touching the file.
        let (code, _stdout, stderr) = run_script(
            WRITE_SCRIPT,
            &[path_arg.clone(), BASE64.encode(digest.as_bytes())],
            Some(b"three"),
        );
        assert_eq!(code, EXIT_VERSION_CONFLICT, "{stderr}");
        assert_eq!(std::fs::read(&target).unwrap(), b"two");

        // create-new against an existing file conflicts.
        let (code, _stdout, _stderr) =
            run_script(WRITE_SCRIPT, &[path_arg, BASE64.encode(b"")], Some(b"four"));
        assert_eq!(code, EXIT_VERSION_CONFLICT);
        assert_eq!(std::fs::read(&target).unwrap(), b"two");
    }

    #[cfg(unix)]
    #[test]
    fn the_stat_read_and_grep_scripts_work_on_a_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("notes.txt");
        std::fs::write(&target, b"alpha\nbeta\n").unwrap();
        let path_arg = BASE64.encode(target.to_string_lossy().as_bytes());

        let (code, stdout, stderr) = run_script(STAT_SCRIPT, std::slice::from_ref(&path_arg), None);
        assert_eq!(code, 0, "{stderr}");
        let fields: Vec<&str> = stdout.split_whitespace().collect();
        assert_eq!(fields.len(), 3, "{stdout}");
        assert_eq!(fields[0].len(), 64);
        assert_eq!(fields[1], "11");

        let (code, stdout, stderr) = run_script(READ_SCRIPT, &[path_arg], None);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout, "alpha\nbeta\n");

        let (code, stdout, stderr) = run_script(
            GREP_SCRIPT,
            &[
                BASE64.encode(dir.path().to_string_lossy().as_bytes()),
                BASE64.encode(b"beta"),
            ],
            None,
        );
        assert_eq!(code, 0, "{stderr}");
        assert!(stdout.contains("beta"), "{stdout}");
    }

    #[test]
    fn a_windows_root_needs_a_native_node() {
        let error = SshTransport::new(
            access(),
            RootPath::parse(r"C:\projects").unwrap(),
            NodeId::parse("backend-server").unwrap(),
            ResourceId::parse("backend").unwrap(),
            "fs-backend",
        )
        .unwrap_err();
        assert_eq!(error.code, codes::INVALID);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_list_and_find_scripts_work_without_tofu_client() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.py"), b"print(1)\n").unwrap();
        let (code, stdout, stderr) = run_script(
            LIST_DIR_SCRIPT,
            &[BASE64.encode(dir.path().to_string_lossy().as_bytes())],
            None,
        );
        assert_eq!(code, 0, "{stderr}");
        assert!(stdout.contains("app.py"), "{stdout}");

        let (code, stdout, stderr) = run_script(
            FIND_FILES_SCRIPT,
            &[
                BASE64.encode(dir.path().to_string_lossy().as_bytes()),
                BASE64.encode(b"*.py"),
            ],
            None,
        );
        assert_eq!(code, 0, "{stderr}");
        assert!(stdout.contains("app.py"), "{stdout}");

        let (code, stdout, stderr) = run_script(DISCOVER_SCRIPT, &[], None);
        assert_eq!(code, 0, "{stderr}");
        let manifest = parse_discovery_output(
            NodeId::parse("ssh-box").unwrap(),
            "SSH Box",
            &stdout,
            1000.0,
            300.0,
        )
        .unwrap();
        assert_eq!(manifest.node.id.as_str(), "ssh-box");
        assert_eq!(
            manifest.inventory.discovery_source,
            crate::discovery::DiscoverySource::Ssh
        );
        assert_eq!(
            manifest.inventory.discovery_state,
            crate::discovery::DiscoveryState::Basic
        );
        assert!(manifest.protocol.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_real_discovery_script_can_emit_all_empty_headers_and_parser_rejects_them() {
        let empty_path = tempfile::tempdir().unwrap();
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(DISCOVER_SCRIPT)
            .arg("tofu-fabric")
            .env("PATH", empty_path.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout, "os=\narch=\ncpus=\nmem_kb=\n", "{stdout:?}");
        assert!(
            parse_discovery_output(
                NodeId::parse("ssh-box").unwrap(),
                "SSH Box",
                &stdout,
                1000.0,
                300.0,
            )
            .is_err(),
            "empty recognized headers must not become a fresh manifest"
        );
    }

    #[test]
    fn observed_storage_ignores_zero_or_inverted_df_capacities() {
        let node = NodeId::parse("ssh-box").unwrap();
        let roots = vec![RootProjection {
            resource_id: Some(ResourceId::parse("data-root").unwrap()),
            name: "Data".into(),
            path: "/srv/data".into(),
            filesystem_id: None,
            read_only: true,
            capabilities: Default::default(),
        }];
        for output in [
            "storage=0 7 0 0\n",
            "storage=0 7 100 200\n",
            "storage=0 7\n",
            "storage=0 unknown 0 0\n",
        ] {
            let storage = observed_storage(&node, &roots, output).unwrap();
            assert_eq!(storage.roots.len(), 1, "{output}");
            assert_eq!(storage.disk_total_gib, None, "{output}");
            assert_eq!(storage.disk_free_gib, None, "{output}");
        }
        let known_zero = observed_storage(&node, &roots, "storage=0 7 2097152 0\n").unwrap();
        assert_eq!(known_zero.disk_total_gib, Some(2.0));
        assert_eq!(known_zero.disk_free_gib, Some(0.0));
    }

    #[cfg(unix)]
    #[test]
    fn control_dir_refuses_symlink_and_permissive_mode_and_scopes_to_uid() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

        let uid = rustix::process::getuid().as_raw();
        let expected_name = format!("tofu-ssh-ctl-{uid}");

        // Fresh UID-scoped 0700 directory when XDG_RUNTIME_DIR is absent.
        let fresh_tmp = tempfile::tempdir().unwrap();
        let resolved = resolve_ssh_control_dir_with_limit(None, fresh_tmp.path(), uid, 256)
            .unwrap()
            .expect("fresh dir must resolve");
        let resolved_path = std::path::PathBuf::from(&resolved);
        assert_eq!(resolved_path, fresh_tmp.path().join(&expected_name));
        let meta = std::fs::symlink_metadata(&resolved_path).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.mode() & 0o777, 0o700);

        // Pre-existing symlink at the ControlMaster dir path fails closed.
        let sym_tmp = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        symlink(target.path(), sym_tmp.path().join(&expected_name)).unwrap();
        assert!(
            resolve_ssh_control_dir_with_limit(None, sym_tmp.path(), uid, 256).is_err(),
            "symlinked ControlMaster dir must be refused"
        );

        // Pre-existing 0755 directory fails closed.
        let open_tmp = tempfile::tempdir().unwrap();
        let open_dir = open_tmp.path().join(&expected_name);
        std::fs::create_dir(&open_dir).unwrap();
        std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            resolve_ssh_control_dir_with_limit(None, open_tmp.path(), uid, 256).is_err(),
            "0755 ControlMaster dir must be refused"
        );

        // Regular file at target path fails closed.
        let file_tmp = tempfile::tempdir().unwrap();
        std::fs::write(file_tmp.path().join(&expected_name), b"not-a-dir").unwrap();
        assert!(
            resolve_ssh_control_dir_with_limit(None, file_tmp.path(), uid, 256).is_err(),
            "regular file at ControlMaster dir must be refused"
        );

        // Wrong expected UID fails closed.
        let other_uid = uid.checked_add(1).unwrap_or(0);
        let wrong_owner_tmp = tempfile::tempdir().unwrap();
        let wrong_dir = wrong_owner_tmp
            .path()
            .join(format!("tofu-ssh-ctl-{other_uid}"));
        std::fs::create_dir(&wrong_dir).unwrap();
        std::fs::set_permissions(&wrong_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            resolve_ssh_control_dir_with_limit(None, wrong_owner_tmp.path(), other_uid, 256)
                .is_err(),
            "directory owned by another UID must be refused"
        );

        // Valid 0700 XDG_RUNTIME_DIR is preferred and creates <xdg>/tofu-ssh-ctl.
        let xdg_tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(xdg_tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let fallback_tmp = tempfile::tempdir().unwrap();
        let xdg_resolved = resolve_ssh_control_dir_with_limit(
            Some(xdg_tmp.path().as_os_str()),
            fallback_tmp.path(),
            uid,
            256,
        )
        .unwrap()
        .expect("xdg dir must resolve");
        assert_eq!(
            std::path::PathBuf::from(&xdg_resolved),
            xdg_tmp.path().join("tofu-ssh-ctl")
        );

        // Symlink inside valid XDG_RUNTIME_DIR is never used: falls back to a verified
        // UID-scoped dir when available, and fails closed with Err if no safe fallback fits.
        let xdg_poison = tempfile::tempdir().unwrap();
        std::fs::set_permissions(xdg_poison.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let xdg_poison_ctl = xdg_poison.path().join("tofu-ssh-ctl");
        symlink(target.path(), &xdg_poison_ctl).unwrap();
        assert!(
            ensure_private_dir(&xdg_poison_ctl, uid).is_err(),
            "symlinked xdg/tofu-ssh-ctl must fail verification directly"
        );
        let from_fb_after_poison = resolve_ssh_control_dir_with_limit(
            Some(xdg_poison.path().as_os_str()),
            fallback_tmp.path(),
            uid,
            256,
        )
        .unwrap()
        .expect("verified UID-scoped fallback must resolve");
        assert_eq!(
            std::path::PathBuf::from(&from_fb_after_poison),
            fallback_tmp.path().join(&expected_name)
        );
        let xdg_poison_len = xdg_poison_ctl.as_os_str().as_encoded_bytes().len();
        let long_fb = tempfile::tempdir().unwrap();
        let long_fb_dir = long_fb.path().join("z".repeat(40));
        std::fs::create_dir(&long_fb_dir).unwrap();
        assert!(
            resolve_ssh_control_dir_with_limit(
                Some(xdg_poison.path().as_os_str()),
                &long_fb_dir,
                uid,
                xdg_poison_len,
            )
            .is_err(),
            "symlinked xdg/tofu-ssh-ctl must fail closed when fallback does not fit"
        );
        assert!(
            resolve_ssh_control_dir_with_limit(
                Some(xdg_poison.path().as_os_str()),
                sym_tmp.path(),
                uid,
                256,
            )
            .is_err(),
            "symlinked xdg/tofu-ssh-ctl and symlinked fallback must fail closed"
        );

        // Symlinked or 0755 XDG_RUNTIME_DIR itself is ignored in favor of fallback.
        let xdg_bad_parent = tempfile::tempdir().unwrap();
        let xdg_link = xdg_bad_parent.path().join("xdg-link");
        symlink(xdg_tmp.path(), &xdg_link).unwrap();
        let fb_after_link = tempfile::tempdir().unwrap();
        let from_fb = resolve_ssh_control_dir_with_limit(
            Some(xdg_link.as_os_str()),
            fb_after_link.path(),
            uid,
            256,
        )
        .unwrap()
        .expect("fallback after symlinked XDG must resolve");
        assert_eq!(
            std::path::PathBuf::from(&from_fb),
            fb_after_link.path().join(&expected_name)
        );

        let xdg_wide = tempfile::tempdir().unwrap();
        std::fs::set_permissions(xdg_wide.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let fb_after_wide = tempfile::tempdir().unwrap();
        let from_fb2 = resolve_ssh_control_dir_with_limit(
            Some(xdg_wide.path().as_os_str()),
            fb_after_wide.path(),
            uid,
            256,
        )
        .unwrap()
        .expect("fallback after 0755 XDG must resolve");
        assert_eq!(
            std::path::PathBuf::from(&from_fb2),
            fb_after_wide.path().join(&expected_name)
        );

        // Relative XDG_RUNTIME_DIR is ignored in favor of fallback.
        let fb_after_rel = tempfile::tempdir().unwrap();
        let from_fb3 = resolve_ssh_control_dir_with_limit(
            Some(std::ffi::OsStr::new("relative/runtime")),
            fb_after_rel.path(),
            uid,
            256,
        )
        .unwrap()
        .expect("fallback after relative XDG must resolve");
        assert_eq!(
            std::path::PathBuf::from(&from_fb3),
            fb_after_rel.path().join(&expected_name)
        );

        // Exact sun_path directory budget boundary: fits at exact length, disabled at length - 1.
        let bound_tmp = tempfile::tempdir().unwrap();
        let bound_candidate = bound_tmp.path().join(&expected_name);
        let exact_len = bound_candidate.as_os_str().as_encoded_bytes().len();
        assert_eq!(
            resolve_ssh_control_dir_with_limit(None, bound_tmp.path(), uid, exact_len - 1).unwrap(),
            None
        );
        assert!(!bound_candidate.exists());
        assert_eq!(
            resolve_ssh_control_dir_with_limit(None, bound_tmp.path(), uid, exact_len).unwrap(),
            Some(bound_candidate.to_string_lossy().into_owned())
        );

        // Overlong path exceeding POSIX sun_path budget disables ControlMaster cleanly.
        let deep_tmp = tempfile::tempdir().unwrap();
        let deep = deep_tmp.path().join("a".repeat(80));
        std::fs::create_dir(&deep).unwrap();
        assert_eq!(
            resolve_ssh_control_dir_from(None, &deep, uid).unwrap(),
            None,
            "oversized ControlPath must cleanly disable ControlMaster"
        );
        assert!(!deep.join(&expected_name).exists());
    }

    #[cfg(unix)]
    #[test]
    fn ssh_keygen_lookup_is_bounded_in_time_and_bytes() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let make_stub = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        // Hanging stub times out cleanly.
        let pid_file = dir.path().join("hang.pid");
        let hang = make_stub(
            "hang.sh",
            &format!("echo $$ > '{}'; exec sleep 5", pid_file.display()),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let hang_clone = hang.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(run_ssh_keygen_lookup(
                hang_clone.as_os_str(),
                "example.com",
                "/dev/null",
                Duration::from_millis(80),
                4096,
            ));
        });
        let res = rx.recv_timeout(Duration::from_millis(900));
        if res.is_err() {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    let _ = Command::new("kill")
                        .args(["-9", pid])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
        let outcome = res.expect("run_ssh_keygen_lookup hung past timeout");
        let _ = handle.join();
        assert_eq!(
            outcome.expect_err("expected timeout error").kind(),
            std::io::ErrorKind::TimedOut
        );

        // Chatty stub exceeding max_bytes fails closed instead of buffering unboundedly.
        let chatty = make_stub(
            "chatty.sh",
            "dd if=/dev/zero bs=1024 count=16 2>/dev/null | tr '\\0' 'k'",
        );
        let err = run_ssh_keygen_lookup(
            chatty.as_os_str(),
            "example.com",
            "/dev/null",
            Duration::from_secs(5),
            4096,
        )
        .expect_err("expected oversized output refusal");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        // Normal stub passes and receives null stdin (cat exits immediately at EOF).
        let ok_stub = make_stub(
            "ok.sh",
            "cat >/dev/null; printf 'example.com ssh-ed25519 AA\\n'",
        );
        let out = run_ssh_keygen_lookup(
            ok_stub.as_os_str(),
            "example.com",
            "/dev/null",
            Duration::from_secs(5),
            4096,
        )
        .unwrap();
        assert_eq!(out, b"example.com ssh-ed25519 AA\n");

        // Exit 1 (host not found) returns empty bytes; exit 2 (error) fails closed.
        let absent = make_stub("absent.sh", "exit 1");
        let empty = run_ssh_keygen_lookup(
            absent.as_os_str(),
            "example.com",
            "/dev/null",
            Duration::from_secs(5),
            4096,
        )
        .unwrap();
        assert!(empty.is_empty());

        let broken = make_stub("broken.sh", "exit 2");
        assert!(run_ssh_keygen_lookup(
            broken.as_os_str(),
            "example.com",
            "/dev/null",
            Duration::from_secs(5),
            4096,
        )
        .is_err());
    }

    #[cfg(unix)]
    fn pinned_test_access(dir: &std::path::Path) -> SshAccess {
        use base64::engine::general_purpose::STANDARD_NO_PAD;
        use sha2::{Digest, Sha256};

        const PUBKEY_B64: &str =
            "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let raw_key = BASE64.decode(PUBKEY_B64).unwrap();
        let fp = format!(
            "SHA256:{}",
            STANDARD_NO_PAD.encode(Sha256::digest(&raw_key))
        );
        let known = dir.join("known_hosts");
        std::fs::write(
            &known,
            format!("[gpu.example.com]:2222 ssh-ed25519 {PUBKEY_B64}\n"),
        )
        .unwrap();
        let mut cfg = access();
        cfg.known_hosts = known.to_string_lossy().into_owned();
        cfg.host_key_sha256 = fp;
        cfg.control_persist_s = Some(0);
        cfg
    }

    #[cfg(unix)]
    #[test]
    fn pin_host_creates_private_0700_dir_and_0600_known_hosts_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let pinned = pin_host(pinned_test_access(dir.path())).unwrap();
        let known_path = std::path::PathBuf::from(&pinned.access.known_hosts);
        assert_eq!(
            known_path.file_name().and_then(|n| n.to_str()),
            Some("known_hosts")
        );
        let trust_dir = known_path.parent().unwrap().to_path_buf();
        assert!(
            trust_dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("tofu-ssh-trust-"),
            "unexpected trust dir {}",
            trust_dir.display()
        );
        let dir_meta = std::fs::symlink_metadata(&trust_dir).unwrap();
        assert!(dir_meta.is_dir());
        assert_eq!(dir_meta.permissions().mode() & 0o7777, 0o700);
        let file_meta = std::fs::symlink_metadata(&known_path).unwrap();
        assert!(file_meta.is_file());
        assert!(!file_meta.file_type().is_symlink());
        assert_eq!(file_meta.permissions().mode() & 0o7777, 0o600);

        drop(pinned);
        assert!(!known_path.exists());
        assert!(!trust_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn ssh_transport_run_drains_output_concurrently_with_large_stdin() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        const CHILD_ENV: &str = "TOFU_TEST_SSH_RUN_BIDIR_CHILD";
        const OUT_BYTES: usize = 128 * 1024;
        const IN_BYTES: usize = 512 * 1024;

        if std::env::var_os(CHILD_ENV).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let transport = SshTransport::new(
                pinned_test_access(dir.path()),
                RootPath::parse("/registered").unwrap(),
                NodeId::parse("gpu").unwrap(),
                ResourceId::parse("workspace").unwrap(),
                "gpu:workspace",
            )
            .unwrap();
            let body = vec![b'x'; IN_BYTES];
            let (code, stdout, stderr) = transport
                .run(
                    &RemoteOp::WriteFile {
                        path: "/registered/big.bin".into(),
                        expected_sha256: None,
                    },
                    Some(&body),
                )
                .expect("bidirectional ssh run must succeed without deadlock");
            assert_eq!(code, 0);
            assert_eq!(stdout.len(), OUT_BYTES);
            assert_eq!(stderr.len(), OUT_BYTES);
            return;
        }

        let shim_dir = tempfile::tempdir().unwrap();
        let pid_file = shim_dir.path().join("ssh.pid");
        let shim = shim_dir.path().join("ssh");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\necho $$ > '{}'\ndd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'o'\ndd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'e' >&2\ncat >/dev/null\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut paths = vec![shim_dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let module = module_path!().split_once("::").unwrap().1;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(CHILD_ENV, "1")
            .env("PATH", std::env::join_paths(paths).unwrap())
            .args([
                "--exact",
                &format!("{module}::ssh_transport_run_drains_output_concurrently_with_large_stdin"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = raw.trim().parse::<i32>() {
                        if let Some(pid) = rustix::process::Pid::from_raw(pid) {
                            let _ =
                                rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                        }
                    }
                }
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let status = status.expect("SshTransport::run deadlocked on large stdin + stdout/stderr");
        assert!(status.success(), "child test exited with {status}");
    }

    #[cfg(unix)]
    #[test]
    fn bounded_runner_handles_large_stdin_timeout_reap_and_runaway_output() {
        use std::time::Duration;

        // 1. Concurrent echo of 512 KiB (> Linux 64 KiB pipe buffer) never deadlocks.
        let payload = vec![b'z'; 512 * 1024];
        let cat = Command::new("cat");
        let echoed = run_command_bounded(
            cat,
            StdinSource::Bytes(payload.clone()),
            StreamCapture::Unbounded,
            StreamCapture::Bounded(4096),
            Some(Duration::from_secs(5)),
        )
        .map_err(BoundedRunError::into_io)
        .unwrap();
        assert!(echoed.status.success());
        assert_eq!(echoed.stdout, payload);
        assert!(!echoed.stdout_truncated);
        assert!(echoed.stdin_error.is_none());

        // 2. Timeout kills AND reaps the child while this parent is still alive.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("sleep.pid");
        let mut hang = Command::new("sh");
        hang.args([
            "-c",
            &format!("echo $$ > '{}'; exec sleep 30", pid_file.display()),
        ]);
        let err = run_command_bounded(
            hang,
            StdinSource::Null,
            StreamCapture::Bounded(4096),
            StreamCapture::Bounded(4096),
            Some(Duration::from_millis(250)),
        )
        .err()
        .expect("hanging child must time out")
        .into_io();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let raw_pid = std::fs::read_to_string(&pid_file).unwrap();
        let pid = rustix::process::Pid::from_raw(raw_pid.trim().parse::<i32>().unwrap()).unwrap();
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH),
            "timed-out child pid {} was left alive or un-reaped",
            pid.as_raw_nonzero()
        );

        // 3. Runaway stdout and stderr are capped and drained without OOM.
        let mut flood = Command::new("sh");
        flood.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=256 2>/dev/null; dd if=/dev/zero bs=1024 count=256 >&2 2>/dev/null",
        ]);
        let capped = run_command_bounded(
            flood,
            StdinSource::Null,
            StreamCapture::Bounded(4096),
            StreamCapture::Bounded(4096),
            Some(Duration::from_secs(5)),
        )
        .map_err(BoundedRunError::into_io)
        .unwrap();
        assert!(capped.status.success());
        assert_eq!(capped.stdout.len(), 4096);
        assert!(capped.stdout_truncated);
        assert_eq!(capped.stderr.len(), 4096);
        assert!(capped.stderr_truncated);

        // 4. KillOnDropChild kills and reaps on drop without waiting for sleep.
        let drop_pid_file = dir.path().join("drop.pid");
        let mut sleeper = Command::new("sh");
        sleeper.args([
            "-c",
            &format!("echo $$ > '{}'; exec sleep 30", drop_pid_file.display()),
        ]);
        let guard = KillOnDropChild::new(
            sleeper
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let wait_pid_deadline = std::time::Instant::now() + Duration::from_secs(2);
        let drop_pid = loop {
            if let Ok(raw) = std::fs::read_to_string(&drop_pid_file) {
                if let Ok(n) = raw.trim().parse::<i32>() {
                    if let Some(pid) = rustix::process::Pid::from_raw(n) {
                        break pid;
                    }
                }
            }
            assert!(std::time::Instant::now() < wait_pid_deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        drop(guard);
        assert_eq!(
            rustix::process::test_kill_process(drop_pid),
            Err(rustix::io::Errno::SRCH)
        );
    }

    #[cfg(unix)]
    #[test]
    fn ssh_transport_preserves_version_conflict_on_large_write_and_rejects_oversized_stat() {
        use std::os::unix::fs::PermissionsExt;

        const CHILD_ENV: &str = "TOFU_TEST_SSH_RUN_POLICY_CHILD";
        const MODE_ENV: &str = "TOFU_TEST_SSH_RUN_POLICY_MODE";

        if let Some(mode) = std::env::var_os(CHILD_ENV).and_then(|_| std::env::var(MODE_ENV).ok()) {
            let dir = tempfile::tempdir().unwrap();
            let transport = SshTransport::new(
                pinned_test_access(dir.path()),
                RootPath::parse("/registered").unwrap(),
                NodeId::parse("gpu").unwrap(),
                ResourceId::parse("workspace").unwrap(),
                "gpu:workspace",
            )
            .unwrap();
            match mode.as_str() {
                "conflict" => {
                    let body = vec![b'y'; 512 * 1024];
                    let err = transport
                        .write("/registered/a.txt", None, &body)
                        .unwrap_err();
                    assert!(matches!(
                        err,
                        TransportError::VersionConflict {
                            current_digest: Some(ref d)
                        } if d == "deadbeef"
                    ));
                }
                "oversized-stat" => {
                    let err = transport.stat("/registered/a.txt").unwrap_err();
                    assert!(matches!(
                        err,
                        TransportError::Unknown { ref detail } if detail.contains("byte limit")
                    ));
                }
                other => panic!("unexpected mode {other}"),
            }
            return;
        }

        let module = module_path!().split_once("::").unwrap().1;
        let test_name = format!(
            "{module}::ssh_transport_preserves_version_conflict_on_large_write_and_rejects_oversized_stat"
        );
        let kib = (crate::workspace_file::HARD_READ_MAX_BYTES / 1024) + 16;
        for (mode, script) in [
            (
                "conflict",
                "#!/bin/sh\nprintf 'version_conflict deadbeef' >&2\nexit 42\n".to_string(),
            ),
            (
                "oversized-stat",
                format!("#!/bin/sh\ndd if=/dev/zero bs=1024 count={kib} 2>/dev/null\n"),
            ),
        ] {
            let shim_dir = tempfile::tempdir().unwrap();
            let shim = shim_dir.path().join("ssh");
            std::fs::write(&shim, script).unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut paths = vec![shim_dir.path().to_path_buf()];
            paths.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            let output = Command::new(std::env::current_exe().unwrap())
                .env(CHILD_ENV, "1")
                .env(MODE_ENV, mode)
                .env("PATH", std::env::join_paths(paths).unwrap())
                .args(["--exact", &test_name])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mode {mode} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
