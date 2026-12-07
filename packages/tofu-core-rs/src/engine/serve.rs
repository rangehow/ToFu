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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_storage_client::{Cancellation, StorageBackend, StorageV2Client};

use crate::wire::Protocol;

use super::cancel::CancelToken;
use super::context::{
    estimate_tool_schemas_tokens, ArtifactOffloadPort, ContextBudgetConfig,
    DEFAULT_MAX_INLINE_TOOL_CHARS,
};
use super::cost::TurnUsageTotals;
use super::ledger_runtime::{
    ClientCompactionStorage, CompactionSummarizer, LedgerStorageConfig,
    ProviderCompactionSummarizer, ResidentCompactionWorker, StorageLedgerPort,
};
use super::oauth::{OAuthTokenManager, RustlsOAuthRefreshTransport};
use super::ports::{ApprovalDecision, ApprovalGatePort, DurableStore, EventSink, StoreError};
use super::ports::{ProviderPort, ToolPort};
use super::provider_adapters::ProviderVendor;
use super::provider_routing::{RouteLookup, SecretKeySource, StorageProviderResolver};
use super::provider_wire::{
    HttpStreamingTransport, ProviderCircuitBreaker, ResilientStreamingProvider, RetryBackoffConfig,
    WireEndpointTarget,
};
use super::recovery::{
    parse_checkpoint_messages, retire_dead_source_attempt, verify_and_adopt_checkpoint,
    verify_process_dead, AdoptRecoveryRequest, AdoptedRecoveryView, CheckpointPolicyExpectations, DeadProcessProof,
    RetireSourceRequest,
};
use super::redaction::SettlementRedactor;
use super::resident::{
    ActiveTurnRegistration, ActiveTurnRegistry, CommandControlServer, PendingHumanGateRegistry,
    ResidentControlHandler, RetainedSourceFingerprint, FORMAT as CONTROL_FORMAT,
};
use super::scratch::{ScratchBinding, ScratchRoot};
use super::session::{
    run_with_runtime, LedgerBinding, Ports, RuntimeOptions, SessionConfig, SessionOutcome,
    AUTO_TURN_RETRY_MAX,
};
use super::storage_v2::{
    claim_horizon, claim_next_worker_job, complete_worker_job, create_successor_attempt,
    dispatch_attempt_worker, heartbeat_worker_job, list_compaction_archives, read_attempt,
    read_checkpoint_archive, read_turn_record, retire_attempt_interrupted, start_attempt_with_project_grant,
    verify_worker_claim_state, worker_cancellation_requested, CheckpointArchive, PreparedTurnEvent,
    SteerRequeue, StorageCredentialRedactor, StorageIdentity, StorageProjection,
    StorageV2DurableStore, WorkerClaim,
};
use super::tools::{
    DomainCliPool, McpHostClient, ProductionToolPort, PyHostClient, PyHostClientConfig,
    SearchCliClient, SearchProviderKind, WebToolConfig, ARTIFACT_NAMESPACE,
};
use super::types::{Message, MessageImage, MessageVideo, Role, ToolCall};

/// Contract format for `tofu-manager` execution host state files (`--state-file`).
pub const EXECUTION_SERVICE_FORMAT: &str = "tofu.execution-service/v1";

/// Contract constants from `contracts/durable_worker_runtime_v1.json`.
pub const WORKER_LEASE_MS: u64 = 60_000;
pub const HEARTBEAT_INTERVAL_MS: u64 = 20_000;
pub const FAILURE_BACKOFF_MS: u64 = 1_000;
pub const ACTION_WAIT_MS: u64 = 1_000;
pub const HORIZON_REANCHOR_MS: u64 = 60_000;

use tofu_contracts::conversation_dispatch::{CONVERSATION_JOB_KIND, CONVERSATION_JOB_CONTRACT, PLANNER_JOB_KIND, PLANNER_JOB_CONTRACT};
const PROJECT_DISPATCH_ADMISSION_KEY: &str = "_projectDispatchAdmission";
const PROJECT_DISPATCH_RUNTIME_UNAVAILABLE: &str = "project_dispatch_runtime_unavailable";

pub(super) mod attended_deadline;
mod attended_limits;
mod automation;
mod assignment_delivery;
mod antigravity;
mod integration;
#[path = "serve/orchestration_text_role.rs"]
mod orchestration_text_role;
mod research_review;
mod research_harvest;
mod research_survey_map;
pub(super) mod swarm_native;
#[path = "serve/project_consultation.rs"]
mod project_consultation;
#[path = "serve/project_file_worker.rs"]
mod project_file_worker;
mod working_view;
mod scheduled_compaction;
mod trading_replay;
mod coordinator_deadline_recovery;
pub(super) use scheduled_compaction::verify_hint as verify_scheduled_compaction_hint;
mod attachment_input;
#[cfg(unix)]
pub use attachment_input::load_claimed_knowledge_image;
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
    pub search_cli_bin: Option<PathBuf>,
    pub search_endpoint: Option<String>,
    pub pyhost_bin: Option<PathBuf>,
    pub pyhost_worker: Option<PathBuf>,
    pub pyhost_python: Option<PathBuf>,
    pub allow_plugins: Vec<String>,
    pub worker_id: Option<String>,
    pub service_id: Option<String>,
    pub manager_pid: Option<u32>,
    pub manager_start: Option<u64>,
    pub manager_fd: Option<i32>,
    pub lease_fd: Option<i32>,
}

pub(super) fn now_unix_ms() -> u64 {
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

struct StorageAuthority {
    backend: StorageBackend,
    client: Arc<StorageV2Client>,
    owner_user_id: u64,
}

fn load_storage_config(path: &Path) -> Result<StorageAuthority, String> {
    let config = tofu_storage_client::read_connection_file(path)?;
    let owner_user_id = config.owner_id;
    let backend = config.backend;
    let client = Arc::new(
        StorageV2Client::new(config)
            .map_err(|err| format!("StorageV2Client init failed: {}", err.message))?,
    );
    Ok(StorageAuthority {
        backend,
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

pub(super) fn read_proc_start_ticks(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        proc_start_ticks(&stat)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
pub(super) fn proc_start_ticks(stat: &str) -> Option<u64> {
    let close_paren = stat.rfind(')')?;
    stat[close_paren + 1..].split_whitespace().nth(19)?.parse().ok()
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
    fingerprint_binary(File::open(exe).ok()?)
}

fn fingerprint_binary(mut file: impl Read) -> Option<RetainedSourceFingerprint> {
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 16384];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hex: String = hasher
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(RetainedSourceFingerprint {
        source_sha256: hex,
        source_files: 1,
    })
}

#[cfg(test)]
mod source_fingerprint_tests {
    use super::*;

    #[test]
    fn retained_source_fingerprint_hashes_every_byte() {
        let bytes = b"resident fingerprint evidence\n".repeat(1501);
        let fingerprint = fingerprint_binary(bytes.as_slice()).unwrap();
        assert_eq!(fingerprint.source_files, 1);
        assert_eq!(
            fingerprint.source_sha256,
            format!("{:x}", Sha256::digest(&bytes)),
        );
    }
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

/// The live Turn projection owner used by the resident engine. Exposed so a
/// composed host can bind the same projection to `StorageV2DurableStore`
/// instead of growing a second projection implementation.
pub struct LiveProjection {
    planner: bool,
    next_sequence: AtomicU64,
    next_revision: AtomicU64,
    state: Mutex<ProjectionAccumulator>,
}

struct ProjectionAccumulator {
    content: String,
    thinking: String,
    tool_rounds: Vec<Value>,
    file_changes: BTreeMap<String, Value>,
    file_task: Option<String>,
    file_undo_operation: Option<String>,
    file_undo_exclusive: bool,
    rolled_back: Vec<Value>,
    usage: TurnUsageTotals,
    projection_initialized: bool,
}

impl LiveProjection {
    pub fn new(
        base_revision: u64,
        next_sequence: u64,
        initial_content: String,
        initial_thinking: String,
        initial_tool_rounds: Vec<Value>,
    ) -> Self {
        let file_undo_exclusive = initial_tool_rounds.is_empty();
        Self {
            planner: false,
            next_sequence: AtomicU64::new(next_sequence.max(1)),
            next_revision: AtomicU64::new(base_revision),
            state: Mutex::new(ProjectionAccumulator {
                content: initial_content,
                thinking: initial_thinking,
                tool_rounds: initial_tool_rounds,
                file_changes: BTreeMap::new(),
                file_task: None,
                file_undo_operation: None,
                file_undo_exclusive,
                rolled_back: Vec::new(),
                usage: TurnUsageTotals::default(),
                projection_initialized: false,
            }),
        }
    }
}

impl LiveProjection {
    fn with_planner(mut self, planner: bool) -> Self {
        self.planner = planner;
        self
    }

    fn with_recovery_history(self, usage: TurnUsageTotals, rolled_back: Vec<Value>) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.usage = usage;
            state.rolled_back = rolled_back;
        }
        self
    }
}

impl StorageProjection for LiveProjection {
    fn prepare(
        &self,
        identity: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let event_type_str = event.get("type").and_then(Value::as_str);
        if terminal.is_none() && event_type_str == Some("delta") && guard.projection_initialized {
            let content_chunk = event.get("content").and_then(Value::as_str).unwrap_or("");
            let thinking_chunk = event.get("thinking").and_then(Value::as_str).unwrap_or("");
            let delta_bytes = content_chunk.len().saturating_add(thinking_chunk.len());
            if delta_bytes <= tofu_db::generated_tofudb_ir::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES {
                if !content_chunk.is_empty() {
                    guard.content.push_str(content_chunk);
                }
                if !thinking_chunk.is_empty() {
                    guard.thinking.push_str(thinking_chunk);
                }
                let mut ops = Vec::with_capacity(2);
                if !content_chunk.is_empty() {
                    ops.push(json!({
                        "op": "append_text",
                        "path": ["content"],
                        "value": content_chunk,
                    }));
                }
                if !thinking_chunk.is_empty() {
                    ops.push(json!({
                        "op": "append_text",
                        "path": ["thinking"],
                        "value": thinking_chunk,
                    }));
                }
                let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
                let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
                return Ok(PreparedTurnEvent {
                    projection: Map::new(),
                    patch_operations: Some(ops),
                    base_revision,
                    status: "running".to_owned(),
                    settlement: Map::new(),
                    error: Value::Null,
                    event_type: "projection_updated".to_owned(),
                    event_payload: json!({"updateKind": event["type"]})
                        .as_object()
                        .unwrap()
                        .clone(),
                    sequence: seq,
                    now_ms: now_unix_ms(),
                });
            }
        }
        match event_type_str {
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
            Some("stdin_request") => {
                let round = json!({
                    "roundNum": event["roundNum"],
                    "toolCallId": event["toolCallId"],
                    "toolName": "run_command",
                    "status": "awaiting_stdin",
                    "stdinId": event["stdinId"],
                    "stdinPrompt": event["prompt"],
                });
                if let Some(previous) = guard.tool_rounds.iter_mut().rev().find(|previous| {
                    previous["toolCallId"] == event["toolCallId"]
                        && previous["roundNum"] == event["roundNum"]
                        && previous["stdinId"].is_string()
                }) {
                    *previous = round;
                } else {
                    guard.tool_rounds.push(round);
                }
            }
            Some("stdin_resolved") => {
                if let Some(waiting) = guard.tool_rounds.iter_mut().find(|round| {
                    round["stdinId"] == event["stdinId"] && round["status"] == "awaiting_stdin"
                }) {
                    waiting["status"] = json!("running");
                }
            }
            Some("human_guidance_request") if event["guidanceId"].as_str().is_some_and(|id| id.starts_with("hg_")) => {
                guard.tool_rounds.push(json!({
                    "roundNum": event["roundNum"],
                    "toolCallId": event["toolCallId"],
                    "toolName": "ask_human",
                    "status": "awaiting_human",
                    "guidanceId": event["guidanceId"],
                    "guidanceType": event["responseType"],
                    "guidanceQuestion": event["question"],
                    "guidanceOptions": event["options"],
                }));
            }
            Some("tool_effect") => {
                let effect = &event["executionEffect"];
                let state = effect["state"].as_str().unwrap_or("");
                let reference = &effect["reconciliation"];
                let file_tool = event["toolName"].as_str()
                    .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement);
                let journaled = file_tool && reference["kind"] == "project_file_write";
                if effect["recovery"] != "read_only" {
                    let operation = effect["operationId"].as_str().filter(|id| !id.is_empty());
                    if !file_tool || operation.is_none()
                        || guard.file_undo_operation.as_deref().is_some_and(|known| Some(known) != operation)
                    {
                        guard.file_undo_exclusive = false;
                    } else if let Some(operation) = operation {
                        guard.file_undo_operation.get_or_insert_with(|| operation.to_owned());
                    }
                }
                if journaled && state == "entered" {
                    guard.tool_rounds.push(json!({
                        "roundNum":event["roundNum"],"toolCallId":event["toolCallId"],"toolName":event["toolName"],
                        "taskId":reference["taskId"],"attemptId":identity.attempt_id,
                        "executionEffect":effect,"status":"running",
                    }));
                }
                if journaled && state == "returned" && event["isError"] == false {
                    if let (Some(path), Some(task)) = (reference["path"].as_str(), reference["taskId"].as_str()) {
                        if guard.file_task.as_deref().is_none_or(|current| current == task) {
                            guard.file_task.get_or_insert_with(|| task.to_owned());
                            let creation = event["toolContent"].as_str().and_then(|result| {
                                tofu_project::modifications_cmd_core::settled_creation_status(reference, result)
                            });
                            if creation.is_some() {
                                guard.file_undo_exclusive = false;
                            }
                            if creation != Some(false) {
                                guard.file_changes.insert(path.to_owned(), json!({
                                    "changeId":reference["changeId"],"path":path,
                                    "rootPath":reference["basePath"],
                                    "action":if creation == Some(true) { "created" } else { "written" },
                                }));
                            }
                        }
                    }
                }
                if matches!(state, "returned" | "not_started" | "unknown") {
                    let finished = json!({
                        "toolCallId": event["toolCallId"],
                        "toolName": event["toolName"],
                        "executionEffect": event["executionEffect"],
                        "toolContent": event["toolContent"],
                        "status": if event["isError"] == true { "error" } else { "done" },
                    });
                    if let Some(prompt) = guard.tool_rounds.iter_mut().rev().find(|round| {
                        (journaled && round["executionEffect"]["operationId"] == effect["operationId"])
                            || (round["toolCallId"] == event["toolCallId"] && (
                            round["status"] == "awaiting_human"
                            || (round["stdinId"].is_string() && matches!(round["status"].as_str(), Some("awaiting_stdin" | "running")))
                        ))
                    }) {
                        prompt.as_object_mut().expect("guidance round is an object")
                            .extend(finished.as_object().expect("finished round is an object").clone());
                    } else {
                        guard.tool_rounds.push(finished);
                    }
                }
            }
            Some("round_usage") => {
                let round_num = event.get("roundNum").and_then(Value::as_u64).unwrap_or(1) as u32;
                let model = event.get("model").and_then(Value::as_str).unwrap_or("");
                let tag = event.get("tag").and_then(Value::as_str).unwrap_or("R1");
                if let Some(raw_usage) = event.get("usage") {
                    let _ = guard.usage.record_round(round_num, model, tag, raw_usage);
                }
            }
            _ => {}
        }
        let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
        let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
        let usage_json = guard.usage.to_projection_json();
        let mut projection = json!({
            "content": guard.content,
            "thinking": guard.thinking,
            "toolRounds": guard.tool_rounds,
            "usage": usage_json,
        })
        .as_object()
        .unwrap()
        .clone();
        if let Some(task) = &guard.file_task {
            // The Conversation Sync contract bounds projected file rows to 512.
            const MAX_PROJECTED_FILE_CHANGES: usize = 512;
            let count = guard.file_changes.len();
            projection.insert("fileChanges".into(), json!({
                "blockId":"file-changes","taskId":task,"count":count,"state":"applied","undoAvailable":false,
                "truncated":count > MAX_PROJECTED_FILE_CHANGES,
                "files":guard.file_changes.values().take(MAX_PROJECTED_FILE_CHANGES).collect::<Vec<_>>(),
            }));
        }
        if !guard.rolled_back.is_empty() {
            projection.insert("rolledBack".into(), json!(guard.rolled_back));
        }
        let mut attempt_error = Value::Null;
        let (status, event_type, settlement) = if let Some(summary) = terminal {
            let status = match summary.get("status").and_then(Value::as_str) {
                Some("aborted" | "interrupted") => "interrupted",
                Some("error") => "failed",
                _ => "completed",
            };
            if status == "completed" && guard.file_undo_exclusive && guard.file_changes.len() == 1
                && guard.file_changes.values().next().and_then(|file| file["changeId"].as_str())
                    == guard.file_undo_operation.as_deref()
            {
                if let Some(file_changes) = projection.get_mut("fileChanges") {
                    file_changes["undoAvailable"] = json!(true);
                }
            }
            let finish_reason = event
                .get("finishReason")
                .or_else(|| summary.get("finishReason"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut settlement_map = Map::new();
            settlement_map.insert("outcome".into(), Value::from(status));
            let user_stopped = summary["status"] == "aborted" && finish_reason == "aborted";
            if self.planner && status == "completed" && finish_reason == "stop" {
                if let Some(plan) = tofu_core_lib::turn_contracts::proposed_plan_document(
                    None, true, projection.get("content"),
                ) {
                    projection.insert("proposedPlan".into(), plan);
                }
            }
            settlement_map.insert("finishReason".into(), finish_reason);
            if summary["usageComplete"] == false {
                projection.insert("usageComplete".into(), Value::Bool(false));
                if guard.usage.rounds == 0 {
                    projection.remove("usage");
                } else {
                    settlement_map.insert("usage".into(), guard.usage.to_projection_json());
                }
            } else {
                settlement_map.insert("usage".into(), guard.usage.to_projection_json());
            }
            let error = &event["error"];
            if error["kind"] == "budget_exceeded" {
                if let Some(detail @ (attended_deadline::EXCEEDED
                    | super::session::attended_tool_budget::EXHAUSTED
                    | super::session::attended_tool_budget::UNAVAILABLE)) = error["detail"].as_str()
                {
                    settlement_map.insert("cause".into(), json!(detail));
                    attempt_error = json!({"code":"budget_exceeded","detail":detail});
                    settlement_map.insert("error".into(), attempt_error.clone());
                }
            }
            if status == "interrupted" {
                let (cause, evidence) = if user_stopped {
                    ("user_abort", "user_abort")
                } else {
                    ("server_restart", "system_recovery")
                };
                settlement_map.insert("cause".into(), json!(cause));
                settlement_map.insert("evidence".into(), json!(evidence));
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
        guard.projection_initialized = true;
        Ok(PreparedTurnEvent {
            projection,
            patch_operations: None,
            base_revision,
            status,
            settlement,
            error: attempt_error,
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

const CONVERSATION_WAKE_NAMESPACE: &str = "conversation_wake_v1";

/// Publishes best-effort owner-scoped conversation wake notifications into
/// `tofu-db` on milestone & terminal Turn events so SSE/push mirrors wake
/// promptly without ever blocking or failing Turn settlement.
struct ConversationWakeSink {
    client: Arc<StorageV2Client>,
    owner_user_id: u64,
    conversation_id: String,
    task_id: String,
    attempt_id: String,
    wake_seq: AtomicU64,
}

impl ConversationWakeSink {
    fn new(
        client: Arc<StorageV2Client>,
        owner_user_id: u64,
        conversation_id: impl Into<String>,
        task_id: impl Into<String>,
        attempt_id: impl Into<String>,
    ) -> Self {
        Self {
            client,
            owner_user_id,
            conversation_id: conversation_id.into(),
            task_id: task_id.into(),
            attempt_id: attempt_id.into(),
            wake_seq: AtomicU64::new(1),
        }
    }
}

impl EventSink for ConversationWakeSink {
    fn publish(&self, event: &Value) {
        let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        if !matches!(
            ev_type,
            "done"
                | "aborted"
                | "error"
                | "stdin_request"
                | "stdin_resolved"
                | "human_guidance_request"
                | "approval_required"
                | "compaction_done"
                | "tool_complete"
                | "round_usage"
        ) {
            return;
        }
        let seq = self.wake_seq.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms();
        let payload = json!({
            "namespace": CONVERSATION_WAKE_NAMESPACE,
            "key": self.conversation_id,
            "value": {
                "owner_user_id": self.owner_user_id,
                "conversation_id": self.conversation_id,
                "task_id": self.task_id,
                "attempt_id": self.attempt_id,
                "event_type": ev_type,
                "seq": event.get("seq").cloned().unwrap_or(Value::Null),
                "updated_at_ms": now_ms,
            },
        });
        let cmd_id = format!("conv-wake:{}:{seq}", self.attempt_id);
        let _ = self
            .client
            .command("record.put", payload.as_object(), Some(&cmd_id), None);
    }
}

/// Offloads oversized tool outputs directly to owner-scoped `subagent_artifact_v1`
/// records readable via `read_artifact`.
struct StorageArtifactOffloader {
    client: Arc<StorageV2Client>,
    owner_user_id: u64,
    conversation_id: String,
    task_id: String,
    attempt_id: String,
    seq: AtomicU64,
}

impl ArtifactOffloadPort for StorageArtifactOffloader {
    fn offload_tool_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Result<String, String> {
        let idx = self.seq.fetch_add(1, Ordering::Relaxed);
        let content_digest = format!("{:x}", Sha256::digest(content.as_bytes()));
        let identity = json!([self.task_id, tool_name, tool_call_id, idx, content_digest]);
        let artifact_key = format!("tool-{:x}", Sha256::digest(
            serde_json::to_vec(&identity).expect("native tool archive identity")
        ));
        let scoped = !self.conversation_id.is_empty();
        let mut payload = if scoped {
            let mut payload = tofu_contracts::tool_archive_records::request(
                self.owner_user_id, &self.conversation_id, &artifact_key,
            );
            payload.insert("expected_version".into(), 0.into());
            payload
        } else {
            Map::from_iter([
                ("namespace".into(), ARTIFACT_NAMESPACE.into()),
                ("key".into(), format!("global:{artifact_key}").into()),
            ])
        };
        payload.insert("value".into(), json!({
            "key": artifact_key,
            "owner_user_id": self.owner_user_id,
            "conversation_id": self.conversation_id,
            "tool_name": tool_name,
            "tool_call_id": tool_call_id,
            "task_id": self.task_id,
            "content_sha256": content_digest,
            "content": content,
            "tags": ["tool_offload", tool_name],
            "updated_at_ms": now_unix_ms(),
        }));
        let cmd_id = format!("artifact-offload:{}:{artifact_key}", self.attempt_id);
        let receipt = self.client
            .command("record.put", Some(&payload), Some(&cmd_id), None)
            .map_err(|err| err.message)?;
        if scoped && receipt["version"] != 1 {
            return Err("The tool archive write was not acknowledged".into());
        }
        Ok(artifact_key)
    }
}

/// Interactive human-approval gate backed by `PendingHumanGateRegistry` and
/// `ActiveTurnRegistry` (`command_control_v1` `guidance_answer`).
struct ResidentApprovalGate {
    require_tools: HashSet<String>,
    owner_user_id: u64,
    task_id: String,
    registry: Arc<ActiveTurnRegistry>,
    human_gates: Arc<PendingHumanGateRegistry>,
}

impl ApprovalGatePort for ResidentApprovalGate {
    fn requires_approval(&self, call: &ToolCall) -> bool {
        self.require_tools.contains("*") || self.require_tools.contains(&call.name)
    }

    fn await_approval(
        &self,
        guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision {
        let Some(waiter) = self
            .human_gates
            .open_gate(self.owner_user_id, guidance_id, cancel)
        else {
            return ApprovalDecision::Denied("human guidance ID is already pending".into());
        };
        self.registry.set_status(&self.task_id, "waiting_human");
        let answer = loop {
            if cancel.is_cancelled() {
                break None;
            }
            if let Some(direct) = self
                .registry
                .drain_guidance_answers(&self.task_id)
                .into_iter()
                .next()
            {
                break Some(direct);
            }
            if let Some(ans) = waiter.wait_timeout(Duration::from_millis(50)) {
                break Some(ans);
            }
        };
        self.registry.set_status(&self.task_id, "running");
        match answer {
            None => ApprovalDecision::Cancelled,
            Some(resp) => {
                let norm = resp.trim().to_ascii_lowercase();
                if matches!(
                    norm.as_str(),
                    "approve" | "approved" | "yes" | "y" | "allow" | "ok" | "true"
                ) {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Denied(format!(
                        "human denied approval for tool {:?}: {}",
                        call.name,
                        resp.trim()
                    ))
                }
            }
        }
    }
}

/// Bridges `StorageV2DurableStore` with live steers enqueued over
/// `command_control_v1` in [`ActiveTurnRegistry`].
struct ResidentDurableStore {
    inner: StorageV2DurableStore,
    registry: Arc<ActiveTurnRegistry>,
    task_id: String,
    live_steers: Mutex<Vec<Value>>,
    working_view: Option<working_view::WorkingView>,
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
            working_view: None,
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

    fn save_compaction_archive(&self, archive: &Value) -> Result<(), StoreError> {
        self.inner.save_compaction_archive(archive)
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        self.inner.record_events(events)
    }

    fn record_event_sequences(&self, events: &[Value]) -> Result<Option<Vec<u64>>, StoreError> {
        self.inner.record_event_sequences(events)
    }

    fn stage_completed_model_view(
        &self,
        turn_id: &str,
        model: &str,
        content: &str,
        messages: &[Message],
        compacted: bool,
        applied_scheduled_request: Option<&str>,
    ) {
        if let Some(candidate) = self.working_view.as_ref()
            .and_then(|view| view.candidate(messages, model, compacted, applied_scheduled_request, turn_id, content))
        {
            self.inner.stage_model_continuation(candidate);
        }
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

    fn read_router_report_steer(
        &self,
        witness: &tofu_contracts::router_report_notice::SteerWitness,
        command: &str,
        preview: &str,
    ) -> Result<Option<String>, StoreError> {
        self.inner.read_router_report_steer(witness, command, preview)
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

type ResidentStreamingProvider = ResilientStreamingProvider<Arc<HttpStreamingTransport>>;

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
        Self::start_with_shutdown(client, task_id, claim, cancel, None)
    }

    fn start_with_shutdown(
        client: Arc<StorageV2Client>,
        task_id: String,
        claim: WorkerClaim,
        cancel: CancelToken,
        shutdown: Option<Arc<AtomicBool>>,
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
                if shutdown.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    cancel.cancel("server_shutdown");
                    break;
                }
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
                        if worker_cancellation_requested(&reply["job"]) {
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
    research_harvest_available: bool,
    native_swarm: bool,
    automation_execution: bool,
    coordinator_report_available: bool,
    trading_replay: Option<trading_replay::Runner>,
    coordinator_board_available: bool,
    coordinator_deadline_available: bool,
    coordinator_report_files_available: bool,
    device_wait_available: bool,
    device_wait_selector_available: bool,
    worker_id: String,
    registry: Arc<ActiveTurnRegistry>,
    swarms: Arc<super::resident::SwarmSessionRegistry>,
    human_gates: Arc<PendingHumanGateRegistry>,
    transport: Arc<HttpStreamingTransport>,
    circuit_breaker: Arc<ProviderCircuitBreaker>,
    oauth_manager: Arc<OAuthTokenManager>,
    redactor: Arc<dyn SettlementRedactor>,
    mcp_client: Option<Arc<McpHostClient>>,
    web_config: WebToolConfig,
    search_cli: Option<Arc<SearchCliClient>>,
    domain_cli: Arc<DomainCliPool>,
    pyhost: Option<Arc<PyHostClient>>,
    browser: Arc<tofu_browser::bridge::BrowserBridge>,
    scratch: Option<ScratchBinding>,
    #[cfg(target_os = "linux")]
    skill_transfer_scratch: std::sync::OnceLock<Result<ScratchRoot, String>>,
    compaction_pool: std::sync::OnceLock<Arc<ResidentCompactionWorker>>,
    shutdown: Arc<AtomicBool>,
}

impl ServeContext {
    fn shared_compaction_pool(&self) -> &Arc<ResidentCompactionWorker> {
        self.compaction_pool.get_or_init(|| {
            ResidentCompactionWorker::new_shared(Arc::new(ClientCompactionStorage::new(
                Arc::clone(&self.client),
            )))
        })
    }

    fn build_compaction_summarizer(
        &self,
        attempt_config: &Map<String, Value>,
        provider: &ResidentStreamingProvider,
        model: &str,
        trace_id: &str,
    ) -> Option<Arc<dyn CompactionSummarizer>> {
        let tenant = self
            .client
            .tenant_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        let config_dir = if self.data_root.join("config").is_dir() {
            self.data_root.join("config")
        } else {
            self.data_root.clone()
        };
        let resolver =
            StorageProviderResolver::for_storage_client(Arc::clone(&self.client), config_dir)
                .with_oauth_manager(Arc::clone(&self.oauth_manager));
        let explicit_model = attempt_config
            .get("compactionModel")
            .or_else(|| attempt_config.get("compaction_model"))
            .or_else(|| attempt_config.get("summaryModel"))
            .or_else(|| attempt_config.get("summary_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resolved_cheap = if let Some(explicit) = explicit_model {
            let lookup = RouteLookup {
                tenant_id: tenant.clone(),
                ..RouteLookup::for_model(self.owner_user_id, explicit)
            };
            resolver
                .resolve_all(&lookup)
                .ok()
                .filter(|routes| !routes.is_empty())
                .map(|routes| (explicit.to_owned(), routes))
        } else {
            resolver
                .resolve_cheap_compaction_routes(self.owner_user_id, &tenant)
                .ok()
                .flatten()
        };
        let (summary_model, targets) = if let Some((cheap_model, routes)) = resolved_cheap {
            let targets = routes
                .into_iter()
                .map(|route| {
                    let cap = route.max_output_tokens.unwrap_or(2048).min(2048);
                    WireEndpointTarget::from_resolved(route, cap)
                })
                .collect::<Vec<_>>();
            (cheap_model, targets)
        } else {
            let fallback_targets: Vec<WireEndpointTarget> = provider
                .routes
                .get(model)?
                .iter()
                .map(|target| {
                    let mut cloned = target.clone();
                    cloned.max_tokens = cloned.max_tokens.min(2048);
                    cloned
                })
                .collect();
            if fallback_targets.is_empty() {
                return None;
            }
            (model.to_owned(), fallback_targets)
        };
        let summary_provider = Arc::new(ResilientStreamingProvider {
            routes: HashMap::from([(summary_model.clone(), targets)]),
            transport: Arc::clone(&self.transport),
            retry: RetryBackoffConfig {
                max_retries_per_endpoint: 0,
                max_total_attempts: 1,
                ..RetryBackoffConfig::default()
            },
            temperature: None,
            tools: None,
            // Background L2/L3 JSON sealing never enables reasoning/thinking.
            reasoning: None,
            lineage: provider.lineage.clone(),
            working_dir: provider.working_dir.clone(),
            trace_id: format!("{trace_id}-ledger-compaction"),
            sleep_fn: None,
            circuit_breaker: Some(Arc::clone(&self.circuit_breaker)),
        });
        let owner = self.owner_user_id;
        let summarizer = ProviderCompactionSummarizer::new(summary_provider, summary_model)
            .with_usage_hook(Arc::new(move |used_model, usage| {
                let prompt = usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                let completion = usage
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                eprintln!(
                    "tofu-engine serve: ledger compaction usage owner={owner} model={used_model} prompt_tokens={prompt} completion_tokens={completion}"
                );
            }));
        Some(Arc::new(summarizer))
    }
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

fn load_adopted_checkpoint(
    client: &StorageV2Client,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    config: &Map<String, Value>,
) -> Result<AdoptedRecoveryView, (String, String)> {
    let source_id = config
        .get("_resumeSource")
        .and_then(|source| source["attemptId"].as_str())
        .unwrap_or_default();
    let archive_id = locate_source_checkpoint_archive(
        client,
        identity.owner_user_id,
        &identity.conversation_id,
        &identity.turn_id,
        source_id,
        config,
    )
    .ok_or_else(|| {
        (
            "checkpoint_not_found".to_owned(),
            "The source Attempt has no completed checkpoint".to_owned(),
        )
    })?;
    verify_and_adopt_checkpoint(
        client,
        &AdoptRecoveryRequest {
            owner_user_id: identity.owner_user_id,
            conversation_id: identity.conversation_id.clone(),
            turn_id: identity.turn_id.clone(),
            successor_attempt_id: identity.attempt_id.clone(),
            successor_task_id: identity.task_id.clone(),
            claim: claim.clone(),
            archive_id,
            expectations: CheckpointPolicyExpectations {
                forbid_uncertain_effects: true,
                ..Default::default()
            },
            now_ms: now_unix_ms(),
        },
    )
    .map_err(|err| (err.code.as_str().to_owned(), err.detail))
}

fn is_attended_checkpoint_recovery(attempt: &Value, config: &Map<String, Value>) -> bool {
    let marker = match attempt["operation"].as_str() {
        Some("continue") => "_attendedCheckpointContinue",
        Some("checkpoint_resume") => "_attendedCheckpointRewind",
        Some("answer_guidance") => "_attendedLateGuidance",
        _ => return false,
    };
    config.get(marker) == Some(&Value::Bool(true))
}

/// Match every durable model entry to an explicit, paid result receipt. A
/// crash between entry and receipt stands down even with an older checkpoint.
fn attended_checkpoint_usage(events: &[Value]) -> Option<TurnUsageTotals> {
    let mut usage = TurnUsageTotals::default();
    let mut pending = None;
    for row in events {
        let event = row.get("event").unwrap_or(row);
        match event["type"].as_str() {
            Some("round_start") => {
                let round = u32::try_from(event["roundNum"].as_u64()?).ok()?;
                if round != usage.rounds.checked_add(1)? || pending.replace(round).is_some() {
                    return None;
                }
            }
            Some("round_usage") => {
                let round = pending.take()?;
                if event["roundNum"] != round || event["tag"] != format!("R{round}") {
                    return None;
                }
                let model = event["model"].as_str().filter(|name| !name.is_empty())?;
                let counts = super::cost::extract_usage_counts(&event["usage"]);
                if counts.input_tokens == 0
                    && counts.output_tokens == 0
                    && counts.cache_read_tokens == 0
                {
                    return None;
                }
                let paid = event["usage"]["estimated_cost_usd"]
                    .as_f64()
                    .filter(|amount| amount.is_finite() && *amount >= 0.0)?;
                let cumulative = usage.estimated_cost_usd + paid;
                usage.record_round(round, model, event["tag"].as_str()?, &event["usage"]);
                usage.estimated_cost_usd = cumulative;
            }
            Some("model_fallback" | "retry_reset" | "delta_reset") => return None,
            _ => {}
        }
    }
    (pending.is_none() && usage.rounds > 0).then_some(usage)
}

fn attended_recovery_usage(checkpoint: &AdoptedRecoveryView) -> Option<TurnUsageTotals> {
    let Some(guidance) = &checkpoint.guidance else {
        return attended_checkpoint_usage(&checkpoint.source_events);
    };
    let event = &guidance.paid_usage;
    let mut usage = TurnUsageTotals::default();
    usage.record_round(1, event["model"].as_str()?, "R1", &event["usage"]);
    usage.estimated_cost_usd = event["usage"]["estimated_cost_usd"].as_f64()?;
    Some(usage)
}

fn load_owned_reference(
    client: &StorageV2Client,
    owner: u64,
    id: &str,
) -> Result<Option<tofu_business_domains::conv_ref::reference::ConversationReference>, String> {
    use tofu_business_domains::conv_ref::reference::{read_reference, ReadError};
    match read_reference(id, false, |window, before| {
        let mut payload = json!({
            "user_id":owner,"conv_id":id,"derive_messages":true,"message_window":window,
        });
        if let Some(before) = before {
            payload["before_sequence"] = json!(before);
        }
        client.query("conversation.get", payload.as_object(), None, None)
    }) {
        Ok(reference) => Ok(reference),
        Err(ReadError::Storage(error)) if matches!(error.code.as_str(), "database_not_found" | "database_forbidden") => Ok(None),
        Err(_) => Err("Could not read a consistent owned conversation reference".into()),
    }
}

fn load_owned_document(
    client: &StorageV2Client,
    owner_user_id: u64,
    id: &str,
    digest: &str,
) -> Result<Option<String>, String> {
    use tofu_contracts::document_attachments::document_projection;

    let invalid = || "Could not read a consistent owned document attachment".to_owned();
    let mut offset = 0;
    let mut revision = None;
    let mut text = String::new();
    loop {
        // A single page row stays within the existing knowledge response
        // limit even for the largest validated chunk.
        let payload = json!({"user_id":owner_user_id,"document_id":id,"offset":offset,"limit":1});
        let page = client.query("knowledge.document.content", payload.as_object(), None, None)
            .map_err(|_| invalid())?;
        let document = &page["document"];
        if document["scope"] == "draft" || document["sha256"] != digest
            || document_projection(id, document).is_none()
        {
            return Ok(None);
        }
        let total = document["chunk_count"].as_u64().ok_or_else(invalid)?;
        let updated = document["updated_at"].as_f64().ok_or_else(invalid)?;
        let proof = (updated, total);
        if *revision.get_or_insert(proof) != proof {
            return Err(invalid());
        }
        let chunk = &page["chunks"][0];
        if chunk["ordinal"].as_u64() != Some(offset) || offset >= total {
            return Err(invalid());
        }
        if offset == 0 {
            let name = document["name"].as_str().ok_or_else(invalid)?;
            text = format!("Attached document: {name:?}\n");
        }
        text.push_str("\n");
        text.push_str(chunk["content"].as_str().ok_or_else(invalid)?);
        offset += 1;
        if offset == total {
            return Ok(Some(text));
        }
    }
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
    let mut prefetched: HashMap<String, Value> = HashMap::new();
    if turn.get("laneId").and_then(Value::as_str) == Some("main") {
        if let Some(target_turn_id) = turn.get("turnId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let mut after_turn_id: Option<String> = None;
            let mut visited_pages = HashSet::new();
            loop {
                let mut payload = json!({
                    "user_id": owner_user_id,
                    "conversation_id": conversation_id,
                    "turn_id": target_turn_id,
                    "replay": false,
                });
                if let Some(cursor_id) = &after_turn_id {
                    payload["after_turn_id"] = json!(cursor_id);
                }
                let Ok(context) = client.query("turn.context.read", payload.as_object(), None, None) else {
                    prefetched.clear();
                    break;
                };
                if context.get("supported") != Some(&Value::Bool(true)) {
                    prefetched.clear();
                    break;
                }
                if let Some(rows) = context.get("turns").and_then(Value::as_array) {
                    for row in rows {
                        // Paged turns arrive as {"pagedTurn": head} and must fall back
                        // to full turn.get so attachments/content are never truncated.
                        if row.get("pagedTurn").is_some() {
                            continue;
                        }
                        if let Some(id) = row.get("turnId").and_then(Value::as_str) {
                            prefetched.insert(id.to_owned(), row.clone());
                        }
                    }
                }
                match context.get("nextTurnId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    Some(next) if visited_pages.insert(next.to_owned()) => {
                        after_turn_id = Some(next.to_owned());
                    }
                    _ => break,
                }
            }
        }
    }
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut references = HashMap::new();
    let mut documents = HashMap::new();
    let load_references = config.get("_loadOwnedConversationReferences") == Some(&Value::Bool(true));
    let mut cursor = turn
        .get("parentTurnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let submitted_parent = cursor.clone();
    let mut steps = 0usize;
    while let Some(parent_id) = cursor {
        if steps >= MAX_HISTORY_CHAIN_STEPS
            || chain.len() >= MAX_HISTORY_CHAIN_STEPS
            || !visited.insert(parent_id.clone())
        {
            break;
        }
        steps += 1;
        let parent = match prefetched.remove(&parent_id) {
            Some(row) => row,
            None => read_turn_record(client, owner_user_id, conversation_id, &parent_id)
                .map_err(|err| format!("failed reading parent turn {parent_id}: {}", err.message))?,
        };
        cursor = parent
            .get("parentTurnId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if tofu_contracts::coordinator_report::is_report_turn(&parent) {
            continue;
        }
        let actor = parent.get("actor").and_then(Value::as_str).unwrap_or("");
        let projection = parent["projection"].as_object();
        let content = projection.and_then(|p| p.get("content")).and_then(Value::as_str).unwrap_or("");
        let mut formatted = content.to_owned();
        if actor == "human" && parent["kind"] == "plan_execution" {
            let handoff = &parent["projection"]["planExecution"];
            formatted = tofu_core_lib::turn_contracts::plan_execution_model_prompt(handoff)
                .map_err(|error| error.to_string())?;
            if submitted_parent.as_deref() == Some(parent_id.as_str()) && handoff["contextMode"] == "fresh" {
                cursor = None;
            }
        }
        let mut images = Vec::new();
        let mut videos = Vec::new();
        if let Some(projection) = projection.filter(|_| actor == "human") {
            use tofu_tasks_handlers::conv_message_builder::{
                format_conversation_references, format_reply_quotes,
            };
            if !content.is_empty() {
                formatted = format_reply_quotes(projection, content);
            }
            let ids = projection.get("convRefs").and_then(Value::as_array).filter(|ids| !ids.is_empty());
            if ids.is_some() && !load_references && submitted_parent.as_deref() == Some(parent_id.as_str()) {
                return Err("Conversation reference scope is unavailable for the submitted Turn".into());
            }
            if let Some(ids) = ids.filter(|_| load_references) {
                let mut selected = Vec::with_capacity(ids.len());
                for entry in ids {
                    let id = entry["id"].as_str().filter(|id| !id.is_empty() && *id != conversation_id)
                        .ok_or("Invalid owned conversation reference")?;
                    use std::collections::hash_map::Entry;
                    let reference = match references.entry(id.to_owned()) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(
                            load_owned_reference(client, owner_user_id, id)?),
                    };
                    match reference {
                        Some(reference) => selected.push(json!({
                            "id":id, "title":reference.title, "text":reference.text,
                        })),
                        None if submitted_parent.as_deref() == Some(parent_id.as_str()) => {
                            return Err("A submitted conversation reference is no longer available".into());
                        }
                        None => selected.push(json!({
                            "id":id, "title":entry["title"], "text":"The referenced conversation is no longer available.",
                        })),
                    }
                }
                formatted = format_conversation_references(&selected, &formatted);
            }
            if let Some(attachments) = projection.get("attachments").and_then(Value::as_array) {
                use std::collections::hash_map::Entry;
                use tofu_contracts::document_attachments::retained_document_digest;
                for entry in attachments.iter().filter(|entry| entry["kind"] == "document") {
                    let Some(digest) = retained_document_digest(entry) else {
                        continue;
                    };
                    let id = entry["attachmentId"].as_str().ok_or("Invalid document attachment")?;
                    let document = match documents.entry((id.to_owned(), digest.to_owned())) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(
                            load_owned_document(client, owner_user_id, id, digest)?),
                    };
                    if !formatted.is_empty() {
                        formatted.push_str("\n\n");
                    }
                    match document {
                        Some(text) => formatted.push_str(text),
                        None if submitted_parent.as_deref() == Some(parent_id.as_str()) => {
                            return Err("A submitted document attachment is no longer available".into());
                        }
                        None => formatted.push_str("A previously attached document is no longer available."),
                    }
                }
            }
            if let Some(entries) = projection.get("images").and_then(Value::as_array) {
                use tofu_contracts::image_attachments::ImageReference;
                for entry in entries.iter().filter(|entry| {
                    entry["kind"] == "image" && entry.get("attachmentId").is_some()
                }) {
                    let reference = ImageReference::from_projection(entry)
                        .ok_or("Invalid retained image attachment")?;
                    images.push(MessageImage::Reference(reference));
                }
            }
            if let Some(entries) = projection.get("videos").and_then(Value::as_array) {
                use tofu_contracts::video_attachments::VideoReference;
                for entry in entries.iter().filter(|entry| entry.get("videoDigest").is_some()) {
                    let reference = VideoReference::from_projection(entry)
                        .ok_or("Invalid retained video attachment")?;
                    videos.push(MessageVideo::Reference(reference));
                }
            }
        }
        if !formatted.is_empty() || !images.is_empty() || !videos.is_empty() {
            let role = if matches!(actor, "assistant" | "planner") { Role::Assistant } else { Role::User };
            let mut message = Message::text(role, formatted);
            message.images = images;
            message.videos = videos;
            chain.push(message);
        }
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
    build_provider_with_context_window(ctx, attempt_config, model, fallback_model, conversation_id, attempt_id)
        .map(|(provider, _)| provider)
}

#[derive(Default)]
struct ResidentRouteContext {
    window: Option<u64>,
    scheduled_quote: Option<scheduled_compaction::Quote>,
}

fn build_provider_with_context_window(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    model: &str,
    fallback_model: Option<&str>,
    conversation_id: &str,
    attempt_id: &str,
) -> Result<(ResidentStreamingProvider, ResidentRouteContext), String> {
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

    let mut routes: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
    let mut context = ResidentRouteContext::default();
    let known_window = |routes: &[super::provider_routing::ResolvedProviderRoute]| {
        routes.iter().try_fold(u64::MAX, |smallest, route| {
            route.context_window.filter(|window| *window > 0).map(|window| smallest.min(window))
        })
    };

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
        let vendor = attempt_config
            .get("vendor")
            .or_else(|| attempt_config.get("providerVendor"))
            .and_then(Value::as_str)
            .map(|v| ProviderVendor::detect(v, protocol_name, &base_url))
            .unwrap_or_else(|| ProviderVendor::detect("", protocol_name, &base_url));
        let default_headers: Vec<(String, String)> = vendor
            .default_headers()
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let make_target = |m: &str| WireEndpointTarget {
            wire_model_id: m.to_owned(),
            base_url: base_url.clone(),
            api_key: api_key.clone(),
            protocol,
            extra_headers: default_headers.clone(),
            inference_profile: None,
            max_tokens: default_max_tokens,
        };
        routes.insert(model.to_owned(), vec![make_target(model)]);
        if let Some(fb) = fallback_model.filter(|s| !s.is_empty() && *s != model) {
            routes.insert(fb.to_owned(), vec![make_target(fb)]);
        }
    } else {
        // Production storage-backed resolution from owner's `tofu.model-routing/v2`,
        // supporting per-owner Fernet API keys, auto-refreshed OAuth tokens,
        // vendor adaptations, and retaining ALL ranked authorized endpoints for
        // circuit-breaker & transient 429/5xx failover.
        let config_dir = if ctx.data_root.join("config").is_dir() {
            ctx.data_root.join("config")
        } else {
            ctx.data_root.clone()
        };
        let resolver =
            StorageProviderResolver::for_storage_client(Arc::clone(&ctx.client), config_dir)
                .with_oauth_manager(Arc::clone(&ctx.oauth_manager));
        let primary_lookup = build_lookup_from_config(ctx.owner_user_id, attempt_config, model);
        let resolved_list = resolver
            .resolve_all(&primary_lookup)
            .map_err(|err| format!("storage provider route failed for {model:?}: {err}"))?;
        context.window = known_window(&resolved_list);
        let config_max = attempt_config
            .get("maxTokens")
            .or_else(|| attempt_config.get("max_tokens"))
            .and_then(Value::as_u64)
            .filter(|&n| n > 0);
        if let [route] = resolved_list.as_slice() {
            if fallback_model.is_none_or(|fallback| fallback.is_empty() || fallback == model) {
                let output = config_max.or(route.max_output_tokens).unwrap_or(default_max_tokens);
                context.scheduled_quote = route.local_zero_price_context(output).and_then(|window| {
                    let mut budget = ContextBudgetConfig::new(conversation_id, window, output);
                    budget.tool_schema_tokens = estimate_tool_schemas_tokens(tools.as_deref());
                    let ceiling = super::compaction::AdmissionBudget::resolve(window, output).hard_ceiling;
                    (budget.tool_schema_tokens < ceiling).then(|| scheduled_compaction::Quote {
                        budget,
                        revision: route.revision,
                        tenant: primary_lookup.tenant_id.clone(),
                    })
                });
            }
        }
        let primary_targets: Vec<WireEndpointTarget> = resolved_list
            .into_iter()
            .map(|resolved| {
                let mut target = WireEndpointTarget::from_resolved(resolved, default_max_tokens);
                if let Some(max_t) = config_max {
                    target.max_tokens = max_t;
                }
                target
            })
            .collect();
        routes.insert(model.to_owned(), primary_targets);
        if let Some(fb) = fallback_model.filter(|s| !s.is_empty() && *s != model) {
            let fb_lookup = RouteLookup::for_model(ctx.owner_user_id, fb);
            if let Ok(fb_list) = resolver.resolve_all(&fb_lookup) {
                if !fb_list.is_empty() {
                    context.window = context.window.zip(known_window(&fb_list)).map(|(a, b)| a.min(b));
                }
                let fb_targets: Vec<WireEndpointTarget> = fb_list
                    .into_iter()
                    .map(|fb_resolved| {
                        WireEndpointTarget::from_resolved(fb_resolved, default_max_tokens)
                    })
                    .collect();
                if !fb_targets.is_empty() {
                    routes.insert(fb.to_owned(), fb_targets);
                }
            }
        }
    }

    Ok((ResilientStreamingProvider {
        routes,
        transport: Arc::clone(&ctx.transport),
        retry: RetryBackoffConfig::default(),
        temperature,
        tools,
        reasoning,
        lineage: conversation_id.to_owned(),
        working_dir: ctx.data_root.to_string_lossy().into_owned(),
        trace_id: format!("resident-{attempt_id}"),
        sleep_fn: None,
        circuit_breaker: Some(Arc::clone(&ctx.circuit_breaker)),
    }, context))
}

fn finish_worker_job(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    status: &str,
    error: Value,
) -> Option<Value> {
    let cmd_id = format!("complete:{task_id}:{}", claim.fencing_token);
    match complete_worker_job(
        client,
        task_id,
        claim,
        status,
        task_id,
        error,
        now_unix_ms(),
        &cmd_id,
    ) {
        Ok(mut receipt) if receipt["ok"] == true && receipt["job"].is_object() => {
            Some(receipt["job"].take())
        }
        Ok(_) => {
            eprintln!("tofu-engine serve: worker_job.complete({task_id}) was not acknowledged");
            None
        }
        Err(err) => {
            eprintln!(
                "tofu-engine serve: worker_job.complete({task_id}) failed: {}: {}",
                err.code, err.message
            );
            None
        }
    }
}

fn pending_interruption_error(cause: &str) -> Value {
    if matches!(cause, PROJECT_DISPATCH_RUNTIME_UNAVAILABLE | "external_runtime_admission_required") {
        json!({"code": cause})
    } else {
        json!({})
    }
}

/// A job refused before engine entry still owes the browser a
/// terminal Turn. Publish it under the worker fence before closing the job.
fn settle_pending_interruption(
    ctx: &ServeContext,
    claim: &WorkerClaim,
    identity: &StorageIdentity,
    cause: &str,
) {
    let command_prefix = if cause == "user_abort" {
        "stop-pending"
    } else {
        "project-dispatch-fence"
    };
    let result = (|| {
        let turn = read_turn_record(
            &ctx.client,
            identity.owner_user_id,
            &identity.conversation_id,
            &identity.turn_id,
        )?;
        let (Some(base_revision), Some(projection)) = (
            turn["projectionRevision"].as_u64(),
            turn["projection"].as_object(),
        ) else {
            return Ok(false);
        };
        if turn["currentAttemptId"] != identity.attempt_id || turn["status"] != "pending" {
            return Ok(false);
        }
        let response = retire_attempt_interrupted(
            &ctx.client,
            identity,
            base_revision,
            projection.clone(),
            1,
            cause,
            now_unix_ms(),
            Some(claim),
            &format!(
                "{command_prefix}:{}:{}",
                identity.attempt_id, claim.fencing_token
            ),
        )?;
        Ok::<_, StoreError>(response["applied"] == true)
    })();
    match result {
        Ok(true) => {
            finish_worker_job(
                &ctx.client,
                &identity.task_id,
                claim,
                "cancelled",
                pending_interruption_error(cause),
            );
        }
        other => eprintln!(
            "tofu-engine serve: pending interruption of {} did not settle: {other:?}",
            identity.attempt_id
        ),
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
    let project_dispatch = config_map.contains_key(PROJECT_DISPATCH_ADMISSION_KEY);
    let external_runtime = antigravity::selected(&attempt["config"]);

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

    // Closing the source job serializes with Stop. The receipt reflects any
    // cancellation committed even after the source's retirement probe.
    let retirement_code = if project_dispatch {
        PROJECT_DISPATCH_RUNTIME_UNAVAILABLE
    } else {
        "server_restart_retired"
    };
    let Some(closed) = finish_worker_job(
        &ctx.client,
        task_id,
        claim,
        "cancelled",
        json!({"code": retirement_code, "sourceAttemptId": attempt_id}),
    ) else {
        return;
    };

    // Project authorization names the original physical Attempt. Only the
    // project continuation owner can admit a successor under that grant.
    // A second recovery of an explicit checkpoint Continue would need the
    // paid lineage of more than one source Attempt. A bounded execution also
    // needs its original usage and deadline; retain the interrupted head.
    if project_dispatch
        || external_runtime
        || attended_limits::from_saved_config(&Value::Object(config_map.clone()), ctx.owner_user_id).is_some()
        || is_attended_checkpoint_recovery(attempt, &config_map)
        || worker_cancellation_requested(&closed)
        || ctx.shutdown.load(Ordering::SeqCst)
    {
        return;
    }

    // The settled owner may have selected a required human answer. A resident
    // takeover cannot synthesize the owner action or reissue its model call.
    if !read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id)
        .is_ok_and(|turn| turn["settlement"]["resumeOptions"].as_array().is_some_and(|options| {
            options.iter().any(|option| option["operation"] == "continue")
        }))
    {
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
    if job["taskKind"] == tofu_storage_client::trading_replay_job::kind() {
        trading_replay::execute(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND {
        swarm_native::execute(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == automation::CLOCK_KIND {
        automation::execute_clock(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == automation::EVENT_KIND {
        automation::execute_event(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == automation::RUN_KIND {
        automation::execute_run(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == tofu_contracts::integration_execution::JOB_KIND {
        integration::execute(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == tofu_contracts::assignment_publication::JOB_KIND {
        assignment_delivery::execute(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == tofu_contracts::coordinator_deadline::JOB_KIND {
        let delivery = tofu_contracts::coordinator_deadline::Delivery {
            user_id: ctx.owner_user_id,
            task_id: task_id.to_owned(),
            worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
                worker_id: claim.worker_id.clone(), fencing_token: claim.fencing_token,
            },
        };
        let payload = json!({
            "user_id":ctx.owner_user_id, "key":task_id,
            "namespace":tofu_contracts::coordinator_board::namespace(),
            (tofu_contracts::coordinator_deadline::DELIVERY):delivery,
        });
        let command = format!("{task_id}:deadline:{}", claim.fencing_token);
        if let Err(error) = ctx.client.command("record.put", payload.as_object(), Some(&command), None) {
            eprintln!("tofu-engine serve: Coordinator deadline delivery failed: {}", error.code);
        }
        return;
    }
    if job["taskKind"] == tofu_contracts::router_report_notice::JOB_KIND {
        let quiet_until_ms = match tofu_channels_router::router::owner_ops::report_quiet_end_ms(now_unix_ms()) {
            Ok(value) => value,
            Err(_) => {
                eprintln!("tofu-engine serve: could not establish local Router quiet hours");
                return;
            }
        };
        let delivery = tofu_contracts::router_report_notice::Delivery {
            user_id: ctx.owner_user_id,
            task_id: task_id.to_owned(),
            worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
                worker_id: claim.worker_id.clone(),
                fencing_token: claim.fencing_token,
            },
            quiet_until_ms,
        };
        let payload = serde_json::to_value(&delivery).expect("serialize Router report delivery");
        let command_id = format!("{task_id}:delivery:{}", claim.fencing_token);
        if let Err(error) = ctx.client.command(
            tofu_contracts::router_report_notice::DELIVER_OPERATION, payload.as_object(), Some(&command_id), None,
        ) {
            eprintln!("tofu-engine serve: Router report delivery failed: {}", error.code);
        }
        return;
    }
    if job["taskKind"].as_str().is_some_and(orchestration_text_role::handles_job)
    {
        orchestration_text_role::execute(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == tofu_contracts::research_discovery_birth::HARVEST_JOB {
        research_harvest::execute(ctx, &job, task_id, &claim);
        return;
    }
    if matches!(
        job["taskKind"].as_str(),
        Some(tofu_contracts::research_survey_map::JOB_KIND | tofu_contracts::research_survey_map::MAP_BATCH_JOB | tofu_contracts::research_survey_map::REDUCE_JOB | tofu_contracts::research_survey_map::REDUCE_GROUP_JOB | tofu_contracts::research_survey_map::SYNTHESIS_JOB | tofu_contracts::research_survey_map::MULTI_SYNTHESIS_JOB)
    ) {
        research_survey_map::execute(ctx, &job, task_id, &claim);
        return;
    }
    if job["taskKind"] == tofu_contracts::research_review_dispatch::JOB_KIND {
        research_review::execute(ctx, &job, task_id, &claim);
        return;
    }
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
    let planner_job = job["taskKind"] == PLANNER_JOB_KIND;
    let job_contract = if planner_job { PLANNER_JOB_CONTRACT } else { CONVERSATION_JOB_CONTRACT };
    if payload.get("contract").and_then(Value::as_str) != Some(job_contract) {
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
    let staged_file_grant = attempt["config"][tofu_contracts::project_file_grant::MARKER].is_string();
    match status {
        "completed" | "truncated" => {
            if staged_file_grant && status == "completed" {
                let identity = StorageIdentity {
                    owner_user_id: ctx.owner_user_id, conversation_id: conversation_id.to_owned(),
                    task_id: task_id.to_owned(), turn_id: turn_id.to_owned(), attempt_id: attempt_id.to_owned(),
                };
                if let Err(error) = project_file_worker::FileWorker::bind(ctx, &identity, &claim, &attempt["config"])
                    .and_then(|worker| worker.checkpoint())
                {
                    eprintln!("tofu-engine serve: could not recover project file checkpoint {task_id}: {error}");
                    integration::defer_claimed_effect(ctx, &job, &claim);
                    return;
                }
            }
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

    let settle_pending = |cause| {
        let identity = StorageIdentity {
            owner_user_id: ctx.owner_user_id,
            conversation_id: conversation_id.to_owned(),
            task_id: task_id.to_owned(),
            turn_id: turn_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
        };
        settle_pending_interruption(ctx, &claim, &identity, cause);
    };
    if worker_cancellation_requested(&job) {
        settle_pending("user_abort");
        return;
    }
    let external_runtime = antigravity::selected(&attempt["config"]);
    if external_runtime {
        let identity = StorageIdentity {
            owner_user_id: ctx.owner_user_id,
            conversation_id: conversation_id.to_owned(),
            task_id: task_id.to_owned(),
            turn_id: turn_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
        };
        if !antigravity::admitted(ctx, &identity, &attempt["config"], &job["payload"]["principal"]) {
            settle_pending("external_runtime_admission_required");
            return;
        }
    }

    let deadline_notice = tofu_contracts::coordinator_deadline::is_resident_notice(
        &job["payload"]["principal"], ctx.owner_user_id,
    );
    let staged_consultation = attempt["config"][project_consultation::MARKER].is_string();
    let staged_automation_agent =
        attempt["config"][tofu_contracts::automation_agent::ATTEMPT_FIELD].is_object();
    let automation_budget = if staged_automation_agent {
        match serde_json::from_value::<tofu_contracts::automation_agent::AgentBudget>(
            attempt["config"][tofu_contracts::automation_agent::BUDGET_FIELD].clone(),
        ) {
            Ok(budget) => Some(budget),
            Err(_) => {
                settle_pending("automation_agent_budget_invalid");
                return;
            }
        }
    } else {
        None
    };
    let automation_skill_material = match automation_budget {
        Some(budget) => match automation::load_skill_material(ctx, &job, &attempt["config"], budget) {
            Ok(material) => material,
            Err(detail) => {
                eprintln!("tofu-engine serve: automation skill input refused for {attempt_id}: {detail}");
                settle_pending("automation_agent_skill_input_invalid");
                return;
            }
        },
        None => None,
    };
    // A legacy grant cannot enter the generic Turn runner.
    if attempt["config"]
        .as_object()
        .is_some_and(|config| config.contains_key(PROJECT_DISPATCH_ADMISSION_KEY))
        && !staged_consultation && !staged_file_grant
    {
        settle_pending(PROJECT_DISPATCH_RUNTIME_UNAVAILABLE);
        return;
    }

    // Commit durable worker entry before any model/tool effect.
    let worker_process = current_worker_process();
    let started = match start_attempt_with_project_grant(
        &ctx.client,
        ctx.owner_user_id,
        attempt_id,
        task_id,
        &claim,
        worker_process,
        attempt["config"][tofu_contracts::project_dispatch::SEGMENTED_GRANT_CONFIG] == true,
        ctx.automation_execution,
        &format!("start:{attempt_id}:{}", claim.fencing_token),
    ) {
        Ok(res) => res,
        Err(err) => {
            // Cancel can win the storage race after claim and before start.
            if verify_worker_claim_state(&ctx.client, task_id, &claim, now_unix_ms())
                .is_ok_and(|state| state["ok"] == true && worker_cancellation_requested(&state))
            {
                settle_pending("user_abort");
                return;
            }
            if staged_consultation {
                settle_pending(PROJECT_DISPATCH_RUNTIME_UNAVAILABLE);
                return;
            }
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
    if started["entryRefused"] == "conversation_stop" {
        settle_pending("user_abort");
        return;
    }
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

    let identity = StorageIdentity {
        owner_user_id: ctx.owner_user_id,
        conversation_id: conversation_id.to_owned(),
        task_id: task_id.to_owned(),
        turn_id: turn_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
    };
    let limits = (!staged_consultation && !staged_file_grant && !staged_automation_agent && !deadline_notice)
        .then(|| attended_limits::read(&attempt, &job, ctx.owner_user_id))
        .flatten();
    let limits = match limits {
        Some(limits) => match read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id) {
            Ok(turn) if turn["laneId"] == "main" => Some(limits),
            Ok(_) => None,
            Err(error) => {
                settle_attempt_refusal(ctx, &identity, &claim, "error", &error.code, &error.message,
                    "execution_deadline_scope_unavailable");
                return;
            }
        },
        None => None,
    };
    let mut inherited_limit = limits.is_some();
    if matches!(attempt["operation"].as_str(), Some("continue" | "checkpoint_resume" | "answer_guidance")) {
        if let Some(source_id) = attempt["config"]["_resumeSource"]["attemptId"].as_str() {
            match read_attempt(&ctx.client, ctx.owner_user_id, source_id, true) {
                Ok(source) if source["conversationId"] == conversation_id && source["turnId"] == turn_id => {
                    inherited_limit |= attended_limits::from_saved_config(&source["config"], ctx.owner_user_id).is_some();
                }
                Ok(_) => {}
                Err(error) => {
                    settle_attempt_refusal(ctx, &identity, &claim, "error", &error.code,
                        &error.message, "execution_budget_scope_unavailable");
                    return;
                }
            }
        }
    }
    if inherited_limit && attempt["operation"] != "generate" {
        let reason = "execution_budget_resume_unavailable";
        settle_attempt_refusal(ctx, &identity, &claim, "error", "budget_exceeded", reason, reason);
        return;
    }
    if let Some(reason) = limits.as_ref().and_then(|limits| {
        attended_limits::model_preflight_refusal(limits, now_unix_ms() as f64 / 1000.0)
    }) {
        settle_attempt_refusal(ctx, &identity, &claim, "error", "budget_exceeded", reason, reason);
        return;
    }
    let tool_limit = limits.as_ref().and_then(|limits| limits.max_tool_calls);
    let deadline = limits.as_ref().and_then(attended_deadline::Deadline::from_limits);
    if deadline.as_ref().is_some_and(attended_deadline::Deadline::expired) {
        settle_attempt_refusal(
            ctx, &identity, &claim, "error", "budget_exceeded",
            attended_deadline::EXCEEDED, attended_deadline::EXCEEDED,
        );
        return;
    }

    let mut attempt_config = attempt
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let consultation = if staged_consultation {
        let Some(admission) = project_consultation::Admission::read(
            &ctx.client, ctx.owner_user_id, &attempt["config"], &started, task_id, &claim,
        ) else {
            finish_worker_job(
                &ctx.client, task_id, &claim, "failed",
                json!({"code":"project_model_reservation_missing"}),
            );
            return;
        };
        attempt_config = json!({
            "model":attempt["config"]["model"],
            "maxTokens":admission.output_cap().max(1),
            "tools":[],"autoTurnRetryMax":0,"streamingToolExec":false,
        }).as_object().unwrap().clone();
        Some(admission)
    } else {
        None
    };
    if staged_file_grant {
        attempt_config = json!({"model":attempt["config"]["model"],"tools":[],
            "autoTurnRetryMax":0,"streamingToolExec":false})
            .as_object().expect("project file Attempt config").clone();
    }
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
    let deadline_watch = deadline.as_ref().and_then(|deadline| deadline.arm(&cancel));
    let _heartbeat = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        task_id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );

    if external_runtime {
        match antigravity::run(ctx, &identity, &claim, &attempt_config, &cancel) {
            Ok((status, error)) => {
                ctx.registry.set_status(task_id, status);
                finish_worker_job(&ctx.client, task_id, &claim, status, error);
            }
            Err(error) => {
                eprintln!("tofu-engine serve: Antigravity settlement could not be recorded for {attempt_id}: {}", error.code);
                integration::defer_claimed_effect(ctx, &job, &claim);
            }
        }
        return;
    }
    let file_worker = if staged_file_grant {
        match project_file_worker::FileWorker::bind(ctx, &identity, &claim, &attempt["config"]) {
            Ok(worker) => Some(worker),
            Err(error) => {
                settle_checkpoint_refusal(ctx, &identity, &claim, "project_file_workspace_unavailable", &error);
                return;
            }
        }
    } else {
        None
    };
    let planner = planner_job || attempt_config.get("planMode") == Some(&Value::Bool(true));
    let restricted_project = consultation.is_some() || file_worker.is_some() || staged_automation_agent;
    let attended_checkpoint = is_attended_checkpoint_recovery(&attempt, &attempt_config);
    let has_resume_source = attempt_config.get("_resumeSource").is_some_and(Value::is_object);
    let prepared_checkpoint = (attended_checkpoint && has_resume_source)
        .then(|| load_adopted_checkpoint(&ctx.client, &identity, &claim, &attempt_config));
    let resumed_usage = if attended_checkpoint {
        match &prepared_checkpoint {
            Some(Ok(checkpoint))
                if !checkpoint.announced_without_entry.is_empty()
                    || checkpoint.settled_tools.iter().any(|tool| tool.effect_state == "unknown")
                    || checkpoint.checkpoint_receipt["resumeWitness"]["toolRoundCount"]
                        != checkpoint.settled_tools.len() =>
            {
                settle_checkpoint_refusal(ctx, &identity, &claim, "checkpoint_tool_effect_unconfirmed",
                    "The source Attempt has a tool call without a confirmed result.");
                return;
            }
            Some(Ok(checkpoint)) => match attended_recovery_usage(checkpoint) {
                Some(usage) => usage,
                None => {
                    settle_checkpoint_refusal(ctx, &identity, &claim, "checkpoint_usage_unconfirmed",
                        "The source Attempt has no complete record of its model usage.");
                    return;
                }
            },
            Some(Err((code, detail))) => {
                settle_checkpoint_refusal(ctx, &identity, &claim, code, detail);
                return;
            }
            None => {
                settle_checkpoint_refusal(ctx, &identity, &claim, "checkpoint_source_missing",
                    "The accepted Continue has no source Attempt.");
                return;
            }
        }
    } else {
        TurnUsageTotals::default()
    };

    let mut client_tools = HashMap::new();
    let conversation_input_allowed = !planner && !restricted_project && !deadline_notice
        && ProductionToolPort::permits_conversation_input(Some(&attempt_config));
    let managed_owner_guidance = conversation_input_allowed
        && ctx.client.backend() == StorageBackend::Sqlite
        && tofu_contracts::live_guidance::managed_source(&attempt_config, ctx.owner_user_id, conversation_id)
        && super::tools::response_documents::verified_attended_workspace(
            &ctx.data_root, ctx.owner_user_id, conversation_id, &ctx.client, &attempt_config,
        ).is_some();
    let mut coordinator_report = if ctx.coordinator_report_available
        && conversation_input_allowed
        && !attended_checkpoint
    {
        attempt_config.get(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
            .and_then(|scope| serde_json::from_value::<tofu_contracts::coordinator_report::ReportScope>(scope.clone()).ok())
            .filter(|scope| scope.owner == ctx.owner_user_id && scope.coordinator_id == conversation_id)
            .map(|scope| super::tools::coordinator_report::Binding {
                accepts_files: false,
                accepts_board_updates: ctx.coordinator_board_available,
                accepts_board_deadlines: ctx.coordinator_deadline_available,
                scope,
                turn_id: turn_id.to_owned(),
                attempt_id: attempt_id.to_owned(),
                worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
                    worker_id: claim.worker_id.clone(),
                    fencing_token: claim.fencing_token,
                },
            })
    } else {
        None
    };
    if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
        let mut builtins: HashSet<String> = super::tools::builtin_tool_schemas().into_keys().collect();
        builtins.insert(super::tools::coordinator_report::NAME.to_owned());
        builtins.insert(super::tools::coordinator_board::NAME.to_owned());
        builtins.insert("produce_research".to_owned());
        builtins.insert(swarm_native::TOOL.to_owned());
        builtins.insert(super::tools::swarm_archive::NAME.to_owned());
        builtins.insert(super::tools::device_wait::NAME.to_owned());
        builtins.insert(tofu_contracts::timer_management::CREATE_NAME.to_owned());
        builtins.insert(super::tools::response_documents::NAME.to_owned());
        builtins.insert(super::tools::file_effect_inspection::NAME.to_owned());
        builtins.extend(ProductionToolPort::resource_specs().into_iter()
            .chain([ProductionToolPort::resource_execute_spec()])
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned)));
        match super::client_tool_handoff::ClientTool::prepare(specs, &builtins) {
            Ok(tools) if tools.is_empty() || conversation_input_allowed => client_tools = tools,
            Ok(_) => {
                finish_worker_job(&ctx.client, task_id, &claim, "failed",
                    json!({"code": "client_tools_forbidden", "detail": "Delegated tasks cannot use client tools."}));
                return;
            }
            Err(detail) => {
                finish_worker_job(&ctx.client, task_id, &claim, "failed",
                    json!({"code": "client_tools_invalid", "detail": detail}));
                return;
            }
        }
    }

    if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
        specs.retain(|spec| !matches!(spec["function"]["name"].as_str(),
            Some(super::tools::coordinator_report::NAME | super::tools::coordinator_board::NAME
                | super::tools::file_effect_inspection::NAME)));
    }
    let background_stop_allowed = conversation_input_allowed && !conversation_id.is_empty()
        && super::tools::command_background::permits_stop(&attempt_config);
    let background_poll_allowed = conversation_input_allowed && !conversation_id.is_empty()
        && super::tools::command_background::permits_poll(&attempt_config);
    if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
        specs.retain(|spec| !matches!(spec["function"]["name"].as_str(),
            Some("kill" | "kill_background_command" | "poll" | "check_background_command")));
    }
    if background_poll_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.push(super::tools::command_background::poll_specification());
        }
    }
    if background_stop_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.push(super::tools::command_background::kill_specification());
        }
    }

    let timer_management_allowed = !restricted_project
        && !attended_checkpoint
        && !conversation_id.is_empty()
        && ProductionToolPort::permits_timer_management(Some(&attempt_config));
    let timer_creation_allowed = timer_management_allowed
        && tofu_contracts::timer_management::permits_literal_creation(&Value::Object(attempt_config.clone()))
        && read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id)
            .is_ok_and(|turn| turn["laneId"] == "main" && turn["currentAttemptId"] == attempt_id);
    if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
        ProductionToolPort::project_timer_management(specs, timer_management_allowed);
    } else if timer_management_allowed {
        attempt_config.insert(
            "tools".into(),
            json!([tofu_contracts::timer_management::specification()]),
        );
    }
    if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
        use tofu_contracts::timer_management::{create_specification, CREATE_NAME};
        specs.retain(|spec| spec["function"]["name"] != CREATE_NAME);
        if timer_creation_allowed {
            specs.push(create_specification());
        }
    }

    let device_wait_allowed = ctx.device_wait_available
        && !attended_checkpoint
        && !restricted_project
        && super::tools::device_wait::enabled(&ctx.client, ctx.owner_user_id, conversation_id, &attempt_config)
        && read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id)
            .is_ok_and(|turn| turn["laneId"] == "main" && turn["currentAttemptId"] == attempt_id);
    if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
        specs.retain(|spec| spec["function"]["name"] != super::tools::device_wait::NAME);
        if device_wait_allowed {
            specs.push(super::tools::device_wait::specification().clone());
        }
    } else if device_wait_allowed {
        attempt_config.insert("tools".into(), json!([super::tools::device_wait::specification()]));
    }

    let resource_tools_allowed = !restricted_project && conversation_input_allowed && !conversation_id.is_empty();
    #[cfg(unix)]
    let working_fact_scope = tofu_contracts::working_facts_records::attempt_tenant(
        &attempt_config, ctx.owner_user_id, conversation_id,
    )
    .filter(|_| {
        !restricted_project
            && !attended_checkpoint
            && !conversation_id.is_empty()
            && ProductionToolPort::permits_working_facts(&attempt_config)
    })
    .map(|tenant| tenant.map(str::to_owned));
    #[cfg(unix)]
    if working_fact_scope.is_some() {
        if let Some(specs) = attempt_config.entry("tools").or_insert_with(|| json!([])).as_array_mut() {
            super::tools::working_facts::project_specifications(specs);
        }
    }
    let response_publication = resource_tools_allowed
        .then(|| super::tools::response_documents::PublicationRoot::verify(
            &ctx.data_root,
            ctx.owner_user_id,
            conversation_id,
            &ctx.client,
            &attempt_config,
            attempt["createdAt"].as_u64(),
        ))
        .flatten();
    if let Some(binding) = coordinator_report.as_mut() {
        binding.accepts_files = ctx.coordinator_report_files_available && response_publication.is_some();
        if let Some(specs) = attempt_config.entry("tools").or_insert_with(|| json!([])).as_array_mut() {
            specs.push(super::tools::coordinator_report::specification(binding.accepts_files).clone());
            if binding.accepts_board_updates {
                specs.push(super::tools::coordinator_board::specification().clone());
            }
        }
    }
    #[cfg(unix)]
    let managed_file_history = response_publication.is_some() && !attended_checkpoint
        && attempt_config.get(tofu_contracts::coordinator_report::ATTEMPT_SCOPE).is_none();
    if response_publication.is_some() {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.push(super::tools::response_documents::specification());
            #[cfg(unix)]
            if managed_file_history {
                specs.push(super::tools::file_effect_inspection::specification());
            }
        }
    }
    let colab_config = ctx.data_root.join("config");
    let colab_host = (resource_tools_allowed
        && ProductionToolPort::permits_resource_execution(&attempt_config)
        && colab_config.join("colab-oauth.json").is_file())
        .then(|| ctx.mcp_client.clone()).flatten();
    if resource_tools_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.retain(|tool| tool["function"]["name"] != "produce_research");
            if ctx.research_harvest_available {
                specs.push(super::tools::research_discovery::specification());
            }
            ProductionToolPort::advertise_resources(specs, colab_host.is_some());
        }
    }
    let download_allowed = cfg!(unix)
        && resource_tools_allowed
        && ProductionToolPort::permits_resource_execution(&attempt_config)
        && !attempt_config.get("disabledTools")
            .or_else(|| attempt_config.get("disabled_tools"))
            .and_then(Value::as_array)
            .is_some_and(|names| names.iter().any(|name| name == super::tools::resource_download::NAME));
    if download_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            super::tools::resource_download::advertise(specs);
        }
    }
    let web_search_enabled = !restricted_project && super::tools::web::search_enabled(&attempt_config);
    if !web_search_enabled {
        if let Some(specs) = attempt_config
            .get_mut("tools")
            .and_then(Value::as_array_mut)
        {
            specs.retain(|spec| !super::tools::web::is_search_spec(spec));
        }
    } else if ctx.mcp_client.is_some() || ctx.web_config.search_endpoint.is_some() {
        let fetch_enabled = !attempt_config
            .get("disabledTools")
            .or_else(|| attempt_config.get("disabled_tools"))
            .and_then(Value::as_array)
            .is_some_and(|names| names.iter().any(|name| name == "web_fetch" || name == "fetch_url"));
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            super::tools::web::advertise_search(specs);
            if fetch_enabled {
                super::tools::web::advertise_fetch(specs);
            }
        }
    }

    let browser = (!planner && !restricted_project)
        .then(|| {
            super::tools::browser::BrowserTools::for_turn(
                &ctx.browser,
                &Value::Object(attempt_config.clone()),
            )
        })
        .flatten();
    if let Some(browser) = &browser {
        let mut specs = attempt_config.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
        browser.advertise(ctx.owner_user_id, &mut specs);
        if !specs.is_empty() {
            attempt_config.insert("tools".into(), Value::Array(specs));
        }
    }

    if let Some(worker) = &file_worker {
        attempt_config.insert("tools".into(), json!(worker.specs()));
    }
    let swarm = if !restricted_project && conversation_input_allowed && !attended_checkpoint {
        swarm_native::prepare(ctx, &attempt_config, &model, conversation_id, turn_id, attempt_id, &claim)
    } else {
        None
    };
    if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
        specs.retain(|spec| !matches!(spec["function"]["name"].as_str(),
            Some(swarm_native::TOOL | super::tools::swarm_archive::NAME)));
        if swarm.is_some() {
            specs.push(swarm_native::specification());
            specs.push(super::tools::swarm_archive::specification());
        }
    } else if swarm.is_some() {
        attempt_config.insert("tools".into(), json!([swarm_native::specification(), super::tools::swarm_archive::specification()]));
    }

    let automation_mcp = match automation_budget {
        Some(budget) => match automation::McpReadScope::load(ctx, &job, &attempt["config"], budget, &cancel) {
            Ok(scope) => scope,
            Err(detail) => {
                settle_checkpoint_refusal(ctx, &identity, &claim, "automation_agent_mcp_unavailable", &detail);
                return;
            }
        },
        None => None,
    };
    if let Some(scope) = &automation_mcp {
        attempt_config.insert("tools".into(), json!(scope.specs()));
    }
    if cancel.reason().as_deref() == Some(attended_deadline::EXCEEDED) {
        settle_attempt_refusal(
            ctx, &identity, &claim, "error", "budget_exceeded",
            attended_deadline::EXCEEDED, attended_deadline::EXCEEDED,
        );
        return;
    }
    if let Some(limit) = tool_limit {
        if let Some(specs) = attempt_config.get_mut("tools").and_then(Value::as_array_mut) {
            specs.retain(|spec| limit > 0 && spec["function"]["name"].as_str()
                .is_some_and(super::session::attended_tool_budget::advertises));
        }
    }
    if planner {
        attempt_config.remove("tools");
    }
    let (mut provider, route_context) = match build_provider_with_context_window(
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
            if attended_checkpoint {
                settle_checkpoint_refusal(ctx, &identity, &claim, "provider_config_invalid", &detail);
                return;
            }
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
    if restricted_project {
        provider.retry.max_retries_per_endpoint = 0;
        provider.retry.max_total_attempts = 1;
        for targets in provider.routes.values_mut() {
            targets.retain(|target| target.protocol == Protocol::OpenAi);
        }
    }
    let consultation_provider = consultation.as_ref().map(|admission| {
        project_consultation::SingleCall::new(&provider, admission)
    });
    let owned_attachment_provider = attachment_input::OwnedAttachmentProvider {
        provider: &provider,
        client: &ctx.client,
        owner: ctx.owner_user_id,
        data_root: &ctx.data_root,
    };
    let file_provider = file_worker.as_ref().map(|worker| project_file_worker::FileProvider::new(&provider, worker));
    let agent_provider = automation_budget
        .map(|budget| automation::AgentProvider::new(&provider, budget, automation_mcp.as_ref()));
    let provider_port: &dyn ProviderPort = match (&consultation_provider, &file_provider, &agent_provider) {
        (Some(provider), _, _) => provider,
        (_, Some(provider), _) => provider,
        (_, _, Some(provider)) => provider,
        _ => &owned_attachment_provider,
    };
    let mut turn_web_cfg = ctx.web_config.clone();
    turn_web_cfg.search_enabled = web_search_enabled;
    if let Some(browser) = browser.as_ref() {
        turn_web_cfg.browser_reader = Some(Arc::new(
            super::tools::browser::ExtensionBrowserReader::new(browser.clone()),
        ));
    }
    if ProductionToolPort::permits_resource_execution(&attempt_config) {
        turn_web_cfg.home_resources = Some(super::tools::web::HomeResourceEndpoint {
            data_dir: ctx.data_root.clone(),
            owner: ctx.owner_user_id,
        });
    }
    if let Some(endpoint) = attempt_config
        .get("searchEndpoint")
        .or_else(|| attempt_config.get("search_endpoint"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        turn_web_cfg.search_endpoint = Some(endpoint.to_owned());
    }
    if let Some(provider_kind) = attempt_config
        .get("searchProvider")
        .or_else(|| attempt_config.get("search_provider"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        turn_web_cfg.search_provider = SearchProviderKind::parse(provider_kind);
    }
    if let Some(api_key) = attempt_config
        .get("searchApiKey")
        .or_else(|| attempt_config.get("search_api_key"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        turn_web_cfg.search_api_key = Some(api_key.to_owned());
    }
    if let Some(allow_private) = attempt_config
        .get("allowPrivateWebIps")
        .and_then(Value::as_bool)
    {
        turn_web_cfg.allow_private_ips = allow_private;
    }

let workspace_dir = response_publication.as_ref().map(|publication| publication.path.clone())
    .unwrap_or_else(|| attempt_config
        .get("workspace")
        .or_else(|| attempt_config.get("workingDir"))
        .or_else(|| attempt_config.get("working_dir"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.data_root.clone()));

    let frame_id = attempt_config
        .get("frameId")
        .or_else(|| attempt_config.get("frame_id"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut tools = ProductionToolPort::new(
        workspace_dir,
        ctx.owner_user_id,
        task_id,
        Some(Arc::clone(&ctx.registry)),
        ctx.mcp_client.clone(),
    )
    .with_storage(Arc::clone(&ctx.client), conversation_id)
    .with_frame_id(frame_id)
    .with_web(turn_web_cfg, ctx.search_cli.clone())
    .with_domain_cli(Arc::clone(&ctx.domain_cli))
    .with_pyhost(ctx.pyhost.clone());
    #[cfg(unix)]
    if let Some(tenant) = working_fact_scope {
        tools = tools.with_working_file_sources(tenant, turn_id, attempt_id, claim.clone());
    }
    if swarm.is_some() {
        tools.tool_schemas.insert(
            swarm_native::TOOL.into(), swarm_native::specification()["function"]["parameters"].clone(),
        );
        tools.tool_schemas.insert(
            super::tools::swarm_archive::NAME.into(),
            super::tools::swarm_archive::specification()["function"]["parameters"].clone(),
        );
    }
    tools.native_swarm = swarm;
    #[cfg(target_os = "linux")]
    {
        tools.swarm_sessions = Some(Arc::clone(&ctx.swarms));
    }
    if let Some(scratch) = ctx.scratch.clone() {
        tools = tools.with_scratch(scratch);
    }
    if let Some(binding) = coordinator_report {
        tools = tools.with_coordinator_report(binding);
    }
    if device_wait_allowed {
        tools = tools.with_device_wait(super::tools::device_wait::Binding {
            allow_selector: ctx.device_wait_selector_available,
            attempt:attempt_id.to_owned(),turn:turn_id.to_owned(),worker_claim:claim.to_json(),
        });
    }
    if timer_management_allowed {
        tools = tools.with_timer_management(Some(&attempt_config));
    }
    if timer_creation_allowed {
        tools = tools.with_timer_creation(super::tools::timer_create::Binding {
            attempt: attempt_id.to_owned(), turn: turn_id.to_owned(), worker_claim: claim.to_json(),
        });
    }
    if resource_tools_allowed {
        tools = tools.with_resource_tools();
        if ctx.research_harvest_available {
            tools = tools.with_research_discovery(&model);
        }
        if let Some(host) = colab_host {
            tools = tools.with_resource_execution(colab_config, host, Some(&attempt_config));
        }
    }
    if let Some(publication) = response_publication {
        #[cfg(unix)]
        if managed_file_history {
            use super::tools::file_effect_inspection;
            tools.managed_file_write = Some(super::tools::managed_file_write::Binding {
                data_root: ctx.data_root.clone(), turn_id: turn_id.to_owned(), claim: claim.clone(),
            });
            tools.tool_schemas.insert(
                file_effect_inspection::NAME.into(),
                file_effect_inspection::specification()["function"]["parameters"].clone(),
            );
        }
        tools = tools.with_response_publication(publication);
    }
    tools.client_tools = client_tools;
    tools.attended_tool_limit = tool_limit;
    tools.browser = browser;
    if conversation_input_allowed && !conversation_id.is_empty() {
        tools = tools.with_command_stdin().with_owner_command_background(
            &attempt_config, &ctx.data_root, attempt_id, Arc::clone(&ctx.shutdown),
        )
            .with_conversation_human_gates(Arc::clone(&ctx.human_gates), turn_id)
            .with_managed_owner_guidance(managed_owner_guidance);
    }
    if deadline_notice {
        attempt_config.insert("tools".into(), json!([]));
    }
    let no_tools = project_consultation::NoTools { planner };
    let tool_port: &dyn ToolPort = match (&file_worker, &automation_mcp) {
        _ if planner => &no_tools,
        (Some(worker), _) => worker,
        (None, Some(scope)) => scope,
        (None, None) if consultation.is_some() || staged_automation_agent || deadline_notice => &no_tools,
        (None, None) => &tools,
    };
    let file_schemas = file_worker.as_ref().map(|worker| {
        worker.specs().into_iter().map(|spec| {
            let function = &spec["function"];
            (function["name"].as_str().expect("file tool name").to_owned(), function["parameters"].clone())
        }).collect::<HashMap<_, _>>()
    });

    let offloader = StorageArtifactOffloader {
        client: Arc::clone(&ctx.client),
        owner_user_id: ctx.owner_user_id,
        conversation_id: conversation_id.to_owned(),
        task_id: task_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        seq: AtomicU64::new(1),
    };
    let wake_sink = ConversationWakeSink::new(
        Arc::clone(&ctx.client),
        ctx.owner_user_id,
        conversation_id,
        task_id,
        attempt_id,
    );

    let max_output_tokens = provider.routes.values().flatten().map(|target| target.max_tokens)
        .max().unwrap_or(4096);
    let max_inline_tool_chars = attempt_config
        .get("maxInlineToolChars")
        .or_else(|| attempt_config.get("max_inline_tool_chars"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_MAX_INLINE_TOOL_CHARS);
    let configured_window = attempt_config.get("contextWindow")
        .or_else(|| attempt_config.get("context_window"))
        .and_then(Value::as_u64).filter(|window| *window > 0);
    let context_window = match (configured_window, route_context.window) {
        (Some(configured), Some(capacity)) => Some(configured.min(capacity)),
        (configured, capacity) => configured.or(capacity),
    };
    let context_budget = context_window.map(|window| {
            let mut cfg = ContextBudgetConfig::new(conversation_id, window, max_output_tokens);
            cfg.tool_schema_tokens = estimate_tool_schemas_tokens(
                attempt_config
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
            );
            cfg.max_inline_tool_chars = max_inline_tool_chars;
            cfg
        });

    let approval_tools: HashSet<String> = attempt_config
        .get("requireApprovalTools")
        .or_else(|| attempt_config.get("require_approval_tools"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let approval_gate = (!approval_tools.is_empty()).then(|| ResidentApprovalGate {
        require_tools: approval_tools,
        owner_user_id: ctx.owner_user_id,
        task_id: task_id.to_owned(),
        registry: Arc::clone(&ctx.registry),
        human_gates: Arc::clone(&ctx.human_gates),
    });

    let enable_streaming_tool_exec = attempt_config
        .get("streamingToolExec")
        .or_else(|| attempt_config.get("streaming_tool_exec"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let require_action_on_open_work = matches!(
        attempt_config.get("sessionRole").and_then(Value::as_str),
        Some("project_coordinator_l1" | "global_router")
    ) || attempt_config.get("dagCoordinatorWake") == Some(&Value::Bool(true));

    let ledger_eligible = ctx.client.backend() == StorageBackend::TofuDb
        && !conversation_id.is_empty()
        && consultation.is_none()
        && file_worker.is_none()
        && !planner
        && !staged_automation_agent
        && configured_window.is_none();
    let ledger_runtime_handles = if ledger_eligible {
        let tool_tokens = estimate_tool_schemas_tokens(
            attempt_config
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
        );
        let explicit_policy = attempt_config
            .get("ledgerPolicy")
            .or_else(|| attempt_config.get("ledger_policy"))
            .and_then(Value::as_str);
        let session_role = attempt_config
            .get("sessionRole")
            .or_else(|| attempt_config.get("session_role"))
            .and_then(Value::as_str);
        let is_autopilot = require_action_on_open_work
            || attempt_config.get("autopilot").and_then(Value::as_bool) == Some(true)
            || attempt_config.get("goalRunId").is_some();
        let has_tools = attempt_config
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(|tools| !tools.is_empty());
        let ledger_cfg = LedgerStorageConfig::select(
            context_window,
            max_output_tokens,
            tool_tokens,
            explicit_policy,
            session_role,
            frame_id,
            is_autopilot,
            has_tools,
        );
        let ledger_port = StorageLedgerPort::new(Arc::clone(&ctx.client), ledger_cfg.clone());
        let compaction_handle = ctx
            .build_compaction_summarizer(&attempt_config, &provider, &model, task_id)
            .map(|summarizer| {
                ctx.shared_compaction_pool()
                    .scoped_handle(summarizer, None, ledger_cfg)
            });
        Some((ledger_port, compaction_handle))
    } else {
        None
    };

    let runtime_opts = RuntimeOptions {
        context_budget,
        scheduled_summary: None,
        artifact_offloader: Some(&offloader),
        enable_tool_input_repair: true,
        tool_schemas: file_schemas.as_ref().or_else(|| consultation.is_none().then_some(&tools.tool_schemas)),
        enable_streaming_tool_exec,
        emit_round_usage: true,
        approval_gate: approval_gate.as_ref().map(|g| g as &dyn ApprovalGatePort),
        ledger: None,
        require_action_on_open_work,
    };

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

    let adopted_checkpoint = if attended_checkpoint {
        prepared_checkpoint
    } else {
        has_resume_source.then(|| load_adopted_checkpoint(&ctx.client, &identity, &claim, &attempt_config))
    };
    let mut scheduled_retirement = None;
    let outcome: Result<SessionOutcome, (String, String)> = if let Some(adopted) = adopted_checkpoint {
        match adopted {
            Err(err) => Err(err),
                Ok(adopted) => {
                    let mut initial_rounds: Vec<Value> = adopted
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
                    initial_rounds.extend(adopted.guidance.into_iter().map(|guidance| guidance.round));
                    let projection = Arc::new(LiveProjection::new(
                        adopted.projection_revision,
                        1,
                        adopted.committed_content.clone(),
                        if attended_checkpoint { String::new() } else { adopted.committed_thinking.clone() },
                        initial_rounds,
                    ).with_recovery_history(resumed_usage, adopted.rolled_back));
                    match StorageV2DurableStore::new(
                        Arc::clone(&ctx.client),
                        identity.clone(),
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
                            let adopted_runtime_opts = RuntimeOptions {
                                ledger: ledger_runtime_handles.as_ref().map(|(port, worker)| {
                                    LedgerBinding {
                                        port,
                                        worker: worker
                                            .as_deref()
                                            .map(|w| w as &dyn super::ports::CompactionWorkerPort),
                                        conversation_id: conversation_id.to_owned(),
                                        frame_id,
                                        append_initial: false,
                                        cold_resume: true,
                                    }
                                }),
                                ..runtime_opts
                            };
                            Ok(run_with_runtime(
                                &session_cfg,
                                adopted.messages,
                                adopted.committed_content,
                                &Ports {
                                    provider: provider_port,
                                    tools: tool_port,
                                    store: &store,
                                    sink: &wake_sink,
                                    redactor: ctx.redactor.as_ref(),
                                    pause: &pause,
                                },
                                &adopted_runtime_opts,
                                &cancel,
                            ))
                        }
                    }
                }
        }
    } else {
        match read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id) {
            Err(err) => Err((err.code, err.message)),
            Ok(turn) => {
                let base_revision = turn
                    .get("projectionRevision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let working_view = if consultation.is_none() && file_worker.is_none() {
                    working_view::WorkingView::read(
                        &ctx.client, &identity, &attempt, &turn, &attempt_config, &model,
                    )
                } else {
                    None
                };
                let (working_view, messages) = if let Some((scope, view)) = working_view {
                    (Some(scope), Ok(view))
                } else if let Some(admission) = &consultation {
                    (None, Ok(vec![Message::text(Role::User, admission.brief)]))
                } else if let Some(worker) = &file_worker {
                    (None, Ok(vec![Message::text(Role::User, worker.brief())]))
                } else {
                    (None, load_initial_messages(
                        &ctx.client, ctx.owner_user_id, conversation_id, &turn, &attempt_config,
                    ).and_then(|mut messages| {
                        #[cfg(target_os = "linux")]
                        super::tools::command_background_wake::add_receipt_messages(
                            &ctx.client, conversation_id, &attempt, &attempt_config, &mut messages,
                        ).map_err(|error| error.message)?;
                        Ok(messages)
                    }))
                };
                match messages {
                    Err(detail) => Err(("invalid_turn_input".to_owned(), detail)),
                    Ok(mut messages) => {
                        if planner {
                            let end = messages.iter().take_while(|message| message.role == Role::System).count();
                            messages.insert(end, Message::text(Role::System, concat!(
                                "Draft a plan using the supplied conversation context. ",
                                "Only text is available. Do not call tools or perform the work. ",
                                "When the plan is ready, finish with one complete <proposed_plan> block ",
                                "containing the summary, key changes, test plan, and open questions. ",
                                "The user accepts and starts execution in a separate action."
                            )));
                        }
                        if let Some(material) = automation_skill_material {
                            let end = messages.iter().take_while(|message| message.role == Role::System).count();
                            messages.insert(end, material);
                        }
                        let planner_turn = planner && turn["actor"] == "planner" && turn["kind"] == "plan";
                        let projection = Arc::new(
                            LiveProjection::new(
                                base_revision,
                                1,
                                String::new(),
                                String::new(),
                                Vec::new(),
                            )
                            .with_planner(planner_turn),
                        );
                        match StorageV2DurableStore::new(
                            Arc::clone(&ctx.client),
                            identity.clone(),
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
                                let mut store = ResidentDurableStore::new(
                                    fenced,
                                    Arc::clone(&ctx.registry),
                                    task_id.to_owned(),
                                );
                                let scheduled_provider = route_context.scheduled_quote.as_ref().and_then(|_| {
                                    if configured_window.is_some() {
                                        return None;
                                    }
                                    let [target] = provider.routes.get(&model)?.as_slice() else {
                                        return None;
                                    };
                                    Some(ResilientStreamingProvider {
                                        routes: HashMap::from([(model.clone(), vec![target.clone()])]),
                                        transport: Arc::clone(&provider.transport),
                                        retry: RetryBackoffConfig {
                                            max_retries_per_endpoint: 0, max_total_attempts: 1,
                                            ..RetryBackoffConfig::default()
                                        },
                                        temperature: None, tools: None, reasoning: None,
                                        lineage: provider.lineage.clone(),
                                        working_dir: provider.working_dir.clone(),
                                        trace_id: format!("{}-scheduled-compaction", provider.trace_id),
                                        sleep_fn: None,
                                        circuit_breaker: provider.circuit_breaker.clone(),
                                    })
                                });
                                let scheduled_scope = working_view.as_ref().and_then(|view| {
                                    if restricted_project || staged_automation_agent || cancel.is_cancelled() {
                                        return None;
                                    }
                                    let summary = route_context.scheduled_quote.as_ref().zip(
                                        scheduled_provider.as_ref().map(|provider| provider as &dyn ProviderPort),
                                    );
                                    scheduled_compaction::Scope::new(
                                        &ctx.client, &identity, &claim, &ctx.registry, summary,
                                        view.scheduled_request_id().map(str::to_owned),
                                    )
                                });
                                let use_ledger =
                                    working_view.is_none() && scheduled_scope.is_none();
                                let run_options = RuntimeOptions {
                                    scheduled_summary: scheduled_scope.as_ref().map(
                                        |scope| scope as &dyn super::context::ScheduledSummarySource,
                                    ),
                                    ledger: use_ledger
                                        .then_some(ledger_runtime_handles.as_ref())
                                        .flatten()
                                        .map(|(port, worker)| LedgerBinding {
                                            port,
                                            worker: worker
                                                .as_deref()
                                                .map(|w| w as &dyn super::ports::CompactionWorkerPort),
                                            conversation_id: conversation_id.to_owned(),
                                            frame_id,
                                            append_initial: true,
                                            cold_resume: false,
                                        }),
                                    ..runtime_opts
                                };
                                store.working_view = working_view;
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
                                let outcome = run_with_runtime(
                                    &session_cfg,
                                    messages,
                                    String::new(),
                                    &Ports {
                                        provider: provider_port,
                                        tools: tool_port,
                                        store: &store,
                                        sink: &wake_sink,
                                        redactor: ctx.redactor.as_ref(),
                                        pause: &pause,
                                    },
                                    &run_options,
                                    &cancel,
                                );
                                if outcome.terminal_committed {
                                    if let Some(marker) = scheduled_scope.and_then(scheduled_compaction::Scope::into_claimed_marker) {
                                        if working_view::WorkingView::stored_scheduled_request(
                                            &ctx.client, &identity, &marker.request_id,
                                        ) {
                                            scheduled_retirement = Some(marker);
                                        }
                                    }
                                }
                                Ok(outcome)
                            }
                        }
                    }
                }
            }
        }
    };

    drop(deadline_watch);
    match outcome {
        Ok(session_outcome) => {
            let cancelled = (cancel.is_cancelled()
                && cancel.reason().as_deref() != Some(attended_deadline::EXCEEDED))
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
            if terminal_status == "succeeded" && session_outcome.finish_reason.as_deref() != Some("length") {
                if let Some(worker) = &file_worker {
                    if let Err(error) = worker.checkpoint() {
                        eprintln!("tofu-engine serve: could not checkpoint project file work {task_id}: {error}");
                        integration::defer_claimed_effect(ctx, &job, &claim);
                        return;
                    }
                }
            }
            if cancel.reason().as_deref() == Some(attended_deadline::EXCEEDED)
                || session_outcome.error_kind.as_deref() == Some("budget_exceeded")
            {
                finish_budget_worker_job(ctx, task_id, &claim, terminal_status, error_obj);
            } else {
                finish_worker_job(&ctx.client, task_id, &claim, terminal_status, error_obj);
            }
            if let Some(marker) = scheduled_retirement {
                marker.retire(&ctx.client);
            }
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
    #[cfg(target_os = "linux")]
    super::tools::command_background_records::drive_wakes(
        &ctx.data_root, &ctx.client, &ctx.shutdown, Some(conversation_id),
    );
}

fn interruptible_sleep(wait_state: &(Mutex<bool>, Condvar), duration: Duration) {
    let (lock, cv) = wait_state;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return;
    }
    let _ = cv.wait_timeout(guard, duration);
}

fn settle_checkpoint_refusal(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    code: &str,
    detail: &str,
) {
    settle_attempt_refusal(ctx, identity, claim, "checkpoint_refused", code, detail, "checkpoint_refused");
}

fn settle_attempt_refusal(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    finish_reason: &str,
    code: &str,
    detail: &str,
    cause: &str,
) {
    let command_prefix = if cause == "checkpoint_refused" {
        "checkpoint-refused"
    } else {
        cause
    };
    let settled = (|| {
        let turn = read_turn_record(
            &ctx.client,
            identity.owner_user_id,
            &identity.conversation_id,
            &identity.turn_id,
        )
        .ok()?;
        if turn["currentAttemptId"] != identity.attempt_id || turn["status"] != "running" {
            return None;
        }
        let revision = turn["projectionRevision"].as_u64()?;
        let claim_state =
            verify_worker_claim_state(&ctx.client, &identity.task_id, claim, now_unix_ms()).ok()?;
        if claim_state["ok"] != true {
            return None;
        }
        if worker_cancellation_requested(&claim_state) {
            let projection = turn["projection"].as_object()?.clone();
            let response = retire_attempt_interrupted(
                &ctx.client,
                identity,
                revision,
                projection,
                1,
                "user_abort",
                now_unix_ms(),
                Some(claim),
                &format!(
                    "stop-checkpoint:{}:{}",
                    identity.attempt_id, claim.fencing_token
                ),
            )
            .ok()?;
            return (response["applied"] == true)
                .then_some(("cancelled", pending_interruption_error("user_abort")));
        }
        let error = json!({"code":code, "detail":detail});
        let mut events = super::events::Emitter::new(&identity.task_id, &identity.attempt_id);
        let terminal_event = events
            .emit(
                "done",
                json!({
                    "finishReason":finish_reason,"error":{"kind":code,"detail":detail},
                }),
            )
            .ok()?;
        let payload = json!({
            "attempt_id":identity.attempt_id,"task_id":identity.task_id,"user_id":identity.owner_user_id,
            "worker_claim":claim.to_json(),"terminal":true,"status":"failed",
            "event_type":"terminal_settlement","error":error,
            "task_event":{"task_id":identity.task_id,"sequence":1,"user_id":identity.owner_user_id,
                "event":terminal_event},
            "settlement":{"outcome":"failed","cause":cause,"error":error,
                "resumeOptions":if cause == "checkpoint_refused" {
                    json!([{"operation":"regenerate","anchor":{}}])
                } else {
                    json!([])
                }},
            "projection_patch":{"version":1,"baseRevision":revision,"targetRevision":revision.checked_add(1)?,
                "operations":[{"op":"set","path":[],"value":turn["projection"]}]},
        });
        ctx.client
            .command(
                "turn.event.record",
                payload.as_object(),
                Some(&format!(
                    "{command_prefix}:{}:{}",
                    identity.attempt_id, claim.fencing_token
                )),
                None,
            )
            .ok()
            .filter(|result| result["applied"] == true)
            .map(|_| ("failed", error))
    })();
    if let Some((status, error)) = settled {
        ctx.registry.set_status(&identity.task_id, status);
        if code == "budget_exceeded" {
            finish_budget_worker_job(ctx, &identity.task_id, claim, status, error);
        } else {
            finish_worker_job(&ctx.client, &identity.task_id, claim, status, error);
        }
    } else {
        eprintln!(
            "tofu-engine serve: {cause} refusal could not settle {}",
            identity.attempt_id
        );
    }
}

fn finish_budget_worker_job(
    ctx: &ServeContext,
    task: &str,
    claim: &WorkerClaim,
    status: &str,
    error: Value,
) {
    if finish_worker_job(&ctx.client, task, claim, status, error.clone()).is_none()
        && status != "cancelled"
        && verify_worker_claim_state(&ctx.client, task, claim, now_unix_ms())
            .is_ok_and(|active| active["ok"] == true && worker_cancellation_requested(&active))
        && finish_worker_job(&ctx.client, task, claim, "cancelled", error).is_some()
    {
        ctx.registry.set_status(task, "cancelled");
    }
}

fn propagate_cancel_hints(
    client: &StorageV2Client, registry: &ActiveTurnRegistry, worker_id: &str, reply: &Value,
) {
    let Some(hints) = reply.get("cancelTasks") else { return };
    let tasks = match hints {
        Value::Array(tasks) if tasks.is_empty() => return,
        Value::Array(tasks) => Some(tasks),
        Value::Null => None,
        _ => return,
    };
    let owner = client.owner_id();
    for turn in registry.list_owned(owner) {
        let Some(task_id) = turn["id"].as_str() else { continue };
        if turn["aborted"] == true || tasks.is_some_and(|tasks| {
            !tasks.iter().any(|task| task.as_str() == Some(task_id))
        }) {
            continue;
        }
        // A missed notification invalidates the cache, and every hint must
        // still agree with the owned durable job before it stops local work.
        let query = json!({"task_id":task_id,"user_id":owner});
        if client.query("worker_job.get", query.as_object(), None, None).is_ok_and(|job| {
            job["taskId"] == task_id && job["claimOwner"] == worker_id
                && job["status"] == "running" && worker_cancellation_requested(&job)
        }) {
            let _ = registry.cancel_task(task_id, "attempt_stopped_by_user");
        }
    }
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
    let circuit_breaker = ProviderCircuitBreaker::new(3, Duration::from_secs(30));
    let config_dir = if config.data_root.join("config").is_dir() {
        config.data_root.join("config")
    } else {
        config.data_root.clone()
    };
    let redactor = install_redactor(&authority.client, &config.data_root);
    let mcp_client = McpHostClient::discover_binary(
        config.mcp_host_bin.as_deref(),
        config.data_root.parent(),
    )
    .map(|binary| {
        McpHostClient::with_native_channels(
            binary,
            authority.owner_user_id,
            config_dir.clone(),
            config.storage_config.clone(),
        )
    });
    let search_cli_bin = SearchCliClient::discover_binary(config.search_cli_bin.as_deref(), None);
    let search_cli = search_cli_bin.clone().map(SearchCliClient::new);
    let web_config = WebToolConfig {
        search_cli_bin,
        search_endpoint: config.search_endpoint.clone(),
        proxy_url: config.proxy_url.clone(),
        fetch_quality_settings: Some(config_dir.join("server_config.json")),
        fetch_quality_storage: Some(Arc::clone(&authority.client)),
        ..WebToolConfig::default()
    };
    let oauth_transport = Arc::new(RustlsOAuthRefreshTransport {
        web_config: web_config.clone(),
    });
    let oauth_manager = OAuthTokenManager::new(
        Arc::new(Arc::clone(&authority.client)),
        oauth_transport,
        SecretKeySource::ConfigDir(config_dir),
    );
    let domain_cli = DomainCliPool::discover_default(Some(&config.data_root));
    let pyhost = PyHostClientConfig::discover(
        config.pyhost_bin.as_deref(),
        config.pyhost_worker.as_deref(),
        config.pyhost_python.as_deref(),
        Some(config.data_root.clone()),
        config.allow_plugins.clone(),
    )
    .map(PyHostClient::new);

    let registry = ActiveTurnRegistry::new();
    let handler = match compute_self_binary_fingerprint() {
        Some(fp) => ResidentControlHandler::with_source_fingerprint(Arc::clone(&registry), fp),
        None => ResidentControlHandler::new(Arc::clone(&registry)),
    };
    handler.bind_storage_client(Arc::clone(&authority.client));
    let storage_health = if matches!(authority.backend, StorageBackend::TofuDb | StorageBackend::Sqlite) {
        authority.client.health(None)
    } else {
        Value::Null
    };
    let can_execute_roles = authority.backend == StorageBackend::TofuDb
        || storage_health["ownerScopedOrchestrationRoleExecution"] == 1;
    let can_execute_chains = storage_health["ownerScopedOrchestrationRoleChain"] == 1;
    let mut kinds = vec![CONVERSATION_JOB_KIND, PLANNER_JOB_KIND];
    let trading_replay = if authority.backend == StorageBackend::TofuDb || storage_health["ownerScopedWorkerClaims"] == 1 {
        trading_replay::Runner::discover(&config.storage_config)
    } else {
        None
    };
    if trading_replay.is_some() {
        kinds.push(tofu_storage_client::trading_replay_job::kind());
    }
    let native_swarm = authority.backend == StorageBackend::TofuDb
        || (authority.backend == StorageBackend::Sqlite
            && storage_health[tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY] == 1);
    if native_swarm {
        kinds.push(tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND);
    }
    let automation_execution = authority.backend == StorageBackend::TofuDb
        || storage_health[automation::CAPABILITY] == 1;
    if automation_execution {
        kinds.extend([automation::CLOCK_KIND, automation::EVENT_KIND, automation::RUN_KIND]);
    }
    let research_harvest_available = authority.backend == StorageBackend::TofuDb || storage_health["ownerScopedWorkerClaims"] == 1;
    if research_harvest_available {
        kinds.push(tofu_contracts::research_review_dispatch::JOB_KIND);
        kinds.push(tofu_contracts::research_discovery_birth::HARVEST_JOB);
        kinds.push(tofu_contracts::research_survey_map::JOB_KIND);
        kinds.push(tofu_contracts::research_survey_map::MAP_BATCH_JOB);
        kinds.push(tofu_contracts::research_survey_map::REDUCE_JOB);
        kinds.push(tofu_contracts::research_survey_map::REDUCE_GROUP_JOB);
        kinds.push(tofu_contracts::research_survey_map::SYNTHESIS_JOB);
        kinds.push(tofu_contracts::research_survey_map::MULTI_SYNTHESIS_JOB);
    }
    if authority.backend == StorageBackend::TofuDb || storage_health["ownerScopedProjectIntegration"] == 1 {
        kinds.push(tofu_contracts::integration_execution::JOB_KIND);
    }
    if authority.backend == StorageBackend::TofuDb || storage_health["ownerScopedAssignmentPublication"] == 1 {
        kinds.push(tofu_contracts::assignment_publication::JOB_KIND);
    }
    if storage_health[tofu_contracts::router_report_notice::CAPABILITY] == 1 {
        kinds.push(tofu_contracts::router_report_notice::JOB_KIND);
    }
    if storage_health[tofu_contracts::coordinator_deadline::CAPABILITY] == 1 {
        kinds.push(tofu_contracts::coordinator_deadline::JOB_KIND);
    }
    if can_execute_roles { kinds.push(orchestration_text_role::KIND); }
    if can_execute_chains {
        kinds.push(orchestration_text_role::CHAIN_KIND);
        if storage_health["ownerScopedOrchestrationFirstEdgeBranch"] == 1 {
            kinds.push(orchestration_text_role::FIRST_EDGE_KIND);
        }
        if storage_health["ownerScopedOrchestrationChecklistRole"] == 1 {
            kinds.push(orchestration_text_role::CHECKLIST_KIND);
        }
        if storage_health["ownerScopedOrchestrationFirstEdgeChecklist"] == 1 {
            kinds.push(orchestration_text_role::FIRST_EDGE_CHECKLIST_KIND);
        }
    }
    let kinds = kinds.as_slice();
    handler.bind_durable_job_kinds(kinds);
    let browser = tofu_browser::bridge::BrowserBridge::new(config.data_root.join("config"));
    handler.bind_browser(Arc::clone(&browser));
    if let Some(ref mcp) = mcp_client {
        handler.bind_mcp_catalog(Arc::clone(mcp));
        let probe = Arc::clone(mcp);
        let bound_owner = authority.owner_user_id;
        handler.bind_github_account_probe(Arc::new(move |owner, mut params| {
            if owner != bound_owner {
                return Err("control_refused".into());
            }
            params["owner_user_id"] = json!(owner);
            probe
                .request("channel_github_account_probe", params, None)
                .map_err(|_| "control_unavailable".to_owned())
        }));
        let mcp_bg = Arc::clone(mcp);
        handler.set_mcp_reconcile_hook(Arc::new(move |owner, server, action| {
            let _ = mcp_bg.reconcile_server(owner, &server, &action);
        }));
    }

    let channel_stop = CancelToken::new();
    let first_channel_wake = mcp_client.as_ref().map(|mcp| {
        let mcp = Arc::clone(mcp);
        let owner = authority.owner_user_id;
        let stop = channel_stop.clone();
        let wake = Arc::new(move || {
            let mcp = Arc::clone(&mcp);
            let stop = stop.clone();
            let _ = thread::Builder::new()
                .name("tofu-channel-wake".into())
                .spawn(move || {
                    let _ = mcp.request(
                        "channel_outbox_wake",
                        json!({"owner_user_id": owner}),
                        Some(&stop),
                    );
                });
        });
        handler.register_channel_executor(owner, "github", wake.clone());
        wake
    });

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
        let stop_browser = Arc::clone(&browser);
        let stop_channels = channel_stop.clone();
        Arc::new(move |reason: &str| {
            stop_flag.store(true, Ordering::SeqCst);
            stop_watch.wake();
            stop_registry.cancel_all(reason);
            stop_swarms.cancel_all(reason);
            stop_channels.cancel(reason);
            stop_browser.close();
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
        if cfg!(unix) {
            record.insert("nativeCapabilities".into(),
                json!([tofu_oauth::antigravity::RESIDENT_CAPABILITY]));
        }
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
        research_harvest_available,
        native_swarm,
        automation_execution,
        trading_replay,
        coordinator_report_available: storage_health[tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY] == 1,
        coordinator_board_available: storage_health[tofu_contracts::coordinator_board::CAPABILITY] == 1,
        coordinator_deadline_available: storage_health[tofu_contracts::coordinator_deadline::CAPABILITY] == 1,
        coordinator_report_files_available: storage_health[tofu_contracts::coordinator_report::FILES_CAPABILITY] == 1,
        device_wait_available: storage_health["ownerScopedDesktopConnectionObservation"] == 1,
        device_wait_selector_available: storage_health["ownerScopedDesktopDeviceWaitSelector"] == 1,
        worker_id: worker_id.clone(),
        registry: Arc::clone(&registry),
        swarms: Arc::clone(&handler.swarms),
        human_gates: Arc::clone(&handler.human_gates),
        transport,
        circuit_breaker,
        oauth_manager,
        redactor,
        mcp_client: mcp_client.clone(),
        web_config,
        search_cli: search_cli.clone(),
        domain_cli: Arc::clone(&domain_cli),
        pyhost: pyhost.clone(),
        browser,
        scratch: match ScratchRoot::open(&config.data_root) {
            Ok(root) => Some(ScratchBinding::Ready(Arc::new(root))),
            Err(error) => {
                eprintln!(
                    "tofu-engine serve: managed scratch unavailable at {}: {error}",
                    config.data_root.join("scratch").display()
                );
                Some(ScratchBinding::Unavailable(format!(
                    "managed scratch unavailable: {error}"
                )))
            }
        },
        #[cfg(target_os = "linux")]
        skill_transfer_scratch: std::sync::OnceLock::new(),
        compaction_pool: std::sync::OnceLock::new(),
        shutdown: Arc::clone(&shutdown),
    });

    #[cfg(target_os = "linux")]
    let background_recovery = super::tools::command_background_records::recover(
        &ctx.data_root, Arc::clone(&ctx.client), Arc::clone(&shutdown),
        Arc::clone(&registry),
    );
    if storage_health[tofu_contracts::coordinator_deadline::RECOVERY_CAPABILITY] == 1
        && !shutdown.load(Ordering::SeqCst)
    {
        coordinator_deadline_recovery::recover(&ctx.client, ctx.owner_user_id, &ctx.data_root);
    }
    let mut worker_threads: Vec<JoinHandle<()>> = Vec::new();
    let claim_incarnation = random_hex(16);
    let mut claim_seq: u64 = 1;
    let mut watch_cursor = Value::Null;

    if !shutdown.load(Ordering::SeqCst) {
        if let Some(wake) = first_channel_wake {
            wake();
        }
    }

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

        match claim_horizon(&authority.client, kinds) {
            Ok(Some(0)) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let cmd_id = format!("claim:{claim_incarnation}:{claim_seq}");
                claim_seq += 1;
                match claim_next_worker_job(
                    &authority.client,
                    &worker_id,
                    kinds,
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
                        propagate_cancel_hints(&authority.client, &registry, &worker_id, &reply);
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
    #[cfg(target_os = "linux")]
    let _ = background_recovery.join();
    if let Some(ref mcp) = mcp_client {
        mcp.close();
    }
    if let Some(ref scli) = search_cli {
        scli.close();
    }
    domain_cli.close();
    if let Some(ref pyh) = pyhost {
        pyh.close();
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

#[cfg(test)]
mod checkpoint_projection_tests {
    use super::*;

    #[test]
    fn rewound_projection_keeps_the_draft_out_of_the_live_reply() {
        let source = json!([{"attemptId":"source","content":"Abandoned draft"}]);
        let projection = LiveProjection::new(5, 1, String::new(), String::new(), Vec::new())
            .with_recovery_history(TurnUsageTotals { input_tokens: 90, ..Default::default() }, source.as_array().unwrap().clone());
        let identity = StorageIdentity {
            owner_user_id: 1, conversation_id: "conv".into(), task_id: "task".into(),
            turn_id: "turn".into(), attempt_id: "successor".into(),
        };
        let delta = projection.prepare(&identity, &json!({"type":"delta","content":"New answer"}), None).unwrap();
        assert_eq!(delta.projection["content"], "New answer");
        assert_eq!(delta.projection["usage"]["inputTokens"], 90);
        assert_eq!(delta.projection["rolledBack"], source);
        let completed = projection.prepare(&identity, &json!({"type":"done","finishReason":"stop"}),
            Some(&json!({"status":"completed"}))).unwrap();
        assert_eq!(completed.projection["content"], "New answer");
        assert_eq!(completed.projection["rolledBack"], source);
    }

    #[test]
    fn live_projection_emits_append_text_patches_after_initialization() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "att".into(),
        };
        let first = projection
            .prepare(&identity, &json!({"type": "delta", "content": "Hello"}), None)
            .unwrap();
        assert!(first.patch_operations.is_none());
        assert_eq!(first.projection["content"], "Hello");

        let second = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": " world", "thinking": "step1"}),
                None,
            )
            .unwrap();
        let ops = second
            .patch_operations
            .expect("second delta should use incremental append_text");
        assert!(second.projection.is_empty());
        assert_eq!(
            ops,
            vec![
                json!({"op": "append_text", "path": ["content"], "value": " world"}),
                json!({"op": "append_text", "path": ["thinking"], "value": "step1"}),
            ]
        );

        let completed = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert!(completed.patch_operations.is_none());
        assert_eq!(completed.projection["content"], "Hello world");
        assert_eq!(completed.projection["thinking"], "step1");
    }
}
