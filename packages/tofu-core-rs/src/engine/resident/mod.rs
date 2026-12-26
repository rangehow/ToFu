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

use super::cancel::CancelToken;
use super::client_tool_handoff::{self, ClientToolOutcome, ClientToolReply, PendingClientTool};
use super::steer::{INJECTION_PREVIEW_CHARS, MAX_STEER_TEXT_CHARS, STEER_BLOCK_PREFIX};
use super::storage_v2::{dispatch_attempt_worker, read_attempt, StorageIdentity, WorkerClaim};
use crate::pyjson::py_prefix;
use serde_json::{json, Map, Value};
use std::collections::{hash_map::Entry, BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_storage_client::{StorageBackend, StorageObserver, StorageV2Client};

mod active_turns;
mod background_handles;
mod control_client;
mod control_server;
mod endpoint_auth;
mod human_gates;
mod settled_turns;
mod swarm_registry;

pub use active_turns::{
    ActiveTurnGuard, ActiveTurnRegistration, ActiveTurnRegistry, CommandRoundGuard, LiveAttempt,
    RestartRequester, REFUSED_BY_PLANNED_RESTART,
};
pub(super) use background_handles::BackgroundCommandScope;
use background_handles::{background_start_instant, ForegroundCommandSlot};
#[cfg(all(test, target_os = "linux"))]
use background_handles::{wait_for_handoff_stop, HandoffStop, HandoffStopState};
pub use background_handles::{BackgroundCommandHandle, BackgroundHandoffFn};
#[cfg(target_os = "linux")]
pub(super) use background_handles::{BackgroundStopTarget, RecoveredBackgroundObservation};
#[cfg(test)]
use control_client::reply_read_timeout;
use control_client::reply_work_budget;
pub use control_client::{CommandControlClient, ControlClientError};
use control_server::{encode_frame, read_frame};
pub use control_server::{
    reload_persisted_catalog_overlay_from_config_dir, validate_request, ChannelWakeCallback,
    CommandControlServer, ControlHandler, ControlRequest, GitHubAccountProbe, ManualDetectCallback,
    McpReconcileCallback, ResidentControlHandler, RetainedSourceFingerprint, ShutdownCallback,
    StorageRpcMetricsObserver, WakeCallback, STORAGE_RPC_BUCKETS,
};
use endpoint_auth::generate_bearer_token;
pub(super) use endpoint_auth::now_unix_ms;
pub use endpoint_auth::{constant_time_eq, ControlEndpoint, ResidentHealth};
pub use human_gates::{HumanGateWaiter, PendingHumanGateRegistry};
pub use swarm_registry::{SwarmAgentState, SwarmSessionRegistry, SwarmSessionState};

/// Contract format string (`contracts/command_control_v1.json`).
pub const FORMAT: &str = "tofu.execution-command-control/v1";

/// Shared confirmation budget (`contracts/command_control_v1.json`).
pub const ACKNOWLEDGEMENT_MS: u64 = 2000;

/// The manager publishes the execution service incarnation under project/data.
pub const EXECUTION_SERVICE_STATE_NAME: &str = "execution-service.json";

/// `packages/tofu-core-utils/src`.
pub const MAX_HUMAN_GATE_RESPONSE_LENGTH: usize = 8000;

/// `contracts/command_control_v1.json::semantics.manualDetectWire`.
pub const MANUAL_DETECT_TASK_ID_MAX: usize = 256;

pub const MANUAL_DETECT_PARAM_ID_MAX: usize = 128;

pub const MANUAL_DETECT_RESULT_MAX: usize = 5000;

/// Protocol bound on a single control frame payload (generously above any
/// contracted request/response while refusing corrupt u32 allocations).
const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub const METHODS: [&str; 31] = [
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
    "supply_health_ingest",
    "supply_health_snapshot",
    "catalog_overlay_reload",
];

pub const OWNER_METHODS: [&str; 20] = [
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
    "supply_health_ingest",
    "supply_health_snapshot",
    "catalog_overlay_reload",
];

/// Resident `tofu-engine serve` owner-scoped control methods (empty `taskId`).
pub const RESIDENT_OWNER_METHODS: [&str; 7] = [
    "health",
    "active_turns",
    "list_active_tasks",
    "wake",
    "scheduled_compaction_hint",
    "abort_conversation_background_commands",
    "shutdown",
];

/// Resident `tofu-engine serve` task-scoped control methods (non-empty `taskId`).
pub const RESIDENT_TASK_METHODS: [&str; 3] = ["steer", "abort", "remove_settled_task"];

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

use tofu_contracts::live_guidance::{LiveGuidanceCommand, LiveGuidanceTarget};

#[cfg(test)]
mod tests;
