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
#[path = "ssh_tests.rs"]
mod tests;
