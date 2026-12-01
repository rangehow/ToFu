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
//!   before returning; dropping a network client never abandons physical work.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::cancel::CancelToken;
use super::steer::{INJECTION_PREVIEW_CHARS, MAX_STEER_TEXT_CHARS, STEER_BLOCK_PREFIX};
use crate::pyjson::py_prefix;

/// Contract format string (`contracts/command_control_v1.json`).
pub const FORMAT: &str = "tofu.execution-command-control/v1";
/// Shared confirmation budget (`contracts/command_control_v1.json`).
pub const ACKNOWLEDGEMENT_MS: u64 = 2000;
/// `lib/human_gate_contract.py::MAX_HUMAN_GATE_RESPONSE_LENGTH`.
pub const MAX_HUMAN_GATE_RESPONSE_LENGTH: usize = 8000;
/// `contracts/command_control_v1.json::semantics.manualDetectWire`.
pub const MANUAL_DETECT_TASK_ID_MAX: usize = 256;
pub const MANUAL_DETECT_PARAM_ID_MAX: usize = 128;
pub const MANUAL_DETECT_RESULT_MAX: usize = 5000;
/// Protocol bound on a single control frame payload (generously above any
/// contracted request/response while refusing corrupt u32 allocations).
const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub const METHODS: [&str; 16] = [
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
    "mcp_reconcile",
    "device_policy_reconcile",
    "retained_source_fingerprint",
    "channel_outbox_wake",
    "channel_outbox_state",
    "manual_detect",
];

pub const OWNER_METHODS: [&str; 7] = [
    "background_activity",
    "storage_rpc_metrics",
    "mcp_reconcile",
    "device_policy_reconcile",
    "retained_source_fingerprint",
    "channel_outbox_wake",
    "channel_outbox_state",
];

/// Resident `tofu-engine serve` owner-scoped control methods (empty `taskId`).
pub const RESIDENT_OWNER_METHODS: [&str; 2] = ["health", "active_turns"];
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

fn now_unix_ms() -> u64 {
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
    started_at_ms: u64,
    steers: VecDeque<Value>,
    guidance_answers: VecDeque<String>,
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

/// Owner-scoped registry of live Turns hosted in this resident process.
/// Holds no capacity cap: every accepted Turn registers freely.
#[derive(Default)]
pub struct ActiveTurnRegistry {
    turns: Mutex<HashMap<String, ActiveTurnEntry>>,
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
                started_at_ms: now_unix_ms(),
                steers: VecDeque::new(),
                guidance_answers: VecDeque::new(),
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

    pub fn active_count(&self) -> usize {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).len()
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

    /// Owner-scoped `task_view` (`{"task": ..., "workUnit": null}` or `None`).
    pub fn task_view_owned(&self, owner_user_id: u64, task_id: &str) -> Option<Value> {
        let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get(task_id)
            .filter(|e| e.owner_user_id == owner_user_id)?;
        Some(json!({
            "task": Self::project_task_view(entry),
            "workUnit": Value::Null,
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
        let (cancel, pid) = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .get(task_id)
                .filter(|e| e.owner_user_id == owner_user_id)?;
            (entry.cancel.clone(), entry.pid)
        };
        cancel.cancel(reason);
        match pid.filter(|&p| p > 0) {
            Some(live_pid) => Some(json!({
                "interrupted": true,
                "pid": live_pid,
            })),
            None => Some(json!({
                "interrupted": false,
                "reason": "no_live_command_process",
            })),
        }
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
        Ok(entry.steers.len())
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

/// Authenticated, contract-validated `command_control_v1` request.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlRequest {
    pub request_id: String,
    pub owner_id: u64,
    pub method: String,
    pub task_id: String,
    pub params: Map<String, Value>,
    pub deadline_unix_ms: u64,
}

/// Control execution port injected into [`CommandControlServer`].
pub trait ControlHandler: Send + Sync + 'static {
    fn handle(&self, request: &ControlRequest, closing: bool) -> Result<Value, String>;
}

/// Optional source pin metadata for `retained_source_fingerprint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedSourceFingerprint {
    pub source_sha256: String,
    pub source_files: u64,
}

/// Default resident control handler wired to [`ActiveTurnRegistry`].
pub struct ResidentControlHandler {
    pub registry: Arc<ActiveTurnRegistry>,
    pub source_fingerprint: Option<RetainedSourceFingerprint>,
    pub hosted_channels: Mutex<Vec<String>>,
    pub device_policy_invalidations: AtomicUsize,
    endpoint: OnceLock<ControlEndpoint>,
    started_at_ms: u64,
    steer_seq: AtomicU64,
}

impl ResidentControlHandler {
    pub fn new(registry: Arc<ActiveTurnRegistry>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            source_fingerprint: None,
            hosted_channels: Mutex::new(Vec::new()),
            device_policy_invalidations: AtomicUsize::new(0),
            endpoint: OnceLock::new(),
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
            source_fingerprint: Some(fingerprint),
            hosted_channels: Mutex::new(Vec::new()),
            device_policy_invalidations: AtomicUsize::new(0),
            endpoint: OnceLock::new(),
            started_at_ms: now_unix_ms(),
            steer_seq: AtomicU64::new(1),
        })
    }

    /// Bind the listening loopback endpoint after `CommandControlServer::start`
    /// so `health` RPCs report exact `serviceId`, `host`, and `port`.
    pub fn bind_endpoint(&self, endpoint: ControlEndpoint) {
        let _ = self.endpoint.set(endpoint);
    }
}

impl ControlHandler for ResidentControlHandler {
    fn handle(&self, request: &ControlRequest, closing: bool) -> Result<Value, String> {
        match request.method.as_str() {
            "health" => {
                let (service_id, host, port) = match self.endpoint.get() {
                    Some(ep) => (ep.service_id.as_str(), ep.host.as_str(), ep.port),
                    None => ("", "127.0.0.1", 0),
                };
                Ok(json!({
                    "state": if closing { "closing" } else { "ready" },
                    "serviceId": service_id,
                    "host": host,
                    "port": port,
                    "pid": std::process::id(),
                    "activeTurns": self.registry.active_count(),
                    "startedAtMs": self.started_at_ms,
                }))
            }
            "active_turns" => Ok(json!({
                "turns": self.registry.list_owned(request.owner_id),
            })),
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
            "guidance_answer" => {
                let response = request
                    .params
                    .get("response")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(self
                    .registry
                    .resolve_guidance_owned(request.owner_id, &request.task_id, response)
                    .unwrap_or(Value::Null))
            }
            "background_activity" => Ok(json!({
                "swarms": [],
                "backgroundCommands": [],
            })),
            "storage_rpc_metrics" => Ok(json!({
                "histograms": [],
            })),
            "mcp_reconcile" => Ok(json!({
                "scheduled": !closing,
            })),
            "device_policy_reconcile" => {
                self.device_policy_invalidations
                    .fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "applied": true,
                }))
            }
            "channel_outbox_wake" => {
                let has_channels = !self
                    .hosted_channels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
                Ok(json!({"woken": has_channels}))
            }
            "channel_outbox_state" => {
                let mut channels = self
                    .hosted_channels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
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
            "background" | "swarm_abort" | "swarm_agent_stop" | "swarm_status" => Ok(Value::Null),
            "manual_detect" => Ok(json!({
                "success": Value::Null,
                "result": "manual_detect requires primary scheduler binding",
            })),
            _ => Err("control_refused".into()),
        }
    }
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
        "swarm_agent_stop" => {
            params.len() == 1
                && params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
        }
        "guidance_answer" => {
            params.len() == 1
                && params
                    .get("response")
                    .and_then(Value::as_str)
                    .is_some_and(|r| {
                        !r.trim().is_empty() && r.chars().count() <= MAX_HUMAN_GATE_RESPONSE_LENGTH
                    })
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
        "abort" => {
            params.is_empty()
                || (params.len() == 1
                    && params
                        .get("reason")
                        .and_then(Value::as_str)
                        .is_some_and(|r| !r.is_empty() && r.chars().count() <= 128))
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
                        let _ = done.join();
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
        // Unblock listener.incoming() cleanly on loopback.
        let addr: SocketAddr = format!("{}:{}", self.endpoint.host, self.endpoint.port)
            .parse()
            .expect("loopback control address parses");
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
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
            let _ = handle.join();
        }
    }
}

impl Drop for CommandControlServer {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

fn serve_connection(mut stream: TcpStream, shared: &ServerShared, handler: &dyn ControlHandler) {
    let ack_timeout = Duration::from_millis(ACKNOWLEDGEMENT_MS);
    let _ = stream.set_read_timeout(Some(ack_timeout));
    let _ = stream.set_write_timeout(Some(ack_timeout));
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
                            handler.handle(&req, closing)
                        })) {
                            Ok(Ok(value)) => (value, None),
                            Ok(Err(code))
                                if matches!(
                                    code.as_str(),
                                    "control_refused" | "control_unavailable" | "control_failed"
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
    if let Ok(encoded) = encode_frame(&response) {
        let _ = stream.write_all(&encoded);
        let _ = stream.flush();
    }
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
        let deadline = deadline_unix_ms.unwrap_or_else(|| now_unix_ms() + ACKNOWLEDGEMENT_MS);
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
        let response = Self::send_raw_json(endpoint, &payload)?;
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
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let _ = stream.set_nodelay(true);
        let encoded = encode_frame(payload).map_err(|err| ControlClientError {
            code: "control_failed".into(),
            detail: format!("encode failed: {err}"),
        })?;
        stream
            .write_all(&encoded)
            .and_then(|()| stream.flush())
            .map_err(|err| ControlClientError {
                code: "control_unavailable".into(),
                detail: format!("write failed: {err}"),
            })?;
        read_frame(&mut stream).map_err(|err| ControlClientError {
            code: "control_unavailable".into(),
            detail: format!("read response failed: {err}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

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

        // Interrupt returns positive pid when live command PID exists, and cancels token.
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
        assert!(cancel_a.is_cancelled());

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
        assert!(cancel_b.is_cancelled());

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
}
