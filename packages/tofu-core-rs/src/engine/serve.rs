//! Resident execution host daemon (`tofu-engine serve`).
//!
//! Responsibility: host the demand-driven `conversation-attempt` durable worker
//! loop and private loopback `command_control_v1` control server in one Rust
//! process, executing every accepted Turn on its own OS thread (Design
//! Principle 3: no thread-pool or hardware-derived concurrency caps) and
//! recovering crashed attempts fail-closed through `engine::recovery`.
//!
//! Entry points:
//! - `ServeConfig`: CLI configuration (`--storage-config`, `--data-root`,
//!   `--control-file`, optional `--provider-base-url`, `--worker-id`, `--service-id`).
//! - `run_serve(&ServeConfig)`: connects to storage.v2 authority, binds
//!   `CommandControlServer` on `127.0.0.1:0`, atomically publishes the `0600`
//!   control file, prints the single structured `execution.ready` readiness
//!   line on stdout, runs the `claim_horizon` + `worker_watch` + `claim_next`
//!   loop, and drains cleanly on `SIGTERM` / `SIGINT` using an async-signal-safe
//!   self-pipe.
//!
//! Dependencies: `tofu_storage_client::StorageV2Client`, `engine::resident`,
//! `engine::recovery`, `engine::provider_wire`, `engine::session`, and
//! `engine::storage_v2`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_storage_client::{Cancellation, ClientConfig, StorageV2Client};

use crate::route::RouteSpec;
use crate::wire::Protocol;

use super::cancel::CancelToken;
use super::ports::{
    DurableStore, EventSink, ProviderPort, ProviderRequest, StoreError, StreamItem,
};
use super::provider_routing::{RouteLookup, StorageProviderResolver};
use super::provider_wire::{
    prepare, stream_decode, HttpStreamingTransport, RequestOptions, StreamingTransportPort,
};
use super::recovery::{
    parse_checkpoint_messages, retire_dead_source_attempt, verify_and_adopt_checkpoint,
    verify_process_dead, AdoptRecoveryRequest, CheckpointPolicyExpectations, DeadProcessProof,
    RetireSourceRequest,
};
use super::redaction::SettlementRedactor;
use super::resident::{
    ActiveTurnRegistration, ActiveTurnRegistry, CommandControlServer, ResidentControlHandler,
    RetainedSourceFingerprint, FORMAT as CONTROL_FORMAT,
};
use super::session::{
    run, run_with_content, Ports, SessionConfig, SessionOutcome, AUTO_TURN_RETRY_MAX,
};
use super::storage_v2::{
    claim_horizon, claim_next_worker_job, complete_worker_job, create_successor_attempt,
    dispatch_attempt_worker, heartbeat_worker_job, list_compaction_archives, read_attempt,
    read_checkpoint_archive, read_turn_record, start_attempt, CheckpointArchive, PreparedTurnEvent,
    SteerRequeue, StorageCredentialRedactor, StorageIdentity, StorageProjection,
    StorageV2DurableStore, WorkerClaim,
};
use super::tools::{McpHostClient, ProductionToolPort};
use super::types::{Message, ProviderOutcome, Role};

/// Contract format for `tofu-manager` execution host state files (`--state-file`).
pub const EXECUTION_SERVICE_FORMAT: &str = "tofu.execution-service/v1";

/// Contract constants from `contracts/durable_worker_runtime_v1.json`.
pub const WORKER_LEASE_MS: u64 = 60_000;
pub const HEARTBEAT_INTERVAL_MS: u64 = 20_000;
pub const FAILURE_BACKOFF_MS: u64 = 1_000;
pub const ACTION_WAIT_MS: u64 = 1_000;
pub const HORIZON_REANCHOR_MS: u64 = 60_000;

const CONVERSATION_ATTEMPT_KIND: &str = "conversation-attempt";
const CONVERSATION_JOB_CONTRACT: &str = "tofu.conversation-attempt-job/v1";
const WORKER_EXECUTION_CONFIG_KEY: &str = "_conversationWorkerExecution";
const MAX_HISTORY_CHAIN_STEPS: usize = 2048;

/// CLI configuration for `tofu-engine serve`.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub storage_config: PathBuf,
    pub data_root: PathBuf,
    pub control_file: Option<PathBuf>,
    pub state_file: Option<PathBuf>,
    pub provider_base_url: Option<String>,
    pub proxy_url: Option<String>,
    pub mcp_host_bin: Option<PathBuf>,
    pub worker_id: Option<String>,
    pub service_id: Option<String>,
    pub manager_pid: Option<u32>,
    pub manager_start: Option<u64>,
    pub manager_fd: Option<i32>,
    pub lease_fd: Option<i32>,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

fn random_hex(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    #[cfg(unix)]
    let filled = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    #[cfg(not(unix))]
    let filled = false;
    if !filled {
        use sha2::{Digest, Sha256};
        let seed = format!("{}-{}", std::process::id(), now_unix_ms());
        let digest = Sha256::digest(seed.as_bytes());
        for (idx, b) in bytes.iter_mut().enumerate() {
            *b = digest[idx % digest.len()];
        }
    }
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn decode_hex_token(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) || hex.is_empty() {
        return Err("token_hex must be non-empty even-length hex".into());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for pair in pairs {
        let s = std::str::from_utf8(pair).map_err(|_| "invalid UTF-8 in token_hex")?;
        let byte = u8::from_str_radix(s, 16).map_err(|_| "invalid hex digit in token_hex")?;
        out.push(byte);
    }
    Ok(out)
}

struct StorageAuthority {
    client: Arc<StorageV2Client>,
    owner_user_id: u64,
}

fn load_storage_config(path: &Path) -> Result<StorageAuthority, String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("failed reading storage config {}: {err}", path.display()))?;
    let cfg: Value =
        serde_json::from_str(&raw).map_err(|err| format!("invalid storage config JSON: {err}"))?;
    let host = cfg
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("127.0.0.1");
    if host != "127.0.0.1" && host != "::1" && host != "localhost" {
        return Err(format!(
            "storage config host must be loopback, got {host:?}"
        ));
    }
    let port = cfg
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| "storage config requires positive port".to_owned())?;
    let owner_user_id = cfg
        .get("owner_user_id")
        .or_else(|| cfg.get("ownerId"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .ok_or_else(|| "storage config requires positive owner_user_id/ownerId".to_owned())?;
    let tenant_id = cfg
        .get("tenant_id")
        .or_else(|| cfg.get("tenantId"))
        .and_then(Value::as_u64);
    let token = if let Some(hex) = cfg.get("token_hex").and_then(Value::as_str) {
        decode_hex_token(hex)?
    } else if let Some(raw_token) = cfg
        .get("token")
        .or_else(|| cfg.get("authToken"))
        .and_then(Value::as_str)
    {
        raw_token.as_bytes().to_vec()
    } else {
        return Err("storage config requires token, authToken, or token_hex".into());
    };
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            host,
            port,
            &token,
            owner_user_id,
            tenant_id,
        ))
        .map_err(|err| format!("StorageV2Client init failed: {}", err.message))?,
    );
    Ok(StorageAuthority {
        client,
        owner_user_id,
    })
}

fn install_redactor(
    client: &Arc<StorageV2Client>,
    data_root: &Path,
) -> Arc<dyn SettlementRedactor> {
    let config_dir = if data_root.join("config").is_dir() {
        data_root.join("config")
    } else {
        data_root.to_path_buf()
    };
    let redactor = StorageProviderResolver::install_storage_redactor(client, &config_dir);
    Arc::new(StorageCredentialRedactor(redactor))
}

fn current_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `gethostname` writes a NUL-terminated hostname into `buf`.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let s = String::from_utf8_lossy(&buf[..len]).trim().to_owned();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "localhost".to_owned()
}

fn read_proc_start_ticks(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close_paren = stat.rfind(')')?;
        stat[close_paren + 1..]
            .split_whitespace()
            .nth(19)?
            .parse::<u64>()
            .ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn manager_process_alive(manager_pid: u32, manager_start: Option<u64>) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = fs::read_to_string(format!("/proc/{manager_pid}/stat")) else {
            return false;
        };
        let Some(close_paren) = stat.rfind(')') else {
            return false;
        };
        let fields: Vec<&str> = stat[close_paren + 1..].split_whitespace().collect();
        if fields.len() <= 19 {
            return false;
        }
        let state = fields[0];
        let threads: u64 = fields[17].parse().unwrap_or(1);
        if matches!(state, "Z" | "X" | "x") && threads <= 1 {
            return false;
        }
        if let Some(expected) = manager_start {
            if fields[19].parse::<u64>().ok() != Some(expected) {
                return false;
            }
        }
        true
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = manager_start;
        // SAFETY: signal 0 checks process existence without delivering a signal.
        unsafe { libc::kill(manager_pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = (manager_pid, manager_start);
        true
    }
}

fn compute_self_binary_fingerprint() -> Option<RetainedSourceFingerprint> {
    let exe = std::env::current_exe().ok()?;
    let mut file = File::open(exe).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(RetainedSourceFingerprint {
        source_sha256: hex,
        source_files: 1,
    })
}

/// Read an existing manager-published `tofu.execution-service/v1` record if
/// present, private (`0600`), and matching this `(service_id, pid)`.
fn read_prepublished_state_record(
    path: &Path,
    service_id: &str,
    self_pid: u32,
) -> Option<Map<String, Value>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > 65536 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 {
            return None;
        }
    }
    let raw = fs::read_to_string(path).ok()?;
    let Value::Object(map) = serde_json::from_str::<Value>(&raw).ok()? else {
        return None;
    };
    if map.get("format").and_then(Value::as_str) != Some(EXECUTION_SERVICE_FORMAT) {
        return None;
    }
    if map.get("serviceId").and_then(Value::as_str) != Some(service_id) {
        return None;
    }
    if map.get("pid").and_then(Value::as_u64) != Some(u64::from(self_pid)) {
        return None;
    }
    Some(map)
}

#[cfg(unix)]
fn set_cloexec(fd: libc::c_int) {
    // SAFETY: `fcntl(F_GETFD/F_SETFD)` on an open descriptor prevents children
    // (`run_command`, `tofu-mcp-host`) from inheriting supervision descriptors.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Holds the manager-inherited singleton `flock` lease descriptor open for the
/// exact lifetime of `tofu-engine serve`, setting `FD_CLOEXEC` so child tools
/// never retain the lease after this process exits.
#[cfg(unix)]
struct LeaseFdGuard {
    fd: libc::c_int,
}

#[cfg(unix)]
impl LeaseFdGuard {
    fn acquire(fd: libc::c_int) -> Result<Self, String> {
        if fd < 0 {
            return Err(format!("invalid --lease-fd {fd}"));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` verifies the inherited lease descriptor is open.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(format!(
                "--lease-fd {fd} is not a valid open descriptor: {}",
                io::Error::last_os_error()
            ));
        }
        set_cloexec(fd);
        Ok(Self { fd })
    }
}

#[cfg(unix)]
impl Drop for LeaseFdGuard {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: sole owner closing the inherited lease descriptor on exit.
            unsafe { libc::close(self.fd) };
            self.fd = -1;
        }
    }
}

/// Dedicated watcher thread observing EOF on the manager-inherited pipe
/// (`--manager-fd`). When `tofu-manager` closes the writer or dies, pipe EOF
/// immediately triggers clean graceful drain and exit 0.
#[cfg(unix)]
struct ManagerFdWatcher {
    wake_write_fd: libc::c_int,
    watcher: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl ManagerFdWatcher {
    fn start(
        manager_fd: libc::c_int,
        expected_control: Option<&Map<String, Value>>,
        on_eof: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        if manager_fd < 0 {
            return Err(format!("invalid --manager-fd {manager_fd}"));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` inspects the inherited manager control pipe.
        if unsafe { libc::fstat(manager_fd, &mut st) } != 0 {
            return Err(format!(
                "--manager-fd {manager_fd} is not a valid open descriptor: {}",
                io::Error::last_os_error()
            ));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFIFO {
            return Err(format!("--manager-fd {manager_fd} must be a pipe (FIFO)"));
        }
        let fl = unsafe { libc::fcntl(manager_fd, libc::F_GETFL) };
        if fl < 0 || (fl & libc::O_ACCMODE) != libc::O_RDONLY {
            return Err(format!("--manager-fd {manager_fd} must be open read-only"));
        }
        if let Some(control) = expected_control {
            let dev_ok = control
                .get("device")
                .and_then(Value::as_u64)
                .is_none_or(|d| d == st.st_dev);
            let ino_ok = control
                .get("inode")
                .and_then(Value::as_u64)
                .is_none_or(|i| i == st.st_ino);
            if !dev_ok || !ino_ok {
                return Err(
                    "manager control pipe device/inode does not match published state record"
                        .to_owned(),
                );
            }
        }
        set_cloexec(manager_fd);

        let mut wake_fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(wake_fds.as_mut_ptr()) } != 0 {
            return Err(format!(
                "failed creating manager watcher wake pipe: {}",
                io::Error::last_os_error()
            ));
        }
        let (wake_read_fd, wake_write_fd) = (wake_fds[0], wake_fds[1]);
        set_cloexec(wake_read_fd);
        set_cloexec(wake_write_fd);

        let watcher = thread::spawn(move || {
            let mut fds = [
                libc::pollfd {
                    fd: manager_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let mut buf = [0u8; 64];
            loop {
                fds[0].revents = 0;
                fds[1].revents = 0;
                // SAFETY: `poll` blocks on our owned pipe descriptors without busy spinning.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    on_eof();
                    break;
                }
                if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                    // Normal shutdown requested by Drop.
                    break;
                }
                let rev = fds[0].revents;
                if (rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    on_eof();
                    break;
                }
                if (rev & libc::POLLIN) != 0 {
                    let n = unsafe { libc::read(manager_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n <= 0 {
                        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        on_eof();
                        break;
                    }
                }
            }
            unsafe {
                libc::close(manager_fd);
                libc::close(wake_read_fd);
            }
        });

        Ok(Self {
            wake_write_fd,
            watcher: Some(watcher),
        })
    }
}

#[cfg(unix)]
impl Drop for ManagerFdWatcher {
    fn drop(&mut self) {
        if self.wake_write_fd >= 0 {
            let byte: u8 = 1;
            unsafe {
                let _ = libc::write(self.wake_write_fd, (&byte as *const u8).cast(), 1);
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
        if let Some(handle) = self.watcher.take() {
            let _ = handle.join();
        }
    }
}

/// Atomically publish a private (`0600`) JSON file via same-directory temp+rename.
pub fn write_control_file_atomic(path: &Path, payload: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("control.json");
    let tmp_path = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        random_hex(8)
    ));
    let encoded = serde_json::to_vec_pretty(payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_res = (|| -> io::Result<()> {
        let mut file = open.open(&tmp_path)?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

struct ControlFileGuard {
    path: PathBuf,
}

impl Drop for ControlFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Collect the Linux process owner identity accepted by `tofu-db`'s
/// `execution_witness` (`host`, `boot`, `pid_namespace`, `pid`, `started`).
fn current_worker_process() -> Option<Value> {
    #[cfg(target_os = "linux")]
    {
        let pid = std::process::id() as u64;
        let host = {
            let mut buf = [0u8; 256];
            // SAFETY: `gethostname` writes a NUL-terminated hostname into `buf`.
            let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
            if rc != 0 {
                return None;
            }
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let s = String::from_utf8_lossy(&buf[..len]).trim().to_owned();
            if s.is_empty() {
                return None;
            }
            s
        };
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()?
            .trim()
            .to_owned();
        if boot.is_empty() {
            return None;
        }
        let ns_link = fs::read_link("/proc/self/ns/pid").ok()?;
        let ns_text = ns_link.to_string_lossy();
        let start_idx = ns_text.find('[')?;
        let end_idx = ns_text[start_idx + 1..].find(']')?;
        let pid_namespace = ns_text[start_idx + 1..start_idx + 1 + end_idx].to_owned();
        if pid_namespace.is_empty() || !pid_namespace.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let stat = fs::read_to_string("/proc/self/stat").ok()?;
        let close_paren = stat.rfind(')')?;
        // Field 22 (1-indexed) is starttime; after `)` fields begin at field 3.
        let started = stat[close_paren + 1..]
            .split_whitespace()
            .nth(19)?
            .to_owned();
        if started.is_empty() || !started.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(json!({
            "host": host,
            "boot": boot,
            "pid_namespace": pid_namespace,
            "pid": pid,
            "started": started,
        }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

// ── Async-signal-safe SIGTERM / SIGINT self-pipe handler ─────────────────────

#[cfg(unix)]
mod signals {
    use super::*;

    static SHUTDOWN_SIGNALED: AtomicBool = AtomicBool::new(false);
    static SIGNAL_PIPE_WRITER: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handle_stop_signal(_sig: libc::c_int) {
        SHUTDOWN_SIGNALED.store(true, Ordering::SeqCst);
        let fd = SIGNAL_PIPE_WRITER.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write` on a non-blocking pipe fd is async-signal-safe.
            let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
        }
    }

    pub struct SignalGuard {
        write_fd: libc::c_int,
        prev_term: libc::sigaction,
        prev_int: libc::sigaction,
        watcher: Option<JoinHandle<()>>,
    }

    impl SignalGuard {
        pub fn install(on_stop: impl Fn() + Send + 'static) -> io::Result<Self> {
            SHUTDOWN_SIGNALED.store(false, Ordering::SeqCst);
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: `pipe` writes two valid file descriptors on success.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let (read_fd, write_fd) = (fds[0], fds[1]);
            for fd in [read_fd, write_fd] {
                // SAFETY: `fcntl(F_SETFD, FD_CLOEXEC)` on owned pipe fd.
                unsafe {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
            }
            // SAFETY: `O_NONBLOCK` on write end guarantees signal handler never blocks.
            unsafe {
                let flags = libc::fcntl(write_fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            SIGNAL_PIPE_WRITER.store(write_fd, Ordering::Release);

            let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
            sa.sa_sigaction = handle_stop_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            unsafe { libc::sigemptyset(&mut sa.sa_mask) };

            let mut prev_term: libc::sigaction = unsafe { std::mem::zeroed() };
            let mut prev_int: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: Installing async-signal-safe `handle_stop_signal`.
            if unsafe { libc::sigaction(libc::SIGTERM, &sa, &mut prev_term) } != 0 {
                let err = io::Error::last_os_error();
                SIGNAL_PIPE_WRITER.store(-1, Ordering::Release);
                unsafe {
                    libc::close(read_fd);
                    libc::close(write_fd);
                }
                return Err(err);
            }
            if unsafe { libc::sigaction(libc::SIGINT, &sa, &mut prev_int) } != 0 {
                let err = io::Error::last_os_error();
                unsafe { libc::sigaction(libc::SIGTERM, &prev_term, std::ptr::null_mut()) };
                SIGNAL_PIPE_WRITER.store(-1, Ordering::Release);
                unsafe {
                    libc::close(read_fd);
                    libc::close(write_fd);
                }
                return Err(err);
            }

            let watcher = thread::spawn(move || {
                let mut buf = [0u8; 64];
                loop {
                    // SAFETY: blocking read on owned `read_fd`; EOF ends thread on close.
                    let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        on_stop();
                    } else if n == 0 {
                        break;
                    } else {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                }
                // SAFETY: watcher uniquely owns `read_fd`.
                unsafe { libc::close(read_fd) };
            });

            if SHUTDOWN_SIGNALED.load(Ordering::SeqCst) {
                let byte: u8 = 1;
                unsafe { libc::write(write_fd, (&byte as *const u8).cast(), 1) };
            }

            Ok(Self {
                write_fd,
                prev_term,
                prev_int,
                watcher: Some(watcher),
            })
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            // Restore original handlers first so no new signal writes to `write_fd`.
            unsafe {
                libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
                libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            }
            SIGNAL_PIPE_WRITER.store(-1, Ordering::SeqCst);
            if self.write_fd >= 0 {
                unsafe { libc::close(self.write_fd) };
                self.write_fd = -1;
            }
            if let Some(watcher) = self.watcher.take() {
                let _ = watcher.join();
            }
        }
    }
}

// ── Live Turn projection & steer bridge ──────────────────────────────────────

struct LiveProjection {
    next_sequence: AtomicU64,
    next_revision: AtomicU64,
    state: Mutex<ProjectionAccumulator>,
}

struct ProjectionAccumulator {
    content: String,
    thinking: String,
    tool_rounds: Vec<Value>,
}

impl LiveProjection {
    fn new(
        base_revision: u64,
        next_sequence: u64,
        initial_content: String,
        initial_thinking: String,
        initial_tool_rounds: Vec<Value>,
    ) -> Self {
        Self {
            next_sequence: AtomicU64::new(next_sequence.max(1)),
            next_revision: AtomicU64::new(base_revision),
            state: Mutex::new(ProjectionAccumulator {
                content: initial_content,
                thinking: initial_thinking,
                tool_rounds: initial_tool_rounds,
            }),
        }
    }
}

impl StorageProjection for LiveProjection {
    fn prepare(
        &self,
        _identity: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match event.get("type").and_then(Value::as_str) {
            Some("delta") => {
                if let Some(chunk) = event.get("content").and_then(Value::as_str) {
                    guard.content.push_str(chunk);
                }
                if let Some(chunk) = event.get("thinking").and_then(Value::as_str) {
                    guard.thinking.push_str(chunk);
                }
            }
            Some("delta_reset" | "retry_reset") => {
                guard.content.clear();
                guard.thinking.clear();
            }
            Some("tool_effect") => {
                let state = event["executionEffect"]["state"].as_str().unwrap_or("");
                if matches!(state, "returned" | "not_started" | "unknown") {
                    guard.tool_rounds.push(json!({
                        "toolCallId": event["toolCallId"],
                        "toolName": event["toolName"],
                        "executionEffect": event["executionEffect"],
                        "toolContent": event["toolContent"],
                        "status": if event["isError"] == true { "error" } else { "done" },
                    }));
                }
            }
            _ => {}
        }
        let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
        let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
        let projection = json!({
            "content": guard.content,
            "thinking": guard.thinking,
            "toolRounds": guard.tool_rounds,
        })
        .as_object()
        .unwrap()
        .clone();
        let (status, event_type, settlement) = if let Some(summary) = terminal {
            let status = match summary.get("status").and_then(Value::as_str) {
                Some("aborted" | "interrupted") => "interrupted",
                Some("error") => "failed",
                _ => "completed",
            };
            let finish_reason = event
                .get("finishReason")
                .or_else(|| summary.get("finishReason"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut settlement_map = Map::new();
            settlement_map.insert("outcome".into(), Value::from(status));
            settlement_map.insert("finishReason".into(), finish_reason);
            if status == "interrupted" {
                settlement_map.insert("cause".into(), json!("server_restart"));
                settlement_map.insert(
                    "resumeOptions".into(),
                    json!([
                        {"operation": "continue", "anchor": {}},
                        {"operation": "checkpoint_resume", "anchor": {}},
                    ]),
                );
            }
            (
                status.to_owned(),
                "terminal_settlement".to_owned(),
                settlement_map,
            )
        } else {
            (
                "running".to_owned(),
                "projection_updated".to_owned(),
                Map::new(),
            )
        };
        Ok(PreparedTurnEvent {
            projection,
            base_revision,
            status,
            settlement,
            error: Value::Null,
            event_type,
            event_payload: json!({"updateKind": event["type"]})
                .as_object()
                .unwrap()
                .clone(),
            sequence: seq,
            now_ms: now_unix_ms(),
        })
    }
}

struct NoopRequeue;
impl SteerRequeue for NoopRequeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue(&self, _: &StorageIdentity, _: &Value, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

struct NullSink;
impl EventSink for NullSink {
    fn publish(&self, _event: &Value) {}
}

/// Bridges `StorageV2DurableStore` with live steers enqueued over
/// `command_control_v1` in [`ActiveTurnRegistry`].
struct ResidentDurableStore {
    inner: StorageV2DurableStore,
    registry: Arc<ActiveTurnRegistry>,
    task_id: String,
    live_steers: Mutex<Vec<Value>>,
}

impl ResidentDurableStore {
    fn new(
        inner: StorageV2DurableStore,
        registry: Arc<ActiveTurnRegistry>,
        task_id: String,
    ) -> Self {
        Self {
            inner,
            registry,
            task_id,
            live_steers: Mutex::new(Vec::new()),
        }
    }
}

impl DurableStore for ResidentDurableStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_intent(intent)
    }

    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_settlement(settlement)
    }

    fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
        self.inner.save_checkpoint(checkpoint)
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        self.inner.record_events(events)
    }

    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        self.inner.settle_terminal(terminal, projection)
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        let mut combined = self.inner.take_steers()?;
        let freshly_drained = self.registry.drain_steers(&self.task_id);
        let mut live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
        live.extend(freshly_drained);
        let mut seen: HashSet<String> = combined
            .iter()
            .filter_map(|v| v.get("blockId").and_then(Value::as_str).map(str::to_owned))
            .collect();
        for record in live.iter() {
            if let Some(block_id) = record.get("blockId").and_then(Value::as_str) {
                if seen.insert(block_id.to_owned()) {
                    combined.push(record.clone());
                }
            }
        }
        Ok(combined)
    }

    fn confirm_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let delivered_ids: HashSet<&str> = steers
            .iter()
            .filter_map(|s| s.get("blockId").and_then(Value::as_str))
            .collect();
        {
            let mut live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
            for record in live.iter_mut() {
                if record
                    .get("blockId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| delivered_ids.contains(id))
                {
                    record["deliveryState"] = json!("delivered");
                }
            }
        }
        self.inner.confirm_steers(steers)
    }

    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let live_ids: HashSet<String> = {
            let live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
            live.iter()
                .filter_map(|r| r.get("blockId").and_then(Value::as_str).map(str::to_owned))
                .collect()
        };
        let storage_only: Vec<Value> = steers
            .iter()
            .filter(|s| {
                s.get("blockId")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !live_ids.contains(id))
            })
            .cloned()
            .collect();
        if !storage_only.is_empty() {
            self.inner.requeue_steers(&storage_only)?;
        }
        Ok(())
    }
}

// ── Streaming provider & resident tool bindings ──────────────────────────────

#[derive(Clone)]
struct ResolvedWireTarget {
    wire_model_id: String,
    base_url: String,
    api_key: String,
    protocol: Protocol,
    extra_headers: Vec<(String, String)>,
    inference_profile: Option<Value>,
    max_tokens: u64,
}

struct ResidentStreamingProvider {
    routes: HashMap<String, ResolvedWireTarget>,
    temperature: Option<f64>,
    tools: Option<Vec<Value>>,
    reasoning: Option<Value>,
    lineage: String,
    working_dir: String,
    trace_id: String,
    transport: Arc<HttpStreamingTransport>,
}

impl ProviderPort for ResidentStreamingProvider {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let Some(target) = self.routes.get(&request.model) else {
            return ProviderOutcome::Internal {
                detail: format!(
                    "undeclared model {:?} refused by resident provider route",
                    request.model
                ),
            };
        };
        let wire_request = ProviderRequest {
            model: target.wire_model_id.clone(),
            messages: request.messages.clone(),
            round: request.round,
        };
        let route = RouteSpec {
            base_url: &target.base_url,
            api_key: &target.api_key,
            gateway_profiles: &[],
            inference_profile: target.inference_profile.as_ref(),
            extended_cache_ttl: false,
            lineage: &self.lineage,
            working_dir: &self.working_dir,
        };
        let options = RequestOptions {
            protocol: target.protocol,
            route,
            max_tokens: target.max_tokens,
            temperature: self.temperature,
            tools: self.tools.as_deref(),
            reasoning: self.reasoning.as_ref(),
        };
        let mut prepared = match prepare(&wire_request, &options) {
            Ok(p) => p,
            Err(err) => {
                return ProviderOutcome::Internal {
                    detail: err.to_string(),
                };
            }
        };
        // Merge route/deployment/credential extra headers without clobbering transport framing.
        for (name, value) in &target.extra_headers {
            if name.eq_ignore_ascii_case("host")
                || name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("connection")
                || name.eq_ignore_ascii_case("content-type")
            {
                continue;
            }
            if let Some(slot) = prepared
                .sealed
                .headers
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            {
                slot.1 = value.clone();
            } else {
                prepared.sealed.headers.push((name.clone(), value.clone()));
            }
        }
        if cancel.is_cancelled() {
            return ProviderOutcome::Cancelled {
                partial_text: String::new(),
            };
        }
        match self
            .transport
            .open_stream(&prepared.sealed, &self.trace_id, cancel)
        {
            Ok(stream) => stream_decode(&prepared, stream, &self.trace_id, on_item, cancel).outcome,
            Err(super::provider_wire::TransportFailure::Cancelled) => ProviderOutcome::Cancelled {
                partial_text: String::new(),
            },
            Err(super::provider_wire::TransportFailure::Dropped(detail)) => {
                ProviderOutcome::Dropped {
                    partial_text: String::new(),
                    detail,
                }
            }
            Err(super::provider_wire::TransportFailure::Internal(detail)) => {
                ProviderOutcome::Internal { detail }
            }
        }
    }
}

// ── Per-job lease heartbeat guard ────────────────────────────────────────────

struct HeartbeatGuard {
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl HeartbeatGuard {
    fn start(
        client: Arc<StorageV2Client>,
        task_id: String,
        claim: WorkerClaim,
        cancel: CancelToken,
    ) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_clone = Arc::clone(&done);
        let thread = thread::spawn(move || {
            let mut seq: u64 = 1;
            let interval = Duration::from_millis(HEARTBEAT_INTERVAL_MS);
            let (lock, cv) = &*done_clone;
            loop {
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = cv
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                drop(guard);
                let cmd_id = format!("hb:{}:{}:{seq}", task_id, claim.fencing_token);
                seq += 1;
                match heartbeat_worker_job(
                    &client,
                    &task_id,
                    &claim,
                    now_unix_ms(),
                    WORKER_LEASE_MS,
                    0,
                    &cmd_id,
                ) {
                    Ok(reply) => {
                        if reply.get("ok") == Some(&Value::Bool(false)) {
                            cancel.cancel("worker_lease_lost");
                            break;
                        }
                        if reply
                            .get("job")
                            .and_then(|j| j.get("cancelRequestedAtMs"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            > 0
                        {
                            let reason = reply
                                .get("job")
                                .and_then(|j| j.get("cancelReason"))
                                .and_then(Value::as_str)
                                .filter(|r| !r.is_empty())
                                .unwrap_or("attempt_stopped_by_user");
                            cancel.cancel(reason);
                        }
                    }
                    Err(err) if !err.transient => {
                        cancel.cancel("worker_lease_lost");
                        break;
                    }
                    Err(_) => {}
                }
            }
        });
        Self {
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.done;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

// ── Shared runtime context & job execution ───────────────────────────────────

struct ServeContext {
    client: Arc<StorageV2Client>,
    owner_user_id: u64,
    data_root: PathBuf,
    provider_base_url: Option<String>,
    worker_id: String,
    registry: Arc<ActiveTurnRegistry>,
    transport: Arc<HttpStreamingTransport>,
    redactor: Arc<dyn SettlementRedactor>,
    mcp_client: Option<Arc<McpHostClient>>,
    shutdown: Arc<AtomicBool>,
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn locate_source_checkpoint_archive(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    source_attempt_id: &str,
    attempt_config: &Map<String, Value>,
) -> Option<String> {
    // 1. Explicit archive ID in successor config, if supplied.
    for key in ["checkpointArchiveId", "_checkpointArchiveId"] {
        if let Some(id) = attempt_config
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    // 2. Deterministic convention `ckpt-{source_attempt_id}`.
    let default_id = format!("ckpt-{source_attempt_id}");
    if let Ok(archive) =
        read_checkpoint_archive(client, owner_user_id, conversation_id, &default_id)
    {
        if archive
            .get("archive")
            .and_then(|a| a.get("resultStatus"))
            .and_then(Value::as_str)
            == Some("completed")
        {
            return Some(default_id);
        }
    }
    // 3. Fallback scan of completed checkpoints for `(turn_id, source_attempt_id)`.
    let listed = list_compaction_archives(client, owner_user_id, conversation_id).ok()?;
    let rows = listed.as_array()?;
    rows.iter().rev().find_map(|row| {
        let receipt = row.get("receipt")?;
        let ok = row.get("resultStatus").and_then(Value::as_str) == Some("completed")
            && receipt.get("turnId").and_then(Value::as_str) == Some(turn_id)
            && receipt.get("attemptId").and_then(Value::as_str) == Some(source_attempt_id)
            && receipt.get("trigger").and_then(Value::as_str) == Some("checkpoint");
        ok.then(|| {
            row.get("id")
                .or_else(|| row.get("archiveId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .flatten()
    })
}

fn load_initial_messages(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn: &Value,
    config: &Map<String, Value>,
) -> Result<Vec<Message>, String> {
    if let Some(raw_messages) = config.get("messages") {
        if raw_messages.is_array() {
            return parse_checkpoint_messages(raw_messages).map_err(|e| e.to_string());
        }
    }
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = turn
        .get("parentTurnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    while let Some(parent_id) = cursor {
        if chain.len() >= MAX_HISTORY_CHAIN_STEPS || !visited.insert(parent_id.clone()) {
            break;
        }
        let parent = read_turn_record(client, owner_user_id, conversation_id, &parent_id)
            .map_err(|err| format!("failed reading parent turn {parent_id}: {}", err.message))?;
        let actor = parent.get("actor").and_then(Value::as_str).unwrap_or("");
        let content = parent
            .get("projection")
            .and_then(|p| p.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !content.is_empty() {
            let role = match actor {
                "assistant" => Role::Assistant,
                _ => Role::User,
            };
            chain.push(Message::text(role, content));
        }
        cursor = parent
            .get("parentTurnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    chain.reverse();
    let mut messages = Vec::new();
    if let Some(system) = config
        .get("systemPrompt")
        .or_else(|| config.get("system_prompt"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        messages.push(Message::text(Role::System, system));
    }
    messages.extend(chain);
    if messages.is_empty() {
        if let Some(prompt) = config
            .get("prompt")
            .or_else(|| config.get("user"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            messages.push(Message::text(Role::User, prompt));
        }
    }
    if messages.is_empty() {
        return Err("Turn has no reconstructible input messages".into());
    }
    Ok(messages)
}

fn sanitize_successor_config(source_config: &Map<String, Value>) -> Value {
    let mut clean = Map::new();
    for (key, value) in source_config {
        if key == WORKER_EXECUTION_CONFIG_KEY || key == "_resumeSource" {
            continue;
        }
        clean.insert(key.clone(), value.clone());
    }
    Value::Object(clean)
}

fn build_lookup_from_config(
    owner_user_id: u64,
    attempt_config: &Map<String, Value>,
    model: &str,
) -> RouteLookup {
    let mut lookup = RouteLookup::for_model(owner_user_id, model);
    if let Some(creator) = attempt_config
        .get("creatorId")
        .or_else(|| attempt_config.get("creator_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.creator_id = Some(creator.to_owned());
    }
    if let Some(preferred) = attempt_config
        .get("preferredProviderId")
        .or_else(|| attempt_config.get("providerId"))
        .or_else(|| {
            attempt_config
                .get("routing")
                .and_then(|r| r.get("preferred_provider_id"))
        })
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.preferred_provider_id = Some(preferred.to_owned());
    }
    if let Some(offering) = attempt_config
        .get("offeringId")
        .or_else(|| attempt_config.get("offering_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.offering_id = Some(offering.to_owned());
    }
    if let Some(deployment) = attempt_config
        .get("deploymentId")
        .or_else(|| attempt_config.get("deployment_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.deployment_id = Some(deployment.to_owned());
    }
    lookup
}

fn build_provider_from_config(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    model: &str,
    fallback_model: Option<&str>,
    conversation_id: &str,
    attempt_id: &str,
) -> Result<ResidentStreamingProvider, String> {
    let explicit_base_url = attempt_config
        .get("providerBaseUrl")
        .or_else(|| attempt_config.get("baseUrl"))
        .or_else(|| attempt_config.get("base_url"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| ctx.provider_base_url.clone());

    let default_max_tokens = attempt_config
        .get("maxTokens")
        .or_else(|| attempt_config.get("max_tokens"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .unwrap_or(4096);
    let temperature = attempt_config.get("temperature").and_then(Value::as_f64);
    let tools = attempt_config
        .get("tools")
        .and_then(Value::as_array)
        .cloned();
    let reasoning = attempt_config.get("reasoning").cloned();

    let mut routes: HashMap<String, ResolvedWireTarget> = HashMap::new();

    if let Some(base_url) = explicit_base_url {
        // Explicit test override (`--provider-base-url` or attempt config override).
        let protocol_name = attempt_config
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("openai");
        let protocol = super::provider_routing::ProviderDialect::parse(protocol_name)
            .map(|d| d.to_protocol())
            .or_else(|| Protocol::parse(protocol_name))
            .ok_or_else(|| format!("unsupported provider protocol {protocol_name:?}"))?;
        let api_key = attempt_config
            .get("apiKey")
            .or_else(|| attempt_config.get("api_key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let make_target = |m: &str| ResolvedWireTarget {
            wire_model_id: m.to_owned(),
            base_url: base_url.clone(),
            api_key: api_key.clone(),
            protocol,
            extra_headers: Vec::new(),
            inference_profile: None,
            max_tokens: default_max_tokens,
        };
        routes.insert(model.to_owned(), make_target(model));
        if let Some(fb) = fallback_model.filter(|s| !s.is_empty() && *s != model) {
            routes.insert(fb.to_owned(), make_target(fb));
        }
    } else {
        // Production storage-backed resolution from owner's `tofu.model-routing/v2`.
        let config_dir = if ctx.data_root.join("config").is_dir() {
            ctx.data_root.join("config")
        } else {
            ctx.data_root.clone()
        };
        let resolver =
            StorageProviderResolver::for_storage_client(Arc::clone(&ctx.client), config_dir);
        let primary_lookup = build_lookup_from_config(ctx.owner_user_id, attempt_config, model);
        let resolved = resolver
            .resolve(&primary_lookup)
            .map_err(|err| format!("storage provider route failed for {model:?}: {err}"))?;
        let primary_max = attempt_config
            .get("maxTokens")
            .or_else(|| attempt_config.get("max_tokens"))
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .or(resolved.max_output_tokens)
            .unwrap_or(default_max_tokens);
        routes.insert(
            model.to_owned(),
            ResolvedWireTarget {
                wire_model_id: resolved.wire_model_id,
                base_url: resolved.base_url,
                api_key: resolved.api_key,
                protocol: resolved.dialect.to_protocol(),
                extra_headers: resolved.extra_headers,
                inference_profile: resolved.inference_profile,
                max_tokens: primary_max,
            },
        );
        if let Some(fb) = fallback_model.filter(|s| !s.is_empty() && *s != model) {
            let fb_lookup = RouteLookup::for_model(ctx.owner_user_id, fb);
            if let Ok(fb_resolved) = resolver.resolve(&fb_lookup) {
                routes.insert(
                    fb.to_owned(),
                    ResolvedWireTarget {
                        wire_model_id: fb_resolved.wire_model_id,
                        base_url: fb_resolved.base_url,
                        api_key: fb_resolved.api_key,
                        protocol: fb_resolved.dialect.to_protocol(),
                        extra_headers: fb_resolved.extra_headers,
                        inference_profile: fb_resolved.inference_profile,
                        max_tokens: fb_resolved.max_output_tokens.unwrap_or(default_max_tokens),
                    },
                );
            }
        }
    }

    Ok(ResidentStreamingProvider {
        routes,
        temperature,
        tools,
        reasoning,
        lineage: conversation_id.to_owned(),
        working_dir: ctx.data_root.to_string_lossy().into_owned(),
        trace_id: format!("resident-{attempt_id}"),
        transport: Arc::clone(&ctx.transport),
    })
}

fn finish_worker_job(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    status: &str,
    error: Value,
) {
    let cmd_id = format!("complete:{task_id}:{}", claim.fencing_token);
    if let Err(err) = complete_worker_job(
        client,
        task_id,
        claim,
        status,
        task_id,
        error,
        now_unix_ms(),
        &cmd_id,
    ) {
        eprintln!(
            "tofu-engine serve: worker_job.complete({task_id}) failed: {}: {}",
            err.code, err.message
        );
    }
}

/// Handle takeover of an already-entered `running` attempt whose owning process
/// died (e.g., `SIGKILL` followed by lease takeover / storage epoch rotation).
/// Fails closed if the recorded source PID is still alive.
fn recover_crashed_running_attempt(
    ctx: &ServeContext,
    task_id: &str,
    claim: &WorkerClaim,
    attempt: &Value,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
) {
    let config_map = attempt
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    // Fail closed if the original worker execution witness names a live PID.
    if let Some(recorded_pid) = config_map
        .get(WORKER_EXECUTION_CONFIG_KEY)
        .and_then(|w| w.get("process"))
        .and_then(|p| p.get("pid"))
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
    {
        if recorded_pid != std::process::id() {
            if let Err(err) = verify_process_dead(recorded_pid) {
                eprintln!(
                    "tofu-engine serve: refusing takeover of live source attempt {attempt_id}: {err}"
                );
                return;
            }
        }
    }

    let now = now_unix_ms();
    let retired = match retire_dead_source_attempt(
        &ctx.client,
        &RetireSourceRequest {
            owner_user_id: ctx.owner_user_id,
            conversation_id: conversation_id.to_owned(),
            turn_id: turn_id.to_owned(),
            source_attempt_id: attempt_id.to_owned(),
            proof: DeadProcessProof::WorkerTakeoverClaim(claim.clone()),
            cause: "server_restart".into(),
            now_ms: now,
            command_id: format!("retire-takeover:{attempt_id}:{}", claim.fencing_token),
        },
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            eprintln!("tofu-engine serve: retire_dead_source_attempt({attempt_id}) failed: {err}");
            finish_worker_job(
                &ctx.client,
                task_id,
                claim,
                "failed",
                json!({"code": err.code.as_str(), "detail": err.detail}),
            );
            return;
        }
    };

    // Close the dead source attempt's worker job before dispatching its successor.
    finish_worker_job(
        &ctx.client,
        task_id,
        claim,
        "cancelled",
        json!({"code": "server_restart_retired", "sourceAttemptId": attempt_id}),
    );

    if ctx.shutdown.load(Ordering::SeqCst) {
        return;
    }

    let successor_cmd = format!("restart-resume:{attempt_id}");
    let successor_cfg = sanitize_successor_config(&config_map);
    let created = match create_successor_attempt(
        &ctx.client,
        ctx.owner_user_id,
        &retired.conversation_id,
        &retired.turn_id,
        "continue",
        retired.projection_revision,
        successor_cfg,
        &successor_cmd,
    ) {
        Ok(val) => val,
        Err(err) => {
            eprintln!(
                "tofu-engine serve: create_successor_attempt for {attempt_id} failed: {}: {}",
                err.code, err.message
            );
            return;
        }
    };
    let Some(successor_attempt_id) = created
        .get("attempt")
        .and_then(|a| a.get("attemptId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        eprintln!("tofu-engine serve: create_successor_attempt returned no attemptId: {created}");
        return;
    };
    if let Err(err) = dispatch_attempt_worker(
        &ctx.client,
        ctx.owner_user_id,
        successor_attempt_id,
        now_unix_ms(),
        &format!("{successor_cmd}:dispatch"),
    ) {
        eprintln!(
            "tofu-engine serve: dispatch_attempt_worker({successor_attempt_id}) failed: {}: {}",
            err.code, err.message
        );
    }
}

fn execute_claimed_job(ctx: &ServeContext, job: Value) {
    let Some(task_id) = str_field(&job, "taskId").filter(|s| !s.is_empty()) else {
        eprintln!("tofu-engine serve: claimed job missing taskId");
        return;
    };
    let claim = match WorkerClaim::from_job_document(&job, &ctx.worker_id) {
        Ok(c) => c,
        Err(err) => {
            eprintln!(
                "tofu-engine serve: invalid worker claim for {task_id}: {}",
                err.message
            );
            return;
        }
    };
    let payload = match job.get("payload").and_then(Value::as_object) {
        Some(p) => p,
        None => {
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": "invalid_job_payload"}),
            );
            return;
        }
    };
    if payload.get("contract").and_then(Value::as_str) != Some(CONVERSATION_JOB_CONTRACT) {
        finish_worker_job(
            &ctx.client,
            task_id,
            &claim,
            "failed",
            json!({"code": "unsupported_contract"}),
        );
        return;
    }
    let Some(conversation_id) = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        finish_worker_job(
            &ctx.client,
            task_id,
            &claim,
            "failed",
            json!({"code": "missing_conversation_id"}),
        );
        return;
    };
    let Some(turn_id) = payload
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        finish_worker_job(
            &ctx.client,
            task_id,
            &claim,
            "failed",
            json!({"code": "missing_turn_id"}),
        );
        return;
    };
    let Some(attempt_id) = payload
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        finish_worker_job(
            &ctx.client,
            task_id,
            &claim,
            "failed",
            json!({"code": "missing_attempt_id"}),
        );
        return;
    };
    if task_id != format!("conversation-attempt:{attempt_id}") {
        finish_worker_job(
            &ctx.client,
            task_id,
            &claim,
            "failed",
            json!({"code": "task_attempt_mismatch"}),
        );
        return;
    }

    let attempt = match read_attempt(&ctx.client, ctx.owner_user_id, attempt_id, true) {
        Ok(a) => a,
        Err(err) => {
            eprintln!(
                "tofu-engine serve: read_attempt({attempt_id}) failed: {}",
                err.message
            );
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": err.code, "detail": err.message}),
            );
            return;
        }
    };
    let status = str_field(&attempt, "status").unwrap_or("");
    match status {
        "completed" | "truncated" => {
            finish_worker_job(&ctx.client, task_id, &claim, "succeeded", json!({}));
            return;
        }
        "interrupted" => {
            finish_worker_job(&ctx.client, task_id, &claim, "cancelled", json!({}));
            return;
        }
        "failed" => {
            finish_worker_job(&ctx.client, task_id, &claim, "failed", json!({}));
            return;
        }
        "running" => {
            // Entered attempt reclaimed after worker crash/lease expiry: never replay blindly.
            recover_crashed_running_attempt(
                ctx,
                task_id,
                &claim,
                &attempt,
                conversation_id,
                turn_id,
                attempt_id,
            );
            return;
        }
        "pending" => {}
        other => {
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": "unexpected_attempt_status", "status": other}),
            );
            return;
        }
    }

    // Check cancellation before starting the attempt.
    if job
        .get("cancelRequestedAtMs")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
    {
        finish_worker_job(&ctx.client, task_id, &claim, "cancelled", json!({}));
        return;
    }

    // Commit durable worker entry before any model/tool effect.
    let worker_process = current_worker_process();
    let started = match start_attempt(
        &ctx.client,
        ctx.owner_user_id,
        attempt_id,
        task_id,
        &claim,
        worker_process,
        &format!("start:{attempt_id}:{}", claim.fencing_token),
    ) {
        Ok(res) => res,
        Err(err) => {
            eprintln!(
                "tofu-engine serve: start_attempt({attempt_id}) failed: {}",
                err.message
            );
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": err.code, "detail": err.message}),
            );
            return;
        }
    };
    if started.get("status").and_then(Value::as_str) != Some("running") {
        finish_worker_job(
            &ctx.client,
            task_id,
            &claim,
            "failed",
            json!({"code": "attempt_start_refused"}),
        );
        return;
    }

    let attempt_config = attempt
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let model = match attempt_config
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(m) => m.to_owned(),
        None => {
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": "missing_model"}),
            );
            return;
        }
    };
    let fallback_model = attempt_config
        .get("fallbackModel")
        .or_else(|| attempt_config.get("fallback_model"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let auto_turn_retry_max = attempt_config
        .get("autoTurnRetryMax")
        .or_else(|| attempt_config.get("auto_turn_retry_max"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(AUTO_TURN_RETRY_MAX);

    let cancel = CancelToken::new();
    let _turn_guard = match ctx.registry.register(ActiveTurnRegistration {
        owner_user_id: ctx.owner_user_id,
        task_id: task_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        status: "running".to_owned(),
        cancel: cancel.clone(),
        pid: None,
    }) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("tofu-engine serve: registry.register({task_id}) failed: {err}");
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": "active_turn_registration_failed", "detail": err}),
            );
            return;
        }
    };
    if ctx.shutdown.load(Ordering::SeqCst) {
        cancel.cancel("server_shutdown");
    }
    let _heartbeat = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        task_id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );

    let provider = match build_provider_from_config(
        ctx,
        &attempt_config,
        &model,
        fallback_model.as_deref(),
        conversation_id,
        attempt_id,
    ) {
        Ok(p) => p,
        Err(detail) => {
            eprintln!("tofu-engine serve: provider config failed for {attempt_id}: {detail}");
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": "provider_config_invalid", "detail": detail}),
            );
            return;
        }
    };
    let tools = ProductionToolPort::new(
        ctx.data_root.clone(),
        ctx.owner_user_id,
        task_id,
        Some(Arc::clone(&ctx.registry)),
        ctx.mcp_client.clone(),
    );
    let pause_cancel = cancel.clone();
    let pause = move |seconds: f64| {
        if seconds <= 0.0 || pause_cancel.is_cancelled() {
            return;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs_f64(seconds);
        while std::time::Instant::now() < deadline && !pause_cancel.is_cancelled() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    };

    let identity = StorageIdentity {
        owner_user_id: ctx.owner_user_id,
        conversation_id: conversation_id.to_owned(),
        task_id: task_id.to_owned(),
        turn_id: turn_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
    };

    let has_resume_source = attempt_config
        .get("_resumeSource")
        .is_some_and(Value::is_object);

    let outcome: Result<SessionOutcome, (String, String)> = if has_resume_source {
        let source_attempt_id = attempt_config
            .get("_resumeSource")
            .and_then(|s| s.get("attemptId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match locate_source_checkpoint_archive(
            &ctx.client,
            ctx.owner_user_id,
            conversation_id,
            turn_id,
            source_attempt_id,
            &attempt_config,
        ) {
            None => Err((
                "checkpoint_not_found".to_owned(),
                format!("no completed checkpoint archive found for source attempt {source_attempt_id:?}"),
            )),
            Some(archive_id) => match verify_and_adopt_checkpoint(
                &ctx.client,
                &AdoptRecoveryRequest {
                    owner_user_id: ctx.owner_user_id,
                    conversation_id: conversation_id.to_owned(),
                    turn_id: turn_id.to_owned(),
                    successor_attempt_id: attempt_id.to_owned(),
                    successor_task_id: task_id.to_owned(),
                    claim: claim.clone(),
                    archive_id,
                    expectations: CheckpointPolicyExpectations {
                        forbid_uncertain_effects: true,
                        ..Default::default()
                    },
                    now_ms: now_unix_ms(),
                },
            ) {
                Err(err) => Err((err.code.as_str().to_owned(), err.detail)),
                Ok(adopted) => {
                    let initial_rounds: Vec<Value> = adopted
                        .settled_tools
                        .iter()
                        .map(|t| {
                            json!({
                                "toolCallId": t.call_id,
                                "toolName": t.tool_name,
                                "toolContent": t.result,
                                "status": if t.is_error { "error" } else { "done" },
                            })
                        })
                        .collect();
                    let projection = Arc::new(LiveProjection::new(
                        adopted.projection_revision,
                        1,
                        adopted.committed_content.clone(),
                        adopted.committed_thinking.clone(),
                        initial_rounds,
                    ));
                    match StorageV2DurableStore::new(
                        Arc::clone(&ctx.client),
                        identity,
                        CheckpointArchive {
                            archive_id: format!("ckpt-{attempt_id}"),
                            created_at_ms: now_unix_ms(),
                        },
                        projection,
                        Arc::new(NoopRequeue),
                    ) {
                        Err(err) => Err((err.code, err.message)),
                        Ok(base_store) => {
                            let fenced = base_store.with_publication_fence(claim.to_json(), None);
                            let store = ResidentDurableStore::new(
                                fenced,
                                Arc::clone(&ctx.registry),
                                task_id.to_owned(),
                            );
                            let session_cfg = SessionConfig {
                                task_id: task_id.to_owned(),
                                attempt_id: attempt_id.to_owned(),
                                turn_id: turn_id.to_owned(),
                                owner_user_id: ctx.owner_user_id,
                                primary_model: model.clone(),
                                fallback_model,
                                resumed_accepted_model: Some(model),
                                auto_turn_retry_max,
                            };
                            Ok(run_with_content(
                                &session_cfg,
                                adopted.messages,
                                adopted.committed_content,
                                &Ports {
                                    provider: &provider,
                                    tools: &tools,
                                    store: &store,
                                    sink: &NullSink,
                                    redactor: ctx.redactor.as_ref(),
                                    pause: &pause,
                                },
                                &cancel,
                            ))
                        }
                    }
                }
            },
        }
    } else {
        match read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id) {
            Err(err) => Err((err.code, err.message)),
            Ok(turn) => {
                let base_revision = turn
                    .get("projectionRevision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                match load_initial_messages(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    &turn,
                    &attempt_config,
                ) {
                    Err(detail) => Err(("invalid_turn_input".to_owned(), detail)),
                    Ok(messages) => {
                        let projection = Arc::new(LiveProjection::new(
                            base_revision,
                            1,
                            String::new(),
                            String::new(),
                            Vec::new(),
                        ));
                        match StorageV2DurableStore::new(
                            Arc::clone(&ctx.client),
                            identity,
                            CheckpointArchive {
                                archive_id: format!("ckpt-{attempt_id}"),
                                created_at_ms: now_unix_ms(),
                            },
                            projection,
                            Arc::new(NoopRequeue),
                        ) {
                            Err(err) => Err((err.code, err.message)),
                            Ok(base_store) => {
                                let fenced =
                                    base_store.with_publication_fence(claim.to_json(), None);
                                let store = ResidentDurableStore::new(
                                    fenced,
                                    Arc::clone(&ctx.registry),
                                    task_id.to_owned(),
                                );
                                let session_cfg = SessionConfig {
                                    task_id: task_id.to_owned(),
                                    attempt_id: attempt_id.to_owned(),
                                    turn_id: turn_id.to_owned(),
                                    owner_user_id: ctx.owner_user_id,
                                    primary_model: model,
                                    fallback_model,
                                    resumed_accepted_model: None,
                                    auto_turn_retry_max,
                                };
                                Ok(run(
                                    &session_cfg,
                                    messages,
                                    &Ports {
                                        provider: &provider,
                                        tools: &tools,
                                        store: &store,
                                        sink: &NullSink,
                                        redactor: ctx.redactor.as_ref(),
                                        pause: &pause,
                                    },
                                    &cancel,
                                ))
                            }
                        }
                    }
                }
            }
        }
    };

    match outcome {
        Ok(session_outcome) => {
            let cancelled = cancel.is_cancelled()
                || session_outcome.finish_reason.as_deref() == Some("aborted");
            let terminal_status = if !session_outcome.terminal_committed {
                "failed"
            } else if cancelled {
                "cancelled"
            } else if session_outcome.error_kind.is_some() {
                "failed"
            } else {
                "succeeded"
            };
            let error_obj = if let Some(ref kind) = session_outcome.error_kind {
                json!({"code": kind})
            } else if let Some(ref err) = session_outcome.settlement_error {
                json!({"code": err.code, "detail": err.message})
            } else {
                json!({})
            };
            ctx.registry.set_status(task_id, terminal_status);
            finish_worker_job(&ctx.client, task_id, &claim, terminal_status, error_obj);
        }
        Err((code, detail)) => {
            eprintln!("tofu-engine serve: attempt {attempt_id} refused/failed: {code}: {detail}");
            ctx.registry.set_status(task_id, "failed");
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": code, "detail": detail}),
            );
        }
    }
}

fn interruptible_sleep(wait_state: &(Mutex<bool>, Condvar), duration: Duration) {
    let (lock, cv) = wait_state;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return;
    }
    let _ = cv.wait_timeout(guard, duration);
}

fn propagate_cancel_hints(client: &StorageV2Client, registry: &ActiveTurnRegistry, reply: &Value) {
    let Some(tasks) = reply.get("cancelTasks").and_then(Value::as_array) else {
        return;
    };
    for task_id in tasks.iter().filter_map(Value::as_str) {
        if !task_id.is_empty() {
            let _ = registry.cancel_task(task_id, "attempt_stopped_by_user");
        }
    }
    let _ = client;
}

/// Coordinates waking an in-flight `worker_watch` call without permanently
/// cancelling subsequent watches (used by `wake` RPC as well as shutdown).
struct WatchWake {
    current: Mutex<Option<Arc<Cancellation>>>,
    wake_state: Arc<(Mutex<bool>, Condvar)>,
}

impl WatchWake {
    fn new(wake_state: Arc<(Mutex<bool>, Condvar)>) -> Arc<Self> {
        Arc::new(Self {
            current: Mutex::new(None),
            wake_state,
        })
    }

    fn begin_watch(&self) -> Arc<Cancellation> {
        let token = Arc::new(Cancellation::new());
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&token));
        token
    }

    fn end_watch(&self) {
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn wake(&self) {
        if let Some(token) = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            token.cancel();
        }
        let (lock, cv) = &*self.wake_state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        cv.notify_all();
    }

    fn reset_sleep_flag(&self) {
        let (lock, _) = &*self.wake_state;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

/// Run the resident `tofu-engine serve` execution host until `SIGTERM`/`SIGINT`,
/// `--manager-fd` pipe EOF, or `command_control_v1` `shutdown` RPC.
pub fn run_serve(config: &ServeConfig) -> Result<(), String> {
    // 1. Validate & hold manager-inherited singleton lease fd for the ENTIRE lifetime.
    #[cfg(unix)]
    let _lease_guard = match config.lease_fd {
        Some(fd) => Some(LeaseFdGuard::acquire(fd)?),
        None => None,
    };

    fs::create_dir_all(&config.data_root).map_err(|err| {
        format!(
            "failed creating data root {}: {err}",
            config.data_root.display()
        )
    })?;

    let pid = std::process::id();
    let started_at_ms = now_unix_ms();
    let worker_id = config
        .worker_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("tofu-engine-{pid}-{}", random_hex(6)));
    let service_id = config
        .service_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("svc-engine-{pid}-{}", random_hex(6)));

    // Inspect any manager-prepublished `tofu.execution-service/v1` state file
    // so managerControl/plan/projectPath fields are verified and preserved.
    let prepublished_record = config
        .state_file
        .as_deref()
        .and_then(|p| read_prepublished_state_record(p, &service_id, pid));
    let manager_prepublished = prepublished_record
        .as_ref()
        .is_some_and(|rec| rec.get("managerControl").is_some_and(Value::is_object));

    if let Some(ref pre) = prepublished_record {
        if let Some(want_pid) = config.manager_pid {
            if pre.get("managerPid").and_then(Value::as_u64) != Some(u64::from(want_pid)) {
                return Err("published state file managerPid does not match --manager-pid".into());
            }
        }
        if let Some(want_start) = config.manager_start {
            if pre.get("managerStartTime").and_then(Value::as_u64) != Some(want_start) {
                return Err(
                    "published state file managerStartTime does not match --manager-start".into(),
                );
            }
        }
    }

    let authority = load_storage_config(&config.storage_config)?;
    let mut transport = HttpStreamingTransport::new()
        .map_err(|err| format!("failed initializing TLS transport: {err:?}"))?;
    if let Some(ref proxy_url) = config.proxy_url {
        transport = transport
            .with_http_proxy(proxy_url)
            .map_err(|err| format!("invalid --proxy-url {proxy_url:?}: {err:?}"))?;
    }
    let transport = Arc::new(transport);
    let redactor = install_redactor(&authority.client, &config.data_root);
    let mcp_client = McpHostClient::discover_binary(config.mcp_host_bin.as_deref(), None)
        .map(McpHostClient::new);

    let registry = ActiveTurnRegistry::new();
    let handler = match compute_self_binary_fingerprint() {
        Some(fp) => ResidentControlHandler::with_source_fingerprint(Arc::clone(&registry), fp),
        None => ResidentControlHandler::new(Arc::clone(&registry)),
    };
    handler.bind_storage_client(Arc::clone(&authority.client));
    if let Some(ref mcp) = mcp_client {
        let mcp_bg = Arc::clone(mcp);
        handler.set_mcp_reconcile_hook(Arc::new(move |owner, server, action| {
            let _ = mcp_bg.reconcile_server(owner, &server, &action);
        }));
    }

    let control_server = CommandControlServer::start(
        service_id.clone(),
        handler.clone(),
        Some(Arc::clone(&registry)),
    )
    .map_err(|err| format!("failed starting command control server: {err}"))?;
    let endpoint = control_server.endpoint().clone();
    handler.bind_endpoint(endpoint.clone());

    let shutdown = Arc::new(AtomicBool::new(false));
    let manager_eof = Arc::new(AtomicBool::new(false));
    let wake_state = Arc::new((Mutex::new(false), Condvar::new()));
    let watch_wake = WatchWake::new(Arc::clone(&wake_state));

    let trigger_shutdown: Arc<dyn Fn(&str) + Send + Sync> = {
        let stop_flag = Arc::clone(&shutdown);
        let stop_watch = Arc::clone(&watch_wake);
        let stop_registry = Arc::clone(&registry);
        let stop_swarms = Arc::clone(&handler.swarms);
        Arc::new(move |reason: &str| {
            stop_flag.store(true, Ordering::SeqCst);
            stop_watch.wake();
            stop_registry.cancel_all(reason);
            stop_swarms.cancel_all(reason);
        })
    };

    {
        let wake_ref = Arc::clone(&watch_wake);
        handler.bind_wake_hook(Arc::new(move || wake_ref.wake()));
    }
    handler.bind_shutdown_hook(Arc::clone(&trigger_shutdown));

    // 2. Install async-signal-safe SIGTERM/SIGINT self-pipe handler.
    #[cfg(unix)]
    let _signal_guard = {
        let stop_fn = Arc::clone(&trigger_shutdown);
        signals::SignalGuard::install(move || {
            stop_fn("server_shutdown");
        })
        .map_err(|err| format!("failed installing signal handlers: {err}"))?
    };

    // 3. Start dedicated `--manager-fd` EOF watcher thread (if supervised).
    #[cfg(unix)]
    let _manager_watcher = match config.manager_fd {
        Some(fd) => {
            let expected_ctrl = prepublished_record
                .as_ref()
                .and_then(|r| r.get("managerControl"))
                .and_then(Value::as_object);
            let eof_flag = Arc::clone(&manager_eof);
            let stop_fn = Arc::clone(&trigger_shutdown);
            Some(ManagerFdWatcher::start(fd, expected_ctrl, move || {
                eof_flag.store(true, Ordering::SeqCst);
                stop_fn("server_shutdown");
            })?)
        }
        None => None,
    };

    // 4. Verify live manager identity before publishing readiness / claiming work.
    if let Some(mpid) = config.manager_pid {
        if !manager_process_alive(mpid, config.manager_start) {
            manager_eof.store(true, Ordering::SeqCst);
            trigger_shutdown("server_shutdown");
        }
    }

    // 5. Atomically publish `--control-file` (if requested) and `--state-file`
    //    (`format = "tofu.execution-service/v1"`, mode `0600`).
    let _control_file_guard = if let Some(ref ctrl_path) = config.control_file {
        let control_record = json!({
            "format": CONTROL_FORMAT,
            "protocol": CONTROL_FORMAT,
            "serviceId": endpoint.service_id,
            "workerId": worker_id,
            "host": endpoint.host,
            "port": endpoint.port,
            "token": endpoint.token,
            "pid": pid,
        });
        write_control_file_atomic(ctrl_path, &control_record).map_err(|err| {
            format!(
                "failed publishing control file {}: {err}",
                ctrl_path.display()
            )
        })?;
        Some(ControlFileGuard {
            path: ctrl_path.clone(),
        })
    } else {
        None
    };

    let mut state_record: Option<Map<String, Value>> = if let Some(ref state_path) =
        config.state_file
    {
        let mut record = prepublished_record.unwrap_or_default();
        let ready_at_ms = now_unix_ms();
        record.insert("format".into(), json!(EXECUTION_SERVICE_FORMAT));
        record.insert("serviceId".into(), json!(service_id));
        record.insert("pid".into(), json!(pid));
        record
            .entry("host".to_owned())
            .or_insert_with(|| json!(current_hostname()));
        if let Some(ticks) = read_proc_start_ticks(pid) {
            record.insert("processStartTime".into(), json!(ticks));
        }
        if let Some(mpid) = config.manager_pid {
            record
                .entry("managerPid".to_owned())
                .or_insert_with(|| json!(mpid));
        }
        if let Some(mstart) = config.manager_start {
            record
                .entry("managerStartTime".to_owned())
                .or_insert_with(|| json!(mstart));
        }
        record.insert("startedAt".into(), json!(started_at_ms));
        record.insert("workerId".into(), json!(worker_id));
        record.insert("implementation".into(), json!("rust"));
        record.insert("state".into(), json!("ready"));
        record.insert("error".into(), json!(""));
        record.insert(
            "readiness".into(),
            json!({
                "state": "ready",
                "error": "",
                "readyAt": ready_at_ms,
            }),
        );
        record.insert("commandControl".into(), endpoint.to_json());
        if let Some(owner) = current_worker_process() {
            record.insert("processOwner".into(), owner);
        }
        write_control_file_atomic(state_path, &Value::Object(record.clone())).map_err(|err| {
            format!(
                "failed publishing state file {}: {err}",
                state_path.display()
            )
        })?;
        Some(record)
    } else {
        None
    };

    // Emit single structured readiness JSON line on stdout and flush immediately.
    let mut readiness = json!({
        "event": "execution.ready",
        "pid": pid,
        "serviceId": service_id,
        "workerId": worker_id,
        "host": endpoint.host,
        "port": endpoint.port,
        "implementation": "rust",
    });
    if let Some(ref ctrl_path) = config.control_file {
        readiness["controlFile"] = json!(ctrl_path.to_string_lossy());
    }
    if let Some(ref state_path) = config.state_file {
        readiness["stateFile"] = json!(state_path.to_string_lossy());
    }
    {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let _ = writeln!(out, "{readiness}");
        let _ = out.flush();
    }

    let ctx = Arc::new(ServeContext {
        client: Arc::clone(&authority.client),
        owner_user_id: authority.owner_user_id,
        data_root: config.data_root.clone(),
        provider_base_url: config.provider_base_url.clone(),
        worker_id: worker_id.clone(),
        registry: Arc::clone(&registry),
        transport,
        redactor,
        mcp_client: mcp_client.clone(),
        shutdown: Arc::clone(&shutdown),
    });

    let mut worker_threads: Vec<JoinHandle<()>> = Vec::new();
    let mut claim_seq: u64 = 1;
    let mut watch_cursor = Value::Null;

    // Seed initial commit-watch cursor so no enqueue racing our first horizon probe is missed.
    if !shutdown.load(Ordering::SeqCst) {
        let token = watch_wake.begin_watch();
        if let Ok(reply) =
            authority
                .client
                .worker_watch(Value::Null, now_unix_ms() + ACTION_WAIT_MS, Some(&token))
        {
            if let Some(cursor) = reply.get("cursor") {
                watch_cursor = cursor.clone();
            }
        }
        watch_wake.end_watch();
    }

    // Demand-driven claim loop: read-only `claim_horizon`, exclusive `claim_next`
    // only when `claimableInMs == 0`, thread-per-claimed-job (`std::thread::spawn`
    // with zero concurrency caps), and event-driven `worker_watch` sleep when idle.
    while !shutdown.load(Ordering::SeqCst) {
        watch_wake.reset_sleep_flag();
        // Opportunistically reap finished worker threads.
        let mut still_running = Vec::with_capacity(worker_threads.len());
        for handle in worker_threads.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                still_running.push(handle);
            }
        }
        worker_threads = still_running;

        match claim_horizon(&authority.client, &[CONVERSATION_ATTEMPT_KIND]) {
            Ok(Some(0)) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let cmd_id = format!("claim:{worker_id}:{claim_seq}");
                claim_seq += 1;
                match claim_next_worker_job(
                    &authority.client,
                    &worker_id,
                    &[CONVERSATION_ATTEMPT_KIND],
                    now_unix_ms(),
                    WORKER_LEASE_MS,
                    &cmd_id,
                ) {
                    Ok(job) if !job.is_null() => {
                        let job_ctx = Arc::clone(&ctx);
                        let handle = thread::spawn(move || execute_claimed_job(&job_ctx, job));
                        worker_threads.push(handle);
                        // Immediately check for additional queued work before waiting.
                        continue;
                    }
                    Ok(_) => {
                        interruptible_sleep(&wake_state, Duration::from_millis(FAILURE_BACKOFF_MS));
                    }
                    Err(err) => {
                        if shutdown.load(Ordering::SeqCst) {
                            break;
                        }
                        eprintln!(
                            "tofu-engine serve: worker_job.claim_next failed: {}: {}",
                            err.code, err.message
                        );
                        interruptible_sleep(&wake_state, Duration::from_millis(FAILURE_BACKOFF_MS));
                    }
                }
            }
            Ok(delay_opt) => {
                let wait_ms = delay_opt
                    .map(|d| d.clamp(1, HORIZON_REANCHOR_MS))
                    .unwrap_or(HORIZON_REANCHOR_MS);
                let deadline = now_unix_ms().saturating_add(wait_ms);
                let token = watch_wake.begin_watch();
                let watch_res =
                    authority
                        .client
                        .worker_watch(watch_cursor.clone(), deadline, Some(&token));
                watch_wake.end_watch();
                match watch_res {
                    Ok(reply) => {
                        if let Some(cursor) = reply.get("cursor") {
                            watch_cursor = cursor.clone();
                        }
                        propagate_cancel_hints(&authority.client, &registry, &reply);
                    }
                    Err(err) => {
                        if shutdown.load(Ordering::SeqCst) {
                            break;
                        }
                        // A `wake` RPC intentionally cancelled this watch; re-probe horizon right away.
                        if token.is_cancelled() {
                            continue;
                        }
                        if err.code != "database_timeout" {
                            watch_cursor = Value::Null;
                            interruptible_sleep(
                                &wake_state,
                                Duration::from_millis(FAILURE_BACKOFF_MS),
                            );
                        }
                    }
                }
            }
            Err(err) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                eprintln!(
                    "tofu-engine serve: worker_job.claim_horizon failed: {}: {}",
                    err.code, err.message
                );
                interruptible_sleep(&wake_state, Duration::from_millis(FAILURE_BACKOFF_MS));
            }
        }
    }

    // Graceful shutdown: cancel any still-active turns & swarms, join every worker
    // thread, reap background commands, close MCP host, close command control server,
    // publish/clean state & control files, close storage, then release lease fd.
    registry.cancel_all("server_shutdown");
    handler.swarms.cancel_all("server_shutdown");
    for handle in worker_threads {
        let _ = handle.join();
    }
    registry.shutdown_background_commands();
    if let Some(ref mcp) = mcp_client {
        mcp.close();
    }
    control_server.close();

    if let Some(ref state_path) = config.state_file {
        let hit_eof = manager_eof.load(Ordering::SeqCst);
        if manager_prepublished && !hit_eof {
            // Manager explicitly stopped us via SIGTERM while holding `managerControl`:
            // confirm clean `stopped` state so `tofu-manager`'s `stop()` records exit
            // evidence and unlinks the state file.
            if let Some(ref mut rec) = state_record {
                rec.insert("state".into(), json!("stopped"));
                rec.insert("error".into(), json!(""));
                rec.insert(
                    "readiness".into(),
                    json!({
                        "state": "stopped",
                        "error": "",
                    }),
                );
                let _ = write_control_file_atomic(state_path, &Value::Object(rec.clone()));
            }
        } else {
            // Manager-fd pipe EOF or standalone shutdown: remove state file cleanly.
            let _ = fs::remove_file(state_path);
        }
    }

    authority.client.close();
    Ok(())
}
