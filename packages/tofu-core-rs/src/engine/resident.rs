//! Resident execution-host `command_control_v1` loopback control server and
//! active-Turn registry (`contracts/command_control_v1.json`).
//!
//! Responsibility: expose the private incarnation-bound loopback control
//! protocol (`tofu.execution-command-control/v1`) for resident `tofu-engine`
//! control: active-Turn registration & health snapshots, owner-scoped
//! cancellation/interruption via `CancelToken`, owner-scoped steer enqueue,
//! and strict fail-closed authentication and wire validation.
//!
//! Wire contract (`contracts/command_control_v1.json`):
//! - Loopback-only bind (`127.0.0.1:0`); never binds a non-loopback address.
//! - One TCP connection per control request, framed as big-endian `u32` byte
//!   length followed by one UTF-8 JSON object.
//! - Exact 9 request fields (`format`, `serviceId`, `token`, `requestId`,
//!   `ownerId`, `method`, `taskId`, `params`, `deadlineUnixMs`) and exact 4
//!   response fields (`format`, `requestId`, `result`, `error`).
//! - Constant-time bearer token verification and incarnation `serviceId` match.
//! - Thread-per-connection (`std::thread::spawn`): no fixed pool or hardware
//!   capacity cap ("Hardware never limits work").
//! - Closing withdraws admission and joins every entered control callback
//!   before returning. For a browser paper build the request's write half
//!   also carries the viewer lifetime.

use std::collections::{hash_map::Entry, BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_storage_client::{StorageBackend, StorageObserver, StorageV2Client};

use super::cancel::CancelToken;
use super::client_tool_handoff::{self, ClientToolOutcome, ClientToolReply, PendingClientTool};
use super::steer::{INJECTION_PREVIEW_CHARS, MAX_STEER_TEXT_CHARS, STEER_BLOCK_PREFIX};
use super::storage_v2::{dispatch_attempt_worker, read_attempt, StorageIdentity, WorkerClaim};
use crate::pyjson::py_prefix;
use std::process::Child;

/// Contract format string (`contracts/command_control_v1.json`).
pub const FORMAT: &str = "tofu.execution-command-control/v1";
/// Shared confirmation budget (`contracts/command_control_v1.json`).
pub const ACKNOWLEDGEMENT_MS: u64 = 2000;
/// The manager publishes the execution service incarnation under project/data.
pub const EXECUTION_SERVICE_STATE_NAME: &str = "execution-service.json";
/// `lib/human_gate_contract.py::MAX_HUMAN_GATE_RESPONSE_LENGTH`.
pub const MAX_HUMAN_GATE_RESPONSE_LENGTH: usize = 8000;
/// `contracts/command_control_v1.json::semantics.manualDetectWire`.
pub const MANUAL_DETECT_TASK_ID_MAX: usize = 256;
pub const MANUAL_DETECT_PARAM_ID_MAX: usize = 128;
pub const MANUAL_DETECT_RESULT_MAX: usize = 5000;
/// Protocol bound on a single control frame payload (generously above any
/// contracted request/response while refusing corrupt u32 allocations).
const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub const METHODS: [&str; 28] = [
    "interrupt",
    "background",
    "swarm_abort",
    "swarm_agent_stop",
    "swarm_status",
    "background_activity",
    "storage_rpc_metrics",
    "task_view",
    "task_abort",
    "guidance_answer",
    "stdin_response",
    "client_tool_result",
    "mcp_reconcile",
    "mcp_catalog_snapshot",
    "mcp_connect_configured",
    "mcp_disconnect_configured",
    "mcp_replace_tool_filter",
    "mcp_remove_configured",
    "paper_build",
    "device_policy_reconcile",
    "retained_source_fingerprint",
    "channel_outbox_wake",
    "channel_outbox_state",
    "channel_github_account_probe",
    "browser_poll",
    "browser_status",
    "browser_cookie_presence",
    "manual_detect",
];

pub const OWNER_METHODS: [&str; 17] = [
    "background_activity",
    "storage_rpc_metrics",
    "mcp_reconcile",
    "mcp_catalog_snapshot",
    "mcp_connect_configured",
    "mcp_disconnect_configured",
    "mcp_replace_tool_filter",
    "mcp_remove_configured",
    "paper_build",
    "device_policy_reconcile",
    "retained_source_fingerprint",
    "channel_outbox_wake",
    "channel_outbox_state",
    "channel_github_account_probe",
    "browser_poll",
    "browser_status",
    "browser_cookie_presence",
];

/// Resident `tofu-engine serve` owner-scoped control methods (empty `taskId`).
pub const RESIDENT_OWNER_METHODS: [&str; 5] = [
    "health", "active_turns", "wake", "scheduled_compaction_hint", "shutdown",
];
/// Resident `tofu-engine serve` task-scoped control methods (non-empty `taskId`).
pub const RESIDENT_TASK_METHODS: [&str; 2] = ["steer", "abort"];

const REQUEST_FIELDS: [&str; 9] = [
    "format",
    "serviceId",
    "token",
    "requestId",
    "ownerId",
    "method",
    "taskId",
    "params",
    "deadlineUnixMs",
];

const RESPONSE_FIELDS: [&str; 4] = ["format", "requestId", "result", "error"];

const MANUAL_DETECT_FIELDS: [&str; 4] = ["conversation_id", "turn_id", "attempt_id", "schedule_id"];

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Constant-time byte-slice comparison for bearer token verification.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let max_len = left.len().max(right.len());
    for i in 0..max_len {
        let a = left.get(i).copied().unwrap_or(0);
        let b = right.get(i).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    std::hint::black_box(diff) == 0
}

fn generate_bearer_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    {
        let mut urandom = std::fs::File::open("/dev/urandom")?;
        urandom.read_exact(&mut bytes)?;
    }
    #[cfg(not(unix))]
    {
        use sha2::{Digest, Sha256};
        let seed = format!(
            "{}-{}-{}",
            std::process::id(),
            now_unix_ms(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        bytes.copy_from_slice(&Sha256::digest(seed.as_bytes()));
    }
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        // Infallible: `fmt::Write` for `String` never returns an error.
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

/// Private endpoint descriptor published in the execution incarnation's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlEndpoint {
    pub format: String,
    pub service_id: String,
    pub token: String,
    pub host: String,
    pub port: u16,
}

impl ControlEndpoint {
    pub fn to_json(&self) -> Value {
        json!({
            "format": self.format,
            "serviceId": self.service_id,
            "token": self.token,
            "host": self.host,
            "port": self.port,
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "control endpoint must be a JSON object".to_owned())?;
        let format = obj
            .get("format")
            .or_else(|| obj.get("protocol"))
            .and_then(Value::as_str)
            .filter(|f| *f == FORMAT)
            .ok_or_else(|| format!("control endpoint format/protocol must be {FORMAT:?}"))?;
        let service_id = obj
            .get("serviceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "control endpoint missing non-empty serviceId".to_owned())?;
        let token = obj
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| "control endpoint missing non-empty token".to_owned())?;
        let host = obj
            .get("host")
            .and_then(Value::as_str)
            .filter(|h| *h == "127.0.0.1")
            .ok_or_else(|| "control endpoint host must be 127.0.0.1".to_owned())?;
        let port = obj
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0)
            .ok_or_else(|| "control endpoint requires positive port".to_owned())?;
        Ok(Self {
            format: format.to_owned(),
            service_id: service_id.to_owned(),
            token: token.to_owned(),
            host: host.to_owned(),
            port,
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed reading control file {}: {err}", path.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|err| format!("invalid control file JSON {}: {err}", path.display()))?;
        Self::from_json(&parsed)
    }

    /// Extract the authenticated control endpoint from a `tofu.execution-service/v1`
    /// state file (`--state-file`), matching `lib/tasks_pkg/command_control_runtime.py`.
    pub fn from_service_state_file(path: &Path) -> Result<Self, String> {
        Self::read_service_state(path, false, None)?
            .map(|(endpoint, _)| endpoint)
            .ok_or_else(|| "execution incarnation is no longer current".into())
    }

    /// Select the manager's current incarnation before sending owner input.
    pub fn from_current_service_state(path: &Path) -> Result<Self, String> {
        Self::probe_current_service_state(path)?
            .ok_or_else(|| "execution incarnation is no longer current".into())
    }

    /// Return an absent endpoint only when the published incarnation is proven gone.
    pub fn probe_current_service_state(path: &Path) -> Result<Option<Self>, String> {
        Self::read_service_state(path, true, None).map(|state| state.map(|(endpoint, _)| endpoint))
    }

    /// Locate the current ready incarnation only when it declares the requested capability.
    pub fn current_service_with_capability(path: &Path, capability: &str) -> Option<Self> {
        Self::read_service_state(path, true, Some(capability))
            .ok()
            .flatten()
            .map(|(endpoint, _)| endpoint)
    }

    /// Return the verified PID of the manager's current ready execution process.
    #[cfg(target_os = "linux")]
    pub fn current_service_pid(path: &Path) -> Result<u32, String> {
        Self::read_service_state(path, true, None)?
            .and_then(|(_, pid)| pid)
            .ok_or_else(|| "execution incarnation is no longer current".into())
    }

    fn read_service_state(
        path: &Path,
        // Incarnation liveness verification relies on Linux `/proc/{pid}/stat`
        // start ticks (`processStartTime`), which are only published on Linux.
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        verify_incarnation: bool,
        required_capability: Option<&str>,
    ) -> Result<Option<(Self, Option<u32>)>, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed reading state file {}: {err}", path.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|err| format!("invalid state file JSON {}: {err}", path.display()))?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| "state file must be a JSON object".to_owned())?;
        if obj.get("format").and_then(Value::as_str) != Some("tofu.execution-service/v1") {
            return Err("state file format must be tofu.execution-service/v1".into());
        }
        if obj.get("state").and_then(Value::as_str) != Some("ready") {
            return Err("execution service state is not ready".into());
        }
        if required_capability.is_some_and(|capability| {
            !obj.get("nativeCapabilities").and_then(Value::as_array).is_some_and(|values| {
                values.iter().any(|value| value.as_str() == Some(capability))
            })
        }) {
            return Ok(None);
        }
        let service_id = obj
            .get("serviceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "state file missing non-empty serviceId".to_owned())?;
        let cc = obj
            .get("commandControl")
            .ok_or_else(|| "state file missing commandControl".to_owned())?;
        let endpoint = Self::from_json(cc)?;
        if endpoint.service_id != service_id {
            return Err("commandControl.serviceId does not match state file serviceId".into());
        }
        let pid = obj.get("pid").and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|&pid| pid > 0);
        #[cfg(target_os = "linux")]
        if verify_incarnation {
            let pid = pid.ok_or_else(|| "state file requires a positive execution PID".to_owned())?;
            let expected = obj.get("processStartTime").and_then(Value::as_u64)
                .filter(|ticks| *ticks > 0)
                .ok_or_else(|| "state file requires an execution start time".to_owned())?;
            let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(format!("execution process identity unavailable: {error}")),
            };
            let actual = super::serve::proc_start_ticks(&stat)
                .ok_or_else(|| "execution process identity is malformed".to_owned())?;
            if actual != expected {
                return Ok(None);
            }
        }
        Ok(Some((endpoint, pid)))
    }
}

/// Snapshot of the resident control server's health and live workload counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentHealth {
    pub state: &'static str,
    pub service_id: String,
    pub host: String,
    pub port: u16,
    pub active_turns: usize,
    pub active_connections: usize,
    pub started_at_ms: u64,
}

impl ResidentHealth {
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "serviceId": self.service_id,
            "host": self.host,
            "port": self.port,
            "activeTurns": self.active_turns,
            "activeConnections": self.active_connections,
            "startedAtMs": self.started_at_ms,
        })
    }
}

/// Handoff callback invoked by `command_control_v1` `background` RPC.
/// Returns `Some(background_command_id)` ONLY after the running command has
/// actually transferred its child process and pipe readers to background tracking.
pub type BackgroundHandoffFn = Arc<dyn Fn(Instant) -> Option<String> + Send + Sync>;

struct ForegroundCommandSlot {
    tool_call_id: String,
    round: Option<u32>,
    pid: u32,
    handoff: BackgroundHandoffFn,
    interrupt: CancelToken,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct BackgroundCommandScope {
    backend: StorageBackend,
    tenant: Option<u64>,
}

impl BackgroundCommandScope {
    #[cfg(target_os = "linux")]
    pub(super) fn from_storage(storage: &StorageV2Client) -> Option<Self> {
        let backend = storage.backend();
        matches!(backend, StorageBackend::TofuDb | StorageBackend::Sqlite).then_some(Self {
            backend,
            tenant: storage.tenant_id(),
        })
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(super) struct HandoffStop {
    scope: Option<BackgroundCommandScope>,
    requests: mpsc::Sender<mpsc::Sender<bool>>,
}

#[cfg(target_os = "linux")]
impl HandoffStop {
    pub(super) fn request(&self) -> bool {
        let (reply, result) = mpsc::channel();
        self.requests.send(reply).is_ok() && result.recv().unwrap_or(false)
    }
}

#[cfg(target_os = "linux")]
pub(super) enum BackgroundStopTarget {
    Recorded(Value),
    Handoff(HandoffStop),
}

#[cfg(target_os = "linux")]
fn wait_for_handoff_stop(
    child: &mut Child,
    identity: Value,
    requests: mpsc::Receiver<mpsc::Sender<bool>>,
    streams_finished: impl Fn() -> bool,
    deadline: Option<Instant>,
) -> io::Result<(std::process::ExitStatus, bool, bool)> {
    use super::tools::command::{COMMAND_POLL_MS, REAP_GRACE_MS};
    use tofu_process_identity::checkpoint_writer::capture_pid;

    let pid = child.id();
    let group = pid as libc::pid_t;
    loop {
        let poll = Duration::from_millis(COMMAND_POLL_MS);
        let remaining = deadline.map_or(poll, |at| at.saturating_duration_since(Instant::now()).min(poll));
        let reply = match requests.recv_timeout(remaining) {
            Ok(reply) => Some(reply),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => return child.wait().map(|status| (status, false, false)),
        };
        // Descendants may still own the pipes after the leader exits. Retain
        // the unreaped Child until those streams close or the group is stopped.
        if streams_finished() {
            if let Some(status) = child.try_wait()? {
                return Ok((status, false, false));
            }
        }
        let timed_out = deadline.is_some_and(|at| Instant::now() >= at);
        if reply.is_none() && !timed_out {
            continue;
        }
        // SAFETY: verify the held Child still owns this isolated process group.
        let signalled = capture_pid(pid).as_ref() == Some(&identity)
            && unsafe {
                libc::getsid(group) == group
                    && libc::getpgid(group) == group
                    && libc::kill(-group, libc::SIGTERM) == 0
            };
        if let Some(reply) = reply {
            // Best-effort reply: caller may have dropped its receiver; still reap the child.
            let _ = reply.send(signalled && !timed_out);
        }
        if signalled {
            drop(requests);
            thread::sleep(Duration::from_millis(REAP_GRACE_MS));
            // SAFETY: the same direct Child remains unreaped and reserves the
            // process group identity, even if the leader exited on TERM.
            unsafe { libc::kill(-group, libc::SIGKILL) };
            return child.wait().map(|status| (status, timed_out, !timed_out));
        }
        if timed_out {
            return child.wait().map(|status| (status, false, false));
        }
    }
}

/// Live backgrounded command tracked by the resident execution host.
pub struct BackgroundCommandHandle {
    pub owner_user_id: u64,
    pub task_id: String,
    conversation_id: String,
    pub command_id: String,
    pub command: String,
    pub pid: u32,
    pub started_at_ms: u64,
    started_at: Instant,
    running: Arc<AtomicBool>,
    reaped: Arc<AtomicBool>,
    exit_code: Arc<Mutex<Option<i32>>>,
    reaper: Mutex<Option<JoinHandle<()>>>,
    #[cfg(target_os = "linux")]
    supervisor_identity: Option<Value>,
    #[cfg(target_os = "linux")]
    handoff_stop: Option<HandoffStop>,
    #[cfg(target_os = "linux")]
    source_scope: Option<BackgroundCommandScope>,
}

// BackgroundCommandCompletion.command.maxLength in conversation_sync_v3.yaml.
const BACKGROUND_COMMAND_COMPLETION_COMMAND_MAX_CHARS: usize = 2000;

fn background_start_instant(started_at_ms: u64) -> Instant {
    let now = Instant::now();
    now.checked_sub(Duration::from_millis(now_unix_ms().saturating_sub(started_at_ms)))
        .unwrap_or(now)
}

#[cfg(target_os = "linux")]
pub(super) struct RecoveredBackgroundObservation(
    Arc<BackgroundCommandHandle>, Arc<super::tools::command_background_wait::BackgroundPollEvents>,
);

#[cfg(target_os = "linux")]
impl RecoveredBackgroundObservation {
    pub(super) fn mark_exited(&self) {
        self.0.running.store(false, Ordering::SeqCst);
    }
}

#[cfg(target_os = "linux")]
impl Drop for RecoveredBackgroundObservation {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::SeqCst);
        self.0.reaped.store(true, Ordering::SeqCst);
        if let Some(scope) = self.0.source_scope {
            self.1.command_settled(self.0.owner_user_id, &self.0.conversation_id, scope, &self.0.command_id);
        }
    }
}

impl BackgroundCommandHandle {
    /// Take ownership of a running `Child` and its stdout/stderr pipe drainers,
    /// tracking its liveness until physical exit.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(super) fn spawn_tracker(
        owner_user_id: u64,
        task_id: String,
        conversation_id: String,
        command_id: String,
        command: String,
        pid: u32,
        child: Child,
        stdout_handle: Option<JoinHandle<String>>,
        stderr_handle: Option<JoinHandle<String>>,
        services: Option<super::tools::command_services::CommandServiceLease>,
        handoff_scope: Option<BackgroundCommandScope>,
    ) -> Arc<Self> {
        Self::spawn_tracker_with_completion(
            owner_user_id, task_id, conversation_id, command_id, command, pid, child,
            stdout_handle, stderr_handle, services, None, handoff_scope,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_tracker_with_completion(
        owner_user_id: u64,
        task_id: String,
        conversation_id: String,
        command_id: String,
        command: String,
        pid: u32,
        mut child: Child,
        stdout_handle: Option<JoinHandle<String>>,
        stderr_handle: Option<JoinHandle<String>>,
        services: Option<super::tools::command_services::CommandServiceLease>,
        completion: Option<super::tools::command_background::Completion>,
        // `HandoffStop` (which enforces `handoff_scope` matching against Linux
        // `/proc` process identity) is Linux-only.
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        handoff_scope: Option<BackgroundCommandScope>,
    ) -> Arc<Self> {
        let started_at_ms = completion.as_ref()
            .and_then(super::tools::command_background::Completion::started_at_ms)
            .unwrap_or_else(now_unix_ms);
        let running = Arc::new(AtomicBool::new(true));
        let reaped = Arc::new(AtomicBool::new(false));
        let exit_code = Arc::new(Mutex::new(None));
        let run_flag = Arc::clone(&running);
        let reaped_flag = Arc::clone(&reaped);
        let code_slot = Arc::clone(&exit_code);
        #[cfg(target_os = "linux")]
        let supervisor_identity = completion.as_ref()
            .and_then(super::tools::command_background::Completion::supervisor_identity);
        #[cfg(target_os = "linux")]
        let source_scope = completion.as_ref()
            .and_then(super::tools::command_background::Completion::storage_scope);
        #[cfg(target_os = "linux")]
        let (handoff_stop, handoff_receiver) = (handoff_scope.is_some()
            || completion.as_ref().is_some_and(super::tools::command_background::Completion::captures_handoff))
            .then(|| {
                let identity = tofu_process_identity::checkpoint_writer::capture_pid(child.id())?;
                let (requests, receiver) = mpsc::channel();
                Some((HandoffStop { scope: handoff_scope, requests }, (identity, receiver)))
            })
            .flatten()
            .unzip();
        #[cfg(target_os = "linux")]
        let notify_poll = completion.as_ref().map(super::tools::command_background::Completion::poll_notifier);
        let reaper = thread::spawn(move || {
            let wait = |child: &mut Child| {
                let (status, timed_out) = match completion.as_ref() {
                    Some(completion) => completion.wait_for_exit(child),
                    None => (child.wait().ok(), false),
                };
                (status, timed_out, false)
            };
            #[cfg(target_os = "linux")]
            let (status, timed_out, interrupted) = if let Some((identity, receiver)) = handoff_receiver {
                let deadline = completion.as_ref().and_then(super::tools::command_background::Completion::deadline);
                let streams_finished = || stdout_handle.as_ref().is_none_or(JoinHandle::is_finished)
                    && stderr_handle.as_ref().is_none_or(JoinHandle::is_finished);
                match wait_for_handoff_stop(&mut child, identity, receiver, streams_finished, deadline) {
                    Ok((status, timed_out, interrupted)) => (Some(status), timed_out, interrupted),
                    Err(_) => (None, false, false),
                }
            } else {
                wait(&mut child)
            };
            #[cfg(not(target_os = "linux"))]
            let (status, timed_out, interrupted) = wait(&mut child);
            drop(services);
            let stdout = stdout_handle.and_then(|reader| reader.join().ok()).unwrap_or_default();
            let stderr = stderr_handle.and_then(|reader| reader.join().ok()).unwrap_or_default();
            *code_slot.lock().unwrap_or_else(|e| e.into_inner()) = match completion.as_ref() {
                Some(completion) => completion.exit_code(status),
                None => status.and_then(|status| status.code()),
            };
            run_flag.store(false, Ordering::SeqCst);
            if let Some(completion) = completion {
                completion.publish(status, timed_out, interrupted, stdout, stderr);
            }
            reaped_flag.store(true, Ordering::SeqCst);
            #[cfg(target_os = "linux")]
            if let Some(notify) = notify_poll {
                notify();
            }
        });
        Arc::new(Self {
            owner_user_id,
            task_id,
            conversation_id,
            command_id,
            command,
            pid,
            started_at_ms,
            started_at: background_start_instant(started_at_ms),
            running,
            reaped,
            exit_code,
            reaper: Mutex::new(Some(reaper)),
            #[cfg(target_os = "linux")]
            supervisor_identity,
            #[cfg(target_os = "linux")]
            handoff_stop,
            #[cfg(target_os = "linux")]
            source_scope,
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn to_activity_json(&self) -> Value {
        let code = *self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        let command = self.command.chars()
            .take(BACKGROUND_COMMAND_COMPLETION_COMMAND_MAX_CHARS)
            .collect::<String>();
        json!({
            "command_id": self.command_id,
            "conv_id": self.conversation_id,
            "command": command,
            "pid": self.pid,
            "status": if self.is_running() { "running" } else { "exited" },
            "exitCode": code,
            "startedAtMs": self.started_at_ms,
            "started_at": self.started_at_ms as f64 / 1000.0,
            "elapsed_s": self.started_at.elapsed().as_secs(),
        })
    }

    pub fn terminate_and_join(&self) {
        let Some(handle) = self.reaper.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        #[cfg(target_os = "linux")]
        if let Some(handoff_stop) = &self.handoff_stop {
            handoff_stop.request();
            if handle.join().is_err() {
                eprintln!(
                    "resident: background command {} reaper thread panicked",
                    self.command_id
                );
            }
            return;
        }
        if self.is_running() && self.pid > 0 {
            #[cfg(unix)]
            // SAFETY: signaling the isolated process group of the backgrounded child.
            unsafe {
                libc::kill(-(self.pid as libc::pid_t), libc::SIGTERM);
                libc::kill(-(self.pid as libc::pid_t), libc::SIGKILL);
            }
        }
        if handle.join().is_err() {
            eprintln!(
                "resident: background command {} reaper thread panicked",
                self.command_id
            );
        }
    }
}

/// Registration descriptor for a live Turn executing in this resident process.
#[derive(Clone)]
pub struct ActiveTurnRegistration {
    pub owner_user_id: u64,
    pub task_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub status: String,
    pub cancel: CancelToken,
    pub pid: Option<u32>,
}

struct ActiveTurnEntry {
    owner_user_id: u64,
    task_id: String,
    conversation_id: String,
    turn_id: String,
    attempt_id: String,
    status: String,
    cancel: CancelToken,
    pid: Option<u32>,
    work_unit: Option<Value>,
    foreground_commands: Vec<ForegroundCommandSlot>,
    handoff_stop_scope: Option<BackgroundCommandScope>,
    #[cfg(target_os = "linux")]
    handoff_delivery: Option<super::tools::command_background::Delivery>,
    command_rounds: HashMap<String, u32>,
    command_events: HashMap<(String, std::thread::ThreadId), (String, super::ports::ToolEventPublisher)>,
    started_at_ms: u64,
    steers: VecDeque<Value>,
    guidance_answers: VecDeque<String>,
    client_tool_calls: HashMap<String, Arc<PendingClientTool>>,
    compaction_retry: Option<CompactionRetry>,
}

#[derive(Clone)]
struct CompactionRetry {
    generation: Arc<()>,
    worker: WorkerClaim,
    tenant: String,
    catalog_revision: u64,
    request_id: Option<String>,
}

/// RAII guard that automatically unregisters an active Turn when dropped.
pub struct ActiveTurnGuard {
    registry: Arc<ActiveTurnRegistry>,
    task_id: Option<String>,
}

impl ActiveTurnGuard {
    pub fn task_id(&self) -> &str {
        self.task_id.as_deref().unwrap_or("")
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if let Some(task_id) = self.task_id.take() {
            self.registry.unregister(&task_id);
        }
    }
}

/// Binds an exact tool round until the command tool finishes.
pub struct CommandRoundGuard {
    registry: Arc<ActiveTurnRegistry>,
    task_id: String,
    tool_call_id: String,
    round: u32,
}

impl Drop for CommandRoundGuard {
    fn drop(&mut self) {
        let mut active = self.registry.turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = active.get_mut(&self.task_id) {
            if turn.command_rounds.get(&self.tool_call_id) == Some(&self.round) {
                turn.command_rounds.remove(&self.tool_call_id);
            }
        }
    }
}

/// Owner-scoped registry of live Turns and background commands hosted in this
/// resident process. Holds no capacity cap: every accepted Turn registers freely.
#[derive(Default)]
pub struct ActiveTurnRegistry {
    pub(crate) command_stdin: Arc<super::tools::command_stdin::CommandStdinRegistry>,
    turns: Mutex<HashMap<String, ActiveTurnEntry>>,
    background_commands: Mutex<HashMap<String, Arc<BackgroundCommandHandle>>>,
    #[cfg(target_os = "linux")]
    pub(super) background_poll_events: Arc<super::tools::command_background_wait::BackgroundPollEvents>,
}

pub(crate) struct CommandEventsGuard {
    registry: Arc<ActiveTurnRegistry>,
    task: String,
    occurrence: (String, std::thread::ThreadId),
}

impl Drop for CommandEventsGuard {
    fn drop(&mut self) {
        let mut turns = self.registry.turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = turns.get_mut(&self.task) {
            turn.command_events.remove(&self.occurrence);
        }
    }
}

pub(super) struct ClientToolWaiter {
    registry: Arc<ActiveTurnRegistry>,
    task: String,
    call: String,
    slot: Arc<PendingClientTool>,
    cancel: CancelToken,
}

impl ClientToolWaiter {
    pub fn wait(&self, timeout: Duration) -> ClientToolOutcome {
        self.slot.wait(timeout, &self.cancel)
    }
}

impl Drop for ClientToolWaiter {
    fn drop(&mut self) {
        let mut active = self.registry.turns.lock().unwrap_or_else(|e| e.into_inner());
        self.slot.close();
        if let Some(turn) = active.get_mut(&self.task) {
            if turn.client_tool_calls.get(&self.call)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.slot))
            {
                turn.client_tool_calls.remove(&self.call);
            }
        }
    }
}

impl ActiveTurnRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn register(
        self: &Arc<Self>,
        reg: ActiveTurnRegistration,
    ) -> Result<ActiveTurnGuard, &'static str> {
        if reg.owner_user_id == 0 || reg.task_id.is_empty() {
            return Err(
                "active turn registration requires positive owner_user_id and non-empty task_id",
            );
        }
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&reg.task_id) {
            return Err("task_id is already registered as an active turn");
        }
        let task_id = reg.task_id.clone();
        guard.insert(
            task_id.clone(),
            ActiveTurnEntry {
                owner_user_id: reg.owner_user_id,
                task_id: reg.task_id,
                conversation_id: reg.conversation_id,
                turn_id: reg.turn_id,
                attempt_id: reg.attempt_id,
                status: reg.status,
                cancel: reg.cancel,
                pid: reg.pid,
                work_unit: None,
                foreground_commands: Vec::new(),
                handoff_stop_scope: None,
                #[cfg(target_os = "linux")]
                handoff_delivery: None,
                command_rounds: HashMap::new(),
                command_events: HashMap::new(),
                started_at_ms: now_unix_ms(),
                steers: VecDeque::new(),
                guidance_answers: VecDeque::new(),
                client_tool_calls: HashMap::new(),
                compaction_retry: None,
            },
        );
        Ok(ActiveTurnGuard {
            registry: Arc::clone(self),
            task_id: Some(task_id),
        })
    }

    pub fn unregister(&self, task_id: &str) -> bool {
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id)
            .is_some()
    }

    pub fn set_status(&self, task_id: &str, status: &str) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.status = status.to_owned();
        }
    }

    pub fn set_pid(&self, task_id: &str, pid: Option<u32>) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.pid = pid;
        }
    }

    pub fn set_work_unit(&self, task_id: &str, work_unit: Option<Value>) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.work_unit = work_unit;
        }
    }

    pub fn bind_command_round(
        self: &Arc<Self>,
        task_id: &str,
        tool_call_id: &str,
        round: u32,
    ) -> Option<CommandRoundGuard> {
        let mut active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = active.get_mut(task_id)?;
        turn.command_rounds.insert(tool_call_id.to_owned(), round);
        Some(CommandRoundGuard {
            registry: Arc::clone(self),
            task_id: task_id.to_owned(),
            tool_call_id: tool_call_id.to_owned(),
            round,
        })
    }

    pub(super) fn open_client_tool(
        self: &Arc<Self>, owner: u64, task: &str, call: String,
    ) -> Option<ClientToolWaiter> {
        let mut active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = active.get_mut(task).filter(|turn| turn.owner_user_id == owner)?;
        if turn.cancel.is_cancelled() {
            return None;
        }
        let Entry::Vacant(entry) = turn.client_tool_calls.entry(call.clone()) else {
            return None;
        };
        let slot = Arc::new(PendingClientTool::default());
        entry.insert(Arc::clone(&slot));
        Some(ClientToolWaiter {
            registry: Arc::clone(self), task: task.to_owned(), call, slot,
            cancel: turn.cancel.clone(),
        })
    }

    pub fn client_tool_callback_params(task: &str, body: &Value) -> Option<Map<String, Value>> {
        let mut params = body.as_object()?.clone();
        params.entry("is_error").or_insert(Value::Bool(false));
        client_tool_handoff::valid_callback(task, &params).then_some(params)
    }

    /// Resolve only the first valid receipt for the exact live owner/task/call.
    pub fn resolve_client_tool(&self, owner: u64, task: &str, params: &Map<String, Value>) -> bool {
        if !client_tool_handoff::valid_callback(task, params) {
            return false;
        }
        let active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = active.get(task).filter(|turn| turn.owner_user_id == owner) else {
            return false;
        };
        let Some(pending) = turn.client_tool_calls.get(params["call_id"].as_str().unwrap()) else {
            return false;
        };
        pending.deliver(&turn.cancel, ClientToolReply {
            content: params["content"].as_str().unwrap().to_owned(),
            is_error: params["is_error"].as_bool().unwrap(),
        })
    }

    pub fn respond_to_command_stdin(&self, owner: u64, id: &str, line: Option<&str>) -> bool {
        use super::tools::command_stdin::StdinInput;
        let reply = line.map_or(StdinInput::Eof, |line| StdinInput::Line(line.to_owned()));
        self.command_stdin.respond(owner, id, reply)
    }

    pub(crate) fn command_events(
        &self, owner: u64, task: &str, call: &str,
    ) -> Option<(String, super::ports::ToolEventPublisher)> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).get(task)
            .filter(|turn| turn.owner_user_id == owner && !turn.conversation_id.is_empty())?
            .command_events.get(&(call.to_owned(), std::thread::current().id())).cloned()
    }

    pub(crate) fn attach_command_events(
        self: &Arc<Self>, task: &str, call: &str, operation_id: &str,
        publisher: super::ports::ToolEventPublisher,
    ) -> Option<CommandEventsGuard> {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = turns.get_mut(task)?;
        let occurrence = (call.to_owned(), std::thread::current().id());
        let std::collections::hash_map::Entry::Vacant(slot) = turn.command_events.entry(occurrence.clone()) else {
            return None;
        };
        slot.insert((operation_id.to_owned(), publisher));
        Some(CommandEventsGuard {
            registry: Arc::clone(self),
            task: task.to_owned(),
            occurrence,
        })
    }

    pub fn register_foreground_command(
        &self,
        task_id: &str,
        tool_call_id: &str,
        pid: u32,
        interrupt: CancelToken,
        handoff: BackgroundHandoffFn,
    ) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.pid = Some(pid);
            entry.foreground_commands.push(ForegroundCommandSlot {
                tool_call_id: tool_call_id.to_owned(),
                round: entry.command_rounds.get(tool_call_id).copied(),
                pid,
                handoff,
                interrupt,
            });
        }
    }

    pub fn clear_foreground_command(&self, task_id: &str, pid: u32) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.foreground_commands.retain(|slot| slot.pid != pid);
            entry.pid = entry.foreground_commands.last().map(|slot| slot.pid);
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn bind_handoff_delivery(
        &self, owner: u64, task: &str, conversation: &str,
        delivery: super::tools::command_background::Delivery, stop_scope: Option<BackgroundCommandScope>,
    ) {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = turns.get_mut(task).filter(|turn| {
            turn.owner_user_id == owner && turn.conversation_id == conversation
                && !turn.cancel.is_cancelled()
        }) {
            turn.handoff_stop_scope = stop_scope;
            turn.handoff_delivery = Some(delivery);
        }
    }
    #[cfg(target_os = "linux")]
    pub(super) fn active_handoff_delivery(
        &self, owner: u64, task: &str,
    ) -> Option<super::tools::command_background::Delivery> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).get(task)
            .filter(|turn| turn.owner_user_id == owner && !turn.cancel.is_cancelled())?
            .handoff_delivery.clone()
    }

    /// Transfer a still-live command occurrence before the handoff deadline.
    /// Removal and the interrupt check share the live Turn lock.
    pub(super) fn claim_background_command(
        &self,
        owner_user_id: u64,
        task_id: &str,
        pid: u32,
        deadline: Option<Instant>,
    ) -> Option<(Instant, String, Option<BackgroundCommandScope>)> {
        let mut active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = active.get_mut(task_id).filter(|turn| turn.owner_user_id == owner_user_id)?;
        let index = turn.foreground_commands.iter().position(|slot| slot.pid == pid)?;
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) || turn.cancel.is_cancelled()
            || turn.foreground_commands[index].interrupt.is_cancelled()
        {
            return None;
        }
        turn.foreground_commands.remove(index);
        turn.pid = turn.foreground_commands.last().map(|slot| slot.pid);
        Some((now, turn.conversation_id.clone(), turn.handoff_stop_scope))
    }

    pub fn register_background_command(&self, handle: Arc<BackgroundCommandHandle>) {
        let mut bg = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        bg.retain(|_, existing| !existing.reaped.load(Ordering::SeqCst));
        bg.insert(handle.command_id.clone(), handle);
    }

    /// Publish the recovery watcher's observation without acquiring a Child
    /// or the ability to signal its process group.
    #[cfg(target_os = "linux")]
    pub(super) fn observe_recovered_background_command(
        &self, owner: u64, conversation: &str, command_id: &str, command: &str,
        pid: u32, started_at_ms: u64, supervisor_identity: &Value,
        source_scope: BackgroundCommandScope,
    ) -> Option<RecoveredBackgroundObservation> {
        let mut commands = self.background_commands.lock().unwrap_or_else(|e| e.into_inner());
        commands.retain(|_, existing| !existing.reaped.load(Ordering::SeqCst));
        let Entry::Vacant(entry) = commands.entry(command_id.to_owned()) else {
            return None;
        };
        let handle = Arc::new(BackgroundCommandHandle {
            owner_user_id: owner,
            task_id: String::new(),
            conversation_id: conversation.to_owned(),
            command_id: command_id.to_owned(),
            command: command.to_owned(),
            pid,
            started_at_ms,
            started_at: background_start_instant(started_at_ms),
            running: Arc::new(AtomicBool::new(true)),
            reaped: Arc::new(AtomicBool::new(false)),
            exit_code: Arc::new(Mutex::new(None)),
            reaper: Mutex::new(None),
            supervisor_identity: Some(supervisor_identity.clone()),
            handoff_stop: None,
            source_scope: Some(source_scope),
        });
        entry.insert(Arc::clone(&handle));
        Some(RecoveredBackgroundObservation(handle, Arc::clone(&self.background_poll_events)))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn owned_background_stop(
        &self, owner: u64, conversation: &str, command_id: &str, scope: BackgroundCommandScope,
    ) -> Option<BackgroundStopTarget> {
        let commands = self.background_commands.lock().unwrap_or_else(|e| e.into_inner());
        let handle = commands.get(command_id).filter(|handle| {
            handle.owner_user_id == owner && handle.conversation_id == conversation && handle.is_running()
        })?;
        if let Some(handoff) = &handle.handoff_stop {
            return (handoff.scope == Some(scope)).then(|| BackgroundStopTarget::Handoff(handoff.clone()));
        }
        handle.supervisor_identity.clone().map(BackgroundStopTarget::Recorded)
    }

    pub(super) fn register_direct_background_command(
        &self, owner: u64, task: &str, conversation: &str,
        launch_tracker: impl FnOnce() -> Option<Arc<BackgroundCommandHandle>>,
    ) -> bool {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if !turns.get(task).is_some_and(|turn| {
            turn.owner_user_id == owner && turn.conversation_id == conversation
                && !turn.cancel.is_cancelled()
        }) {
            return false;
        }
        let Some(handle) = launch_tracker() else { return false };
        self.register_background_command(handle);
        true
    }

    pub(super) fn owns_active_conversation(&self, owner: u64, task: &str, conversation: &str) -> bool {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).get(task)
            .is_some_and(|turn| turn.owner_user_id == owner
                && turn.conversation_id == conversation && !turn.cancel.is_cancelled())
    }

    /// Whether a Turn still owns a foreground or background command. A
    /// background command outlives its Turn's tool host, so its managed
    /// scratch may only be removed after this returns false.
    pub fn task_has_live_commands(&self, task_id: &str) -> bool {
        {
            let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            if turns
                .get(task_id)
                .is_some_and(|turn| !turn.foreground_commands.is_empty())
            {
                return true;
            }
        }
        let bg = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        bg.values()
            .any(|handle| handle.task_id == task_id && handle.is_running())
    }

    /// List running background commands strictly belonging to `owner_user_id`.
    pub fn list_background_commands_owned(&self, owner_user_id: u64) -> Vec<Value> {
        let bg = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Value> = bg
            .values()
            .filter(|cmd| cmd.owner_user_id == owner_user_id && cmd.is_running())
            .map(|cmd| cmd.to_activity_json())
            .collect();
        rows.sort_by(|a, b| a["command_id"].as_str().cmp(&b["command_id"].as_str()));
        rows
    }

    #[cfg(target_os = "linux")]
    pub(super) fn background_commands_in_conversation(
        &self, owner: u64, conversation: &str, scope: BackgroundCommandScope,
    ) -> BTreeMap<String, Value> {
        let commands = self.background_commands.lock().unwrap_or_else(|e| e.into_inner());
        commands.values().filter_map(|handle| {
            if handle.owner_user_id != owner || handle.conversation_id != conversation
                || handle.source_scope != Some(scope)
                || handle.reaped.load(Ordering::SeqCst)
            {
                return None;
            }
            let mut info = handle.to_activity_json();
            if info["status"] == "exited" {
                info["status"] = json!("publishing");
            }
            Some((handle.command_id.clone(), info))
        }).collect()
    }

    /// Reap all tracked background commands during host shutdown.
    pub fn shutdown_background_commands(&self) {
        let handles: Vec<Arc<BackgroundCommandHandle>> = {
            let mut bg = self
                .background_commands
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            bg.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            handle.terminate_and_join();
        }
    }

    /// Owner-scoped `background` handoff: transfers an active foreground
    /// command to background tracking ONLY when the running command worker
    /// confirms transfer within `deadline_unix_ms`.
    pub fn background_owned(
        &self,
        owner_user_id: u64,
        task_id: &str,
        round: u32,
        tool_call_id: &str,
        deadline_unix_ms: u64,
    ) -> Option<Value> {
        let remaining_ms = deadline_unix_ms.saturating_sub(now_unix_ms()).min(ACKNOWLEDGEMENT_MS);
        let deadline = Instant::now() + Duration::from_millis(remaining_ms);
        self.background_before(owner_user_id, task_id, round, tool_call_id, deadline)
    }

    pub fn background_command(
        &self,
        owner_user_id: u64,
        task_id: &str,
        round: u32,
        tool_call_id: &str,
    ) -> Option<Value> {
        let deadline = Instant::now() + Duration::from_millis(ACKNOWLEDGEMENT_MS);
        self.background_before(owner_user_id, task_id, round, tool_call_id, deadline)
    }

    fn background_before(
        &self,
        owner_user_id: u64,
        task_id: &str,
        round: u32,
        tool_call_id: &str,
        deadline: Instant,
    ) -> Option<Value> {
        let handoff: Result<BackgroundHandoffFn, &'static str> = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .get(task_id)
                .filter(|e| e.owner_user_id == owner_user_id)?;
            if entry.status != "running" || entry.cancel.is_cancelled() {
                Err("task_not_running")
            } else {
                match entry.foreground_commands.iter().rev().find(|slot| {
                    slot.tool_call_id == tool_call_id && slot.round == Some(round) && slot.pid > 0
                }) {
                    Some(slot) => {
                        Ok(Arc::clone(&slot.handoff))
                    }
                    _ => Err("no_active_command"),
                }
            }
        };
        match handoff {
            Err(reason) => Some(json!({
                "backgrounded": false,
                "reason": reason,
            })),
            Ok(cb) => {
                let confirmation = (Instant::now() < deadline).then(|| cb(deadline)).flatten();
                match confirmation {
                    Some(bg_id) => Some(json!({
                        "backgrounded": true,
                        "commandId": bg_id,
                    })),
                    None => Some(json!({
                        "backgrounded": false,
                        "reason": "handoff_timeout",
                    })),
                }
            }
        }
    }

    pub fn active_count(&self) -> usize {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub(super) fn begin_compaction_retry(
        &self,
        identity: &StorageIdentity,
        worker: &WorkerClaim,
        tenant: &str,
        catalog_revision: u64,
    ) {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = turns.get_mut(&identity.task_id).filter(|turn| {
            turn.attempt_id == identity.attempt_id && !turn.cancel.is_cancelled()
        }) {
            entry.compaction_retry = Some(CompactionRetry {
                generation: Arc::new(()),
                worker: worker.clone(),
                tenant: tenant.to_owned(),
                catalog_revision,
                request_id: None,
            });
        }
    }

    pub(super) fn end_compaction_retry(&self, task: &str, attempt: &str) -> Option<String> {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = turns.get_mut(task).filter(|turn| turn.attempt_id == attempt)?;
        entry.compaction_retry.take()?.request_id
    }

    fn attach_scheduled_compaction(
        &self,
        owner: u64,
        tenant: &str,
        conversation: &str,
        request_id: &str,
        verify: impl FnOnce(&StorageIdentity, &WorkerClaim, u64) -> bool,
    ) -> Option<String> {
        let (identity, snapshot) = {
            let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let mut candidates = turns.values().filter_map(|entry| {
                let retry = entry.compaction_retry.as_ref()?;
                (entry.owner_user_id == owner
                    && entry.conversation_id == conversation
                    && retry.tenant == tenant
                    && !entry.cancel.is_cancelled())
                .then_some((entry, retry))
            });
            let (entry, retry) = candidates.next()?;
            if candidates.next().is_some() {
                return None;
            }
            (
                StorageIdentity {
                    owner_user_id: owner,
                    conversation_id: conversation.to_owned(),
                    task_id: entry.task_id.clone(),
                    turn_id: entry.turn_id.clone(),
                    attempt_id: entry.attempt_id.clone(),
                },
                retry.clone(),
            )
        };
        if !verify(&identity, &snapshot.worker, snapshot.catalog_revision) {
            return None;
        }
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = turns.get_mut(&identity.task_id).filter(|entry| {
            entry.attempt_id == identity.attempt_id && !entry.cancel.is_cancelled()
        })?;
        let retry = entry.compaction_retry.as_mut()
            .filter(|retry| Arc::ptr_eq(&retry.generation, &snapshot.generation))?;
        if retry.request_id.as_deref().is_some_and(|id| id != request_id) {
            return None;
        }
        retry.request_id = Some(request_id.to_owned());
        Some(identity.attempt_id)
    }

    /// List live Turns belonging strictly to `owner_user_id`.
    pub fn list_owned(&self, owner_user_id: u64) -> Vec<Value> {
        let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Value> = guard
            .values()
            .filter(|entry| entry.owner_user_id == owner_user_id)
            .map(Self::project_task_view)
            .collect();
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        rows
    }

    fn project_task_view(entry: &ActiveTurnEntry) -> Value {
        json!({
            "id": entry.task_id,
            "conversationId": entry.conversation_id,
            "turnId": entry.turn_id,
            "attemptId": entry.attempt_id,
            "status": entry.status,
            "aborted": entry.cancel.is_cancelled(),
            "abortReason": entry.cancel.reason(),
            "pendingSteers": entry.steers.len(),
            "startedAtMs": entry.started_at_ms,
        })
    }

    /// Owner-scoped `task_view` (`{"task": ..., "workUnit": ...}` or `None`).
    pub fn task_view_owned(&self, owner_user_id: u64, task_id: &str) -> Option<Value> {
        let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get(task_id)
            .filter(|e| e.owner_user_id == owner_user_id)?;
        Some(json!({
            "task": Self::project_task_view(entry),
            "workUnit": entry.work_unit.clone().unwrap_or(Value::Null),
        }))
    }

    /// Owner-scoped `task_abort`: triggers `CancelToken::cancel` and returns
    /// `{"aborting": true, "status": <observed status>}` (or `None` if absent/foreign).
    pub fn abort_owned(&self, owner_user_id: u64, task_id: &str, reason: &str) -> Option<Value> {
        let (cancel, status) = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .get(task_id)
                .filter(|e| e.owner_user_id == owner_user_id)?;
            (entry.cancel.clone(), entry.status.clone())
        };
        cancel.cancel(reason);
        Some(json!({
            "aborting": true,
            "status": status,
        }))
    }

    /// Owner-scoped `interrupt`: triggers `CancelToken::cancel` and reports
    /// `{"interrupted": true, "pid": pid}` only when a positive PID exists, or
    /// `{"interrupted": false, "reason": ...}` without `pid` otherwise.
    pub fn interrupt_owned(
        &self,
        owner_user_id: u64,
        task_id: &str,
        reason: &str,
    ) -> Option<Value> {
        let active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = active
            .get(task_id)
            .filter(|entry| entry.owner_user_id == owner_user_id)?;
        if entry.cancel.is_cancelled() || entry.status != "running" {
            return Some(json!({"interrupted": false, "reason": "task_not_running"}));
        }
        let Some(slot) = entry.foreground_commands.last().filter(|slot| slot.pid > 0) else {
            return Some(json!({"interrupted": false, "reason": "no_active_command"}));
        };
        // A command occurrence owns this token. The Turn token is untouched.
        slot.interrupt.cancel(reason);
        Some(json!({"interrupted": true, "pid": slot.pid}))
    }

    /// Owner-scoped steer enqueue into a live Turn's FIFO queue.
    pub fn enqueue_steer(
        &self,
        owner_user_id: u64,
        task_id: &str,
        steer: Value,
    ) -> Result<usize, &'static str> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get_mut(task_id)
            .filter(|e| e.owner_user_id == owner_user_id)
            .ok_or("active turn not found for authenticated owner")?;
        entry.steers.push_back(steer);
        let pending = entry.steers.len();
        drop(guard);
        #[cfg(target_os = "linux")]
        self.background_poll_events.steer_queued(owner_user_id, task_id);
        Ok(pending)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn has_pending_steer(&self, owner: u64, task: &str, conversation: &str) -> bool {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).get(task)
            .is_some_and(|entry| entry.owner_user_id == owner
                && entry.conversation_id == conversation && !entry.steers.is_empty())
    }

    /// Drain pending steers in FIFO order for consumption at the Turn's next boundary.
    pub fn drain_steers(&self, task_id: &str) -> Vec<Value> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get_mut(task_id) {
            Some(entry) => entry.steers.drain(..).collect(),
            None => Vec::new(),
        }
    }

    /// Owner-scoped `guidance_answer`: delivers a validated response text to the
    /// active Turn and returns `{"resolved": true}` (or `None` if absent/foreign).
    pub fn resolve_guidance_owned(
        &self,
        owner_user_id: u64,
        task_id: &str,
        response: &str,
    ) -> Option<Value> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get_mut(task_id)
            .filter(|e| e.owner_user_id == owner_user_id)?;
        entry.guidance_answers.push_back(response.to_owned());
        Some(json!({"resolved": true}))
    }

    /// Drain resolved guidance answers in FIFO order for `task_id`.
    pub fn drain_guidance_answers(&self, task_id: &str) -> Vec<String> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get_mut(task_id) {
            Some(entry) => entry.guidance_answers.drain(..).collect(),
            None => Vec::new(),
        }
    }

    /// Cancel a single active Turn by `task_id` (used for storage-propagated
    /// durable cancellation signals). Drops the registry lock before invoking
    /// `CancelToken::cancel` hooks.
    pub fn cancel_task(&self, task_id: &str, reason: &str) -> bool {
        let token = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(task_id).map(|entry| entry.cancel.clone())
        };
        token.is_some_and(|cancel| cancel.cancel(reason))
    }

    /// Cancel every currently registered active Turn with `reason` (used on
    /// graceful `SIGTERM`/`SIGINT` drain). Drops the registry lock before
    /// invoking `CancelToken::cancel` hooks.
    pub fn cancel_all(&self, reason: &str) -> usize {
        let tokens: Vec<CancelToken> = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|entry| entry.cancel.clone()).collect()
        };
        let mut newly_cancelled = 0usize;
        for token in tokens {
            if token.cancel(reason) {
                newly_cancelled += 1;
            }
        }
        newly_cancelled
    }
}

// ── Owner-scoped Swarm / Subagent session registry ───────────────────────────

/// Registration descriptor for one subagent inside a live swarm session.
#[derive(Clone)]
pub struct SwarmAgentState {
    pub agent_id: String,
    pub role: String,
    pub status: String,
    pub cancel: CancelToken,
}

/// Registration descriptor for one live swarm session hosted in this process.
#[derive(Clone)]
pub struct SwarmSessionState {
    pub owner_user_id: u64,
    pub swarm_id: String,
    pub swarm_run_id: String,
    pub task_aliases: Vec<String>,
    pub active: bool,
    pub terminated: bool,
    pub awaiting_continue: bool,
    pub cancel: CancelToken,
    pub agents: Vec<SwarmAgentState>,
}

/// Owner-scoped registry of live swarm sessions for `swarm_status`,
/// `swarm_abort`, `swarm_agent_stop`, and `background_activity`.
#[derive(Default)]
pub struct SwarmSessionRegistry {
    active: Mutex<LiveSwarmSessions>,
}

#[derive(Default)]
struct LiveSwarmSessions {
    sessions: HashMap<(u64, String), SwarmSessionState>,
    // The local worker registrations that can emit settlement wakeups.
    native_members: HashMap<(u64, String), std::collections::BTreeSet<String>>,
}

impl SwarmSessionRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn register(&self, session: SwarmSessionState) {
        let mut active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        let key = (session.owner_user_id, session.swarm_id.clone());
        active.native_members.remove(&key);
        active.sessions.insert(key, session);
    }

    pub(crate) fn register_native_member(&self, mut session: SwarmSessionState, agent_id: &str) {
        let Some(index) = session.agents.iter().position(|agent| agent.agent_id == agent_id) else {
            return;
        };
        let mut active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        let key = (session.owner_user_id, session.swarm_id.clone());
        let Some(current) = active.sessions.get_mut(&key).filter(|entry| entry.swarm_run_id == session.swarm_run_id) else {
            active.sessions.insert(key.clone(), session);
            active.native_members.insert(key, [agent_id.to_owned()].into());
            return;
        };
        for alias in session.task_aliases {
            if !current.task_aliases.contains(&alias) {
                current.task_aliases.push(alias);
            }
        }
        let mut member = session.agents.remove(index);
        if current.terminated {
            drop(active);
            member.cancel.cancel("swarm_abort");
            return;
        }
        let Some(previous) = current.agents.iter_mut().find(|agent| agent.agent_id == agent_id) else {
            return;
        };
        // A sibling can expose this member's durable start before its own token
        // is registered. Preserve a Stop already accepted against that roster.
        let accepted_stop = (previous.status == "stopped").then(|| {
            member.status = previous.status.clone();
            member.cancel.clone()
        });
        *previous = member;
        active.native_members.entry(key).or_default().insert(agent_id.to_owned());
        drop(active);
        if let Some(cancel) = accepted_stop {
            cancel.cancel("swarm_agent_stop");
        }
    }

    pub(crate) fn settle_native_member(
        &self, owner_user_id: u64, swarm_id: &str, run: &str, agent_id: &str, status: &str,
    ) {
        let mut active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        let key = (owner_user_id, swarm_id.to_owned());
        if let Some(agent) = active.sessions.get_mut(&key)
            .filter(|session| session.swarm_run_id == run)
            .and_then(|session| session.agents.iter_mut().find(|agent| agent.agent_id == agent_id))
        {
            agent.status = status.to_owned();
            if let Some(members) = active.native_members.get_mut(&key) {
                members.remove(agent_id);
            }
        }
    }

    pub fn unregister(&self, owner_user_id: u64, swarm_id: &str) -> bool {
        let mut active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        let key = (owner_user_id, swarm_id.to_owned());
        active.native_members.remove(&key);
        active.sessions.remove(&key).is_some()
    }

    pub(crate) fn unregister_run(&self, owner_user_id: u64, swarm_id: &str, run: &str) -> bool {
        let mut active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        let key = (owner_user_id, swarm_id.to_owned());
        if active.sessions.get(&key).is_some_and(|session| session.swarm_run_id == run) {
            active.native_members.remove(&key);
            active.sessions.remove(&key);
            return true;
        }
        false
    }

    fn find_owned_mut<'a>(
        map: &'a mut HashMap<(u64, String), SwarmSessionState>,
        owner_user_id: u64,
        key: &str,
    ) -> Option<&'a mut SwarmSessionState> {
        let exact = (owner_user_id, key.to_owned());
        if map.contains_key(&exact) {
            return map.get_mut(&exact);
        }
        let mut candidates = map.values_mut().filter(|s| {
            s.owner_user_id == owner_user_id && !s.terminated
                && (s.swarm_run_id == key || s.task_aliases.iter().any(|alias| alias == key))
        });
        let session = candidates.next()?;
        candidates.next().is_none().then_some(session)
    }

    fn project_status(session: &SwarmSessionState) -> Value {
        let agents: Vec<Value> = session
            .agents
            .iter()
            .map(|a| {
                json!({
                    "agent_id": a.agent_id,
                    "role": a.role,
                    "status": a.status,
                    "aborted": a.cancel.is_cancelled(),
                })
            })
            .collect();
        json!({
            "active": session.active && !session.terminated,
            "known": true,
            "terminated": session.terminated,
            "awaitingContinue": session.awaiting_continue,
            "swarm_id": session.swarm_id,
            "swarm_run_id": session.swarm_run_id,
            "agents": agents,
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn observes_native_members(
        &self, owner: u64, key: &str, run: &str, agents: &[&str],
    ) -> bool {
        let active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        let key = (owner, key.to_owned());
        // A whole-run abort stops admission, but registered Workers still
        // own publication until their terminal outcomes commit.
        active.sessions.get(&key).is_some_and(|session| {
            session.swarm_run_id == run
                && active.native_members.get(&key).is_some_and(|members| {
                    agents.iter().all(|id| members.contains(*id))
                })
        })
    }

    pub fn status_owned(&self, owner_user_id: u64, key: &str) -> Option<Value> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let session = Self::find_owned_mut(&mut active.sessions, owner_user_id, key)?;
        Some(Self::project_status(session))
    }

    pub fn abort_owned(&self, owner_user_id: u64, key: &str) -> Option<Value> {
        let tokens: Vec<CancelToken> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let session = Self::find_owned_mut(&mut active.sessions, owner_user_id, key)?;
            session.active = false;
            session.terminated = true;
            let mut list = vec![session.cancel.clone()];
            for agent in &mut session.agents {
                if agent.status == "running" || agent.status == "queued" {
                    agent.status = "stopped".to_owned();
                }
                list.push(agent.cancel.clone());
            }
            list
        };
        for token in tokens {
            token.cancel("swarm_abort");
        }
        Some(json!({"aborted": true}))
    }

    pub fn stop_agent_owned(
        &self,
        owner_user_id: u64,
        swarm_run_id: &str,
        agent_id: &str,
    ) -> Option<Value> {
        let action: Result<CancelToken, String> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let mut owned = active.sessions.values_mut().filter(|session| {
                session.owner_user_id == owner_user_id
                    && session.swarm_run_id == swarm_run_id
                    && session.active
                    && !session.terminated
            });
            let session = owned.next()?;
            if owned.next().is_some() {
                return None;
            }
            let agent = session.agents.iter_mut().find(|a| a.agent_id == agent_id)?;
            if agent.status == "running" && !agent.cancel.is_cancelled() {
                agent.status = "stopped".to_owned();
                Ok(agent.cancel.clone())
            } else {
                Err(agent.status.clone())
            }
        };
        match action {
            Ok(cancel) => {
                cancel.cancel("swarm_agent_stop");
                Some(json!({"stopped": true, "status": "stopped"}))
            }
            Err(status) => Some(json!({
                "stopped": false,
                "reason": "not_running",
                "status": status,
            })),
        }
    }

    pub fn list_active_owned(&self, owner_user_id: u64) -> Vec<Value> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Value> = active.sessions
            .values()
            .filter(|s| s.owner_user_id == owner_user_id && s.active && !s.terminated)
            .map(|session| {
                let mut activity = Self::project_status(session);
                activity["swarm_key"] = json!(session.swarm_id);
                activity["swarm_id"] = json!(session.swarm_run_id);
                activity
            })
            .collect();
        rows.sort_by(|a, b| a["swarm_id"].as_str().cmp(&b["swarm_id"].as_str()));
        rows
    }

    pub fn cancel_all(&self, reason: &str) {
        let tokens: Vec<CancelToken> = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for session in active.sessions.values_mut() {
                session.active = false;
                session.terminated = true;
                out.push(session.cancel.clone());
                for agent in &mut session.agents {
                    out.push(agent.cancel.clone());
                }
            }
            out
        };
        for token in tokens {
            token.cancel(reason);
        }
    }
}

use tofu_contracts::live_guidance::{LiveGuidanceCommand, LiveGuidanceTarget};

// ── Owner-scoped Pending Human-Gate Registry ─────────────────────────────────

type HumanGateCommit = Box<dyn Fn(&str, Option<&LiveGuidanceCommand>) -> Result<Value, super::ports::StoreError> + Send + Sync>;

struct HumanGateSlot {
    target: Option<LiveGuidanceTarget>,
    commit: Option<HumanGateCommit>,
    cancel: CancelToken,
    answer: Mutex<Option<String>>,
    answered: Condvar,
}

/// Owner-scoped registry of pending human guidance gates that block a Turn
/// until resolved via `command_control_v1` `guidance_answer`.
#[derive(Default)]
pub struct PendingHumanGateRegistry {
    gates: Mutex<HashMap<(u64, String), Arc<HumanGateSlot>>>,
}

impl PendingHumanGateRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Open one pending gate for an owner and guidance ID. An existing waiter
    /// keeps its registration until an answer arrives or the waiter drops.
    pub fn open_gate(
        self: &Arc<Self>,
        owner_user_id: u64,
        guidance_id: impl Into<String>,
        cancel: &CancelToken,
    ) -> Option<HumanGateWaiter> {
        self.register_gate(owner_user_id, guidance_id.into(), cancel, None, None)
    }

    pub(crate) fn open_scoped_gate(
        self: &Arc<Self>,
        owner_user_id: u64,
        guidance_id: String,
        cancel: &CancelToken,
        target: Option<LiveGuidanceTarget>,
        commit: HumanGateCommit,
    ) -> Option<HumanGateWaiter> {
        self.register_gate(owner_user_id, guidance_id, cancel, target, Some(commit))
    }

    fn register_gate(
        self: &Arc<Self>,
        owner_user_id: u64,
        guidance_id: String,
        cancel: &CancelToken,
        target: Option<LiveGuidanceTarget>,
        commit: Option<HumanGateCommit>,
    ) -> Option<HumanGateWaiter> {
        let key = (owner_user_id, guidance_id);
        let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        let Entry::Vacant(entry) = gates.entry(key.clone()) else {
            return None;
        };
        let slot = Arc::new(HumanGateSlot {
            target,
            commit,
            cancel: cancel.clone(),
            answer: Mutex::new(None),
            answered: Condvar::new(),
        });
        entry.insert(Arc::clone(&slot));
        Some(HumanGateWaiter {
            registry: Arc::downgrade(self),
            key,
            slot,
        })
    }

    /// Deliver the first answer to the owner's still-pending waiter.
    pub fn resolve_owned(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
    ) -> Option<Value> {
        self.answer_owned(owner_user_id, guidance_id, response).ok().flatten()
    }

    /// Commit a scoped answer before waking the tool. A refused write leaves
    /// the active question available for an owner retry.
    pub fn answer_owned(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Option<Value>, super::ports::StoreError> {
        self.answer_gate(owner_user_id, guidance_id, response, None)
    }

    /// Only the exact tenant and Turn registered by the running ask_human can receive this command.
    pub fn answer_attended(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
        command: &LiveGuidanceCommand,
    ) -> Result<Option<Value>, super::ports::StoreError> {
        self.answer_gate(owner_user_id, guidance_id, response, Some(command))
    }

    fn answer_gate(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
        command: Option<&LiveGuidanceCommand>,
    ) -> Result<Option<Value>, super::ports::StoreError> {
        let key = (owner_user_id, guidance_id.to_owned());
        let slot = self.gates.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
        let Some(slot) = slot else { return Ok(None) };
        if command.is_some_and(|command| !command.is_valid() || slot.target.as_ref() != Some(&command.target)) {
            return Ok(None);
        }
        let mut answer = slot.answer.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.gates.lock().unwrap_or_else(|e| e.into_inner())
            .get(&key).is_some_and(|active| Arc::ptr_eq(active, &slot));
        if !current {
            return Ok(None);
        }
        if slot.cancel.is_cancelled() {
            self.gates.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            return Ok(None);
        }
        let receipt = slot.commit.as_ref().map(|commit| commit(response, command)).transpose()?;
        self.gates.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        *answer = Some(response.to_owned());
        slot.answered.notify_all();
        Ok(Some(if command.is_some() {
            json!({"resolved": true, "acceptance":receipt})
        } else {
            json!({"resolved": true})
        }))
    }
}

pub struct HumanGateWaiter {
    registry: Weak<PendingHumanGateRegistry>,
    key: (u64, String),
    slot: Arc<HumanGateSlot>,
}

impl HumanGateWaiter {
    pub fn wait_timeout(&self, timeout: Duration) -> Option<String> {
        let guard = self.slot.answer.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .slot
            .answered
            .wait_timeout_while(guard, timeout, |answer| answer.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }
}

impl Drop for HumanGateWaiter {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let _answer = self.slot.answer.lock().unwrap_or_else(|e| e.into_inner());
            let mut gates = registry.gates.lock().unwrap_or_else(|e| e.into_inner());
            if gates
                .get(&self.key)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.slot))
            {
                gates.remove(&self.key);
            }
        }
    }
}

// ── Live `tofu_storage_rpc_seconds` histogram observer ───────────────────────

/// Exact bucket boundaries from `lib/observability.py::_STORAGE_BUCKETS`.
pub const STORAGE_RPC_BUCKETS: [f64; 13] = [
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];

#[derive(Default)]
struct HistogramSeries {
    bucket_counts: [u64; 13],
    sum: f64,
    count: u64,
}

/// Implements `tofu_storage_client::StorageObserver` and exports exact
/// `command_control_v1` `storage_rpc_metrics` cumulative histogram rows.
#[derive(Default)]
pub struct StorageRpcMetricsObserver {
    series: Mutex<BTreeMap<(String, String, String), HistogramSeries>>,
}

impl StorageRpcMetricsObserver {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> Vec<Value> {
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .map(|((kind, operation, outcome), stats)| {
                let mut cumulative = Vec::with_capacity(STORAGE_RPC_BUCKETS.len());
                let mut acc = 0u64;
                for c in stats.bucket_counts {
                    acc += c;
                    cumulative.push(acc);
                }
                let mut labels = Map::new();
                labels.insert("kind".into(), json!(kind));
                labels.insert("operation".into(), json!(operation));
                labels.insert("outcome".into(), json!(outcome));
                if outcome == "error" {
                    labels.insert("code".into(), json!("database_internal"));
                }
                json!({
                    "labels": Value::Object(labels),
                    "buckets": STORAGE_RPC_BUCKETS,
                    "counts": cumulative,
                    "sum": stats.sum,
                    "count": stats.count,
                })
            })
            .collect()
    }
}

impl StorageObserver for StorageRpcMetricsObserver {
    fn rpc(
        &self,
        kind: &str,
        operation: &str,
        elapsed: Duration,
        outcome: &str,
        _code: &str,
        _command_id: Option<&str>,
        _attempts: u32,
    ) {
        let seconds = elapsed.as_secs_f64();
        let norm_outcome = match outcome {
            "success" | "error" | "cancelled" => outcome,
            _ => "error",
        };
        let key = (
            kind.to_owned(),
            operation.to_owned(),
            norm_outcome.to_owned(),
        );
        let mut map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key).or_default();
        entry.sum += seconds;
        entry.count += 1;
        for (idx, &bound) in STORAGE_RPC_BUCKETS.iter().enumerate() {
            if seconds <= bound {
                entry.bucket_counts[idx] += 1;
                break;
            }
        }
    }
}

/// Authenticated, contract-validated `command_control_v1` request.
#[derive(Clone, PartialEq)]
pub struct ControlRequest {
    pub request_id: String,
    pub owner_id: u64,
    pub method: String,
    pub task_id: String,
    pub params: Map<String, Value>,
    pub deadline_unix_ms: u64,
}

impl fmt::Debug for ControlRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlRequest")
            .field("request_id", &self.request_id)
            .field("owner_id", &self.owner_id)
            .field("method", &self.method)
            .field("task_id", &self.task_id)
            .field("deadline_unix_ms", &self.deadline_unix_ms)
            .finish_non_exhaustive()
    }
}

/// Control execution port injected into [`CommandControlServer`].
pub trait ControlHandler: Send + Sync + 'static {
    fn handle(&self, request: &ControlRequest, closing: bool) -> Result<Value, String>;

    fn handle_paper_build(
        &self,
        request: &ControlRequest,
        _cancel: &CancelToken,
    ) -> Result<Value, String> {
        self.handle(request, false)
    }
}

/// Optional source pin metadata for `retained_source_fingerprint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedSourceFingerprint {
    pub source_sha256: String,
    pub source_files: u64,
}

pub type McpReconcileCallback = Arc<dyn Fn(u64, String, String) + Send + Sync>;
pub type ManualDetectCallback =
    Arc<dyn Fn(u64, &str, &str, &str, &str, &str) -> (Option<bool>, String) + Send + Sync>;
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;
pub type ShutdownCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type ChannelWakeCallback = Arc<dyn Fn() + Send + Sync>;

pub type GitHubAccountProbe = Arc<dyn Fn(u64, Value) -> Result<Value, String> + Send + Sync>;

struct OwnerChannelEntry {
    channel: String,
    wake: ChannelWakeCallback,
}

/// Full resident control handler wired to [`ActiveTurnRegistry`],
/// [`SwarmSessionRegistry`], [`PendingHumanGateRegistry`],
/// [`StorageRpcMetricsObserver`], and optional [`StorageV2Client`] / host hooks.
pub struct ResidentControlHandler {
    pub registry: Arc<ActiveTurnRegistry>,
    pub swarms: Arc<SwarmSessionRegistry>,
    pub human_gates: Arc<PendingHumanGateRegistry>,
    pub storage_metrics: Arc<StorageRpcMetricsObserver>,
    pub source_fingerprint: Option<RetainedSourceFingerprint>,
    pub hosted_channels: Mutex<Vec<String>>,
    owner_channels: Mutex<HashMap<u64, Vec<OwnerChannelEntry>>>,
    github_account_probe: OnceLock<GitHubAccountProbe>,
    device_policy_cache: Mutex<HashMap<u64, Value>>,
    pub device_policy_invalidations: AtomicUsize,
    mcp_reconcile_log: Mutex<Vec<(u64, String, String)>>,
    mcp_reconcile_hook: Mutex<Option<McpReconcileCallback>>,
    mcp_catalog: OnceLock<Arc<super::tools::McpHostClient>>,
    manual_detect_hook: Mutex<Option<ManualDetectCallback>>,
    storage_client: OnceLock<Arc<StorageV2Client>>,
    durable_job_kinds: OnceLock<Vec<&'static str>>,
    wake_hook: OnceLock<WakeCallback>,
    shutdown_hook: OnceLock<ShutdownCallback>,
    endpoint: OnceLock<ControlEndpoint>,
    browser: OnceLock<Arc<tofu_browser::bridge::BrowserBridge>>,
    started_at_ms: u64,
    steer_seq: AtomicU64,
}

impl ResidentControlHandler {
    pub fn new(registry: Arc<ActiveTurnRegistry>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            swarms: SwarmSessionRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            storage_metrics: StorageRpcMetricsObserver::new(),
            source_fingerprint: None,
            hosted_channels: Mutex::new(Vec::new()),
            owner_channels: Mutex::new(HashMap::new()),
            github_account_probe: OnceLock::new(),
            device_policy_cache: Mutex::new(HashMap::new()),
            device_policy_invalidations: AtomicUsize::new(0),
            mcp_reconcile_log: Mutex::new(Vec::new()),
            mcp_reconcile_hook: Mutex::new(None),
            mcp_catalog: OnceLock::new(),
            manual_detect_hook: Mutex::new(None),
            storage_client: OnceLock::new(),
            durable_job_kinds: OnceLock::new(),
            wake_hook: OnceLock::new(),
            shutdown_hook: OnceLock::new(),
            endpoint: OnceLock::new(),
            browser: OnceLock::new(),
            started_at_ms: now_unix_ms(),
            steer_seq: AtomicU64::new(1),
        })
    }

    pub fn with_source_fingerprint(
        registry: Arc<ActiveTurnRegistry>,
        fingerprint: RetainedSourceFingerprint,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            swarms: SwarmSessionRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            storage_metrics: StorageRpcMetricsObserver::new(),
            source_fingerprint: Some(fingerprint),
            hosted_channels: Mutex::new(Vec::new()),
            owner_channels: Mutex::new(HashMap::new()),
            github_account_probe: OnceLock::new(),
            device_policy_cache: Mutex::new(HashMap::new()),
            device_policy_invalidations: AtomicUsize::new(0),
            mcp_reconcile_log: Mutex::new(Vec::new()),
            mcp_reconcile_hook: Mutex::new(None),
            mcp_catalog: OnceLock::new(),
            manual_detect_hook: Mutex::new(None),
            storage_client: OnceLock::new(),
            durable_job_kinds: OnceLock::new(),
            wake_hook: OnceLock::new(),
            shutdown_hook: OnceLock::new(),
            endpoint: OnceLock::new(),
            browser: OnceLock::new(),
            started_at_ms: now_unix_ms(),
            steer_seq: AtomicU64::new(1),
        })
    }

    fn bind_once<T>(slot: &OnceLock<T>, name: &'static str, value: T) -> bool {
        if slot.set(value).is_err() {
            eprintln!("resident: ignoring duplicate {name} binding");
            return false;
        }
        true
    }

    /// Bind the listening loopback endpoint after `CommandControlServer::start`
    /// so `health` RPCs report exact `serviceId`, `host`, and `port`.
    pub fn bind_endpoint(&self, endpoint: ControlEndpoint) {
        Self::bind_once(&self.endpoint, "endpoint", endpoint);
    }

    /// Bind the authoritative `StorageV2Client` for storage-backed RPCs (`wake`,
    /// `manual_detect`, metrics observer).
    pub fn bind_browser(&self, browser: Arc<tofu_browser::bridge::BrowserBridge>) {
        Self::bind_once(&self.browser, "browser", browser);
    }

    pub fn bind_github_account_probe(&self, probe: GitHubAccountProbe) {
        Self::bind_once(&self.github_account_probe, "github_account_probe", probe);
    }

    pub fn bind_storage_client(&self, client: Arc<StorageV2Client>) {
        if Self::bind_once(&self.storage_client, "storage_client", Arc::clone(&client)) {
            client.set_observer(Arc::clone(&self.storage_metrics) as Arc<dyn StorageObserver>);
        }
    }

    pub(super) fn bind_durable_job_kinds(&self, kinds: &[&'static str]) {
        Self::bind_once(&self.durable_job_kinds, "durable_job_kinds", kinds.to_vec());
    }

    /// Bind a wake callback invoked by the resident `wake` RPC to unblock `worker_watch`.
    pub fn bind_wake_hook(&self, hook: WakeCallback) {
        Self::bind_once(&self.wake_hook, "wake_hook", hook);
    }

    /// Bind a shutdown callback invoked by the resident `shutdown` RPC to trigger clean drain.
    pub fn bind_shutdown_hook(&self, hook: ShutdownCallback) {
        Self::bind_once(&self.shutdown_hook, "shutdown_hook", hook);
    }

    pub fn bind_mcp_catalog(&self, client: Arc<super::tools::McpHostClient>) {
        Self::bind_once(&self.mcp_catalog, "mcp_catalog", client);
    }

    /// Bind an async MCP reconciliation worker callback (invoked on a fresh
    /// thread so `mcp_reconcile` acknowledges queueing immediately).
    pub fn set_mcp_reconcile_hook(&self, hook: McpReconcileCallback) {
        *self
            .mcp_reconcile_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Bind a primary scheduler `manual_detect` callback.
    pub fn set_manual_detect_hook(&self, hook: ManualDetectCallback) {
        *self
            .manual_detect_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Register a live owner-scoped channel executor for `channel_outbox_state` / `channel_outbox_wake`.
    pub fn register_channel_executor(
        &self,
        owner_user_id: u64,
        channel: impl Into<String>,
        wake: ChannelWakeCallback,
    ) {
        self.owner_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(owner_user_id)
            .or_default()
            .push(OwnerChannelEntry {
                channel: channel.into(),
                wake,
            });
    }

    /// Populate per-owner cached device policy (evicted synchronously by `device_policy_reconcile`).
    pub fn cache_device_policy(&self, owner_user_id: u64, policy: Value) {
        self.device_policy_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owner_user_id, policy);
    }

    pub fn cached_device_policy(&self, owner_user_id: u64) -> Option<Value> {
        self.device_policy_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner_user_id)
            .cloned()
    }

    pub fn recorded_mcp_reconciles(&self) -> Vec<(u64, String, String)> {
        self.mcp_reconcile_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl ControlHandler for ResidentControlHandler {
    fn handle(&self, request: &ControlRequest, closing: bool) -> Result<Value, String> {
        if matches!(request.method.as_str(), "swarm_status" | "swarm_agent_stop" | "swarm_abort") {
            if let Some(tenant) = request.params.get("tenantId") {
                let storage = self.storage_client.get().ok_or("control_unavailable")?;
                if tenant.as_u64() != storage.tenant_id() {
                    return Err("control_refused".into());
                }
            }
        }
        match request.method.as_str() {
            "health" => {
                let (service_id, host, port) = match self.endpoint.get() {
                    Some(ep) => (ep.service_id.as_str(), ep.host.as_str(), ep.port),
                    None => ("", "127.0.0.1", 0),
                };
                let storage_scope = self.storage_client.get().filter(|client| {
                    !closing && client.owner_id() == request.owner_id
                });
                let durable_jobs = storage_scope.zip(self.durable_job_kinds.get()).map(|(client, kinds)| {
                    let (host, port) = client.endpoint();
                    json!({"storageEndpoint":[host,port],"storageTenantId":client.tenant_id(),"kinds":kinds})
                });
                Ok(json!({
                    "state": if closing { "closing" } else { "ready" },
                    "durableJobs": durable_jobs,
                    "serviceId": service_id,
                    "host": host,
                    "port": port,
                    "pid": std::process::id(),
                    "activeTurns": self.registry.active_count(),
                    "startedAtMs": self.started_at_ms,
                    "implementation": "rust",
                }))
            }
            "active_turns" => Ok(json!({
                "turns": self.registry.list_owned(request.owner_id),
            })),
            "scheduled_compaction_hint" => {
                let tenant = request.params["tenantId"].as_str().ok_or("control_refused")?;
                let conversation = request.params["conversationId"].as_str().ok_or("control_refused")?;
                let marker = request.params["requestId"].as_str().ok_or("control_refused")?;
                let Some(client) = self.storage_client.get().filter(|client| {
                    !closing && client.owner_id() == request.owner_id
                }) else {
                    return Ok(Value::Null);
                };
                Ok(self.registry.attach_scheduled_compaction(
                    request.owner_id, tenant, conversation, marker, |identity, worker, revision| {
                        super::serve::verify_scheduled_compaction_hint(
                            client, identity, worker, tenant, marker, revision,
                        )
                    },
                ).map_or(Value::Null, |attempt| json!({"requestId": marker, "attemptId": attempt})))
            }
            "wake" => {
                let mut dispatched_attempt_id = Value::Null;
                if let Some(attempt_id) = request
                    .params
                    .get("attemptId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let Some(client) = self.storage_client.get() else {
                        return Err("control_unavailable".to_owned());
                    };
                    if client.owner_id() != request.owner_id {
                        return Err("control_refused".to_owned());
                    }
                    let cmd_id = format!("ctrl-wake:{}:{attempt_id}", request.request_id);
                    let dispatch = dispatch_attempt_worker(
                        client,
                        request.owner_id,
                        attempt_id,
                        now_unix_ms(),
                        &cmd_id,
                    )
                    .map_err(|_| "control_failed".to_owned())?;
                    let expected_task = format!("conversation-attempt:{attempt_id}");
                    if dispatch["attempt"]["attemptId"] != attempt_id
                        || dispatch["attempt"]["taskId"] != expected_task
                        || dispatch["job"]["taskId"] != expected_task
                    {
                        return Err("control_failed".into());
                    }
                    dispatched_attempt_id = json!(attempt_id);
                }
                if let Some(hook) = self.wake_hook.get() {
                    hook();
                }
                Ok(json!({
                    "woken": true,
                    "dispatchedAttemptId": dispatched_attempt_id,
                }))
            }
            "shutdown" => {
                let reason = request
                    .params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("control_shutdown");
                let active = self.registry.active_count();
                if let Some(hook) = self.shutdown_hook.get() {
                    hook(reason);
                } else {
                    self.registry.cancel_all(reason);
                    self.swarms.cancel_all(reason);
                }
                Ok(json!({
                    "draining": true,
                    "activeTurns": active,
                }))
            }
            "abort" => {
                let reason = request
                    .params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("user_abort");
                Ok(self
                    .registry
                    .abort_owned(request.owner_id, &request.task_id, reason)
                    .unwrap_or(Value::Null))
            }
            "steer" => {
                let text = request
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "control_refused".to_owned())?;
                let command_id = request
                    .params
                    .get("commandId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "ctrl-{}-{}",
                            std::process::id(),
                            self.steer_seq.fetch_add(1, Ordering::Relaxed)
                        )
                    });
                let block_id = format!("{STEER_BLOCK_PREFIX}{command_id}");
                let record = json!({
                    "blockId": block_id,
                    "commandId": command_id,
                    "count": 1,
                    "previews": [{"text": py_prefix(text, INJECTION_PREVIEW_CHARS)}],
                    "author": {"actor": "human", "text": text},
                    "deliveryState": "pending",
                });
                match self
                    .registry
                    .enqueue_steer(request.owner_id, &request.task_id, record)
                {
                    Ok(pending) => Ok(json!({
                        "steered": true,
                        "pending": pending,
                        "blockId": block_id,
                        "commandId": command_id,
                    })),
                    Err(_) => Ok(Value::Null),
                }
            }
            "task_view" => Ok(self
                .registry
                .task_view_owned(request.owner_id, &request.task_id)
                .unwrap_or(Value::Null)),
            "task_abort" => Ok(self
                .registry
                .abort_owned(request.owner_id, &request.task_id, "user_abort")
                .unwrap_or(Value::Null)),
            "interrupt" => Ok(self
                .registry
                .interrupt_owned(request.owner_id, &request.task_id, "user_abort")
                .unwrap_or(Value::Null)),
            "background" => {
                let round = request.params.get("round_num").and_then(Value::as_u64)
                    .and_then(|round| u32::try_from(round).ok())
                    .ok_or_else(|| "control_refused".to_owned())?;
                let tool_call_id = request
                    .params
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "control_refused".to_owned())?;
                Ok(self
                    .registry
                    .background_owned(
                        request.owner_id,
                        &request.task_id,
                        round,
                        tool_call_id,
                        request.deadline_unix_ms,
                    )
                    .unwrap_or(Value::Null))
            }
            "swarm_abort" => Ok(self
                .swarms
                .abort_owned(request.owner_id, &request.task_id)
                .unwrap_or(Value::Null)),
            "swarm_agent_stop" => {
                let agent_id = request
                    .params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "control_refused".to_owned())?;
                Ok(self
                    .swarms
                    .stop_agent_owned(request.owner_id, &request.task_id, agent_id)
                    .unwrap_or(Value::Null))
            }
            "swarm_status" => {
                Ok(self.swarms.status_owned(request.owner_id, &request.task_id).unwrap_or(Value::Null))
            }
            "browser_poll" | "browser_status" => {
                use tofu_browser::bridge::BridgePort;
                let browser = self.browser.get().ok_or("browser_bridge_unavailable")?;
                let result = if request.method == "browser_poll" {
                    browser.poll(request.owner_id, &Value::Object(request.params.clone()))
                } else {
                    browser.status(request.owner_id)
                };
                result.map_err(|error| error.code().to_owned())
            }
            "browser_cookie_presence" => {
                use tofu_browser::bridge::{BridgePort, CookiePresenceRequest};
                let browser = self.browser.get().ok_or("browser_bridge_unavailable")?;
                let params = CookiePresenceRequest::from_wire(&request.params)
                    .ok_or("invalid_browser_poll")?;
                let presence = browser.clone().cookie_presence(request.owner_id, params)
                    .map_err(|error| error.code().to_owned())?;
                Ok(presence.to_wire())
            }
            "client_tool_result" => Ok(if self.registry.resolve_client_tool(
                request.owner_id, &request.task_id, &request.params,
            ) {
                json!({"resolved": true})
            } else {
                Value::Null
            }),
            "stdin_response" => {
                let line = request.params.get("input").and_then(Value::as_str);
                Ok(if self.registry.respond_to_command_stdin(request.owner_id, &request.task_id, line) {
                    json!({"resolved": true})
                } else {
                    Value::Null
                })
            }
            "guidance_answer" => {
                let response = request
                    .params
                    .get("response")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(command) = request.params.get("liveCommand") {
                    let command: LiveGuidanceCommand = serde_json::from_value(command.clone()).map_err(|_| "invalid_request")?;
                    return self.human_gates.answer_attended(request.owner_id, &request.task_id, response, &command)
                        .map(|answer| answer.unwrap_or(Value::Null)).map_err(|error| error.code);
                }
                if let Some(res) =
                    self.human_gates
                        .answer_owned(request.owner_id, &request.task_id, response)
                        .map_err(|error| error.code)?
                {
                    return Ok(res);
                }
                Ok(self
                    .registry
                    .resolve_guidance_owned(request.owner_id, &request.task_id, response)
                    .unwrap_or(Value::Null))
            }
            "background_activity" => Ok(json!({
                "swarms": self.swarms.list_active_owned(request.owner_id),
                "backgroundCommands": self.registry.list_background_commands_owned(request.owner_id),
            })),
            "storage_rpc_metrics" => Ok(json!({
                "histograms": self.storage_metrics.snapshot(),
            })),
            "mcp_catalog_snapshot" | "mcp_connect_configured" | "mcp_disconnect_configured"
            | "mcp_replace_tool_filter" | "mcp_remove_configured" => {
                let storage = self.storage_client.get().ok_or("control_unavailable")?;
                let tenant = request.params.get("tenantId").and_then(Value::as_u64);
                if closing || request.owner_id != storage.owner_id() || tenant != storage.tenant_id() {
                    return Err("control_unavailable".to_owned());
                }
                let max_budget = Duration::from_millis(ACKNOWLEDGEMENT_MS) + reply_work_budget(&request.method);
                let budget = Duration::from_millis(request.deadline_unix_ms.saturating_sub(now_unix_ms()))
                    .min(max_budget);
                if budget.is_zero() {
                    return Err("control_unavailable".to_owned());
                }
                let mcp = self.mcp_catalog.get().ok_or("control_unavailable")?;
                let name = request.params.get("server").and_then(Value::as_str);
                let result = match request.method.as_str() {
                    "mcp_connect_configured" => mcp.connect_configured(request.owner_id, name, budget),
                    "mcp_disconnect_configured" => mcp.disconnect_configured(request.owner_id, name, budget),
                    "mcp_remove_configured" => mcp.remove_saved_server(
                        request.owner_id, name.ok_or("invalid_request")?, budget,
                    ),
                    "mcp_replace_tool_filter" => {
                        let name = name.ok_or("invalid_request")?;
                        let tools: Vec<String> = serde_json::from_value(request.params["disabled_tools"].clone())
                            .map_err(|_| "invalid_request")?;
                        mcp.replace_tool_filter(request.owner_id, name, &tools, budget)
                    }
                    _ => match request.params.get("view").and_then(Value::as_str) {
                        Some("settings") => mcp.settings_snapshot(request.owner_id, budget),
                        view => mcp.live_catalog_snapshot(request.owner_id, budget, view == Some("management")),
                    },
                };
                result.map_err(|_| "control_unavailable".to_owned())
            }
            "mcp_reconcile" => {
                if closing {
                    return Ok(json!({"scheduled": false}));
                }
                let server = request
                    .params
                    .get("server")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let action = request
                    .params
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.mcp_reconcile_log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((request.owner_id, server.clone(), action.clone()));
                let hook = self
                    .mcp_reconcile_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cb) = hook {
                    let owner = request.owner_id;
                    thread::spawn(move || cb(owner, server, action));
                }
                Ok(json!({
                    "scheduled": true,
                }))
            }
            "device_policy_reconcile" => {
                self.device_policy_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request.owner_id);
                self.device_policy_invalidations
                    .fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "applied": true,
                }))
            }
            "channel_github_account_probe" => {
                let probe = self
                    .github_account_probe
                    .get()
                    .ok_or("control_unavailable")?;
                probe(request.owner_id, Value::Object(request.params.clone()))
            }
            "channel_outbox_wake" => {
                let wakes: Vec<ChannelWakeCallback> = {
                    let map = self
                        .owner_channels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    map.get(&request.owner_id)
                        .map(|list| list.iter().map(|e| Arc::clone(&e.wake)).collect())
                        .unwrap_or_default()
                };
                if !wakes.is_empty() {
                    for wake in wakes {
                        wake();
                    }
                    return Ok(json!({"woken": true}));
                }
                let has_channels = !self
                    .hosted_channels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
                Ok(json!({"woken": has_channels}))
            }
            "channel_outbox_state" => {
                let mut channels: Vec<String> = {
                    let map = self
                        .owner_channels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    map.get(&request.owner_id)
                        .map(|list| list.iter().map(|e| e.channel.clone()).collect())
                        .unwrap_or_default()
                };
                channels.extend(
                    self.hosted_channels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .cloned(),
                );
                channels.sort();
                channels.dedup();
                Ok(json!({"channels": channels}))
            }
            "retained_source_fingerprint" => match &self.source_fingerprint {
                Some(pin) => Ok(json!({
                    "sourceSha256": pin.source_sha256,
                    "sourceFiles": pin.source_files,
                })),
                None => Err("control_unavailable".into()),
            },
            "manual_detect" => {
                let conv_id = request.params["conversation_id"].as_str().unwrap_or("");
                let turn_id = request.params["turn_id"].as_str().unwrap_or("");
                let attempt_id = request.params["attempt_id"].as_str().unwrap_or("");
                let schedule_id = request.params["schedule_id"].as_str().unwrap_or("");
                let hook = self
                    .manual_detect_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cb) = hook {
                    let (success, result) = cb(
                        request.owner_id,
                        &request.task_id,
                        conv_id,
                        turn_id,
                        attempt_id,
                        schedule_id,
                    );
                    let bounded = py_prefix(&result, MANUAL_DETECT_RESULT_MAX);
                    return Ok(json!({
                        "success": success,
                        "result": bounded,
                    }));
                }
                if let Some(client) = self.storage_client.get() {
                    if client.owner_id() != request.owner_id {
                        return Ok(json!({
                            "success": Value::Null,
                            "result": "manual_detect refused: owner mismatch",
                        }));
                    }
                    match read_attempt(client, request.owner_id, attempt_id, false) {
                        Ok(att)
                            if att.get("conversationId").and_then(Value::as_str)
                                == Some(conv_id)
                                && att.get("turnId").and_then(Value::as_str) == Some(turn_id) =>
                        {
                            return Ok(json!({
                                "success": Value::Null,
                                "result": format!(
                                    "manual_detect validated attempt {attempt_id} for schedule {schedule_id}; scheduler runner not attached"
                                ),
                            }));
                        }
                        _ => {
                            return Ok(json!({
                                "success": Value::Null,
                                "result": "manual_detect refused: attempt identity does not match",
                            }));
                        }
                    }
                }
                Ok(json!({
                    "success": Value::Null,
                    "result": "manual_detect requires primary scheduler binding",
                }))
            }
            "paper_build" => {
                if closing {
                    return Err("control_unavailable".into());
                }
                self.handle_paper_build(request, &CancelToken::new())
            }
            _ => Err("control_refused".into()),
        }
    }

    fn handle_paper_build(
        &self,
        request: &ControlRequest,
        cancel: &CancelToken,
    ) -> Result<Value, String> {
        let storage = self.storage_client.get().ok_or("control_unavailable")?;
        if storage.owner_id() != request.owner_id {
            return Err("control_refused".into());
        }
        let mcp = self.mcp_catalog.get().ok_or("control_unavailable")?;
        let get = |field: &str| request.params[field].as_str().ok_or("control_refused");
        let viewer = get("viewer_task_id")?;
        crate::engine::tools::paper_build::run_for_owner(
            mcp,
            storage,
            request.owner_id,
            get("conversation_id")?,
            viewer,
            get("project_id")?,
            get("mcp_server")?,
            get("main_file")?,
            cancel,
            Some(viewer),
        )
        .map_err(|error| {
            if error.code.as_deref() == Some(tofu_contracts::paper_build_viewer::CANCELLED_CODE) {
                tofu_contracts::paper_build_viewer::CANCELLED_CODE.to_owned()
            } else {
                format!("paper_build: {error}")
            }
        })
    }
}

fn valid_control_tenant(tenant: Option<&Value>) -> bool {
    tenant.is_some_and(|tenant| tenant.is_null() || tenant.as_u64().is_some_and(|id| id > 0))
}

fn is_valid_params(method: &str, task_id: &str, params: &Map<String, Value>) -> bool {
    match method {
        "manual_detect" => {
            task_id.chars().count() <= MANUAL_DETECT_TASK_ID_MAX
                && params.len() == MANUAL_DETECT_FIELDS.len()
                && MANUAL_DETECT_FIELDS.iter().all(|key| {
                    params.get(*key).and_then(Value::as_str).is_some_and(|v| {
                        !v.is_empty() && v.chars().count() <= MANUAL_DETECT_PARAM_ID_MAX
                    })
                })
        }
        "background" => {
            params.len() == 2
                && params
                    .get("round_num")
                    .and_then(Value::as_u64)
                    .is_some_and(|r| r >= 1)
                && params
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
        }
        "swarm_status" | "swarm_abort" => {
            params.is_empty() || (params.len() == 1 && valid_control_tenant(params.get("tenantId")))
        }
        "swarm_agent_stop" => {
            (params.len() == 1 || params.len() == 2 && valid_control_tenant(params.get("tenantId")))
                && params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
        }
        "browser_status" => params.is_empty(),
        "browser_cookie_presence" => tofu_browser::bridge::CookiePresenceRequest::from_wire(params).is_some(),
        "browser_poll" => true,
        "client_tool_result" => client_tool_handoff::valid_callback(task_id, params),
        "stdin_response" => {
            task_id.chars().count() <= 256 && params.len() == 1
                && params.get("input").is_some_and(|input| {
                    input.is_null() || input.as_str().is_some_and(|text| {
                        text.chars().count() <= MAX_HUMAN_GATE_RESPONSE_LENGTH
                    })
                })
        }
        "guidance_answer" => {
            (params.len() == 1 || (params.len() == 2 && params.get("liveCommand").is_some_and(|value| {
                serde_json::from_value::<LiveGuidanceCommand>(value.clone()).is_ok_and(|command| command.is_valid())
            }))) && params
                    .get("response")
                    .and_then(Value::as_str)
                    .is_some_and(|r| {
                        !r.trim().is_empty() && r.chars().count() <= MAX_HUMAN_GATE_RESPONSE_LENGTH
                    })
        }
        "mcp_catalog_snapshot" | "mcp_connect_configured" | "mcp_disconnect_configured"
        | "mcp_replace_tool_filter" | "mcp_remove_configured" => {
            let tenant_valid = params.get("tenantId").is_some_and(|tenant| {
                tenant.is_null() || tenant.as_u64().is_some_and(|id| id > 0)
            });
            tenant_valid && if method == "mcp_catalog_snapshot" {
                params.len() == 1 || (params.len() == 2
                    && matches!(params.get("view").and_then(Value::as_str), Some("management" | "settings")))
            } else if method == "mcp_replace_tool_filter" {
                params.len() == 3
                    && params.get("server").and_then(Value::as_str).is_some_and(|name| !name.trim().is_empty())
                    && params.get("disabled_tools").and_then(Value::as_array).is_some_and(|tools| {
                        tools.iter().all(|tool| tool.as_str().is_some_and(|name| !name.trim().is_empty()))
                    })
            } else {
                (method != "mcp_remove_configured" && params.len() == 1)
                    || (params.len() == 2 && params.get("server").and_then(Value::as_str)
                    .is_some_and(|name| !name.is_empty() && name.trim() == name))
            }
        }
        "mcp_reconcile" => {
            params.len() == 2
                && params
                    .get("server")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                && params
                    .get("action")
                    .and_then(Value::as_str)
                    .is_some_and(|a| matches!(a, "connect" | "disconnect" | "tools"))
        }
        "channel_github_account_probe" => {
            params.len() == 2
                && params.get("plan").is_some_and(Value::is_object)
                && params
                    .get("token")
                    .and_then(Value::as_str)
                    .is_some_and(|token| {
                        !token.is_empty()
                            && token.chars().count() <= 255
                            && !token.contains(char::is_whitespace)
                    })
        }
        "abort" | "shutdown" => {
            params.is_empty()
                || (params.len() == 1
                    && params
                        .get("reason")
                        .and_then(Value::as_str)
                        .is_some_and(|r| !r.is_empty() && r.chars().count() <= 128))
        }
        "wake" => {
            params.is_empty()
                || (params.len() == 1
                    && params
                        .get("attemptId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty() && id.chars().count() <= 128))
        }
        "scheduled_compaction_hint" => {
            params.len() == 3
                && params.get("tenantId").and_then(Value::as_str).is_some_and(|id| id.len() <= 128)
                && ["conversationId", "requestId"].iter().all(|key| {
                    params.get(*key).and_then(Value::as_str).is_some_and(|id| {
                        !id.is_empty() && id.len() <= 128
                    })
                })
        }
        "steer" => {
            params
                .keys()
                .all(|key| matches!(key.as_str(), "text" | "commandId"))
                && params.get("text").and_then(Value::as_str).is_some_and(|t| {
                    !t.trim().is_empty() && t.chars().count() <= MAX_STEER_TEXT_CHARS
                })
                && params.get("commandId").is_none_or(|v| {
                    v.as_str()
                        .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
                })
        }
        "paper_build" => {
            params.len() == 5
                && params.get("viewer_task_id").and_then(Value::as_str)
                    .is_some_and(tofu_contracts::paper_build_viewer::valid_task_id)
                && params
                    .get("project_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| {
                        id.len() == 24
                            && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
                && params
                    .get("mcp_server")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.trim().is_empty() && name.chars().count() <= 160)
                && params
                    .get("main_file")
                    .and_then(Value::as_str)
                    .is_some_and(|main| !main.trim().is_empty() && main.chars().count() <= 512)
                && params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 160)
        }
        _ => params.is_empty(),
    }
}

/// Strictly validate a parsed JSON frame against `contracts/command_control_v1.json`
/// plus the resident `tofu-engine serve` control extensions (`health`, `active_turns`,
/// `steer`, `abort`).
pub fn validate_request(
    raw: &Value,
    expected_service_id: &str,
    expected_token: &str,
) -> Result<ControlRequest, &'static str> {
    let obj = raw.as_object().ok_or("control_refused")?;
    if obj.len() != REQUEST_FIELDS.len()
        || !REQUEST_FIELDS.iter().all(|field| obj.contains_key(*field))
    {
        return Err("control_refused");
    }
    if obj.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err("control_refused");
    }
    let service_id = obj
        .get("serviceId")
        .and_then(Value::as_str)
        .ok_or("control_refused")?;
    let token = obj
        .get("token")
        .and_then(Value::as_str)
        .ok_or("control_refused")?;
    if service_id != expected_service_id
        || !constant_time_eq(token.as_bytes(), expected_token.as_bytes())
    {
        return Err("control_refused");
    }
    let request_id = obj
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("control_refused")?;
    let owner_id = obj
        .get("ownerId")
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .ok_or("control_refused")?;
    let method = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| {
            METHODS.contains(m)
                || RESIDENT_OWNER_METHODS.contains(m)
                || RESIDENT_TASK_METHODS.contains(m)
        })
        .ok_or("control_refused")?;
    let task_id = obj
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or("control_refused")?;
    let is_owner_method =
        OWNER_METHODS.contains(&method) || RESIDENT_OWNER_METHODS.contains(&method);
    if task_id.is_empty() != is_owner_method {
        return Err("control_refused");
    }
    let deadline_unix_ms = obj
        .get("deadlineUnixMs")
        .and_then(Value::as_u64)
        .ok_or("control_refused")?;
    let params = obj
        .get("params")
        .and_then(Value::as_object)
        .ok_or("control_refused")?;
    if !is_valid_params(method, task_id, params) {
        return Err("control_refused");
    }
    Ok(ControlRequest {
        request_id: request_id.to_owned(),
        owner_id,
        method: method.to_owned(),
        task_id: task_id.to_owned(),
        params: params.clone(),
        deadline_unix_ms,
    })
}

fn encode_frame(value: &Value) -> io::Result<Vec<u8>> {
    let payload =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "control frame exceeds u32"))?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

fn read_frame(stream: &mut TcpStream) -> io::Result<Value> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid control frame length {len}"),
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

struct ServerShared {
    service_id: String,
    token: String,
    closing: AtomicBool,
    active_connections: AtomicUsize,
    next_conn_id: AtomicU64,
    conn_handles: Mutex<HashMap<u64, JoinHandle<()>>>,
    registry: Option<Arc<ActiveTurnRegistry>>,
    started_at_ms: u64,
}

/// Loopback-only `command_control_v1` control server.
/// Spawns one OS thread per connection (no pool cap) and joins every active
/// handler before `close()` returns.
pub struct CommandControlServer {
    endpoint: ControlEndpoint,
    shared: Arc<ServerShared>,
    acceptor: Option<JoinHandle<()>>,
}

impl CommandControlServer {
    /// Start a loopback-only control server with a fresh 256-bit random bearer token.
    pub fn start(
        service_id: impl Into<String>,
        handler: Arc<dyn ControlHandler>,
        registry: Option<Arc<ActiveTurnRegistry>>,
    ) -> io::Result<Self> {
        let token = generate_bearer_token()?;
        Self::start_with_token(service_id, token, handler, registry)
    }

    /// Start a loopback-only control server with an explicit bearer token.
    pub fn start_with_token(
        service_id: impl Into<String>,
        token: impl Into<String>,
        handler: Arc<dyn ControlHandler>,
        registry: Option<Arc<ActiveTurnRegistry>>,
    ) -> io::Result<Self> {
        let service_id = service_id.into();
        let token = token.into();
        if service_id.is_empty() || token.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "service_id and bearer token must be non-empty",
            ));
        }
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let local_addr = listener.local_addr()?;
        debug_assert!(local_addr.ip().is_loopback());

        let endpoint = ControlEndpoint {
            format: FORMAT.to_owned(),
            service_id: service_id.clone(),
            token: token.clone(),
            host: "127.0.0.1".to_owned(),
            port: local_addr.port(),
        };
        let shared = Arc::new(ServerShared {
            service_id,
            token,
            closing: AtomicBool::new(false),
            active_connections: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
            conn_handles: Mutex::new(HashMap::new()),
            registry,
            started_at_ms: now_unix_ms(),
        });

        let accept_shared = Arc::clone(&shared);
        let acceptor = thread::spawn(move || {
            for incoming in listener.incoming() {
                if accept_shared.closing.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    if accept_shared.closing.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                };
                if accept_shared.closing.load(Ordering::SeqCst) {
                    // Best-effort teardown: server is closing, drop the late peer connection.
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
                let conn_id = accept_shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
                accept_shared
                    .active_connections
                    .fetch_add(1, Ordering::SeqCst);
                let conn_shared = Arc::clone(&accept_shared);
                let conn_handler = Arc::clone(&handler);
                // Reap any already-finished connection handles opportunistically
                // without capping admission.
                let handle = thread::spawn(move || {
                    serve_connection(stream, &conn_shared, conn_handler.as_ref());
                    conn_shared
                        .active_connections
                        .fetch_sub(1, Ordering::SeqCst);
                });
                let mut handles = accept_shared
                    .conn_handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let finished_ids: Vec<u64> = handles
                    .iter()
                    .filter(|(_, h)| h.is_finished())
                    .map(|(&id, _)| id)
                    .collect();
                for id in finished_ids {
                    if let Some(done) = handles.remove(&id) {
                        if done.join().is_err() {
                            eprintln!("resident: control connection worker {id} panicked");
                        }
                    }
                }
                handles.insert(conn_id, handle);
            }
        });

        Ok(Self {
            endpoint,
            shared,
            acceptor: Some(acceptor),
        })
    }

    pub fn endpoint(&self) -> &ControlEndpoint {
        &self.endpoint
    }

    pub fn active_connections(&self) -> usize {
        self.shared.active_connections.load(Ordering::SeqCst)
    }

    pub fn health(&self) -> ResidentHealth {
        ResidentHealth {
            state: if self.shared.closing.load(Ordering::SeqCst) {
                "closing"
            } else {
                "ready"
            },
            service_id: self.endpoint.service_id.clone(),
            host: self.endpoint.host.clone(),
            port: self.endpoint.port,
            active_turns: self
                .shared
                .registry
                .as_ref()
                .map_or(0, |reg| reg.active_count()),
            active_connections: self.active_connections(),
            started_at_ms: self.shared.started_at_ms,
        }
    }

    /// Withdraw admission, wake the accept loop, and join every entered control
    /// callback thread before returning.
    pub fn close(mut self) {
        self.shutdown_and_join();
    }

    fn shutdown_and_join(&mut self) {
        self.shared.closing.store(true, Ordering::SeqCst);
        // Best-effort loopback wakeup connect to unblock `listener.incoming()`.
        let addr: SocketAddr = format!("{}:{}", self.endpoint.host, self.endpoint.port)
            .parse()
            .expect("loopback control address parses");
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
        if let Some(acceptor) = self.acceptor.take() {
            if acceptor.join().is_err() {
                eprintln!("resident: control server acceptor thread panicked");
            }
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut map = self
                .shared
                .conn_handles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            if handle.join().is_err() {
                eprintln!("resident: control connection worker panicked during shutdown");
            }
        }
    }
}

impl Drop for CommandControlServer {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

fn run_paper_control(
    stream: &TcpStream,
    request: &ControlRequest,
    handler: &dyn ControlHandler,
) -> Result<Value, String> {
    let mut peer = stream.try_clone().map_err(|_| "control_unavailable")?;
    peer.set_read_timeout(None).map_err(|_| "control_unavailable")?;
    let cancel = CancelToken::new();
    thread::scope(|scope| {
        thread::Builder::new()
            .spawn_scoped(scope, || {
                let mut byte = [0];
                while peer
                    .read(&mut byte)
                    .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
                {}
                cancel.cancel("paper viewer released the request");
            })
            .map_err(|_| "control_unavailable")?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handler.handle_paper_build(request, &cancel)
        }));
        // Best-effort half-close to wake the scoped reader monitoring peer disconnect.
        let _ = stream.shutdown(Shutdown::Read);
        result.unwrap_or_else(|_| Err("control_failed".into()))
    })
}

fn serve_connection(mut stream: TcpStream, shared: &ServerShared, handler: &dyn ControlHandler) {
    let ack_timeout = Duration::from_millis(ACKNOWLEDGEMENT_MS);
    if let Err(err) = stream.set_read_timeout(Some(ack_timeout)) {
        eprintln!("resident: failed setting control connection read timeout: {err}");
    }
    if let Err(err) = stream.set_write_timeout(Some(ack_timeout)) {
        eprintln!("resident: failed setting control connection write timeout: {err}");
    }
    // Best-effort TCP_NODELAY latency hint for small loopback control frames.
    let _ = stream.set_nodelay(true);

    let mut request_id = String::new();
    let (result, error): (Value, Option<String>) = match read_frame(&mut stream) {
        Err(_) => (Value::Null, Some("control_refused".to_owned())),
        Ok(raw) => {
            if let Some(id) = raw.get("requestId").and_then(Value::as_str) {
                request_id = id.to_owned();
            }
            match validate_request(&raw, &shared.service_id, &shared.token) {
                Err(code) => (Value::Null, Some(code.to_owned())),
                Ok(req) => {
                    let closing = shared.closing.load(Ordering::SeqCst);
                    if closing || req.deadline_unix_ms <= now_unix_ms() {
                        (Value::Null, Some("control_unavailable".to_owned()))
                    } else {
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if req.method == "paper_build" {
                                run_paper_control(&stream, &req, handler)
                            } else {
                                handler.handle(&req, closing)
                            }
                        })) {
                            Ok(Ok(value)) => (value, None),
                            Ok(Err(code))
                                if matches!(
                                    code.as_str(),
                                    "control_refused" | "control_unavailable" | "control_failed"
                                        | "invalid_browser_poll" | "browser_upgrade_required" | "browser_bridge_unavailable"
                                ) || (req.method == "paper_build"
                                    && code == tofu_contracts::paper_build_viewer::CANCELLED_CODE) =>
                            {
                                (Value::Null, Some(code))
                            }
                            Ok(Err(code))
                                if req.method == "guidance_answer"
                                    && req.params.get("liveCommand").is_some()
                                    && matches!(
                                        code.as_str(),
                                        "database_not_found" | "database_invalid_payload"
                                            | "database_forbidden" | "database_conflict"
                                            | "turn_projection_stale"
                                    ) =>
                            {
                                (Value::Null, Some(code))
                            }
                            Ok(Err(_)) | Err(_) => (Value::Null, Some("control_failed".to_owned())),
                        }
                    }
                }
            }
        }
    };

    let response = json!({
        "format": FORMAT,
        "requestId": request_id,
        "result": result,
        "error": error,
    });
    match encode_frame(&response) {
        Ok(encoded) => {
            if let Err(err) = stream.write_all(&encoded).and_then(|()| stream.flush()) {
                if !matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                ) {
                    eprintln!("resident: failed writing control response frame: {err}");
                }
            }
        }
        Err(err) => {
            eprintln!("resident: failed encoding control response frame: {err}");
        }
    }
    // Best-effort socket teardown after sending the control response.
    let _ = stream.shutdown(Shutdown::Both);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlClientError {
    pub code: String,
    pub detail: String,
}

impl fmt::Display for ControlClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ControlClientError {}

fn reply_work_budget(method: &str) -> Duration {
    match method {
        "browser_poll" | "browser_cookie_presence" => tofu_browser::bridge::POLL_WAIT,
        "mcp_connect_configured" | "mcp_disconnect_configured" | "mcp_replace_tool_filter"
        | "mcp_remove_configured" => {
            let contract: Value = serde_json::from_str(include_str!(
                "../../../../contracts/command_control_v1.json"
            )).expect("valid command control contract");
            Duration::from_millis(contract["mcpConnectWorkMilliseconds"].as_u64().expect("MCP connect confirmation budget"))
        }
        "channel_github_account_probe" => {
            let schema: Value = serde_json::from_str(include_str!(
                "../../../../contracts/channels_v1.schema.json"
            ))
            .expect("valid channel contract");
            Duration::from_millis(
                schema["x-github"]["accountProbeRequestTimeoutMs"]
                    .as_u64()
                    .expect("GitHub account probe timeout"),
            ) * 2
        }
        _ => Duration::ZERO,
    }
}

/// Read deadline for a control reply. `u64::MAX` means the caller supplied no
/// deadline: a synchronous paper build then waits for actual owned completion,
/// while every other method keeps the acknowledgement + work budget. A caller
/// deadline is honored exactly, with no upper clamp.
fn reply_read_timeout(method: &str, deadline_unix_ms: u64) -> Option<Duration> {
    if deadline_unix_ms == u64::MAX {
        return if method == "paper_build" {
            None
        } else {
            Some(Duration::from_millis(
                ACKNOWLEDGEMENT_MS + reply_work_budget(method).as_millis() as u64,
            ))
        };
    }
    Some(Duration::from_millis(
        deadline_unix_ms.saturating_sub(now_unix_ms()).max(1),
    ))
}

/// One-shot loopback `command_control_v1` client (no automatic replay).
pub struct CommandControlClient;

impl CommandControlClient {
    pub fn call(
        endpoint: &ControlEndpoint,
        method: &str,
        task_id: &str,
        owner_id: u64,
        params: Value,
        deadline_unix_ms: Option<u64>,
    ) -> Result<Value, ControlClientError> {
        Self::call_inner(
            endpoint, method, task_id, owner_id, params, deadline_unix_ms, None,
        )
    }

    pub fn call_paper_build(
        endpoint: &ControlEndpoint,
        owner_id: u64,
        params: Value,
        cancel: &CancelToken,
    ) -> Result<Value, ControlClientError> {
        Self::call_inner(endpoint, "paper_build", "", owner_id, params, None, Some(cancel))
    }

    fn call_inner(
        endpoint: &ControlEndpoint,
        method: &str,
        task_id: &str,
        owner_id: u64,
        params: Value,
        deadline_unix_ms: Option<u64>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, ControlClientError> {
        if endpoint.format != FORMAT || endpoint.host != "127.0.0.1" || endpoint.port == 0 {
            return Err(ControlClientError {
                code: "control_unavailable".into(),
                detail: "invalid loopback command_control_v1 endpoint".into(),
            });
        }
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let request_id = format!(
            "req-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let budget_ms = ACKNOWLEDGEMENT_MS + reply_work_budget(method).as_millis() as u64;
        let deadline = deadline_unix_ms.unwrap_or_else(|| {
            // A paper build is synchronous work, not an acknowledgement: the
            // compiler contract says to wait for actual owned completion and
            // install no private deadline. `u64::MAX` encodes "no deadline";
            // an explicit caller deadline is still carried and honored.
            if method == "paper_build" {
                u64::MAX
            } else {
                now_unix_ms() + budget_ms
            }
        });
        let payload = json!({
            "format": FORMAT,
            "serviceId": endpoint.service_id,
            "token": endpoint.token,
            "requestId": request_id,
            "ownerId": owner_id,
            "method": method,
            "taskId": task_id,
            "params": params,
            "deadlineUnixMs": deadline,
        });
        let response = Self::send_json(endpoint, &payload, cancel)?;
        let obj = response.as_object().ok_or_else(|| ControlClientError {
            code: "control_unavailable".into(),
            detail: "response is not a JSON object".into(),
        })?;
        if obj.len() != RESPONSE_FIELDS.len()
            || !RESPONSE_FIELDS.iter().all(|k| obj.contains_key(*k))
            || obj.get("format").and_then(Value::as_str) != Some(FORMAT)
            || obj.get("requestId").and_then(Value::as_str) != Some(request_id.as_str())
        {
            return Err(ControlClientError {
                code: "control_unavailable".into(),
                detail: "malformed command_control_v1 response envelope".into(),
            });
        }
        if let Some(error) = obj.get("error").and_then(Value::as_str) {
            return Err(ControlClientError {
                code: error.to_owned(),
                detail: format!("control server returned error {error}"),
            });
        }
        Ok(obj.get("result").cloned().unwrap_or(Value::Null))
    }

    pub fn send_raw_json(
        endpoint: &ControlEndpoint,
        payload: &Value,
    ) -> Result<Value, ControlClientError> {
        Self::send_json(endpoint, payload, None)
    }

    fn send_json(
        endpoint: &ControlEndpoint,
        payload: &Value,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, ControlClientError> {
        let addr: SocketAddr = format!("{}:{}", endpoint.host, endpoint.port)
            .parse()
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("invalid endpoint address: {err}"),
            })?;
        if !addr.ip().is_loopback() {
            return Err(ControlClientError {
                code: "control_unavailable".into(),
                detail: "command_control_v1 client connects to loopback only".into(),
            });
        }
        let timeout = Duration::from_millis(ACKNOWLEDGEMENT_MS);
        let mut stream =
            TcpStream::connect_timeout(&addr, timeout).map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("connect failed: {err}"),
            })?;
        let method = payload["method"].as_str().unwrap_or("");
        let deadline_unix_ms = payload["deadlineUnixMs"].as_u64().unwrap_or(0);
        stream
            .set_read_timeout(reply_read_timeout(method, deadline_unix_ms))
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("set read timeout failed: {err}"),
            })?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("set write timeout failed: {err}"),
            })?;
        // Best-effort TCP_NODELAY latency hint for small loopback control frames.
        let _ = stream.set_nodelay(true);
        let encoded = encode_frame(payload).map_err(|err| ControlClientError {
            code: "control_failed".into(),
            detail: format!("encode failed: {err}"),
        })?;
        if payload["method"] == "browser_poll" && encoded.len().saturating_sub(4) > MAX_CONTROL_FRAME_BYTES {
            return Err(ControlClientError {code:"browser_poll_too_large".into(),detail:"browser poll exceeds the private frame limit".into()});
        }
        stream
            .write_all(&encoded)
            .and_then(|()| stream.flush())
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("write failed: {err}"),
            })?;
        let _release = if let Some(cancel) = cancel {
            let peer = stream.try_clone().map_err(|error| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("could not own the viewer control socket: {error}"),
            })?;
            Some(cancel.on_cancel(move || {
                // Best-effort half-close on cancellation; leave the response half open
                // for the resident's settlement (peer/socket may already be closed).
                let _ = peer.shutdown(Shutdown::Write);
            }))
        } else {
            None
        };
        read_frame(&mut stream).map_err(|err| ControlClientError {
            code: "control_unavailable".into(),
            detail: format!("read response failed: {err}"),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_control_method_inventories_match_the_contract() {
        let contract: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/command_control_v1.json"
        ))
        .unwrap();
        assert_eq!(contract["methods"], serde_json::json!(super::METHODS));
        assert_eq!(contract["ownerMethods"], serde_json::json!(super::OWNER_METHODS));
    }

    #[test]
    fn paper_build_reply_waits_for_actual_completion() {
        assert_eq!(reply_read_timeout("paper_build", u64::MAX), None);
        let deadline = now_unix_ms() + 60_000;
        assert!(
            reply_read_timeout("paper_build", deadline).unwrap() > Duration::from_secs(50),
            "an explicit build deadline must be honored without the acknowledgement clamp"
        );
        assert_eq!(
            reply_read_timeout("interrupt", u64::MAX),
            Some(Duration::from_millis(ACKNOWLEDGEMENT_MS))
        );
    }

    use super::*;
    use std::sync::mpsc;

    #[test]
    fn native_swarm_stop_survives_local_member_registration() {
        let registry = SwarmSessionRegistry::new();
        let pending_cancel = CancelToken::new();
        let member_cancel = CancelToken::new();
        let sibling_cancel = CancelToken::new();
        let snapshot = |run: &str, first: CancelToken, sibling: CancelToken| SwarmSessionState {
            owner_user_id: 7,
            swarm_id: "native-swarm".into(),
            swarm_run_id: run.into(),
            task_aliases: Vec::new(),
            active: true,
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents: vec![
                SwarmAgentState {
                    agent_id: "first".into(),
                    role: "researcher".into(),
                    status: "running".into(),
                    cancel: first,
                },
                SwarmAgentState {
                    agent_id: "sibling".into(),
                    role: "analyst".into(),
                    status: "running".into(),
                    cancel: sibling,
                },
            ],
        };

        // The authority has acknowledged both starts. The sibling publishes the
        // first roster locally while the first Worker still holds its own token.
        registry.register_native_member(
            snapshot("run-1", pending_cancel.clone(), sibling_cancel.clone()),
            "sibling",
        );
        assert!(registry.stop_agent_owned(8, "run-1", "first").is_none());
        assert_eq!(
            registry.stop_agent_owned(7, "run-1", "first").unwrap()["stopped"],
            true,
        );
        assert!(pending_cancel.is_cancelled());

        registry.register_native_member(
            snapshot("run-1", member_cancel.clone(), CancelToken::new()),
            "first",
        );

        assert_eq!(member_cancel.reason().as_deref(), Some("swarm_agent_stop"));
        assert!(!sibling_cancel.is_cancelled());
        let status = registry.status_owned(7, "native-swarm").unwrap();
        assert_eq!(status["agents"][0]["status"], "stopped");
        assert_eq!(status["agents"][0]["aborted"], true);
        assert_eq!(status["agents"][1]["status"], "running");
        assert_eq!(
            registry.stop_agent_owned(7, "run-1", "first").unwrap()["reason"],
            "not_running",
        );

        let next_cancel = CancelToken::new();
        registry.register_native_member(
            snapshot("run-2", next_cancel.clone(), CancelToken::new()),
            "first",
        );
        assert!(registry.stop_agent_owned(7, "run-1", "first").is_none());
        assert!(registry.stop_agent_owned(7, "native-swarm", "first").is_none());
        assert!(!next_cancel.is_cancelled());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swarm_abort_keeps_the_local_completion_owner_until_worker_settlement() {
        let registry = SwarmSessionRegistry::new();
        let member_cancel = CancelToken::new();
        registry.register_native_member(SwarmSessionState {
            owner_user_id: 7,
            swarm_id: "swarm".into(),
            swarm_run_id: "run".into(),
            task_aliases: Vec::new(),
            active: true,
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents: vec![SwarmAgentState {
                agent_id: "member".into(),
                role: "researcher".into(),
                status: "running".into(),
                cancel: member_cancel.clone(),
            }],
        }, "member");
        assert!(registry.observes_native_members(7, "swarm", "run", &["member"]));

        assert_eq!(registry.abort_owned(7, "swarm").unwrap()["aborted"], true);
        assert_eq!(member_cancel.reason().as_deref(), Some("swarm_abort"));
        assert!(registry.observes_native_members(7, "swarm", "run", &["member"]));

        assert!(registry.unregister_run(7, "swarm", "run"));
        assert!(!registry.observes_native_members(7, "swarm", "run", &["member"]));
    }

    fn register_turn(
        registry: &Arc<ActiveTurnRegistry>,
        owner: u64,
        task_id: &str,
        pid: Option<u32>,
    ) -> (CancelToken, ActiveTurnGuard) {
        let cancel = CancelToken::new();
        let guard = registry
            .register(ActiveTurnRegistration {
                owner_user_id: owner,
                task_id: task_id.into(),
                conversation_id: "conv-resident".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
                status: "running".into(),
                cancel: cancel.clone(),
                pid,
            })
            .unwrap();
        (cancel, guard)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn handed_off_child_keeps_its_original_execution_deadline() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use std::process::Command;
        use tofu_process_identity::checkpoint_writer::capture_pid;

        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        // SAFETY: only the async-signal-safe setsid syscall runs before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let identity = capture_pid(child.id()).unwrap();
        let (_stop_sender, stop_receiver) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_millis(20);
        let (status, timed_out, interrupted) = wait_for_handoff_stop(
            &mut child, identity, stop_receiver, || true, Some(deadline),
        ).unwrap();
        assert!(Instant::now() >= deadline);
        assert!(matches!(status.signal(), Some(libc::SIGTERM | libc::SIGKILL)));
        assert!(timed_out);
        assert!(!interrupted);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn handed_off_stop_uses_the_original_owner_tenant_conversation_and_backend() {
        use std::process::{Command, Stdio};

        let registry = ActiveTurnRegistry::new();
        let scope = BackgroundCommandScope { backend: StorageBackend::Sqlite, tenant: Some(3) };
        let mut child = Command::new("/bin/cat").stdin(Stdio::piped()).spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let handle = BackgroundCommandHandle::spawn_tracker(
            7, "task".into(), "conv".into(), "handle".into(), "cat".into(), child.id(),
            child, None, None, None, Some(scope),
        );
        registry.register_background_command(handle);
        let target = |owner, conversation, scope| {
            registry.owned_background_stop(owner, conversation, "handle", scope)
        };
        assert!(matches!(target(7, "conv", scope), Some(BackgroundStopTarget::Handoff(_))));
        assert!(target(8, "conv", scope).is_none());
        assert!(target(7, "other", scope).is_none());
        assert!(target(7, "conv", BackgroundCommandScope { tenant: Some(4), ..scope }).is_none());
        assert!(target(7, "conv", BackgroundCommandScope { tenant: None, ..scope }).is_none());
        assert!(target(7, "conv", BackgroundCommandScope { backend: StorageBackend::TofuDb, ..scope }).is_none());
        drop(input);
        registry.shutdown_background_commands();
    }

    #[test]
    fn loopback_server_supports_health_registry_abort_interrupt_guidance_and_owner_isolation() {
        let registry = ActiveTurnRegistry::new();
        let handler = ResidentControlHandler::with_source_fingerprint(
            Arc::clone(&registry),
            RetainedSourceFingerprint {
                source_sha256: "a".repeat(64),
                source_files: 42,
            },
        );
        let server =
            CommandControlServer::start("svc-test-1", handler.clone(), Some(Arc::clone(&registry)))
                .unwrap();
        assert_eq!(server.endpoint().host, "127.0.0.1");
        assert!(server.endpoint().port > 0);
        assert_eq!(server.endpoint().token.len(), 64);

        let (cancel_a, _guard_a) = register_turn(&registry, 7, "task-owner-7", Some(4242));
        let (cancel_b, _guard_b) = register_turn(&registry, 9, "task-owner-9", None);

        let health = server.health();
        assert_eq!(health.state, "ready");
        assert_eq!(health.active_turns, 2);
        assert_eq!(health.service_id, "svc-test-1");

        // Owner 7 can inspect its own turn; owner 9 sees null.
        let view = CommandControlClient::call(
            server.endpoint(),
            "task_view",
            "task-owner-7",
            7,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(view["task"]["id"], "task-owner-7");
        assert_eq!(view["task"]["status"], "running");
        assert_eq!(view["task"]["aborted"], false);
        assert_eq!(view["workUnit"], Value::Null);

        let foreign_view = CommandControlClient::call(
            server.endpoint(),
            "task_view",
            "task-owner-7",
            9,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(foreign_view, Value::Null);

        // Foreign owner CANNOT abort owner 7's turn.
        let foreign_abort = CommandControlClient::call(
            server.endpoint(),
            "task_abort",
            "task-owner-7",
            9,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(foreign_abort, Value::Null);
        assert!(!cancel_a.is_cancelled());

        // Steer enqueue enforces owner isolation and preserves FIFO order.
        assert!(registry
            .enqueue_steer(9, "task-owner-7", json!({"blockId": "foreign"}))
            .is_err());
        assert_eq!(
            registry
                .enqueue_steer(
                    7,
                    "task-owner-7",
                    json!({"blockId": "steer-1", "text": "first"})
                )
                .unwrap(),
            1
        );
        assert_eq!(
            registry
                .enqueue_steer(
                    7,
                    "task-owner-7",
                    json!({"blockId": "steer-2", "text": "second"})
                )
                .unwrap(),
            2
        );
        let drained = registry.drain_steers("task-owner-7");
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0]["blockId"], "steer-1");
        assert_eq!(drained[1]["blockId"], "steer-2");

        // Guidance answer resolves owned turn.
        let resolved = CommandControlClient::call(
            server.endpoint(),
            "guidance_answer",
            "task-owner-7",
            7,
            json!({"response": "proceed with option A"}),
            None,
        )
        .unwrap();
        assert_eq!(resolved, json!({"resolved": true}));
        assert_eq!(
            registry.drain_guidance_answers("task-owner-7"),
            vec!["proceed with option A".to_owned()]
        );

        // A bare task PID is insufficient to interrupt a command occurrence.
        assert_eq!(
            registry.interrupt_owned(7, "task-owner-7", "interrupt"),
            Some(json!({"interrupted": false, "reason": "no_active_command"})),
        );
        let command = CancelToken::new();
        registry.register_foreground_command(
            "task-owner-7",
            "call-1",
            4242,
            command.clone(),
            Arc::new(|_| None),
        );
        let interrupted = CommandControlClient::call(
            server.endpoint(),
            "interrupt",
            "task-owner-7",
            7,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(interrupted, json!({"interrupted": true, "pid": 4242}));
        assert!(command.is_cancelled());
        assert!(!cancel_a.is_cancelled());

        let next = CancelToken::new();
        registry.register_foreground_command(
            "task-owner-7",
            "call-2",
            4243,
            next.clone(),
            Arc::new(|_| None),
        );
        registry.clear_foreground_command("task-owner-7", 4242);
        assert_eq!(registry.interrupt_owned(9, "task-owner-7", "interrupt"), None);
        assert!(!next.is_cancelled());
        assert_eq!(
            registry.interrupt_owned(7, "task-owner-7", "interrupt"),
            Some(json!({"interrupted": true, "pid": 4243})),
        );
        assert!(next.is_cancelled());
        assert!(!cancel_a.is_cancelled());
        registry.clear_foreground_command("task-owner-7", 4243);
        assert_eq!(
            registry.interrupt_owned(7, "task-owner-7", "interrupt"),
            Some(json!({"interrupted": false, "reason": "no_active_command"})),
        );

        // Interrupt without a live PID omits `pid` per contract.
        let no_pid = CommandControlClient::call(
            server.endpoint(),
            "interrupt",
            "task-owner-9",
            9,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(no_pid["interrupted"], false);
        assert!(no_pid.get("pid").is_none());
        assert!(!cancel_b.is_cancelled());

        // Owner methods work with empty taskId.
        let activity = CommandControlClient::call(
            server.endpoint(),
            "background_activity",
            "",
            7,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(activity, json!({"swarms": [], "backgroundCommands": []}));

        let fp = CommandControlClient::call(
            server.endpoint(),
            "retained_source_fingerprint",
            "",
            7,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(
            fp,
            json!({"sourceSha256": "a".repeat(64), "sourceFiles": 42})
        );

        let policy = CommandControlClient::call(
            server.endpoint(),
            "device_policy_reconcile",
            "",
            7,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(policy, json!({"applied": true}));
        assert_eq!(
            handler.device_policy_invalidations.load(Ordering::SeqCst),
            1
        );

        drop(_guard_a);
        assert_eq!(server.health().active_turns, 1);
        server.close();
    }

    #[test]
    fn server_fails_closed_on_bad_auth_malformed_requests_and_expired_deadlines() {
        let registry = ActiveTurnRegistry::new();
        let handler = ResidentControlHandler::new(Arc::clone(&registry));
        let server = CommandControlServer::start_with_token(
            "svc-auth",
            "expected-secret-token",
            handler,
            Some(Arc::clone(&registry)),
        )
        .unwrap();
        let ep = server.endpoint().clone();

        // Wrong token
        let mut wrong_token = ep.clone();
        wrong_token.token = "wrong-secret-token".into();
        let err =
            CommandControlClient::call(&wrong_token, "background_activity", "", 7, json!({}), None)
                .unwrap_err();
        assert_eq!(err.code, "control_refused");

        // Wrong serviceId
        let mut wrong_svc = ep.clone();
        wrong_svc.service_id = "other-service".into();
        let err =
            CommandControlClient::call(&wrong_svc, "background_activity", "", 7, json!({}), None)
                .unwrap_err();
        assert_eq!(err.code, "control_refused");

        // Owner method with non-empty taskId refused
        let err = CommandControlClient::call(
            &ep,
            "background_activity",
            "should-be-empty",
            7,
            json!({}),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "control_refused");

        // Task method with empty taskId refused
        let err =
            CommandControlClient::call(&ep, "task_abort", "", 7, json!({}), None).unwrap_err();
        assert_eq!(err.code, "control_refused");

        // Uncontracted method refused
        let err = CommandControlClient::call(&ep, "invented_method", "t1", 7, json!({}), None)
            .unwrap_err();
        assert_eq!(err.code, "control_refused");

        // Extra unknown field refused
        let bad_envelope = json!({
            "format": FORMAT,
            "serviceId": ep.service_id,
            "token": ep.token,
            "requestId": "req-extra",
            "ownerId": 7,
            "method": "background_activity",
            "taskId": "",
            "params": {},
            "deadlineUnixMs": now_unix_ms() + 2000,
            "extra": true,
        });
        let resp = CommandControlClient::send_raw_json(&ep, &bad_envelope).unwrap();
        assert_eq!(resp["error"], "control_refused");

        // Expired deadline returns control_unavailable
        let err = CommandControlClient::call(&ep, "background_activity", "", 7, json!({}), Some(1))
            .unwrap_err();
        assert_eq!(err.code, "control_unavailable");

        // Retained source fingerprint absent returns control_unavailable
        let err =
            CommandControlClient::call(&ep, "retained_source_fingerprint", "", 7, json!({}), None)
                .unwrap_err();
        assert_eq!(err.code, "control_unavailable");

        server.close();
    }

    #[test]
    fn thread_per_connection_handles_concurrent_calls_and_close_joins_entered_callbacks() {
        struct BarrierHandler {
            entered_tx: Mutex<Option<mpsc::Sender<()>>>,
            release_rx: Mutex<mpsc::Receiver<()>>,
            completed: AtomicBool,
        }
        impl ControlHandler for BarrierHandler {
            fn handle(&self, req: &ControlRequest, _closing: bool) -> Result<Value, String> {
                if req.method == "mcp_reconcile" {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = self
                        .release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    self.completed.store(true, Ordering::SeqCst);
                    return Ok(json!({"scheduled": true}));
                }
                Ok(json!({"applied": true}))
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let handler = Arc::new(BarrierHandler {
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(release_rx),
            completed: AtomicBool::new(false),
        });
        let server = CommandControlServer::start("svc-join", handler.clone(), None).unwrap();
        let ep = server.endpoint().clone();

        // Start a blocking callback on connection 1.
        let ep_slow = ep.clone();
        let slow_client = thread::spawn(move || {
            CommandControlClient::call(
                &ep_slow,
                "mcp_reconcile",
                "",
                7,
                json!({"server": "srv-1", "action": "connect"}),
                Some(now_unix_ms() + 5000),
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slow callback entered");

        // Connection 2 MUST complete concurrently while connection 1 is blocked.
        let fast =
            CommandControlClient::call(&ep, "device_policy_reconcile", "", 7, json!({}), None)
                .unwrap();
        assert_eq!(fast, json!({"applied": true}));

        // Close must wait for entered connection 1 to finish before returning.
        let handler_check = Arc::clone(&handler);
        let closer = thread::spawn(move || {
            server.close();
            assert!(
                handler_check.completed.load(Ordering::SeqCst),
                "close() returned before entered callback joined"
            );
        });
        thread::sleep(Duration::from_millis(50));
        assert!(!handler.completed.load(Ordering::SeqCst));
        release_tx.send(()).unwrap();
        closer.join().unwrap();
        assert_eq!(
            slow_client.join().unwrap().unwrap(),
            json!({"scheduled": true})
        );
    }

    #[test]
    fn resident_rpc_extensions_support_health_active_turns_steer_and_abort_with_owner_isolation() {
        let registry = ActiveTurnRegistry::new();
        let handler = ResidentControlHandler::new(Arc::clone(&registry));
        let server =
            CommandControlServer::start("svc-ext-1", handler.clone(), Some(Arc::clone(&registry)))
                .unwrap();
        handler.bind_endpoint(server.endpoint().clone());
        let ep = server.endpoint().clone();

        // ControlEndpoint round-trip via protocol/format field.
        let parsed = ControlEndpoint::from_json(&json!({
            "protocol": FORMAT,
            "serviceId": ep.service_id,
            "token": ep.token,
            "host": ep.host,
            "port": ep.port,
            "pid": std::process::id(),
        }))
        .unwrap();
        assert_eq!(parsed, ep);

        let (cancel_7, _guard_7) = register_turn(&registry, 7, "task-7", None);
        let (cancel_9, _guard_9) = register_turn(&registry, 9, "task-9", None);

        let health = CommandControlClient::call(&ep, "health", "", 7, json!({}), None).unwrap();
        assert_eq!(health["state"], "ready");
        assert_eq!(health["serviceId"], "svc-ext-1");
        assert_eq!(health["port"], ep.port);
        assert_eq!(health["activeTurns"], 2);

        let turns_7 =
            CommandControlClient::call(&ep, "active_turns", "", 7, json!({}), None).unwrap();
        assert_eq!(turns_7["turns"].as_array().unwrap().len(), 1);
        assert_eq!(turns_7["turns"][0]["id"], "task-7");

        // Owner 7 steers task-7; foreign owner 9 receives null.
        let foreign_steer =
            CommandControlClient::call(&ep, "steer", "task-7", 9, json!({"text": "hijack"}), None)
                .unwrap();
        assert_eq!(foreign_steer, Value::Null);

        let steer_ack = CommandControlClient::call(
            &ep,
            "steer",
            "task-7",
            7,
            json!({"text": "switch plan", "commandId": "cmd-steer-1"}),
            None,
        )
        .unwrap();
        assert_eq!(steer_ack["steered"], true);
        assert_eq!(steer_ack["pending"], 1);
        assert_eq!(steer_ack["blockId"], "injection:user-steer:cmd-steer-1");

        let drained = registry.drain_steers("task-7");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0]["blockId"], "injection:user-steer:cmd-steer-1");
        assert_eq!(drained[0]["previews"][0]["text"], "switch plan");

        // Empty steer text or extra params fail closed.
        let bad_steer =
            CommandControlClient::call(&ep, "steer", "task-7", 7, json!({"text": "  "}), None)
                .unwrap_err();
        assert_eq!(bad_steer.code, "control_refused");

        // Owner 7 aborts task-7 via `abort` RPC; task-9 remains active.
        let aborted = CommandControlClient::call(
            &ep,
            "abort",
            "task-7",
            7,
            json!({"reason": "user_abort"}),
            None,
        )
        .unwrap();
        assert_eq!(aborted["aborting"], true);
        assert!(cancel_7.is_cancelled());
        assert!(!cancel_9.is_cancelled());

        // cancel_all cancels remaining active turns cleanly.
        assert_eq!(registry.cancel_all("server_shutdown"), 1);
        assert!(cancel_9.is_cancelled());
        assert_eq!(cancel_9.reason().as_deref(), Some("server_shutdown"));

        server.close();
    }

    #[test]
    fn human_gate_rejects_duplicates_and_isolates_owners_with_the_same_id() {
        let gates = PendingHumanGateRegistry::new();
        let cancel = CancelToken::new();
        let first = gates.open_gate(7, "shared-id", &cancel).unwrap();
        assert!(gates.open_gate(7, "shared-id", &cancel).is_none());
        let second = gates.open_gate(9, "shared-id", &cancel).unwrap();

        assert!(gates.resolve_owned(8, "shared-id", "foreign").is_none());
        assert!(gates.resolve_owned(7, "shared-id", "first").is_some());
        assert!(gates.resolve_owned(7, "shared-id", "duplicate").is_none());
        assert_eq!(first.wait_timeout(Duration::ZERO).as_deref(), Some("first"));
        assert_eq!(second.wait_timeout(Duration::ZERO), None);
        assert!(gates.resolve_owned(9, "shared-id", "second").is_some());
        assert_eq!(
            second.wait_timeout(Duration::ZERO).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn scoped_human_gate_keeps_waiting_after_a_refused_commit() {
        let gates = PendingHumanGateRegistry::new();
        let commits = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::clone(&commits);
        let cancel = CancelToken::new();
        let waiter = gates.open_scoped_gate(7, "scoped".into(), &cancel, None, Box::new(move |_, _| {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(super::super::ports::StoreError {
                    code: "database_unavailable".into(),
                    message: "test refusal".into(),
                    transient: true,
                    not_dispatched: true,
                });
            }
            Ok(Value::Null)
        })).unwrap();
        assert!(gates.answer_owned(9, "scoped", "foreign").unwrap().is_none());
        assert_eq!(commits.load(Ordering::SeqCst), 0);
        assert!(gates.answer_owned(7, "scoped", "first").is_err());
        assert_eq!(waiter.wait_timeout(Duration::ZERO), None);
        assert!(gates.answer_owned(7, "scoped", "accepted").unwrap().is_some());
        assert_eq!(waiter.wait_timeout(Duration::ZERO).as_deref(), Some("accepted"));
        assert_eq!(commits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cancelled_or_dropped_human_gate_cannot_accept_an_answer() {
        let gates = PendingHumanGateRegistry::new();
        let cancel = CancelToken::new();
        let cancelled = gates.open_gate(7, "gate", &cancel).unwrap();
        assert!(cancel.cancel("user_stop"));
        assert!(gates.resolve_owned(7, "gate", "late").is_none());
        assert_eq!(cancelled.wait_timeout(Duration::ZERO), None);

        let next = CancelToken::new();
        let replacement = gates.open_gate(7, "gate", &next).unwrap();
        drop(cancelled);
        assert!(gates.resolve_owned(7, "gate", "replacement").is_some());
        assert_eq!(
            replacement.wait_timeout(Duration::ZERO).as_deref(),
            Some("replacement")
        );

        drop(gates.open_gate(7, "gate", &next).unwrap());
        assert!(gates.resolve_owned(7, "gate", "no waiter").is_none());
    }

    #[test]
    fn all_contracted_command_control_v1_methods_work_end_to_end_with_owner_isolation() {
        let registry = ActiveTurnRegistry::new();
        let handler = ResidentControlHandler::with_source_fingerprint(
            Arc::clone(&registry),
            RetainedSourceFingerprint {
                source_sha256: "b".repeat(64),
                source_files: 7,
            },
        );

        let mcp_calls: Arc<Mutex<Vec<(u64, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let (mcp_tx, mcp_rx) = mpsc::channel();
        {
            let mcp_calls = Arc::clone(&mcp_calls);
            handler.set_mcp_reconcile_hook(Arc::new(move |owner, srv, act| {
                mcp_calls
                    .lock()
                    .unwrap()
                    .push((owner, srv.clone(), act.clone()));
                let _ = mcp_tx.send((owner, srv, act));
            }));
        }

        let wake_count = Arc::new(AtomicUsize::new(0));
        {
            let wc = Arc::clone(&wake_count);
            handler.bind_wake_hook(Arc::new(move || {
                wc.fetch_add(1, Ordering::SeqCst);
            }));
        }

        let shutdown_reasons: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let sr = Arc::clone(&shutdown_reasons);
            handler.bind_shutdown_hook(Arc::new(move |reason| {
                sr.lock().unwrap().push(reason.to_owned());
            }));
        }

        handler.set_manual_detect_hook(Arc::new(|owner, task_id, conv, turn, att, sched| {
            let oversized = format!(
                "ok:{owner}:{task_id}:{conv}:{turn}:{att}:{sched}:{}",
                "x".repeat(6000)
            );
            (Some(true), oversized)
        }));

        let channel_wakes = Arc::new(AtomicUsize::new(0));
        {
            let cw = Arc::clone(&channel_wakes);
            handler.register_channel_executor(
                7,
                "telegram",
                Arc::new(move || {
                    cw.fetch_add(1, Ordering::SeqCst);
                }),
            );
        }
        handler.cache_device_policy(7, json!({"tier": "strict"}));
        handler.cache_device_policy(9, json!({"tier": "standard"}));

        // Seed storage_rpc_metrics observer with two RPC observations.
        handler.storage_metrics.rpc(
            "query",
            "worker_job.claim_horizon",
            Duration::from_millis(3),
            "success",
            "",
            None,
            1,
        );
        handler.storage_metrics.rpc(
            "command",
            "turn.commit_event",
            Duration::from_millis(20),
            "error",
            "",
            None,
            2,
        );

        let server =
            CommandControlServer::start("svc-all-16", handler.clone(), Some(Arc::clone(&registry)))
                .unwrap();
        handler.bind_endpoint(server.endpoint().clone());
        let ep = server.endpoint().clone();

        // 1. `background`: live foreground command handoff + negative cases + owner isolation.
        let (_cancel_7, _guard_7) = register_turn(&registry, 7, "task-bg-7", None);
        let _round = registry.bind_command_round("task-bg-7", "call-cmd-1", 1).unwrap();
        let handoff_called = Arc::new(AtomicBool::new(false));
        {
            let flag = Arc::clone(&handoff_called);
            registry.register_foreground_command(
                "task-bg-7",
                "call-cmd-1",
                9876,
                CancelToken::new(),
                Arc::new(move |_budget| {
                    flag.store(true, Ordering::SeqCst);
                    Some("bg-9876-call-cmd-1".to_owned())
                }),
            );
        }
        // Foreign owner sees null and never triggers handoff.
        let foreign_bg = CommandControlClient::call(
            &ep,
            "background",
            "task-bg-7",
            9,
            json!({"round_num": 1, "tool_call_id": "call-cmd-1"}),
            None,
        )
        .unwrap();
        assert_eq!(foreign_bg, Value::Null);
        assert!(!handoff_called.load(Ordering::SeqCst));

        // Wrong tool_call_id reports no_active_command.
        let wrong_call_bg = CommandControlClient::call(
            &ep,
            "background",
            "task-bg-7",
            7,
            json!({"round_num": 1, "tool_call_id": "other-call"}),
            None,
        )
        .unwrap();
        assert_eq!(wrong_call_bg["backgrounded"], false);
        assert_eq!(wrong_call_bg["reason"], "no_active_command");

        let wrong_round = CommandControlClient::call(
            &ep,
            "background",
            "task-bg-7",
            7,
            json!({"round_num": 2, "tool_call_id": "call-cmd-1"}),
            None,
        )
        .unwrap();
        assert_eq!(wrong_round["reason"], "no_active_command");
        assert!(!handoff_called.load(Ordering::SeqCst));

        // Matching tool_call_id transfers cleanly.
        let ok_bg = CommandControlClient::call(
            &ep,
            "background",
            "task-bg-7",
            7,
            json!({"round_num": 1, "tool_call_id": "call-cmd-1"}),
            None,
        )
        .unwrap();
        assert_eq!(ok_bg["backgrounded"], true);
        assert_eq!(ok_bg["commandId"], "bg-9876-call-cmd-1");
        assert!(handoff_called.load(Ordering::SeqCst));

        // 2. `swarm_status`, `swarm_agent_stop`, `swarm_abort`, `background_activity`.
        let swarm_cancel = CancelToken::new();
        let agent_a_cancel = CancelToken::new();
        let agent_b_cancel = CancelToken::new();
        handler.swarms.register(SwarmSessionState {
            owner_user_id: 7,
            swarm_id: "swarm-1".into(),
            swarm_run_id: "run-1".into(),
            task_aliases: vec!["task-swarm-alias".into()],
            active: true,
            terminated: false,
            awaiting_continue: false,
            cancel: swarm_cancel.clone(),
            agents: vec![
                SwarmAgentState {
                    agent_id: "agent-a".into(),
                    role: "research".into(),
                    status: "running".into(),
                    cancel: agent_a_cancel.clone(),
                },
                SwarmAgentState {
                    agent_id: "agent-b".into(),
                    role: "coder".into(),
                    status: "queued".into(),
                    cancel: agent_b_cancel.clone(),
                },
            ],
        });

        // Owner 7 resolves swarm via alias; owner 9 sees null.
        let sw_status =
            CommandControlClient::call(&ep, "swarm_status", "task-swarm-alias", 7, json!({}), None)
                .unwrap();
        assert_eq!(sw_status["active"], true);
        assert_eq!(sw_status["swarm_id"], "swarm-1");
        assert_eq!(sw_status["agents"].as_array().unwrap().len(), 2);

        let foreign_sw =
            CommandControlClient::call(&ep, "swarm_status", "swarm-1", 9, json!({}), None).unwrap();
        assert_eq!(foreign_sw, Value::Null);

        let activity_7 =
            CommandControlClient::call(&ep, "background_activity", "", 7, json!({}), None).unwrap();
        assert_eq!(activity_7["swarms"].as_array().unwrap().len(), 1);
        assert_eq!(activity_7["swarms"][0]["swarm_id"], "run-1");
        assert_eq!(activity_7["swarms"][0]["swarm_key"], "swarm-1");
        let activity_9 =
            CommandControlClient::call(&ep, "background_activity", "", 9, json!({}), None).unwrap();
        assert!(activity_9["swarms"].as_array().unwrap().is_empty());

        for (key, owner) in [("task-swarm-alias", 7), ("swarm-1", 7), ("run-1", 9)] {
            let result = CommandControlClient::call(
                &ep, "swarm_agent_stop", key, owner, json!({"agent_id":"agent-a"}), None,
            ).unwrap();
            assert_eq!(result, Value::Null);
            assert!(!agent_a_cancel.is_cancelled());
        }

        // Stop single agent `agent-a`.
        let stop_a = CommandControlClient::call(
            &ep,
            "swarm_agent_stop",
            "run-1",
            7,
            json!({"agent_id": "agent-a"}),
            None,
        )
        .unwrap();
        assert_eq!(stop_a["stopped"], true);
        assert!(agent_a_cancel.is_cancelled());
        assert!(!agent_b_cancel.is_cancelled());

        let queued = CommandControlClient::call(
            &ep, "swarm_agent_stop", "run-1", 7, json!({"agent_id":"agent-b"}), None,
        ).unwrap();
        assert_eq!(queued, json!({"stopped":false, "reason":"not_running", "status":"queued"}));
        assert!(!agent_b_cancel.is_cancelled());

        // Second stop on already-stopped agent reports not_running.
        let stop_a_again = CommandControlClient::call(
            &ep,
            "swarm_agent_stop",
            "run-1",
            7,
            json!({"agent_id": "agent-a"}),
            None,
        )
        .unwrap();
        assert_eq!(stop_a_again["stopped"], false);
        assert_eq!(stop_a_again["reason"], "not_running");

        // Abort entire swarm cancels swarm + remaining agent-b.
        let aborted_sw =
            CommandControlClient::call(&ep, "swarm_abort", "run-1", 7, json!({}), None).unwrap();
        assert_eq!(aborted_sw["aborted"], true);
        assert!(swarm_cancel.is_cancelled());
        assert!(agent_b_cancel.is_cancelled());

        // 3. `guidance_answer` waking a live blocking `PendingHumanGateRegistry` waiter.
        let waiter = handler
            .human_gates
            .open_gate(7, "gate-42", &CancelToken::new())
            .unwrap();
        let waiter_thread = thread::spawn(move || waiter.wait_timeout(Duration::from_secs(3)));
        // Foreign owner cannot resolve gate-42.
        let foreign_gate = CommandControlClient::call(
            &ep,
            "guidance_answer",
            "gate-42",
            9,
            json!({"response": "hijack"}),
            None,
        )
        .unwrap();
        assert_eq!(foreign_gate, Value::Null);
        let resolved_gate = CommandControlClient::call(
            &ep,
            "guidance_answer",
            "gate-42",
            7,
            json!({"response": "approved"}),
            None,
        )
        .unwrap();
        assert_eq!(resolved_gate, json!({"resolved": true}));
        assert_eq!(waiter_thread.join().unwrap().as_deref(), Some("approved"));

        // 4. `storage_rpc_metrics`.
        let metrics =
            CommandControlClient::call(&ep, "storage_rpc_metrics", "", 7, json!({}), None).unwrap();
        let hists = metrics["histograms"].as_array().unwrap();
        assert_eq!(hists.len(), 2);
        assert_eq!(hists[0]["buckets"].as_array().unwrap().len(), 13);
        assert_eq!(hists[0]["counts"].as_array().unwrap().len(), 13);

        // 5. `mcp_reconcile` queues asynchronously.
        let mcp_res = CommandControlClient::call(
            &ep,
            "mcp_reconcile",
            "",
            7,
            json!({"server": "filesystem", "action": "connect"}),
            None,
        )
        .unwrap();
        assert_eq!(mcp_res, json!({"scheduled": true}));
        let received = mcp_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(received, (7, "filesystem".into(), "connect".into()));
        assert_eq!(handler.recorded_mcp_reconciles().len(), 1);

        // 6. `device_policy_reconcile` evicts only caller's cached policy.
        let policy_res =
            CommandControlClient::call(&ep, "device_policy_reconcile", "", 7, json!({}), None)
                .unwrap();
        assert_eq!(policy_res, json!({"applied": true}));
        assert!(handler.cached_device_policy(7).is_none());
        assert!(handler.cached_device_policy(9).is_some());

        // 7. `channel_outbox_state` & `channel_outbox_wake` (owner-scoped).
        let ch_state_7 =
            CommandControlClient::call(&ep, "channel_outbox_state", "", 7, json!({}), None)
                .unwrap();
        assert_eq!(ch_state_7, json!({"channels": ["telegram"]}));
        let ch_state_9 =
            CommandControlClient::call(&ep, "channel_outbox_state", "", 9, json!({}), None)
                .unwrap();
        assert_eq!(ch_state_9, json!({"channels": []}));
        let ch_wake_7 =
            CommandControlClient::call(&ep, "channel_outbox_wake", "", 7, json!({}), None).unwrap();
        assert_eq!(ch_wake_7, json!({"woken": true}));
        assert_eq!(channel_wakes.load(Ordering::SeqCst), 1);
        let ch_wake_9 =
            CommandControlClient::call(&ep, "channel_outbox_wake", "", 9, json!({}), None).unwrap();
        assert_eq!(ch_wake_9, json!({"woken": false}));

        // 8. `manual_detect` bounds result to 5000 chars and enforces exact params.
        let md_res = CommandControlClient::call(
            &ep,
            "manual_detect",
            "task-md-1",
            7,
            json!({
                "conversation_id": "conv-1",
                "turn_id": "turn-1",
                "attempt_id": "att-1",
                "schedule_id": "sched-1",
            }),
            None,
        )
        .unwrap();
        assert_eq!(md_res["success"], true);
        assert_eq!(
            md_res["result"].as_str().unwrap().chars().count(),
            MANUAL_DETECT_RESULT_MAX
        );

        // 9. Resident extensions: `wake` and `shutdown`.
        let wake_res = CommandControlClient::call(&ep, "wake", "", 7, json!({}), None).unwrap();
        assert_eq!(wake_res["woken"], true);
        assert_eq!(wake_count.load(Ordering::SeqCst), 1);

        let shutdown_res = CommandControlClient::call(
            &ep,
            "shutdown",
            "",
            7,
            json!({"reason": "planned_drain"}),
            None,
        )
        .unwrap();
        assert_eq!(shutdown_res["draining"], true);
        assert_eq!(
            shutdown_reasons.lock().unwrap().as_slice(),
            &["planned_drain".to_owned()]
        );

        // 10. `ControlEndpoint::from_service_state_file` validation (valid, non-ready, mismatch).
        let state_dir =
            std::env::temp_dir().join(format!("tofu-state-file-unit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&state_dir);
        let state_path = state_dir.join("service.json");
        std::fs::write(
            &state_path,
            serde_json::to_vec(&json!({
                "format": "tofu.execution-service/v1",
                "serviceId": ep.service_id,
                "state": "ready",
                "commandControl": ep.to_json(),
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            ControlEndpoint::from_service_state_file(&state_path).unwrap(),
            ep
        );
        // Non-ready state fails closed.
        std::fs::write(
            &state_path,
            serde_json::to_vec(&json!({
                "format": "tofu.execution-service/v1",
                "serviceId": ep.service_id,
                "state": "stopped",
                "commandControl": ep.to_json(),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(ControlEndpoint::from_service_state_file(&state_path).is_err());
        // Mismatched serviceId fails closed.
        std::fs::write(
            &state_path,
            serde_json::to_vec(&json!({
                "format": "tofu.execution-service/v1",
                "serviceId": "other-service",
                "state": "ready",
                "commandControl": ep.to_json(),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(ControlEndpoint::from_service_state_file(&state_path).is_err());
        #[cfg(target_os = "linux")]
        {
            let pid = std::process::id();
            let started = super::super::serve::read_proc_start_ticks(pid).unwrap();
            let mut current = json!({
                "format":"tofu.execution-service/v1","serviceId":ep.service_id,
                "state":"ready","commandControl":ep.to_json(),"pid":pid,
                "processStartTime":started,
            });
            std::fs::write(&state_path, current.to_string()).unwrap();
            assert_eq!(ControlEndpoint::probe_current_service_state(&state_path).unwrap(), Some(ep));
            current["processStartTime"] = json!(started + 1);
            std::fs::write(&state_path, current.to_string()).unwrap();
            assert!(ControlEndpoint::probe_current_service_state(&state_path).unwrap().is_none());
            assert!(ControlEndpoint::from_current_service_state(&state_path).is_err());
            current["commandControl"]["serviceId"] = json!("wrong-service");
            std::fs::write(&state_path, current.to_string()).unwrap();
            assert!(ControlEndpoint::probe_current_service_state(&state_path).is_err());
        }
        let _ = std::fs::remove_dir_all(&state_dir);

        server.close();
    }
}
